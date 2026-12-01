//! The files a power cut can leave at any moment of an operation on a recorded file, each opened
//! and judged against the commits it may stand on.
//!
//! The disk holds everything before the last sync. Of what the library asked since:
//! - each write is on the disk whole, absent, or torn (a write of several 4 KiB blocks with only
//!   its first blocks; a header write with only its first or its last bytes);
//! - the writes land in any order: a later write may be there while an earlier one is not, and
//!   the reverse;
//! - the file's length is, independently of the writes, the length the last sync made safe, any
//!   length set since, or a length part way into a length change: 1, 512 and 4,095 bytes past
//!   the old end and past the last page boundary before the new end, and 8 KiB past the old end.
//!   A write past the length is cut off with it; a length past the writes reads as zeros.
//!
//! Between two syncs (a stretch), at every one of those lengths, the cuts are:
//! - a cut after every write and every length change, with every write issued so far on the disk;
//! - with every write of the stretch issued: none of them on the disk; each one lost alone; each
//!   pair lost; each one alone on the disk; each write of several blocks torn after each block;
//! - and each header write torn after its first or its last bytes, every 32 and on each side of
//!   the byte that names the primary slot and of each slot's bounds, once with every write before
//!   it on the disk and once alone.
//!
//! Not generated: three or more writes lost together (beyond every write after a cut point, all
//! writes, or all but one); a torn write together with a lost one; a page write torn inside a
//! 4 KiB block; a length change part way through a stretch together with a later write that the
//! shorter length would have cut off and a still later length restored; a file longer than one
//! region (4 GiB), so no region boundary is crossed, since every cut holds its whole file in
//! memory; a reader opened while a writer still runs. A reader here opens alone, before any
//! writer, so it may stand only on the commit the operation began on or the new one.
//!
//! A cut is opened unless it is covered: when it differs from a cut already opened only in bytes
//! that no handle of that open read, and has the same length, every handle reads the same bytes
//! and so gives the same result. Such a cut is counted with that result, not opened again.
#![allow(dead_code)]

use super::common::ROWS;
use super::recording::{Event, PAGE, apply, is_header};
use redb::{BackendError, ReadableDatabase, ReadableTable, StorageBackend};
use std::fmt::{Debug, Formatter};
use std::io;
use std::ops::{Range, RangeInclusive};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// How many rows a commit serves, and a digest of every key and value in key order.
pub type Digest = (usize, u64);

/// A commit a cut may open on: its id (a close takes more than one) and its rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub ids: RangeInclusive<u64>,
    pub rows: Digest,
}

/// What a reader or writer is served: the commit's id, the digest of every row, the digest of
/// every row but 1 to 3, and rows 1 to 3.
pub struct Served {
    pub id: u64,
    pub all: Digest,
    pub rest: Digest,
    pub first: Vec<(u64, Vec<u8>)>,
}

/// Folds bytes into a digest, eight at a time.
fn fold(mut h: u64, bytes: &[u8]) -> u64 {
    let mut words = bytes.chunks_exact(8);
    for word in &mut words {
        h = (h ^ u64::from_le_bytes(word.try_into().unwrap())).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    for &byte in words.remainder() {
        h = (h ^ u64::from(byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    h.rotate_left(29)
}

pub fn served(db: &impl ReadableDatabase) -> Result<Served, redb::Error> {
    let read = db.begin_read()?;
    let table = read.open_table(ROWS)?;
    let (mut count, mut rest) = (0, 0);
    let mut first = Vec::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        let (key, value) = (key.value(), value.value());
        if (1..=3).contains(&key) {
            first.push((key, value.to_vec()));
        } else {
            count += 1;
            rest = fold(rest, &key.to_le_bytes());
            rest = fold(rest, &(value.len() as u64).to_le_bytes());
            rest = fold(rest, value);
        }
    }
    let all = first.iter().fold(rest, |h, (key, value)| {
        fold(
            fold(
                fold(h, &key.to_le_bytes()),
                &(value.len() as u64).to_le_bytes(),
            ),
            value,
        )
    });
    Ok(Served {
        id: read.commit_id(),
        all: (count + first.len(), all),
        rest: (count, rest),
        first,
    })
}

pub fn commit_of(db: &impl ReadableDatabase) -> Commit {
    let now = served(db).unwrap();
    Commit {
        ids: now.id..=now.id,
        rows: now.all,
    }
}

/// One operation and every event of its file before and during it.
pub struct Operation {
    pub name: &'static str,
    /// The file before the first event.
    pub base: Vec<u8>,
    pub events: Vec<Event>,
    /// The operation's events are `events[start..]`.
    pub start: usize,
    /// The commit the operation began on, and what it left.
    pub old: Commit,
    pub new: Commit,
}

impl Operation {
    pub fn own(&self) -> &[Event] {
        &self.events[self.start..]
    }

    /// Whether the file is longer after the operation than before it.
    pub fn grows(&self) -> bool {
        replay(self, self.events.len()).len() > replay(self, self.start).len()
    }

    /// Whether the operation writes a page that an earlier event wrote.
    pub fn rewrites_a_page(&self) -> bool {
        let earlier: std::collections::HashSet<u64> = self.events[..self.start]
            .iter()
            .filter_map(|e| e.span().map(|(at, _)| at))
            .filter(|at| *at >= PAGE)
            .collect();
        self.own()
            .iter()
            .filter_map(Event::span)
            .any(|(at, _)| earlier.contains(&at))
    }

    /// The commits a cut whose disk holds `events[..from]` may open on. Once the operation's last
    /// sync is on the disk, its commit is durable and the writer must stand on it. Before that,
    /// the writer stands on the commit the operation began on or the new one. A reader alone
    /// (no writer running) stands on one of those two at any cut: the commit the operation began
    /// on had returned, so a reader never goes back past it.
    fn may(&self, who: Who, from: usize) -> Vec<Commit> {
        let last = (self.start..self.events.len())
            .rev()
            .find(|at| self.events[*at] == Event::Sync);
        let durable = last.is_some_and(|at| at < from);
        let (old, new) = (self.old.clone(), self.new.clone());
        match (who, durable) {
            (Who::Writer, true) => vec![new],
            (Who::Writer, false) | (Who::Reader, _) => vec![old, new],
        }
    }
}

/// Which of the model's cuts a run judges.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CutSet {
    /// Every cut the model holds.
    Every,
    /// The cuts a commit's safety rests on: of each length change, only the lengths 1 and 4,095
    /// bytes past the old end and 1 byte short of the new end, besides the lengths every cut takes;
    /// of each header write, only the tears on each side of the byte that names the primary slot
    /// and of the bounds between the slots, which split that byte from the slots.
    Core,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Who {
    Writer,
    Reader,
}

/// What an open of a cut gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Right,
    Refused(String),
    Wrong(String),
}

/// What an open of a cut gave, and the byte ranges every handle it opened read.
pub type Opened = (Verdict, Vec<(u64, u64)>);

/// Opens a cut file and judges it against the commits it may stand on.
pub type Open = dyn Fn(Vec<u8>, &[Commit]) -> Opened + Sync;

/// `None` when commit `id` is one of `may` and serves its rows, else what is wrong.
pub fn stands_on(may: &[Commit], id: u64, rows: Digest) -> Option<String> {
    match may.iter().find(|c| c.ids.contains(&id)) {
        None => Some(format!(
            "stood on commit {id}, not one of {:?}",
            may.iter().map(|c| &c.ids).collect::<Vec<_>>()
        )),
        Some(c) if c.rows != rows => Some(format!(
            "stood on commit {id} but served {} rows that are not its {}",
            rows.0, c.rows.0
        )),
        Some(_) => None,
    }
}

/// A file in memory that lists the byte ranges every handle on it reads. A clone shares it.
#[derive(Clone, Default)]
pub struct CutFile {
    image: Arc<Mutex<Vec<u8>>>,
    reads: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl Debug for CutFile {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("CutFile")
    }
}

impl CutFile {
    pub fn new(image: Vec<u8>) -> CutFile {
        CutFile {
            image: Arc::new(Mutex::new(image)),
            reads: Arc::default(),
        }
    }

    pub fn reads(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

impl StorageBackend for CutFile {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.image.lock().unwrap().len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.reads
            .lock()
            .unwrap()
            .push((offset, offset + out.len() as u64));
        let image = self.image.lock().unwrap();
        let end = offset as usize + out.len();
        if end > image.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        out.copy_from_slice(&image[offset as usize..end]);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.image.lock().unwrap().resize(len as usize, 0);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        put(&mut self.image.lock().unwrap(), offset, data);
        Ok(())
    }
}

/// Runs `open` and turns a panic into a wrong verdict.
pub fn judged(open: impl FnOnce() -> Verdict) -> Verdict {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(open)).unwrap_or_else(|panic| {
        let said = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        Verdict::Wrong(format!("panicked: {said}"))
    })
}

/// Byte ranges read, sorted and merged.
#[derive(Debug, Default)]
struct Reads(Vec<(u64, u64)>);

impl Reads {
    fn of(mut list: Vec<(u64, u64)>) -> Reads {
        list.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(list.len());
        for (from, to) in list {
            match merged.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => merged.push((from, to)),
            }
        }
        Reads(merged)
    }

    fn touches(&self, (from, to): (u64, u64)) -> bool {
        let at = self.0.partition_point(|&(_, end)| end <= from);
        from < to && at < self.0.len() && self.0[at].0 < to
    }
}

/// Which part of each write of a stretch a cut keeps.
#[derive(Clone, Debug)]
enum Keep {
    All,
    None,
    LostOne(usize),
    LostTwo(usize, usize),
    OnlyOne(usize),
    /// This write only in part, every other whole.
    Torn(usize, Range<usize>),
    /// This write only in part, every other lost.
    OnlyTorn(usize, Range<usize>),
}

impl Keep {
    fn part(&self, at: usize, len: usize) -> Option<Range<usize>> {
        let whole = Some(0..len);
        match self {
            Keep::All => whole,
            Keep::None => None,
            Keep::LostOne(a) => (at != *a).then_some(0..len),
            Keep::LostTwo(a, b) => (at != *a && at != *b).then_some(0..len),
            Keep::OnlyOne(a) => (at == *a).then_some(0..len),
            Keep::Torn(a, part) if at == *a => Some(part.clone()),
            Keep::Torn(..) => whole,
            Keep::OnlyTorn(a, part) => (at == *a).then(|| part.clone()),
        }
    }
}

/// What one operation's cuts gave.
#[derive(Debug, Default, Clone)]
pub struct Tally {
    pub cuts: usize,
    pub opened: usize,
    pub right: usize,
    pub refused: usize,
    pub wrong: usize,
    /// Of the refused and wrong cuts, those whose length is not a whole number of pages.
    pub inside_a_page: usize,
    /// The first refused or wrong cuts at a whole number of pages, then inside a page.
    pub failures: Vec<String>,
    pub failures_inside_a_page: Vec<String>,
}

impl Tally {
    fn count(&mut self, verdict: &Verdict, times: usize, len: u64, what: impl FnOnce() -> String) {
        self.cuts += times;
        let said = match verdict {
            Verdict::Right => {
                self.right += times;
                return;
            }
            Verdict::Refused(said) => {
                self.refused += times;
                said
            }
            Verdict::Wrong(said) => {
                self.wrong += times;
                said
            }
        };
        let list = if len.is_multiple_of(PAGE) {
            &mut self.failures
        } else {
            self.inside_a_page += times;
            &mut self.failures_inside_a_page
        };
        if list.len() < 6 && times > 0 {
            list.push(format!("{}: {said}", what()));
        }
    }

    fn add(&mut self, other: Tally) {
        self.cuts += other.cuts;
        self.opened += other.opened;
        self.right += other.right;
        self.refused += other.refused;
        self.wrong += other.wrong;
        self.inside_a_page += other.inside_a_page;
        for (mine, theirs) in [
            (&mut self.failures, other.failures),
            (
                &mut self.failures_inside_a_page,
                other.failures_inside_a_page,
            ),
        ] {
            let room = 6usize.saturating_sub(mine.len());
            mine.extend(theirs.into_iter().take(room));
        }
    }
}

/// A stretch between two syncs: the disk holds `events[..from]`; cuts fall after `n` events
/// for `n` in `lo..=hi`.
#[derive(Clone, Copy, Debug)]
struct Stretch {
    from: usize,
    lo: usize,
    hi: usize,
}

fn stretches(op: &Operation) -> Vec<Stretch> {
    let end = op.events.len();
    let is_sync = |at: &usize| op.events[*at] == Event::Sync;
    let mut from = (0..op.start).rev().find(is_sync).map_or(0, |s| s + 1);
    let mut all = Vec::new();
    loop {
        let next = (from..end).find(is_sync).unwrap_or(end);
        all.push(Stretch {
            from,
            lo: from.max(op.start),
            hi: next,
        });
        if next == end {
            return all;
        }
        from = next + 1;
    }
}

fn put(image: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let end = offset as usize + data.len();
    if image.len() < end {
        image.resize(end, 0);
    }
    image[offset as usize..end].copy_from_slice(data);
}

fn replay(op: &Operation, upto: usize) -> Vec<u8> {
    let mut image = op.base.clone();
    op.events[..upto].iter().for_each(|e| apply(&mut image, e));
    image
}

/// The lengths a cut in the stretch may leave.
fn lengths(op: &Operation, stretch: Stretch, durable: u64, set: CutSet) -> Vec<u64> {
    let mut all = vec![durable];
    let mut now = durable;
    for event in &op.events[stretch.from..stretch.hi] {
        match event {
            Event::Write { .. } => now = now.max(event.span().unwrap().1),
            Event::SetLen(len) => {
                let (low, high) = (now.min(*len), now.max(*len));
                if high > low {
                    let last_page = (high - 1) / PAGE * PAGE;
                    let mut inside: Vec<u64> = match set {
                        CutSet::Every => [1, 512, 4095]
                            .into_iter()
                            .flat_map(|k| [low + k, last_page + k])
                            .chain([low + 8192])
                            .collect(),
                        CutSet::Core => vec![low + 1, low + 4095, high - 1],
                    };
                    inside.retain(|l| *l < high);
                    all.extend(inside);
                }
                all.push(*len);
                now = *len;
            }
            Event::Sync => {}
        }
    }
    all.push(now);
    all.sort_unstable();
    all.dedup();
    all
}

/// Where a header write is torn: after its first, or last, this many bytes. Every 32 bytes, and
/// on each side of the byte that names the primary slot (offset 9) and of the slots' bounds (64,
/// 192 and 320). The core set keeps the tears that split the byte naming the primary from the slots.
fn tears(len: usize, set: CutSet) -> Vec<usize> {
    let mut at: Vec<usize> = match set {
        CutSet::Every => [1, 8, 9, 10, 11, 63, 65, 127, 129, 191, 193, 255, 257, 319]
            .into_iter()
            .chain((32..len).step_by(32))
            .collect(),
        CutSet::Core => vec![8, 9, 10, 11, 63, 65, 191, 193],
    };
    at.sort_unstable();
    at.dedup();
    at.retain(|k| *k < len);
    at
}

fn blocks(len: u64) -> usize {
    len.div_ceil(PAGE) as usize
}

/// How many cuts the model holds for this operation, counted from the shape of its events alone.
pub fn model_size(op: &Operation, set: CutSet) -> usize {
    let mut size = 0;
    for stretch in stretches(op) {
        let spans: Vec<(u64, u64)> = op.events[stretch.from..stretch.hi]
            .iter()
            .filter_map(Event::span)
            .collect();
        let w = spans.len();
        let torn: usize = spans
            .iter()
            .map(|(a, b)| blocks(b - a).saturating_sub(1))
            .sum();
        let durable = replay(op, stretch.from).len() as u64;
        let chain = stretch.hi - stretch.lo + 1;
        let per_length = chain + 1 + w + w * w.saturating_sub(1) / 2 + w + torn;
        let tears: usize = spans
            .iter()
            .filter(|(a, _)| *a < PAGE)
            .map(|(a, b)| 4 * tears((b - a) as usize, set).len())
            .sum();
        size += lengths(op, stretch, durable, set).len() * (per_length + tears);
    }
    size
}

/// A cut's verdict and the bytes its open read.
type Res = (Verdict, Arc<Reads>);

/// A cut to judge: the events it falls after, what it keeps of the writes, and the cuts already
/// judged that it differs from only in these byte ranges.
struct Job {
    upto: usize,
    keep: Keep,
    parents: Vec<(Res, Vec<(u64, u64)>)>,
}

/// How many opens may run at once, for every stretch together: each holds a whole file.
struct Slots {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn hold<R>(&self, work: impl FnOnce() -> R) -> R {
        let mut free = self.free.lock().unwrap();
        while *free == 0 {
            free = self.freed.wait(free).unwrap();
        }
        *free -= 1;
        drop(free);
        let done = work();
        *self.free.lock().unwrap() += 1;
        self.freed.notify_one();
        done
    }
}

/// The cuts of one stretch at one length.
struct Cuts<'a> {
    op: &'a Operation,
    stretch: Stretch,
    durable: &'a [u8],
    len: u64,
    may: Vec<Commit>,
    open: &'a Open,
    slots: &'a Slots,
    threads: usize,
    set: CutSet,
    tally: Tally,
}

impl Cuts<'_> {
    fn span(&self, at: usize) -> (u64, u64) {
        self.op.events[at].span().unwrap()
    }

    fn describe(&self, upto: usize, keep: &Keep) -> String {
        let at = |at: usize| at as i64 - self.op.start as i64;
        let write = |w: &usize| {
            let (a, b) = self.span(*w);
            format!("write {} ({a}..{b})", at(*w))
        };
        let keep = match keep {
            Keep::All => "every write since kept".to_string(),
            Keep::None => "every write since lost".to_string(),
            Keep::LostOne(a) => format!("{} lost", write(a)),
            Keep::LostTwo(a, b) => format!("{} and {} lost", write(a), write(b)),
            Keep::OnlyOne(a) => format!("only {} kept", write(a)),
            Keep::Torn(a, part) => format!("{} torn to bytes {part:?}", write(a)),
            Keep::OnlyTorn(a, part) => format!("only {} kept, torn to bytes {part:?}", write(a)),
        };
        format!(
            "{}: cut after event {} (synced to event {}), length {}, {keep}",
            self.op.name,
            at(upto),
            at(self.stretch.from),
            self.len
        )
    }

    fn image(&self, upto: usize, keep: &Keep) -> Vec<u8> {
        let mut image = self.durable.to_vec();
        for at in self.stretch.from..upto {
            if let Event::Write { offset, data } = &self.op.events[at]
                && let Some(part) = keep.part(at, data.len())
            {
                put(&mut image, offset + part.start as u64, &data[part]);
            }
        }
        image.resize(self.len as usize, 0);
        image
    }

    /// Whether `parent`'s open read none of the bytes in `changed` that lie inside the file.
    fn covers(&self, parent: &Res, changed: &[(u64, u64)]) -> bool {
        changed.iter().all(|&(a, b)| {
            let b = b.min(self.len);
            a >= b || !parent.1.touches((a, b))
        })
    }

    /// Judges each cut: with the result of the first of its parents whose open read none of the
    /// bytes it differs in, or else by opening it. The opens run side by side; the results are
    /// counted in the order of `jobs`.
    fn batch(&mut self, jobs: Vec<Job>) -> Vec<Res> {
        let mut results: Vec<Option<Res>> = jobs
            .iter()
            .map(|job| {
                let parent = job.parents.iter().find(|(p, c)| self.covers(p, c));
                parent.map(|(p, _)| p.clone())
            })
            .collect();
        let to_open: Vec<usize> = (0..jobs.len()).filter(|i| results[*i].is_none()).collect();
        let next = AtomicUsize::new(0);
        let opened = Mutex::new(Vec::new());
        let this = &*self;
        std::thread::scope(|scope| {
            for _ in 0..this.threads.min(to_open.len()) {
                scope.spawn(|| {
                    while let Some(&at) = to_open.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let job = &jobs[at];
                        let (verdict, reads) = this
                            .slots
                            .hold(|| (this.open)(this.image(job.upto, &job.keep), &this.may));
                        let res = (verdict, Arc::new(Reads::of(reads)));
                        opened.lock().unwrap().push((at, res));
                    }
                });
            }
        });
        for (at, res) in opened.into_inner().unwrap() {
            results[at] = Some(res);
        }
        self.tally.opened += to_open.len();
        let mut tally = std::mem::take(&mut self.tally);
        let results: Vec<Res> = results.into_iter().map(Option::unwrap).collect();
        for (job, res) in jobs.iter().zip(&results) {
            tally.count(&res.0, 1, self.len, || self.describe(job.upto, &job.keep));
        }
        self.tally = tally;
        results
    }

    fn cut(&mut self, upto: usize, keep: Keep, parents: Vec<(Res, Vec<(u64, u64)>)>) -> Res {
        let job = Job {
            upto,
            keep,
            parents,
        };
        self.batch(vec![job]).remove(0)
    }

    fn run(&mut self) {
        let Stretch { from, lo, hi } = self.stretch;
        let writes: Vec<usize> = (from..hi)
            .filter(|at| self.op.events[*at].span().is_some())
            .collect();
        let op = self.op;
        let span = move |at: usize| vec![op.events[at].span().unwrap()];
        let mut chain: Vec<Res> = Vec::new();
        for n in lo..=hi {
            let parents = match chain.last() {
                None => Vec::new(),
                Some(before) => {
                    let changed = self.op.events[n - 1].span().into_iter().collect();
                    vec![(before.clone(), changed)]
                }
            };
            let res = self.cut(n, Keep::All, parents);
            chain.push(res);
        }
        let all = chain.last().unwrap().clone();
        let issued: Vec<(u64, u64)> = (from..lo)
            .filter_map(|at| self.op.events[at].span())
            .collect();
        let none = self.cut(hi, Keep::None, vec![(chain[0].clone(), issued)]);
        let jobs = writes
            .iter()
            .map(|&w| Job {
                upto: hi,
                keep: Keep::LostOne(w),
                parents: vec![(all.clone(), span(w))],
            })
            .collect();
        let lost = self.batch(jobs);
        // Every pair of lost writes that the open with every write kept never read gives its
        // result; the other pairs are each judged once.
        let alike: Vec<bool> = lost.iter().map(|l| Arc::ptr_eq(&l.1, &all.1)).collect();
        let same = alike.iter().filter(|a| **a).count();
        let mut tally = std::mem::take(&mut self.tally);
        tally.count(&all.0, same * same.saturating_sub(1) / 2, self.len, || {
            format!(
                "{}: pairs of writes no open read lost, at length {}",
                self.op.name, self.len
            )
        });
        self.tally = tally;
        let mut jobs = Vec::new();
        for i in (0..writes.len()).filter(|i| !alike[*i]) {
            for j in (0..writes.len()).filter(|j| *j != i && (alike[*j] || *j > i)) {
                jobs.push(Job {
                    upto: hi,
                    keep: Keep::LostTwo(writes[i.min(j)], writes[i.max(j)]),
                    parents: vec![
                        (lost[i].clone(), span(writes[j])),
                        (lost[j].clone(), span(writes[i])),
                    ],
                });
            }
        }
        self.batch(jobs);
        let jobs = writes
            .iter()
            .map(|&w| Job {
                upto: hi,
                keep: Keep::OnlyOne(w),
                parents: vec![(none.clone(), span(w))],
            })
            .collect();
        let only = self.batch(jobs);
        let mut jobs = Vec::new();
        for &w in &writes {
            let (a, b) = self.span(w);
            for k in 1..blocks(b - a) {
                jobs.push(Job {
                    upto: hi,
                    keep: Keep::Torn(w, 0..k * PAGE as usize),
                    parents: vec![(all.clone(), vec![(a + k as u64 * PAGE, b)])],
                });
            }
        }
        self.batch(jobs);
        let mut jobs = Vec::new();
        for (nth, &w) in writes.iter().enumerate() {
            if !is_header(&self.op.events[w]) {
                continue;
            }
            let (a, b) = self.span(w);
            let len = (b - a) as usize;
            let upto: Vec<_> = (w >= lo)
                .then(|| (chain[w + 1 - lo].clone(), span(w)))
                .into_iter()
                .collect();
            for k in tears(len, self.set) {
                for part in [0..k, len - k..len] {
                    jobs.push(Job {
                        upto: w + 1,
                        keep: Keep::Torn(w, part.clone()),
                        parents: upto.clone(),
                    });
                    jobs.push(Job {
                        upto: w + 1,
                        keep: Keep::OnlyTorn(w, part),
                        parents: vec![(only[nth].clone(), span(w))],
                    });
                }
            }
        }
        self.batch(jobs);
    }
}

/// Every cut of `set` of every operation, with at most `threads` opens at once; one tally per
/// operation.
pub fn run(ops: &[Operation], who: Who, open: &Open, threads: usize, set: CutSet) -> Vec<Tally> {
    let work: Vec<(usize, Stretch, u64)> = ops
        .iter()
        .enumerate()
        .flat_map(|(at, op)| {
            stretches(op).into_iter().flat_map(move |s| {
                let durable = replay(op, s.from).len() as u64;
                lengths(op, s, durable, set)
                    .into_iter()
                    .map(move |len| (at, s, len))
            })
        })
        .collect();
    let slots = Slots {
        free: Mutex::new(threads),
        freed: Condvar::new(),
    };
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(&(at, stretch, len)) = work.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let op = &ops[at];
                    let durable = replay(op, stretch.from);
                    let mut cuts = Cuts {
                        op,
                        stretch,
                        durable: &durable,
                        len,
                        may: op.may(who, stretch.from),
                        open,
                        slots: &slots,
                        threads,
                        set,
                        tally: Tally::default(),
                    };
                    cuts.run();
                    done.lock()
                        .unwrap()
                        .push((at, stretch.from, len, cuts.tally));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|(at, from, len, _)| (*at, *from, *len));
    let mut tallies = vec![Tally::default(); ops.len()];
    for (at, _, _, tally) in done {
        tallies[at].add(tally);
    }
    tallies
}

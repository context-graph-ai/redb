//! The proof that a commit a reader beside the writer has marked is neither refused nor rewritten
//! while the writer commits on. The caller says which settings the writer's builder carries.
#![allow(dead_code)]

use super::beside::{Given, newest};
use super::common::{commit_rows, folder, length, rows_at};
use super::plain_file::{PlainFile, ServedHeader, Watch, pass};
use redb::{Builder, ReadOnlyDatabase, ReadableDatabase};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Barrier, Mutex};

/// A reader of `file` with a cache of `bytes` beside its writer, and what the file is watched by.
pub fn cached(
    settings: &dyn Fn(&mut Builder),
    file: PlainFile,
    bytes: usize,
) -> (ReadOnlyDatabase, Arc<Watch>, Arc<AtomicU64>) {
    let (watch, pages) = (file.watch.clone(), file.read_pages.clone());
    let mut builder = Builder::new();
    settings(&mut builder);
    let reader = builder
        .set_cache_size(bytes)
        .open_beside_writer_with_backend(file);
    (reader.unwrap(), watch, pages)
}

fn keep(list: &Mutex<Option<BTreeSet<u64>>>) {
    *list.lock().unwrap() = Some(BTreeSet::new());
}

fn kept(list: &Mutex<Option<BTreeSet<u64>>>) -> BTreeSet<u64> {
    list.lock().unwrap().take().unwrap()
}

// While the writer asks which commits readers hold, no page the commit a reader holds reaches is
// reused but by its answer, bookkeeping pages included. A reader opened at 3 that marks before
// (`asked_first` false) or just after the writer asked begins on 4, the newest whole commit or the
// one before a torn newest header, and checks it stopped past the header while the writer makes
// `MORE` commits (asked first, 5 is one): it is not refused, and the writer wrote none of the
// pages it read. With no mark held, freed pages are reused.
pub fn a_commit_a_reader_has_marked_stays_whole_while_the_writer_commits_on(
    settings: &dyn Fn(&mut Builder),
) {
    const MORE: u64 = 2;
    let mut taken = rows_at(1..=50, 4);
    taken.extend(rows_at(51..=2000, 3));
    for (asked_first, torn) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("asked first {asked_first}, newest header torn {torn}");
        let path = folder(&format!("beside-{asked_first}-{torn}")).join("data");
        let (held, asked) = (Arc::new(Mutex::new(None)), Arc::<Watch>::default());
        let (answer, question) = (held.clone(), asked.clone());
        let file = PlainFile::open(&path, Vec::new());
        let written = file.watch.clone();
        let mut builder = Builder::new();
        settings(&mut builder);
        let db = builder
            .set_held_commits_callback(move || {
                let oldest = *answer.lock().unwrap();
                pass(&question.gate);
                oldest
            })
            .create_with_backend(file)
            .unwrap();
        (1..=3).for_each(|version| commit_rows(&db, 1..=2000, version));
        let header = ServedHeader::default();
        let (reader, read, _) = cached(settings, PlainFile::serving(&path, header.clone()), 0);
        // The newest header as a cut in its checksum would leave it, served to the reader.
        let tear = || {
            let mut bytes = std::fs::read(&path).unwrap()[..320].to_vec();
            let slot = 64 + usize::from(bytes[9] & 1) * 128;
            bytes[slot + 120] ^= 1;
            *header.lock().unwrap() = Some(bytes);
        };
        let (stop_read, stop_write) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        // The reader begins and stops past the header while `first` runs and `versions` commit.
        let beside = |first: &dyn Fn(), versions: RangeInclusive<u64>| {
            *read.gate.lock().unwrap() = Some(stop_read.clone());
            std::thread::scope(|scope| {
                let reading = scope.spawn(|| newest(&reader));
                stop_read.wait();
                first();
                versions.for_each(|v| commit_rows(&db, 1..=50, v));
                stop_read.wait();
                reading.join().unwrap()
            })
        };
        let mark = || {
            *held.lock().unwrap() = Some(0);
            keep(&written.written);
        };
        keep(&read.read);
        commit_rows(&db, 1..=50, 4);
        let four = db.begin_read().unwrap().commit_id();
        let given: Given = if asked_first {
            *asked.gate.lock().unwrap() = Some(stop_write.clone());
            std::thread::scope(|scope| {
                let writing = scope.spawn(|| commit_rows(&db, 1..=50, 5));
                stop_write.wait();
                mark();
                if !torn {
                    return beside(
                        &|| {
                            stop_write.wait();
                        },
                        6..=4 + MORE,
                    );
                }
                stop_write.wait();
                writing.join().unwrap();
                tear();
                beside(&|| {}, 6..=5 + MORE)
            })
        } else {
            mark();
            if torn {
                commit_rows(&db, 1..=50, 5);
                tear();
            }
            let next = 5 + u64::from(torn);
            beside(&|| {}, next..=next + MORE - 1)
        };
        let (id, rows) = given.unwrap_or_else(|error| panic!("{case}: refused: {error}"));
        assert!(
            (id, &rows) == (four, &taken),
            "{case}: the reader that marked commit 4 is given commit 4 whole"
        );
        let (read, written) = (kept(&read.read), kept(&written.written));
        let under: Vec<_> = read.intersection(&written).filter(|at| **at > 0).collect();
        assert!(
            under.is_empty(),
            "{case}: pages {under:?} that the held commit reads were written again"
        );
        *held.lock().unwrap() = None;
        (10..=13).for_each(|version| commit_rows(&db, 1..=50, version));
        let size = length(&path);
        (14..=33).for_each(|version| commit_rows(&db, 1..=50, version));
        assert!(
            length(&path) <= size,
            "{case}: with no mark held, freed pages are reused and the file stops growing"
        );
    }
}

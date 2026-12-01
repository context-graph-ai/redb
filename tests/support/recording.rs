//! A storage backend that keeps its file in memory and records, in order, every write, every
//! change of length and every sync the library asks of it.
//!
//! Reads see every write at once, the way a second process reading the file through the
//! operating system's cache does. A power cut keeps only what a sync made safe, plus, if the
//! test says so, a prefix of the writes since: [`RecordingFile::replay`] gives the file such a cut
//! leaves. Several handles can share one file: the writer's, and a reader's that logs its own
//! reads.
#![allow(dead_code)]

use redb::{BackendError, StorageBackend};
use std::fmt::{Debug, Formatter};
use std::io;
use std::sync::{Arc, Mutex};

type Done<T> = Result<T, BackendError>;

/// One thing the library asked of the backend.
#[derive(Clone, PartialEq, Eq)]
pub enum Event {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
    Sync,
}

impl Debug for Event {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Event::Write { offset, data } => write!(f, "write {} bytes at {offset}", data.len()),
            Event::SetLen(len) => write!(f, "set length {len}"),
            Event::Sync => write!(f, "sync"),
        }
    }
}

impl Event {
    /// The bytes `[start, end)` this write covers, if it is a write.
    pub fn span(&self) -> Option<(u64, u64)> {
        match self {
            Event::Write { offset, data } => Some((*offset, *offset + data.len() as u64)),
            _ => None,
        }
    }
}

/// The first page of the file holds the header; the library's default page size is 4 KiB.
pub const PAGE: u64 = 4096;

/// Whether this event writes bytes of the header page.
pub fn is_header(e: &Event) -> bool {
    e.span().is_some_and(|(from, _)| from < PAGE)
}

#[derive(Default)]
struct Disk {
    /// The file as it was before the first recorded event.
    base: Vec<u8>,
    /// The file as reads see it: every write so far.
    image: Vec<u8>,
    events: Vec<Event>,
}

type Hook = Box<dyn FnMut() + Send>;
/// The byte ranges read since reads were started, `None` while they are not being kept.
type Reads = Arc<Mutex<Option<Vec<(u64, u64)>>>>;

/// A handle on a recorded file. A clone from [`RecordingFile::beside`] shares the file.
#[derive(Clone)]
pub struct RecordingFile {
    disk: Arc<Mutex<Disk>>,
    /// Called at the start of each sync, before it takes effect, with no lock of the file held.
    before_sync: Arc<Mutex<Option<Hook>>>,
    /// While it holds a list, each read through this handle adds its byte range.
    reads: Reads,
}

impl Debug for RecordingFile {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordingFile")
    }
}

impl Default for RecordingFile {
    fn default() -> Self {
        RecordingFile::from_image(Vec::new())
    }
}

/// Applies one event to a file image.
pub fn apply(image: &mut Vec<u8>, event: &Event) {
    match event {
        Event::Write { offset, data } => {
            let end = *offset as usize + data.len();
            if image.len() < end {
                image.resize(end, 0);
            }
            image[*offset as usize..end].copy_from_slice(data);
        }
        Event::SetLen(len) => image.resize(*len as usize, 0),
        Event::Sync => {}
    }
}

impl RecordingFile {
    /// A file that holds `image` already, with nothing recorded yet.
    pub fn from_image(image: Vec<u8>) -> RecordingFile {
        let disk = Disk {
            base: image.clone(),
            image,
            events: Vec::new(),
        };
        RecordingFile {
            disk: Arc::new(Mutex::new(disk)),
            before_sync: Arc::default(),
            reads: Arc::default(),
        }
    }

    /// Another handle on the same file, with its own read list and no hook: what a second
    /// program opening the file gets.
    pub fn beside(&self) -> RecordingFile {
        RecordingFile {
            disk: self.disk.clone(),
            before_sync: Arc::default(),
            reads: Arc::default(),
        }
    }

    /// Runs `hook` at the start of every sync this handle is asked for.
    pub fn set_before_sync(&self, hook: impl FnMut() + Send + 'static) {
        *self.before_sync.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn clear_before_sync(&self) {
        *self.before_sync.lock().unwrap() = None;
    }

    /// Starts listing the byte ranges this handle reads, from now.
    pub fn start_reads(&self) {
        *self.reads.lock().unwrap() = Some(Vec::new());
    }

    /// The ranges listed since `start_reads`, and stops listing.
    pub fn take_reads(&self) -> Vec<(u64, u64)> {
        self.reads.lock().unwrap().take().unwrap_or_default()
    }

    /// How many events there are so far; a later `events_since` starts here.
    pub fn mark(&self) -> usize {
        self.disk.lock().unwrap().events.len()
    }

    pub fn events_since(&self, mark: usize) -> Vec<Event> {
        self.disk.lock().unwrap().events[mark..].to_vec()
    }

    /// The file as it is now, which is what any reader of it sees.
    pub fn image(&self) -> Vec<u8> {
        self.disk.lock().unwrap().image.clone()
    }

    /// The file a power cut right after the first `events` events leaves. A sync makes safe
    /// everything before it. With `keep_unsynced` the cut also keeps every write since the last
    /// sync, which is the most the disk may have taken in; without it, all of those are lost.
    pub fn replay(&self, events: usize, keep_unsynced: bool) -> Vec<u8> {
        let disk = self.disk.lock().unwrap();
        let (mut image, mut safe) = (disk.base.clone(), disk.base.clone());
        for event in &disk.events[..events] {
            apply(&mut image, event);
            if *event == Event::Sync {
                safe = image.clone();
            }
        }
        if keep_unsynced { image } else { safe }
    }

    /// A new, unrecorded file holding what `replay` gives.
    pub fn after_cut(&self, events: usize, keep_unsynced: bool) -> RecordingFile {
        RecordingFile::from_image(self.replay(events, keep_unsynced))
    }
}

impl StorageBackend for RecordingFile {
    fn len(&self) -> Done<u64> {
        Ok(self.disk.lock().unwrap().image.len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Done<()> {
        if let Some(list) = self.reads.lock().unwrap().as_mut() {
            list.push((offset, offset + out.len() as u64));
        }
        let disk = self.disk.lock().unwrap();
        let end = offset as usize + out.len();
        if end > disk.image.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        out.copy_from_slice(&disk.image[offset as usize..end]);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Done<()> {
        let mut disk = self.disk.lock().unwrap();
        let event = Event::SetLen(len);
        apply(&mut disk.image, &event);
        disk.events.push(event);
        Ok(())
    }

    fn sync_data(&self) -> Done<()> {
        if let Some(hook) = self.before_sync.lock().unwrap().as_mut() {
            hook();
        }
        self.disk.lock().unwrap().events.push(Event::Sync);
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Done<()> {
        let mut disk = self.disk.lock().unwrap();
        let event = Event::Write {
            offset,
            data: data.to_vec(),
        };
        apply(&mut disk.image, &event);
        disk.events.push(event);
        Ok(())
    }
}

//! A file its writer holds opens for reading in another handle, and each read transaction on it
//! is given the newest commit the writer made, with its id. A read transaction says the id of the
//! commit it reads. The writer is opened the way the engine opens it, with a held-commits callback:
//! a plain writer makes a second, unsynced commit after a commit that frees pages, which no other
//! process can see, so a reader beside a writer exists only with such a writer.
#![cfg(unix)]

use redb::ReadableDatabase;

#[path = "support/beside.rs"]
mod beside;
#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;

use beside::{newest, reader};
use common::{commit_rows, folder, rows_at};
use engine::engine_writer;

#[test]
fn a_reader_opened_beside_a_live_writer_reads_each_new_commit_at_its_next_read() {
    let path = folder("a-reader-reads-each-new-commit").join("data");
    let writer = engine_writer(&path);
    commit_rows(&writer, 1..=3, 1);
    let reader = reader(&path);
    let mut last = None;
    for version in 2..=5 {
        let (id, rows) = newest(&reader).unwrap();
        let writer_id = writer.begin_read().unwrap().commit_id();
        assert_eq!(
            id,
            writer_id,
            "the reader's read names the commit the writer made last, version {}",
            version - 1
        );
        assert_eq!(
            rows,
            rows_at(1..=3, version - 1),
            "the reader's read holds the rows of the newest commit"
        );
        assert_eq!(
            newest(&reader).unwrap().0,
            id,
            "two reads of the same commit give the same id"
        );
        if let Some(last) = last {
            assert!(id > last, "ids rise with every commit of the file");
        }
        last = Some(id);
        commit_rows(&writer, 1..=3, version);
    }
}

/// A backend that serves a header with a bit flipped, once per offset listed, as a read caught
/// halfway through the writer's header write would.
#[derive(Debug)]
struct Torn {
    file: plain_file::PlainFile,
    flips: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
}

impl redb::StorageBackend for Torn {
    fn len(&self) -> Result<u64, redb::BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), redb::BackendError> {
        self.file.read(offset, out)?;
        self.flips.lock().unwrap().retain(|at| {
            let inside = (offset..offset + out.len() as u64).contains(at);
            if inside {
                out[(*at - offset) as usize] ^= 1;
            }
            !inside
        });
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), redb::BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), redb::BackendError> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), redb::BackendError> {
        self.file.write(offset, data)
    }
}

/// A program is promised that a reader beside a writer that resizes the file at every commit is
/// never given the commit before the newest and never refused with both commit slots damaged:
/// another process can read the header while it is half written, so the reader reads it again
/// until two reads agree. The half-written read is made here by flipping a bit in the checksum
/// of the newest slot, then of both slots, in the first read of the header only.
#[test]
fn a_header_read_while_the_writer_writes_it_is_read_again_and_never_serves_an_older_commit() {
    let path = folder("header-read-twice").join("data");
    let writer = engine_writer(&path);
    // Rows that make the file longer at every commit.
    for version in 1..=4 {
        commit_rows(&writer, 1..=version * 300, version);
    }
    for (both, what) in [(false, "the newest slot"), (true, "both slots")] {
        let flips_now = std::sync::Arc::<std::sync::Mutex<Vec<u64>>>::default();
        let torn = Torn {
            file: plain_file::PlainFile::read_only(&path),
            flips: flips_now.clone(),
        };
        let reader = engine::engine_reader(torn).unwrap();
        let (newest_id, rows) = newest(&reader).unwrap();
        assert_eq!(newest_id, writer.begin_read().unwrap().commit_id());
        let header = std::fs::read(&path).unwrap();
        let slot = |n: usize| 64 + n * 128;
        let primary = usize::from(header[9] & 1);
        let mut flips = vec![slot(primary) as u64 + 120];
        if both {
            flips.push(slot(1 - primary) as u64 + 120);
        }
        *flips_now.lock().unwrap() = flips;
        let again = newest(&reader).unwrap_or_else(|error| {
            panic!("{what} torn in one read of the header: refused: {error}")
        });
        assert_eq!(
            again.0, newest_id,
            "{what} torn in one read of the header: the reader reads it again and is given the newest commit, not an older one"
        );
        assert_eq!(again.1, rows);
    }
}

//! A failed read is returned to the caller; whether it also ends the handle is the backend's
//! answer to `failed_read_ends_handle`: by default it does, as upstream's does, and a backend that
//! says no keeps the handle usable. A read past the file's end is refused as damage.
#![cfg(unix)]

use redb::{BackendError, Database, ReadableDatabase, ReadableTable, StorageBackend};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit_rows, folder, value};
use plain_file::PlainFile;

/// A file whose next read fails once when `fail` is set, and which says whether such a failure
/// ends the handle.
#[derive(Debug)]
struct Flaky {
    file: PlainFile,
    fail: Arc<AtomicBool>,
    ends_handle: bool,
}

impl StorageBackend for Flaky {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        if self.fail.swap(false, Relaxed) {
            return Err(io::Error::other("the drive failed one read").into());
        }
        self.file.read(offset, out)
    }
    fn failed_read_ends_handle(&self) -> bool {
        self.ends_handle
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.file.write(offset, data)
    }
}

/// A store of rows more than the cache holds, with no cache, so every read reaches the backend;
/// the file is `fail`ed once, and the first read of a row is the one that meets it.
fn store(name: &str, ends_handle: bool) -> (Database, Arc<AtomicBool>, std::path::PathBuf) {
    let path = folder(name).join("data");
    let fail = Arc::new(AtomicBool::new(false));
    let backend = Flaky {
        file: PlainFile::open(&path, Vec::new()),
        fail: fail.clone(),
        ends_handle,
    };
    let mut builder = Database::builder();
    builder.set_cache_size(0);
    let db = builder.create_with_backend(backend).unwrap();
    commit_rows(&db, 1..=300, 1);
    (db, fail, path)
}

fn row(db: &Database, key: u64) -> Result<Option<Vec<u8>>, redb::Error> {
    let read = db.begin_read()?;
    let table = read.open_table(ROWS)?;
    Ok(table.get(key)?.map(|v| v.value().to_vec()))
}

/// A program is promised that when the backend says a failed read does not end the handle, the
/// read's error is returned to the caller and the same handle reads and commits afterwards.
#[test]
fn a_failed_read_is_returned_and_the_handle_stays_usable_when_the_backend_says_so() {
    let (db, fail, _) = store("failed-read-usable", false);
    fail.store(true, Relaxed);
    let failed = row(&db, 150);
    assert!(
        matches!(failed, Err(redb::Error::Io(_))),
        "the failed read is returned to the caller as the drive's error: {failed:?}"
    );
    assert_eq!(
        row(&db, 150).unwrap(),
        Some(value(150, 1)),
        "the same handle reads the row once the drive answers again"
    );
    commit_rows(&db, 1..=5, 2);
    assert_eq!(
        row(&db, 3).unwrap(),
        Some(value(3, 2)),
        "the same handle commits after the failed read"
    );
}

/// A program is promised that with the default answer, a failed read ends the handle as upstream's
/// does: every later call reports the failure, however the drive answers now.
#[test]
fn by_default_a_failed_read_ends_the_handle() {
    let (db, fail, _) = store("failed-read-ends", true);
    fail.store(true, Relaxed);
    assert!(row(&db, 150).is_err(), "the failed read is returned");
    for call in 1..=2 {
        let later = row(&db, 150);
        assert!(
            matches!(later, Err(redb::Error::PreviousIo)),
            "call {call} after the failed read reports the earlier failure, as upstream's handle does: {later:?}"
        );
    }
}

/// A program is promised that a read past the end of the file is refused as damage, not handed to
/// the drive and not answered with bytes.
#[test]
fn a_read_past_the_end_of_the_file_is_refused_as_damage() {
    let (db, _, path) = store("read-past-the-end", false);
    // The file is cut short under the open handle, as a damaged volume leaves it.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(2 * 4096)
        .unwrap();
    let outcome = (1..=300).map(|key| row(&db, key)).find(Result::is_err);
    assert!(
        matches!(outcome, Some(Err(redb::Error::Corrupted(_)))),
        "a row whose page lies past the end of the file is refused as damage: {outcome:?}"
    );
}

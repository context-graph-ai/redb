//! `WriteTransaction::reserve(pages)` leaves at least that many pages free for later work in the
//! same transaction, so the file does not grow while that work takes them, and the declared size
//! limit still applies to the reserve.
#![cfg(unix)]

use redb::{Database, ReadableDatabase, ReadableTableMetadata, StorageError};
use std::io;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use common::{ROWS, commit_rows, fill};
use recording::{Event, RecordingFile};

/// Pages the work below takes: one value of 3,000 bytes fills a leaf of its own. More than the
/// file holds when it is new, so work without a reserve has to lengthen it.
const ROWS_TAKEN: u64 = 500;
const RESERVED: usize = 600;

fn lengthenings(file: &RecordingFile, from: usize) -> usize {
    file.events_since(from)
        .iter()
        .filter(|event| matches!(event, Event::SetLen(_)))
        .count()
}

#[test]
fn work_that_takes_pages_a_reserve_left_free_does_not_lengthen_the_file() {
    // Without a reserve the same work lengthens the file, or the test would say nothing.
    let file = RecordingFile::default();
    let db = Database::builder()
        .create_with_backend(file.clone())
        .unwrap();
    let mark = file.mark();
    let write = db.begin_write().unwrap();
    fill(&write, ROWS, 0..ROWS_TAKEN, &[7; 3000]);
    assert!(
        lengthenings(&file, mark) > 0,
        "{ROWS_TAKEN} pages of rows are more than a new file holds, so the work lengthens it"
    );
    drop(write);

    let file = RecordingFile::default();
    let db = Database::builder()
        .create_with_backend(file.clone())
        .unwrap();
    let mut write = db.begin_write().unwrap();
    write.reserve(RESERVED).unwrap();
    let mark = file.mark();
    fill(&write, ROWS, 0..ROWS_TAKEN, &[7; 3000]);
    assert_eq!(
        lengthenings(&file, mark),
        0,
        "the room for {RESERVED} pages was taken when the transaction reserved it, so work that takes {ROWS_TAKEN} pages needs no more"
    );
    write.commit().unwrap();
    let table = db.begin_read().unwrap().open_table(ROWS).unwrap();
    assert_eq!(
        table.len().unwrap(),
        ROWS_TAKEN,
        "the rows written on the reserved pages are committed whole"
    );
}

#[test]
fn a_reserve_of_nothing_changes_nothing() {
    let file = RecordingFile::default();
    let db = Database::builder()
        .create_with_backend(file.clone())
        .unwrap();
    commit_rows(&db, 1..=10, 1);
    let mut write = db.begin_write().unwrap();
    let mark = file.mark();
    write.reserve(0).unwrap();
    assert!(
        file.events_since(mark).is_empty(),
        "a reserve of no pages asks nothing of the file"
    );
}

#[test]
fn a_reserve_the_size_limit_does_not_allow_is_refused_and_the_store_carries_on() {
    let file = RecordingFile::default();
    let db = Database::builder()
        .create_with_backend(file.clone())
        .unwrap();
    commit_rows(&db, 1..=10, 1);
    let length = file.image().len() as u64;
    db.set_file_size_limit(Some(length));
    let mut write = db.begin_write().unwrap();
    let refused = write.reserve(100_000);
    assert!(
        matches!(&refused, Err(StorageError::Io(e))
            if e.kind() == io::ErrorKind::StorageFull
                && e.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>())),
        "a reserve is room the file must give, so the limit that refuses growth refuses it, as a storage-full error that names the limit: {refused:?}"
    );
    assert_eq!(
        file.image().len() as u64,
        length,
        "the refused reserve left the file as long as it was"
    );
    write.abort().unwrap();
    db.set_file_size_limit(None);
    commit_rows(&db, 11..=11, 2);
    assert_eq!(
        db.begin_read()
            .unwrap()
            .open_table(ROWS)
            .unwrap()
            .len()
            .unwrap(),
        11,
        "a refused reserve is not a past failure: the next commit works"
    );
}

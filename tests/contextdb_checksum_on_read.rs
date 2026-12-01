//! A page read from disk whose bytes no longer match its checksum is refused as damage, never
//! answered as a value. The check is asked for with `Builder::set_verify_on_read(true)`.
#![cfg(unix)]

use redb::{
    Builder, Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, StorageError,
};
use std::path::Path;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit_rows, folder, value, writer};
use plain_file::PlainFile;

/// A builder with the check on read asked for, as the engine opens every database.
fn checked() -> Builder {
    let mut builder = Database::builder();
    builder.set_verify_on_read(true);
    builder
}

/// Opens the file with these offsets damaged and reads one row. The damage is in the leaf that
/// holds the row, which nothing reads before the row is asked for.
fn read_row(path: &Path, damaged: Vec<u64>, row: u64) -> Result<Vec<u8>, StorageError> {
    let db = checked()
        .create_with_backend(PlainFile::open(path, damaged))
        .unwrap();
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    let value = table.get(row)?.expect("the row was committed");
    Ok(value.value().to_vec())
}

#[test]
fn a_page_with_a_wrong_checksum_is_refused_as_damage_when_read() {
    let path = folder("a-page-with-a-wrong-checksum-is-refused").join("data");
    commit_rows(&writer(&path), 1..=500, 1);

    let stored = value(250, 1);
    assert_eq!(read_row(&path, Vec::new(), 250).unwrap(), stored);

    // Damage one byte in the middle of the row's value, wherever the file holds a copy of it.
    let file = std::fs::read(&path).unwrap();
    let damaged: Vec<u64> = file
        .windows(stored.len())
        .enumerate()
        .filter(|(_, window)| *window == stored.as_slice())
        .map(|(at, _)| (at + stored.len() / 2) as u64)
        .collect();
    assert!(
        !damaged.is_empty(),
        "the row's value is in the file as it was written"
    );

    match read_row(&path, damaged, 250) {
        Err(StorageError::Corrupted(_)) => {}
        Err(other) => {
            panic!("a damaged page must be refused as damage; it was refused as {other:?}")
        }
        Ok(answer) if answer == stored => panic!("the damage did not reach the read"),
        Ok(_) => panic!("a damaged page was answered with a wrong value"),
    }
}

/// A read made without a check, here a walk of the table for its statistics, must not leave the
/// page it read in the cache for a later read that checks: the damaged page is refused as damage,
/// never served from the cache. Which public reads are made without a check is the library's to
/// say; this uses the statistics walk, which reads every page of the table by position alone.
#[test]
fn a_page_read_without_a_check_is_never_served_from_the_cache_to_a_read_that_checks() {
    let path = folder("a-page-read-without-a-check").join("data");
    commit_rows(&writer(&path), 1..=500, 1);
    let stored = value(250, 1);
    let file = std::fs::read(&path).unwrap();
    let damaged: Vec<u64> = file
        .windows(stored.len())
        .enumerate()
        .filter(|(_, window)| *window == stored.as_slice())
        .map(|(at, _)| (at + stored.len() / 2) as u64)
        .collect();
    assert!(!damaged.is_empty(), "the row's value is in the file");
    let db = checked()
        .create_with_backend(PlainFile::open(&path, damaged))
        .unwrap();
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    // The unchecked read of every page, the damaged one included. Whatever it answers, it must
    // not have made the damaged page available to the read below as if it were sound.
    let _ = table.stats();
    match table.get(250) {
        Err(StorageError::Corrupted(_)) => {}
        Err(other) => {
            panic!("a damaged page must be refused as damage; it was refused as {other:?}")
        }
        Ok(answer) => panic!(
            "the damaged page was served from the cache to a read that checks, answering {:?}",
            answer.map(|v| v.value().to_vec() == stored)
        ),
    }
}

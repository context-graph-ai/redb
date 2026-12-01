//! Bytes 3840 to 4095 of page 0 are never written by this library: its header ends before them
//! and its first region starts at the page size, so a program that keeps bytes of its own there
//! finds them, byte for byte, after commits, a delete, a compaction, an aborted write, a reopen
//! and a reopen after a kill.
#![cfg(unix)]

use redb::{CompactionMode, Database};
use std::os::unix::fs::FileExt;
use std::path::Path;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{commit, commit_rows, remove, writer};

/// Bytes 3840 to 4095 of the file, read through a handle of the test's own.
fn ours(path: &Path) -> Vec<u8> {
    let mut bytes = vec![0; 256];
    let file = std::fs::File::open(path).unwrap();
    file.read_exact_at(&mut bytes, 3840).unwrap();
    bytes
}

#[test]
fn bytes_3840_to_4095_of_page_0_are_left_as_written() {
    let path = common::folder("page0-bytes").join("data");
    drop(Database::create(&path).unwrap());
    assert_eq!(ours(&path), [0; 256], "a new file holds zeros there");
    let written: Vec<u8> = (0..=255).collect();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&written, 3840).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let check = |what: &str| assert_eq!(ours(&path), written, "{what} changed the bytes");
    let mut db = writer(&path);
    for version in 1..=3 {
        commit_rows(&db, 1..=2000, version);
        check("a commit");
    }
    commit(&db, |write| remove(write, 1..=1500));
    check("a delete");
    while db.compact(CompactionMode::Maximum).unwrap() {}
    check("a compaction");
    let write = db.begin_write().unwrap();
    remove(&write, 1501..=2000);
    write.abort().unwrap();
    check("an aborted write");
    drop(db);
    check("a close");
    let db = writer(&path);
    commit_rows(&db, 1..=500, 4);
    check("a reopen and a commit");
    std::mem::forget(db); // a kill: nothing more is written
    drop(writer(&path));
    check("a reopen after a kill");
}

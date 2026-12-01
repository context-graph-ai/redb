//! Freed pages are written out in pieces while a transaction is open, and pages given back by a
//! transaction that is then aborted are the same after a full repair. These read and drive the
//! free-page counters of a write transaction, which the tidy-up also uses.
#![cfg(unix)]

use redb::{Builder, Database, ReadableDatabase, ReadableTable, ReadableTableMetadata};
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit_rows, folder, length, rows_of, writer};
use plain_file::PlainFile;

#[test]
fn an_aborted_prepare_restores_pages_before_full_repair() {
    let path = folder("aborted-release").join("data");
    let mut db = writer(&path);
    commit_rows(&db, 1..=200, 0);
    let pinned = db.begin_read().unwrap();
    commit_rows(&db, 1..=200, 1);
    drop(pinned);
    let mut write = db.begin_write().unwrap();
    let before = write.compaction_state().unwrap().0;
    write.prepare_compaction_commit().unwrap();
    assert!(
        write.compaction_state().unwrap().0 > before,
        "preparing a commit releases the pages no reader holds"
    );
    write.abort().unwrap();
    commit_rows(&db, 201..=201, 2);
    assert!(
        db.check_integrity().unwrap(),
        "the pages an aborted prepare gave back are allocated again, so the allocator agrees with the tree"
    );
    let copy = path.with_file_name("repair");
    std::fs::copy(&path, &copy).unwrap(); // Dirty header: reopen performs full repair.
    let mut repaired = Database::create(&copy).unwrap();
    assert!(repaired.check_integrity().unwrap());
    assert_eq!(
        rows_of(&repaired.begin_read().unwrap()),
        rows_of(&db.begin_read().unwrap()),
        "a full repair of the copy finds the same rows"
    );
}

#[test]
fn checkpoints_append_freed_pages_with_a_user_table_open() {
    const N: u64 = 3 * 4096;
    let path = folder("checkpoint-append").join("data");
    let file = PlainFile::open(&path, Vec::new());
    let sent = file.sent.clone();
    let mut builder = Builder::new();
    builder.set_incremental_recovery(true);
    let db = builder.set_cache_size(0).create_with_backend(file).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for n in 1..=N {
            table.insert(n, vec![7_u8; 4096].as_slice()).unwrap();
        }
    }
    write.commit().unwrap();
    let held = db.begin_read().unwrap();
    let free = db.begin_write().unwrap().compaction_state().unwrap().0;
    let initial_length = length(&path);
    for abort in [true, false] {
        let write = db.begin_write().unwrap();
        let mut table = write.open_table(ROWS).unwrap();
        let before = sent.load(Relaxed);
        write.flush_freed_pages().unwrap();
        assert_eq!(
            sent.load(Relaxed),
            before,
            "a checkpoint with nothing freed writes no pages"
        );
        for n in 1..=N {
            table.remove(n).unwrap();
            if n % 4096 == 0 {
                let before = sent.load(Relaxed);
                write.flush_freed_pages().unwrap();
                let written = sent.load(Relaxed) - before;
                assert!(
                    written > 0,
                    "a checkpoint writes the pages freed so far, with a user table open"
                );
            }
        }
        drop(table);
        if abort {
            write.abort().unwrap();
        } else {
            write.commit().unwrap();
        }
        let read = db.begin_read().unwrap();
        let table = read.open_table(ROWS).unwrap();
        assert_eq!(
            table.len().unwrap(),
            if abort { N } else { 0 },
            "an aborted transaction leaves every row, a committed one removes them"
        );
    }
    assert!(
        db.begin_write().unwrap().compaction_state().unwrap().2 >= N,
        "the pages the removals freed wait for the reader that holds the old commit"
    );
    for entry in held.open_table(ROWS).unwrap().iter().unwrap() {
        assert_eq!(entry.unwrap().1.value(), vec![7_u8; 4096]);
    }
    drop(held);
    for version in 0..8 {
        commit_rows(&db, 0..=0, version);
    }
    let after = db.begin_write().unwrap().compaction_state().unwrap().0;
    let trimmed = initial_length.saturating_sub(length(&path)) / 4096;
    assert!(
        after + trimmed >= free + N,
        "write-outs lost freed pages: every page the removals freed is free again or was trimmed off the file"
    );
}

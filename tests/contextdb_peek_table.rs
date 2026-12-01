//! `WriteTransaction::peek_table` reads a closed table at its current uncommitted root and refuses
//! a table that is open for writing.
#![cfg(unix)]

use redb::{
    Builder, CommitError, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    TableError,
};
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, folder};
use plain_file::PlainFile;

#[test]
fn peek_table_reads_a_closed_table_at_its_uncommitted_root() {
    const OTHER: TableDefinition<&str, &[u8]> = TableDefinition::new("rows");
    let path = folder("peek-table").join("data");
    let file = PlainFile::open(&path, Vec::new());
    let sent = file.sent.clone();
    let mut builder = Builder::new();
    builder.set_cache_size(64 * 1024);
    let db = builder.create_with_backend(file).unwrap();
    let write = db.begin_write().unwrap();
    assert!(
        matches!(
            write.peek_table(ROWS),
            Err(TableError::TableDoesNotExist(_))
        ),
        "a table that was never made cannot be peeked"
    );
    let mut table = write.open_table(ROWS).unwrap();
    assert!(
        matches!(
            write.peek_table(ROWS),
            Err(TableError::TableAlreadyOpen(..))
        ),
        "a table open for writing is refused"
    );
    let count = 2000u64;
    for row in 0..count {
        table.insert(row, [7u8; 3000].as_slice()).unwrap();
    }
    table.insert(0, [9u8].as_slice()).unwrap();
    table.remove(1).unwrap();
    drop(table);
    assert!(
        write.peek_table(OTHER).is_err(),
        "a table is peeked with the key and value types it was made with"
    );
    let peeked = write.peek_table(ROWS).unwrap();
    assert_eq!(
        peeked.get(0).unwrap().map(|row| row.value().to_vec()),
        Some(vec![9]),
        "the peek reads the uncommitted root: the row written in this transaction and not yet committed is the one it sees, not the committed table's"
    );
    assert!(
        peeked.get(1).unwrap().is_none(),
        "a peek does not see a row this transaction removed"
    );
    assert_eq!(
        peeked.get(count - 1).unwrap().unwrap().value(),
        &[7; 3000][..],
        "a peek sees a row this transaction wrote"
    );
    assert_eq!(peeked.len().unwrap(), count - 1);
    assert!(
        sent.load(Relaxed) > 0,
        "the rows are more than the cache holds, so the peek read pages that were written out before the commit"
    );
    drop(peeked);
    write
        .open_table(ROWS)
        .unwrap()
        .insert(count, [1u8].as_slice())
        .unwrap();
    write.commit().unwrap();
    let read = db.begin_read().unwrap().open_table(ROWS).unwrap();
    assert_eq!(
        read.len().unwrap(),
        count,
        "the commit holds what the peeks saw and what was written after them"
    );

    let write = db.begin_write().unwrap();
    assert!(write.delete_table(ROWS).unwrap());
    assert!(
        matches!(
            write.peek_table(ROWS),
            Err(TableError::TableDoesNotExist(_))
        ),
        "a table deleted in this transaction cannot be peeked"
    );
}

/// A program is promised that while a table from `peek_table` lives, the transaction refuses to
/// open that table, delete it, peek it again and commit, and that once the peek is dropped each of
/// them goes on. Abort is not refused: keeping a peeked table past its transaction is the caller's
/// duty.
#[test]
fn while_a_peeked_table_lives_the_transaction_refuses_to_open_delete_peek_again_or_commit() {
    let path = folder("peek-table-in-use").join("data");
    let db = Builder::new()
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    common::commit_rows(&db, 1..=10, 1);
    // A write transaction with a peeked table alive.
    let begin = || {
        let write = db.begin_write().unwrap();
        let peeked = write.peek_table(ROWS).unwrap();
        (write, peeked)
    };

    let (write, peeked) = begin();
    assert!(
        matches!(
            write.open_table(ROWS),
            Err(TableError::TableAlreadyOpen(..))
        ),
        "open_table is refused with TableAlreadyOpen while a peeked table lives"
    );
    assert!(
        matches!(
            write.delete_table(ROWS),
            Err(TableError::TableAlreadyOpen(..))
        ),
        "delete_table is refused with TableAlreadyOpen while a peeked table lives"
    );
    assert!(
        write.peek_table(ROWS).is_err(),
        "a second peek of the same table is refused while the first lives"
    );
    drop(peeked);
    assert!(
        write.peek_table(ROWS).is_ok(),
        "a peek goes on once the peeked table is dropped"
    );
    assert!(
        write.open_table(ROWS).is_ok(),
        "open_table goes on once the peeked table is dropped"
    );
    write.abort().unwrap();

    let (write, peeked) = begin();
    // The commit's error is a poisoned transaction (the only error besides a storage failure,
    // and no storage failed here).
    assert!(
        matches!(write.commit(), Err(CommitError::TransactionPoisoned)),
        "commit is refused while a peeked table lives"
    );
    drop(peeked);
    let (write, peeked) = begin();
    drop(peeked);
    write
        .commit()
        .expect("commit goes on once the peek is dropped");

    let (write, peeked) = begin();
    drop(peeked);
    assert!(
        write.delete_table(ROWS).unwrap(),
        "delete_table goes on once the peeked table is dropped"
    );
}

/// A program is promised that a table read inside a write counts as open while the table or any
/// range or guard taken from it lives, so a range kept past its peeked table never reads a row
/// this transaction removes and commits under it.
#[test]
fn a_range_kept_from_a_peeked_table_keeps_it_counted_as_open() {
    let path = folder("peek-table-range-kept").join("data");
    let db = Builder::new()
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    common::commit_rows(&db, 1..=10, 1);
    let write = db.begin_write().unwrap();
    let peeked = write.peek_table(ROWS).unwrap();
    let mut range = peeked.range_owned(..).unwrap();
    let guard = peeked.get_owned(5).unwrap().expect("a committed row");
    drop(peeked);
    let refused = |what: &str| {
        assert!(
            matches!(
                write.open_table(ROWS),
                Err(TableError::TableAlreadyOpen(..))
            ),
            "open_table is refused with TableAlreadyOpen with {what} from the peeked table alive"
        );
        assert!(
            matches!(
                write.delete_table(ROWS),
                Err(TableError::TableAlreadyOpen(..))
            ),
            "delete_table is refused with {what} from the peeked table alive"
        );
        assert!(
            write.peek_table(ROWS).is_err(),
            "a second peek is refused with {what} from the peeked table alive"
        );
    };
    refused("a range and a guard");
    assert_eq!(
        range.next().unwrap().unwrap().0.value(),
        1,
        "the kept range still reads the table it was taken from"
    );
    drop(range);
    refused("a guard");
    assert_eq!(guard.value(), common::value(5, 1).as_slice());
    drop(guard);
    assert!(
        write.peek_table(ROWS).is_ok(),
        "a peek goes on once the table and all taken from it are dropped"
    );
    assert!(
        write.open_table(ROWS).is_ok(),
        "open_table goes on once the table and all taken from it are dropped"
    );
    write.abort().unwrap();
}

/// A program is promised that a commit is refused while a range from a peeked table lives, and
/// that nothing the refused transaction wrote is kept.
#[test]
fn a_commit_while_a_range_from_a_peeked_table_lives_is_refused() {
    const NOTES: TableDefinition<u64, &[u8]> = TableDefinition::new("notes");
    let path = folder("peek-table-range-commit").join("data");
    let db = Builder::new()
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    common::commit_rows(&db, 1..=10, 1);
    let write = db.begin_write().unwrap();
    write
        .open_table(NOTES)
        .unwrap()
        .insert(1, [1u8].as_slice())
        .unwrap();
    let peeked = write.peek_table(ROWS).unwrap();
    let range = peeked.range_owned(..).unwrap();
    drop(peeked);
    assert!(
        matches!(write.commit(), Err(CommitError::TransactionPoisoned)),
        "commit is refused while a range from the peeked table lives"
    );
    drop(range);
    let next = db.begin_write().unwrap();
    assert!(
        matches!(
            next.peek_table(NOTES),
            Err(TableError::TableDoesNotExist(_))
        ),
        "the refused transaction's table was not kept"
    );
    let rows: Vec<(u64, Vec<u8>)> = next
        .peek_table(ROWS)
        .unwrap()
        .iter()
        .unwrap()
        .map(|e| {
            let (k, v) = e.unwrap();
            (k.value(), v.value().to_vec())
        })
        .collect();
    assert_eq!(
        rows,
        common::rows_at(1..=10, 1),
        "the next write transaction sees the rows of the last commit"
    );
}

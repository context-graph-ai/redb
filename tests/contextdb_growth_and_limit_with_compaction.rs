//! A size limit that leaves no room for a block of the size asked for, and a limit met inside a
//! commit, both leave the handle usable. These use the compaction counters of a write
//! transaction to use up the free pages first.
#![cfg(unix)]

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, StorageError};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit_rows, folder, length, value, writer};
use plain_file::PlainFile;

/// Before a growth, the layout it would give is checked to hold a block of the size asked for: a
/// size limit that leaves room for the pages but for no block of their size answers no room with
/// the file's length and the layout unchanged, and the next allocation that fits succeeds.
#[test]
fn a_size_limit_with_no_block_of_the_size_changes_nothing() {
    let path = folder("no-block-of-the-size").join("data");
    let db = writer(&path);
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(ROWS).unwrap();
    let mut row = 0;
    while write.compaction_state().unwrap().0 > 1 {
        row += 1; // use the free pages up, so the value below needs a growth
        table.insert(row, &[7u8; 2000][..]).unwrap();
    }
    let (_, pages, ..) = write.compaction_state().unwrap();
    // A block of 2^k pages starts at a multiple of 2^k pages. The layout's end is not one for this
    // k, so growing by exactly 2^k pages gives that many pages and no block of them.
    let block = 1u64 << (pages.trailing_zeros() + 1);
    let len = length(&path);
    db.set_file_size_limit(Some(len + block * 4096));
    let value = vec![1u8; (block * 4096 * 3 / 4) as usize];
    let refused = table.insert(0, value.as_slice()).map(|_| ());
    assert!(
        matches!(&refused, Err(StorageError::Io(e)) if e.kind() == io::ErrorKind::StorageFull),
        "no block of the size is no room: {refused:?}"
    );
    let after = (length(&path), write.compaction_state().unwrap().1);
    assert_eq!(
        after,
        (len, pages),
        "a refused growth leaves the length and layout"
    );
    table.insert(row + 1, &[7u8; 2000][..]).unwrap();
    drop(table);
    write.commit().unwrap();
}

#[test]
fn a_disk_limit_inside_commit_leaves_the_same_handle_usable() {
    for capped in [true, false] {
        for k in 1.. {
            let path = folder(&format!("late-commit-disk-limit-{capped}-{k}")).join("data");
            let backend = PlainFile::open(&path, Vec::new());
            let growth = backend.refuse_growth.clone();
            // Opened as the engine opens it: a refused commit leaves the handle usable under the fork's options.
            let db = engine::engine_builder()
                .create_with_backend(backend)
                .unwrap();
            commit_rows(&db, 0..=0, 0);
            let write = db.begin_write().unwrap();
            let mut count = 0;
            {
                let mut table = write.open_table(ROWS).unwrap();
                // Consume the current layout; commit must still allocate its bookkeeping.
                loop {
                    count += 1;
                    table.insert(count, &[7u8; 2000][..]).unwrap();
                    if write.compaction_state().unwrap().0 <= 1 {
                        break;
                    }
                    assert!(count < 10000, "the fixture must consume the free pages");
                }
            }
            // All row writes succeeded; only commit's bookkeeping can now need growth.
            db.set_file_size_limit(capped.then_some(0));
            growth.store(if capped { 0 } else { k }, Relaxed);
            let outcome = write.commit();
            if let Err(error) = &outcome {
                let redb::CommitError::Storage(StorageError::Io(io)) = error else {
                    panic!("the commit was refused as {error:?}");
                };
                assert_eq!(io.kind(), io::ErrorKind::StorageFull);
                if capped {
                    assert!(io.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>()));
                } else {
                    assert_eq!(io.to_string(), "growth refused inside commit");
                    assert_eq!(growth.load(Relaxed), 0, "the k-th growth was refused");
                }
            } else {
                assert!(
                    !capped && growth.load(Relaxed) > 0,
                    "the control had no refusal"
                );
            }
            growth.store(0, Relaxed);
            db.set_file_size_limit(None);
            // A limit refusal is recoverable: the same handle must commit again.
            commit_rows(&db, 99999..=99999, 2);
            let check = |db: &Database| {
                let table = db.begin_read().unwrap().open_table(ROWS).unwrap();
                assert_eq!(
                    table.len().unwrap(),
                    if outcome.is_err() { 2 } else { count + 2 },
                    "the handle holds the rows that were committed"
                );
                assert_eq!(table.get(0).unwrap().unwrap().value(), value(0, 0));
                assert_eq!(table.get(99999).unwrap().unwrap().value(), value(99999, 2));
            };
            check(&db);
            drop(db);
            check(&writer(&path));
            if capped || outcome.is_ok() {
                break;
            }
        }
    }
}

/// Under a size limit a write that first releases the pages earlier commits freed takes them, so
/// more rows fit than without the release. The release ends a rest of compaction as a step's
/// release does, and a pending non-durable commit holds its durable commit as read meanwhile.
#[test]
fn at_the_size_limit_a_write_takes_the_pages_earlier_commits_freed_once_it_releases_them() {
    let path = folder("released-before-writing").join("data");
    let mut builder = engine::engine_builder();
    builder.set_manual_compaction(true);
    let db = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    commit_rows(&db, 1..=400, 0);
    // A reader keeps the rewrite's freed pages waiting while compaction comes to rest.
    let read = db.begin_read().unwrap();
    commit_rows(&db, 1..=400, 1);
    loop {
        let mut write = db.begin_write().unwrap();
        let place = write.compaction_position(false).unwrap().0;
        let (step, _) = write
            .compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false)
            .unwrap();
        write.commit().unwrap();
        if step.ended {
            break;
        }
    }
    drop(read);
    let mut write = db.begin_write().unwrap();
    write.set_durability(redb::Durability::None).unwrap();
    let mut table = write.open_table(ROWS).unwrap();
    table.insert(1, value(1, 2).as_slice()).unwrap();
    drop(table);
    write.commit().unwrap();
    db.set_file_size_limit(Some(length(&path)));
    let fill = |write: &redb::WriteTransaction| {
        let mut table = write.open_table(ROWS).unwrap();
        (1000..)
            .find_map(|row| table.insert(row, &[7u8; 2000][..]).err().map(|e| (row, e)))
            .unwrap()
    };
    let write = db.begin_write().unwrap();
    let (refused, error) = fill(&write);
    assert!(
        matches!(&error, StorageError::Io(io) if io.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>())),
        "{error:?}"
    );
    write.abort().unwrap();
    let mut write = db.begin_write().unwrap();
    let (last, held) = write.compaction_mark().unwrap();
    assert!(
        held < last,
        "the non-durable commit holds its durable commit as read"
    );
    assert_eq!(write.compaction_position(false).unwrap(), (None, true));
    let free = write.compaction_state().unwrap().0;
    write.release_freed().unwrap();
    assert!(write.compaction_state().unwrap().0 > free);
    assert_eq!(
        write.compaction_position(false).unwrap(),
        (None, false),
        "the release ends the rest"
    );
    let (taken, _) = fill(&write);
    assert!(
        taken > refused,
        "{taken} rows fit after the release, {refused} before"
    );
    write.abort().unwrap();
}

/// A value type that panics where a table of it is opened, inside the library.
#[derive(Debug)]
struct Panics;

impl redb::Value for Panics {
    type SelfType<'a> = ();
    type AsBytes<'a> = [u8; 0];
    fn fixed_width() -> Option<usize> {
        Some(0)
    }
    fn from_bytes<'a>(_: &'a [u8])
    where
        Self: 'a,
    {
    }
    fn as_bytes<'a, 'b: 'a>(_: &'a ()) -> [u8; 0]
    where
        Self: 'b,
    {
        []
    }
    fn type_name() -> redb::TypeName {
        panic!("while the transaction is open")
    }
}

/// Were the pages it released left free, which the last commit still lists, a later commit would be
/// told it is saved and write over pages it is made of.
fn what_is_saved_is_there_after(ends_with_a_panic: fn(redb::WriteTransaction)) {
    let filler = redb::TableDefinition::<u64, &[u8]>::new("filler");
    for written in 0..30 {
        let path = folder("panic-past-released").join("data");
        let db = engine::engine_writer(&path);
        let commit = |rows, table, value: &[u8]| {
            let write = db.begin_write()?;
            common::fill(&write, table, rows, value);
            write.commit().unwrap();
            Ok::<_, redb::TransactionError>(())
        };
        commit(0..600, ROWS, &[1; 1_000]).unwrap();
        commit(0..300, filler, &[1; 3_000]).unwrap();
        let write = db.begin_write().unwrap();
        write.delete_table(filler).unwrap();
        write.commit().unwrap();
        commit(77..78, ROWS, &[5; 100]).unwrap();
        db.set_file_size_limit(Some(length(&path)));
        let mut write = db.begin_write().unwrap();
        write.release_freed().unwrap();
        common::fill(&write, ROWS, 0..written, &[8; 1_000]);
        let ended = catch_unwind(AssertUnwindSafe(|| ends_with_a_panic(write)));
        assert!(ended.is_err());
        let saved = commit(78..79, ROWS, &[9; 100]).is_ok();
        drop(db);
        let mut db = engine::engine_writer(&path);
        assert!(db.check_integrity().unwrap(), "{written} rows");
        let read = db.begin_read().unwrap();
        let table = read.open_table(ROWS).unwrap();
        let row = table.get(78).unwrap().unwrap();
        assert_eq!(row.value()[0] == 9, saved, "{written} rows");
    }
}

fn catch_a_panic_of(write: &redb::WriteTransaction) {
    let table = redb::TableDefinition::<u64, Panics>::new("panics");
    let opened = catch_unwind(AssertUnwindSafe(|| write.open_table(table).is_ok()));
    assert!(opened.is_err());
}

#[test]
fn what_is_saved_after_a_panic_past_released_pages_is_there_at_the_next_open() {
    what_is_saved_is_there_after(|_write| panic!("while the transaction is open"));
}

#[test]
fn what_is_saved_after_a_caught_panic_and_an_abort_is_there_at_the_next_open() {
    what_is_saved_is_there_after(|write| {
        catch_a_panic_of(&write);
        write.abort().unwrap();
    });
}

#[test]
fn what_is_saved_after_a_caught_panic_and_a_drop_is_there_at_the_next_open() {
    what_is_saved_is_there_after(|write| {
        catch_a_panic_of(&write);
        drop(write);
    });
}

//! A reader in another handle holds a commit; the writer asks which commit that is before it
//! reuses any page, and never writes a page that commit reaches while it is held.
#![cfg(unix)]

use redb::{Database, ReadableDatabase};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[path = "support/beside.rs"]
mod beside;
#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/marked_commit.rs"]
mod marked_commit;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use beside::reader;
use common::{commit_rows, folder, rows_at, rows_of};
use engine::engine_writer;
use plain_file::PlainFile;
use recording::RecordingFile;

#[test]
fn pages_a_held_commit_reaches_are_not_reused_until_it_is_released() {
    let path = folder("pages-a-held-commit-reaches-are-not-reused").join("data");
    // The writer cannot see a reader that opened the file for itself. It asks this, before it
    // uses a freed page again, which commit such a reader still holds.
    let held: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let asked = Arc::clone(&held);
    let mut builder = Database::builder();
    builder.set_held_commits_callback(move || *asked.lock().unwrap());
    let writer = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    commit_rows(&writer, 1..=200, 0);

    let mut allocated = Vec::new();
    for cycle in 1..=12 {
        // An outside reader holds the newest commit, and the writer is told which one that is.
        let outside = reader(&path);
        let outside_read = outside.begin_read().unwrap();
        *held.lock().unwrap() = Some(outside_read.commit_id());

        // Replace every row, twice, while that commit is held.
        commit_rows(&writer, 1..=200, 1000 + cycle);
        commit_rows(&writer, 1..=200, cycle);

        // The held commit still reads whole: none of its pages was written over.
        assert_eq!(
            rows_of(&outside_read),
            rows_at(1..=200, cycle - 1),
            "cycle {cycle}: the held commit still reads whole, none of its pages was written over"
        );

        // Let go of it, and count the pages the file has in use.
        drop(outside_read);
        drop(outside);
        *held.lock().unwrap() = None;
        let write = writer.begin_write().unwrap();
        allocated.push(write.stats().unwrap().allocated_pages());
        write.abort().unwrap();
    }

    // Once released, the replaced pages are used again: the count stops growing.
    let settled = &allocated[4..];
    assert!(
        settled.iter().all(|pages| *pages == settled[0]),
        "once the hold is released the replaced pages are reused, so the pages in use stop growing: {allocated:?}"
    );
}

#[test]
fn a_commit_a_reader_has_marked_stays_whole_while_the_writer_commits_on() {
    marked_commit::a_commit_a_reader_has_marked_stays_whole_while_the_writer_commits_on(
        &engine::engine_reader_settings,
    );
}

/// A commit a reader holds reaches pages; no later commit may write any of them while the
/// writer is told the commit is held, and the commit right after the held one is the first to
/// be tried, because it is the one that frees the held commit's superseded pages.
#[test]
fn no_commit_after_a_held_one_writes_a_page_the_held_commit_reaches() {
    // The library's default page size, which the header page also takes.
    const PAGE: u64 = 4096;
    let file = RecordingFile::default();
    let outside = file.beside();
    let held: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let asked = Arc::clone(&held);
    let mut builder = Database::builder();
    builder.set_held_commits_callback(move || *asked.lock().unwrap());
    let writer = builder.create_with_backend(file.clone()).unwrap();
    commit_rows(&writer, 1..=300, 0);
    commit_rows(&writer, 1..=300, 1);

    // The outside reader has no cache, so its list of reads is every page the commit needs.
    let mut reading = engine::engine_reader_builder();
    reading.set_cache_size(0);
    outside.start_reads();
    let reader = reading
        .open_beside_writer_with_backend(outside.clone())
        .unwrap();
    let outside_read = reader.begin_read().unwrap();
    *held.lock().unwrap() = Some(outside_read.commit_id());
    assert_eq!(
        rows_of(&outside_read),
        rows_at(1..=300, 1),
        "the held commit holds the second commit's rows"
    );
    let reached: Vec<(u64, u64)> = outside
        .take_reads()
        .into_iter()
        .filter(|(start, _)| *start >= PAGE) // the header page is rewritten by every commit
        .collect();
    assert!(
        !reached.is_empty(),
        "the reader read the pages of the commit it holds"
    );

    // Every later commit replaces every row, so each one has freed pages to choose from.
    for version in 2..=8 {
        let mark = file.mark();
        commit_rows(&writer, 1..=300, version);
        for event in file.events_since(mark) {
            let Some((from, to)) = event.span() else {
                continue;
            };
            for (start, end) in &reached {
                assert!(
                    to <= *start || from >= *end,
                    "commit {version} after the held one wrote bytes {from}..{to}, over bytes {start}..{end} that the held commit reaches"
                );
            }
        }
        assert_eq!(
            rows_of(&outside_read),
            rows_at(1..=300, 1),
            "after commit {version} the held commit still reads whole"
        );
    }
}

/// After a commit that frees data pages, the writer's newest commit is the commit a reader beside
/// the writer reports: no second, unsynced commit runs ahead of the file when the writer is open
/// with a held-commits callback.
#[test]
fn after_a_commit_that_frees_pages_the_writers_newest_commit_is_the_readers() {
    let path = folder("newest-commit-after-freeing").join("data");
    let writer = engine_writer(&path);
    commit_rows(&writer, 1..=400, 1);
    let outside = reader(&path);
    for (version, rows) in [(2, 1..=400), (3, 1..=400), (4, 1..=10)] {
        commit_rows(&writer, rows, version);
        // The commits replace every row, so the pages of the commit before are freed.
        let (id, _) = beside::newest(&outside).unwrap();
        let newest = writer.begin_read().unwrap().commit_id();
        assert_eq!(
            id, newest,
            "version {version}: the commit that frees pages leaves the file's newest commit the writer's newest, so the reader and the writer agree on its id"
        );
    }
}

/// The callback is called with no lock held that beginning a read takes, so a callback that itself
/// begins a read on the same database returns and the commit completes. The wait below is a bound
/// that only detects a hang; a commit that works finishes at once and the bound is never reached.
#[test]
fn a_held_commits_callback_that_begins_a_read_returns_and_the_commit_completes() {
    let path = folder("callback-begins-a-read").join("data");
    let cell: Arc<OnceLock<Arc<Database>>> = Arc::default();
    let inside = cell.clone();
    let mut builder = Database::builder();
    builder.set_held_commits_callback(move || {
        if let Some(db) = inside.get() {
            drop(db.begin_read().unwrap());
        }
        None
    });
    let db = Arc::new(
        builder
            .create_with_backend(PlainFile::open(&path, Vec::new()))
            .unwrap(),
    );
    cell.set(db.clone()).ok();
    let (done, finished) = std::sync::mpsc::channel();
    let working = db.clone();
    std::thread::spawn(move || {
        for version in 1..=3 {
            commit_rows(&working, 1..=100, version);
        }
        done.send(()).ok();
    });
    match finished.recv_timeout(Duration::from_secs(60)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!(
            "the commits did not finish: the callback begins a read while the writer still holds the lock that beginning a read needs"
        ),
        Err(RecvTimeoutError::Disconnected) => panic!("the committing thread failed"),
    }
    assert!(
        rows_of(&db.begin_read().unwrap()) == rows_at(1..=100, 3),
        "every commit took effect"
    );
}

/// Compaction frees no page a reader in another handle still holds: while a commit is held,
/// freed pages wait on it and `Database::compact` returns `TransactionInProgress`; once nothing
/// is held, they are released and `compact` shortens the file.
#[test]
fn compaction_waits_for_a_held_commit_and_goes_on_once_nothing_is_held() {
    let path = folder("compaction-waits-for-a-held-commit").join("data");
    let held: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let asked = Arc::clone(&held);
    let mut builder = Database::builder();
    builder.set_held_commits_callback(move || *asked.lock().unwrap());
    let mut db = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    commit_rows(&db, 1..=3000, 1);
    // An outside reader holds this commit, and the writer is told which one it is.
    let outside = reader(&path);
    let outside_read = outside.begin_read().unwrap();
    *held.lock().unwrap() = Some(outside_read.commit_id());
    // Every row but one is deleted: the pages the rows took are freed after the held commit.
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(common::ROWS).unwrap();
        for row in 2..=3000 {
            table.remove(row).unwrap();
        }
    }
    write.commit().unwrap();
    common::drain(&db, 2);
    let before = common::length(&path);
    {
        let write = db.begin_write().unwrap();
        assert!(
            write.readers_hold_freed_pages().unwrap(),
            "freed pages wait on the held commit, so a reader is said to hold them"
        );
    }
    assert!(
        matches!(
            db.compact(redb::CompactionMode::Balanced),
            Err(redb::CompactionError::TransactionInProgress)
        ),
        "compact returns TransactionInProgress while a commit is held"
    );
    assert_eq!(
        common::length(&path),
        before,
        "the refused compact did not touch the file"
    );
    assert_eq!(
        rows_of(&outside_read),
        rows_at(1..=3000, 1),
        "the held commit still reads whole"
    );

    // The hold is gone: nothing is held, so the freed pages are released and compact goes on.
    drop(outside_read);
    *held.lock().unwrap() = None;
    {
        let write = db.begin_write().unwrap();
        assert!(
            !write.readers_hold_freed_pages().unwrap(),
            "no commit is held, so no reader is said to hold freed pages"
        );
    }
    db.compact(redb::CompactionMode::Balanced)
        .expect("compact goes on once nothing is held");
    assert!(
        common::length(&path) < before,
        "compact shortened the file once the freed pages were released"
    );
}

/// A program is promised that a builder given a held-commits callback and a mode in which other
/// processes share the file refuses to open: the callback cannot see another process's readers.
/// The same mode without the callback opens, so the callback is what is refused.
#[test]
fn a_held_commits_callback_with_a_multi_process_mode_refuses_to_open() {
    use redb::ConcurrencyMode::{ExclusiveWriter, MultiWriter, SingleWriter};
    for mode in [SingleWriter, MultiWriter] {
        let dir = folder(&format!("held-callback-{mode:?}"));
        let mut plain = Database::builder();
        plain.set_concurrency_mode(mode);
        assert!(
            plain.create(dir.join("without")).is_ok(),
            "{mode:?} opens without a callback"
        );
        let mut builder = Database::builder();
        builder.set_concurrency_mode(mode);
        builder.set_held_commits_callback(|| None);
        let opened = builder.create(dir.join("with"));
        assert!(
            opened.is_err(),
            "{mode:?} shares the file with other processes, whose readers the callback cannot see, so the open is refused"
        );
    }
    let path = folder("held-callback-exclusive").join("data");
    let mut builder = Database::builder();
    builder.set_concurrency_mode(ExclusiveWriter);
    builder.set_held_commits_callback(|| None);
    assert!(
        builder.create(path).is_ok(),
        "a callback with the one-writer mode, as the engine opens, is accepted"
    );
}

/// A program is promised that a builder with incremental recovery and a mode in which other
/// processes share the file refuses to open, as a held-commits callback is refused: the
/// recovery keeps its progress in this process's memory, and a commit from another process
/// replaces the free-page state under it. The same mode without incremental recovery opens, so
/// the recovery is what is refused. Each read-only open refuses the same builder alike, the
/// plain one as the ones beside a writer and alone: a recovering read-only handle syncs the
/// file at its close, which a file opened only for reading cannot take.
#[test]
fn incremental_recovery_with_a_multi_process_mode_refuses_to_open() {
    use redb::ConcurrencyMode::{ExclusiveWriter, MultiWriter, SingleWriter};
    use redb::backends::FileBackend;
    use redb::{Builder, DatabaseError, ReadOnlyDatabase, StorageError};
    fn kind<T>(opened: Result<T, DatabaseError>) -> Option<std::io::ErrorKind> {
        match opened {
            Err(DatabaseError::Storage(StorageError::Io(error))) => Some(error.kind()),
            _ => None,
        }
    }
    type ReadOnly = fn(&Builder, FileBackend) -> Result<ReadOnlyDatabase, DatabaseError>;
    let read_only: [(&str, ReadOnly); 3] = [
        ("the plain read-only open", |b, file| {
            b.open_read_only_with_backend(file)
        }),
        ("the open beside a writer", |b, file| {
            b.open_beside_writer_with_backend(file)
        }),
        ("the open alone", |b, file| b.open_alone_with_backend(file)),
    ];
    for mode in [SingleWriter, MultiWriter] {
        let dir = folder(&format!("incremental-recovery-{mode:?}"));
        let mut plain = Database::builder();
        plain.set_concurrency_mode(mode);
        assert!(
            plain.create(dir.join("without")).is_ok(),
            "{mode:?} opens without incremental recovery"
        );
        let mut held = Database::builder();
        held.set_concurrency_mode(mode);
        held.set_held_commits_callback(|| None);
        let held = kind(held.create(dir.join("held")));
        let mut builder = Database::builder();
        builder.set_concurrency_mode(mode);
        builder.set_incremental_recovery(true);
        let opened = builder.create(dir.join("with"));
        let refused = opened.as_ref().err().map(ToString::to_string);
        assert!(
            held.is_some() && kind(opened) == held,
            "{mode:?} lets another process replace the free-page state the recovery works from, so \
             the open is refused with the error a held-commits callback gets ({held:?}): {refused:?}"
        );
        // The library's own file, which takes the locks a mode shared between processes uses.
        let file = || FileBackend::new(std::fs::File::open(dir.join("without")).unwrap());
        for (entry, open) in read_only {
            let mut plain = Database::builder();
            plain.set_concurrency_mode(mode);
            let opened = open(&plain, file()).map(drop);
            assert!(
                opened.is_ok(),
                "{entry} opens in {mode:?} without incremental recovery: {opened:?}"
            );
            let mut builder = Database::builder();
            builder.set_concurrency_mode(mode);
            builder.set_incremental_recovery(true);
            let opened = open(&builder, file()).map(drop);
            let said = format!("{opened:?}");
            assert!(
                kind(opened) == held,
                "{entry} with incremental recovery in {mode:?} is refused as the writer's open \
                 is ({held:?}): {said}"
            );
        }
    }
    let path = folder("incremental-recovery-exclusive").join("data");
    let mut builder = Database::builder();
    builder.set_concurrency_mode(ExclusiveWriter);
    builder.set_incremental_recovery(true);
    assert!(
        builder.create(path).is_ok(),
        "incremental recovery with the one-writer mode, as the engine opens, is accepted"
    );
}

/// A program is promised that with the free-page record on, `Durability::None` is refused with
/// `NonDurableCommitUnsupported` before the transaction does anything, and the store is left as it
/// was: a commit kept only in this process's memory has no list of its pages in the file for the
/// next open to prove. The engine's builder without the record accepts it, so the record is what
/// refuses.
#[test]
fn the_free_page_record_refuses_a_commit_that_is_not_durable() {
    use redb::{Durability, SetDurabilityError};
    for record in [false, true] {
        let build = || match record {
            true => engine::incremental_builder(),
            false => engine::engine_builder(),
        };
        let path = folder(&format!("not-durable-{record}")).join("data");
        let open = || {
            build()
                .create_with_backend(PlainFile::open(&path, Vec::new()))
                .unwrap()
        };
        let db = open();
        commit_rows(&db, 1..=100, 1);
        let before = std::fs::read(&path).unwrap();
        let mut write = db.begin_write().unwrap();
        let set = write.set_durability(Durability::None);
        if !record {
            assert!(
                set.is_ok(),
                "without the free-page record a commit that is not durable is accepted: {set:?}"
            );
            continue;
        }
        assert!(
            matches!(set, Err(SetDurabilityError::NonDurableCommitUnsupported)),
            "with the free-page record on, Durability::None is refused: {set:?}"
        );
        write.abort().unwrap();
        assert!(
            std::fs::read(&path).unwrap() == before,
            "the refused transaction left the file byte for byte as it was"
        );
        drop(db);
        assert_eq!(
            rows_of(&open().begin_read().unwrap()),
            rows_at(1..=100, 1),
            "every row is kept across a reopen after the refusal"
        );
    }
}

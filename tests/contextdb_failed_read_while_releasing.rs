//! A commit releases the pages earlier commits freed, reading the two freed-page tables as it
//! goes. When one of its reads fails on a backend whose failed read does not end the handle, the
//! commit returns the error and the transaction is aborted; the database lives on. What it then
//! holds must be what it held before that transaction: every page the freed-page tables still
//! name stays taken until a later commit releases it once.
#![cfg(unix)]

use redb::{
    BackendError, Builder, CommitError, Database, ReadableDatabase, ReadableTable, StorageBackend,
    WriteTransaction,
};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, folder, value};
use plain_file::PlainFile;

/// The plain file, whose read fails once when the countdown reaches it, and whose failed read
/// does not end the handle.
#[derive(Debug)]
struct FailsOneRead {
    file: PlainFile,
    countdown: Arc<AtomicI64>,
    reads: Arc<AtomicU64>,
}

impl StorageBackend for FailsOneRead {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.reads.fetch_add(1, Relaxed);
        if self.countdown.fetch_sub(1, Relaxed) == 1 {
            return Err(io::Error::other("the drive failed one read").into());
        }
        self.file.read(offset, out)
    }
    fn failed_read_ends_handle(&self) -> bool {
        false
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

/// The settings a commit releases freed pages under before it writes its tables, so that a
/// failure there aborts the transaction: the free-page record alone, and the engine's own.
#[derive(Clone, Copy, Debug)]
enum Settings {
    FreePageRecord,
    Engine,
}

fn builder(settings: Settings) -> Builder {
    let mut builder = Database::builder();
    // No cache, so every page a commit reads is a read of the backend
    builder.set_cache_size(0);
    builder.set_incremental_recovery(true);
    if let Settings::Engine = settings {
        builder.set_manual_compaction(true);
        builder.set_held_commits_callback(|| None);
        builder.set_verify_on_read(true);
    }
    builder
}

struct Store {
    db: Database,
    countdown: Arc<AtomicI64>,
    reads: Arc<AtomicU64>,
}

fn open(settings: Settings, path: &Path) -> Store {
    let countdown = Arc::new(AtomicI64::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let backend = FailsOneRead {
        file: PlainFile::open(path, Vec::new()),
        countdown: countdown.clone(),
        reads: reads.clone(),
    };
    let db = builder(settings).create_with_backend(backend).unwrap();
    Store {
        db,
        countdown,
        reads,
    }
}

type Rows = BTreeMap<u64, Vec<u8>>;

const KEYS: std::ops::RangeInclusive<u64> = 1..=400;

/// Step `step` removes a third of the rows and writes another third again, so each commit frees
/// data pages and system pages for the next one to release.
fn apply(write: &WriteTransaction, rows: &mut Rows, step: u64) -> Result<(), redb::Error> {
    let mut table = write.open_table(ROWS)?;
    for key in KEYS {
        match (key + step) % 3 {
            0 => {
                table.remove(key)?;
                rows.remove(&key);
            }
            1 => {
                table.insert(key, value(key, step).as_slice())?;
                rows.insert(key, value(key, step));
            }
            _ => {}
        }
    }
    Ok(())
}

fn commit_step(db: &Database, rows: &mut Rows, step: u64) -> Result<(), redb::Error> {
    let write = db.begin_write()?;
    apply(&write, rows, step)?;
    write.commit()?;
    Ok(())
}

/// Every row written, then several commits of removals and rewrites, so both freed-page tables
/// hold records when the next commit begins.
fn history(db: &Database) -> Rows {
    let mut rows = Rows::new();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for key in KEYS {
            table.insert(key, value(key, 0).as_slice()).unwrap();
            rows.insert(key, value(key, 0));
        }
    }
    write.commit().unwrap();
    for step in 1..=4 {
        commit_step(db, &mut rows, step).unwrap();
    }
    rows
}

const FAILING_STEP: u64 = 5;
const LATER_STEPS: std::ops::RangeInclusive<u64> = 6..=10;

fn read_rows(db: &Database) -> Result<Rows, redb::Error> {
    let read = db.begin_read()?;
    let table = read.open_table(ROWS)?;
    let mut rows = Rows::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        rows.insert(key.value(), value.value().to_vec());
    }
    Ok(rows)
}

fn allocated_pages(db: &Database) -> Result<u64, redb::Error> {
    let write = db.begin_write()?;
    let pages = write.stats()?.allocated_pages();
    write.abort()?;
    Ok(pages)
}

/// What a store holds after the later commits, at each point a program can look.
#[derive(Debug, PartialEq)]
struct Outcome {
    rows: Rows,
    allocated: u64,
    sound: bool,
    reopened_rows: Rows,
    reopened_allocated: u64,
    reopened_sound: bool,
}

/// The later commits, then the rows, the allocated pages and the check, before and after a
/// close and reopen.
fn later(settings: Settings, path: &Path, store: Store, mut rows: Rows) -> Result<Outcome, String> {
    let mut db = store.db;
    for step in LATER_STEPS {
        commit_step(&db, &mut rows, step).map_err(|e| format!("later commit {step}: {e}"))?;
    }
    let read = read_rows(&db).map_err(|e| format!("rows: {e}"))?;
    let allocated = allocated_pages(&db).map_err(|e| format!("allocated pages: {e}"))?;
    let sound = db.check_integrity().map_err(|e| format!("check: {e}"))?;
    drop(db);
    let mut db = open(settings, path).db;
    let reopened_rows = read_rows(&db).map_err(|e| format!("rows after reopen: {e}"))?;
    let reopened_allocated =
        allocated_pages(&db).map_err(|e| format!("allocated pages after reopen: {e}"))?;
    let reopened_sound = db
        .check_integrity()
        .map_err(|e| format!("check after reopen: {e}"))?;
    if read != rows || reopened_rows != rows {
        return Err(format!(
            "rows differ from the rows written: {} rows read, {} after reopen, {} written",
            read.len(),
            reopened_rows.len(),
            rows.len()
        ));
    }
    Ok(Outcome {
        rows: read,
        allocated,
        sound,
        reopened_rows,
        reopened_allocated,
        reopened_sound,
    })
}

fn path(settings: Settings, name: &str) -> PathBuf {
    folder(&format!("failed-read-while-releasing-{settings:?}-{name}")).join("data")
}

/// A program is promised that a commit that fails on a read and is aborted leaves the store as
/// it was before that transaction: later commits succeed, a close and reopen succeed, the check
/// answers true, every row reads back, and the allocated pages are those of a store whose same
/// transaction was aborted without any failure. A page released twice, or handed out while a
/// freed-page table still names it, shows as a row that reads back wrong, a check that answers
/// false, or a different count of allocated pages.
#[test]
fn a_commit_whose_read_fails_while_releasing_freed_pages_leaves_the_store_as_before() {
    for settings in [Settings::FreePageRecord, Settings::Engine] {
        // The reads one commit of the failing step makes, so that every one of them is failed
        // once below
        let measured = path(settings, "measured");
        let store = open(settings, &measured);
        let mut rows = history(&store.db);
        let write = store.db.begin_write().unwrap();
        apply(&write, &mut rows, FAILING_STEP).unwrap();
        let before = store.reads.load(Relaxed);
        write.commit().unwrap();
        let commit_reads = store.reads.load(Relaxed) - before;
        assert!(
            commit_reads > 0,
            "{settings:?}: the commit reads the freed-page tables of the earlier commits"
        );
        drop(store);

        // The same store whose transaction of the failing step was aborted, with no failure
        let twin_path = path(settings, "twin");
        let twin = open(settings, &twin_path);
        let rows = history(&twin.db);
        let write = twin.db.begin_write().unwrap();
        apply(&write, &mut rows.clone(), FAILING_STEP).unwrap();
        write.abort().unwrap();
        let expected = later(settings, &twin_path, twin, rows).unwrap();
        assert!(
            expected.sound && expected.reopened_sound,
            "{settings:?}: the store that never failed checks sound"
        );

        let mut broken = Vec::new();
        for n in 1..=commit_reads {
            eprintln!("{settings:?}: failing read {n} of {commit_reads}");
            let at = path(settings, &format!("read-{n}"));
            let store = open(settings, &at);
            let rows = history(&store.db);
            let write = store.db.begin_write().unwrap();
            apply(&write, &mut rows.clone(), FAILING_STEP).unwrap();
            store.countdown.store(n as i64, Relaxed);
            let committed = write.commit();
            store.countdown.store(0, Relaxed);
            if committed.is_ok() {
                broken.push(format!(
                    "read {n}: the commit succeeded although its read {n} failed"
                ));
                continue;
            }
            match later(settings, &at, store, rows) {
                Err(error) => broken.push(format!("read {n}: {error}")),
                Ok(outcome) if outcome != expected => broken.push(format!(
                    "read {n}: allocated pages {} (after reopen {}), check {} (after reopen {}), \
                     where the store that never failed has {} ({}), {} ({})",
                    outcome.allocated,
                    outcome.reopened_allocated,
                    outcome.sound,
                    outcome.reopened_sound,
                    expected.allocated,
                    expected.reopened_allocated,
                    expected.sound,
                    expected.reopened_sound,
                )),
                Ok(_) => {}
            }
        }
        assert!(
            broken.is_empty(),
            "{settings:?}: a commit that failed on a read and was aborted must leave the store \
             as it was before that transaction; of its {commit_reads} reads, failing these did \
             not:\n{}",
            broken.join("\n")
        );
    }
}

/// More freed pages than one release takes, in a list of many short entries: the release stops part
/// way through it. An entry it could not take off the list would have its pages released again, so
/// the caller is told, and a commit all the same is refused.
fn a_failed_read_is_told_and_nothing_is_committed_after(
    name: &str,
    release: fn(&mut WriteTransaction) -> redb::Result,
) {
    let path = path(Settings::Engine, name);
    let mut store = open(Settings::Engine, &path);
    let commit = |db: &Database, version| {
        let write = db.begin_write().unwrap();
        common::fill(&write, ROWS, 0..20, &[version; 3_000]);
        write.commit().unwrap();
    };
    commit(&store.db, 0);
    let read = store.db.begin_read().unwrap();
    (0..400).for_each(|n| commit(&store.db, n as u8));
    drop(read);
    store.db.set_file_size_limit(Some(common::length(&path)));
    for failing in 1.. {
        let mut write = store.db.begin_write().unwrap();
        store.countdown.store(failing, Relaxed);
        let released = release(&mut write);
        let failed = store.countdown.swap(0, Relaxed) <= 0;
        assert_eq!(released.is_err(), failed, "read {failing}");
        if !failed {
            assert!(failing > 1);
            break;
        }
        assert!(release(&mut write).is_err(), "read {failing}");
        common::fill(&write, ROWS, 0..20, &[1; 3_000]);
        let committed = write.commit();
        assert!(
            matches!(committed, Err(CommitError::TransactionPoisoned)),
            "read {failing}: {committed:?}"
        );
    }
    (1..=6).for_each(|version| commit(&store.db, version));
    assert!(store.db.check_integrity().unwrap());
    drop(store);
    let mut db = open(Settings::Engine, &path).db;
    let rows = read_rows(&db).unwrap();
    assert!(rows.len() == 20 && rows.values().all(|value| value == &[6; 3_000]));
    assert!(db.check_integrity().unwrap());
}

#[test]
fn a_release_whose_read_fails_says_so_and_its_transaction_commits_nothing() {
    a_failed_read_is_told_and_nothing_is_committed_after("release", |write| write.release_freed());
}

#[test]
fn a_prepared_commit_whose_read_fails_says_so_and_its_transaction_commits_nothing() {
    a_failed_read_is_told_and_nothing_is_committed_after("prepare", |write| {
        write.prepare_compaction_commit()
    });
}

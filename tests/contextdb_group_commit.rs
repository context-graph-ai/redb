//! Commits that leave their sync to the next durable one, a group, on the engine's options: what a
//! read is served, in this program and beside it, what a kill, a failed sync and a close leave, and
//! the room that is kept for the commit that makes the group durable.
#![cfg(unix)]

use rand::{RngExt, SeedableRng, rngs::StdRng};
use redb::backends::InMemoryBackend;
use redb::{
    BackendError, Builder, CommitError, Database, Durability, ReadTransaction, ReadableDatabase,
    ReadableTable, StorageBackend, StorageError, SyncedBy, TableDefinition, WriteTransaction,
};
use std::collections::BTreeMap;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use common::{ROWS, commit, drain, fill, remove, rows_of, value};
use engine::{engine_options, engine_reader};
use recording::{Event, RecordingFile, apply};

type Rows = BTreeMap<u64, Vec<u8>>;

/// A store in the state a test begins on, its file, and its rows.
type Start<'a> = &'a dyn Fn() -> (RecordingFile, Database, Rows);

/// The most commits of a group, the most pages it takes, and the pages that are free for the commit
/// that makes it durable.
const MOST_COMMITS: u64 = 64;
const MOST_PAGES: u64 = 8_192;
const ROOM: u64 = 256;

fn map(read: &ReadTransaction) -> Rows {
    rows_of(read).into_iter().collect()
}

fn served(db: &impl ReadableDatabase) -> Rows {
    map(&db.begin_read().unwrap())
}

fn open(file: &RecordingFile) -> Database {
    engine_options().create_with_backend(file.clone()).unwrap()
}

/// The file as it is, in a store of its own: what a kill leaves, for a write reaches the file at
/// once and only what the library had not written is lost.
fn killed(file: &RecordingFile) -> RecordingFile {
    RecordingFile::from_image(file.image())
}

fn write_rows(write: &WriteTransaction, rows: &mut Rows, keys: &[u64], version: u64) {
    let mut table = write.open_table(ROWS).unwrap();
    for &key in keys {
        if key % 7 == version % 7 {
            table.remove(key).unwrap();
            rows.remove(&key);
        } else {
            table.insert(key, value(key, version).as_slice()).unwrap();
            rows.insert(key, value(key, version));
        }
    }
}

/// Commits these keys and waits for the sync.
fn put(db: &Database, rows: &mut Rows, keys: &[u64], version: u64) {
    let write = db.begin_write().unwrap();
    write_rows(&write, rows, keys, version);
    write.commit().unwrap();
}

/// Commits these keys and leaves the sync to the next commit.
fn put_in_group(db: &Database, rows: &mut Rows, keys: &[u64], version: u64) {
    let write = db.begin_write().unwrap();
    write_rows(&write, rows, keys, version);
    assert_eq!(write.commit_in_group().unwrap(), SyncedBy::NextCommit);
}

/// Makes the commits that wait durable.
fn end_group(db: &Database) {
    db.begin_write().unwrap().commit().unwrap();
}

/// A writer that makes groups of random size, with aborted writes and steps of compaction between
/// them, and what is to be read after each.
struct Writer {
    db: Database,
    file: RecordingFile,
    /// The oldest commit a reader in another program holds, as the writer is told.
    held_beside: Arc<Mutex<Option<u64>>>,
    random: StdRng,
    version: u64,
    newest: Rows,
    durable: Rows,
}

impl Writer {
    /// Every second seed has no cache, so the pages of commits that wait reach the file early.
    fn new(seed: u64) -> Writer {
        let file = RecordingFile::default();
        let held_beside = Arc::<Mutex<Option<u64>>>::default();
        let told = held_beside.clone();
        let mut options = engine_options();
        options.set_held_commits_callback(move || *told.lock().unwrap());
        if seed % 2 == 1 {
            options.set_cache_size(0);
        }
        let mut writer = Writer {
            db: options.create_with_backend(file.clone()).unwrap(),
            file,
            held_beside,
            random: StdRng::seed_from_u64(seed),
            version: 0,
            newest: Rows::new(),
            durable: Rows::new(),
        };
        writer.commit(&(0..300).collect::<Vec<_>>());
        writer
    }

    fn commit(&mut self, keys: &[u64]) {
        self.version += 1;
        put(&self.db, &mut self.newest, keys, self.version);
        self.durable = self.newest.clone();
    }

    fn step(&mut self) {
        let keys: Vec<u64> = (0..self.random.random_range(1..12))
            .map(|_| self.random.random_range(0..400))
            .collect();
        match self.random.random_range(0..12) {
            0 => {
                let write = self.db.begin_write().unwrap();
                write_rows(&write, &mut Rows::new(), &keys, 1_000);
                write.abort().unwrap();
            }
            1 => {
                let mut write = self.db.begin_write().unwrap();
                let from = write.compaction_position(false).unwrap().0;
                write
                    .compact_pages_choosing(16, from.as_deref(), 0, 0, &mut false)
                    .unwrap();
                write.prepare_compaction_commit().unwrap();
                write.commit().unwrap();
                self.durable = self.newest.clone();
            }
            2 | 3 => self.commit(&keys),
            _ => {
                self.version += 1;
                put_in_group(&self.db, &mut self.newest, &keys, self.version);
            }
        }
    }
}

fn for_each_step(mut check: impl FnMut(&mut Writer)) {
    for seed in 0..12 {
        let mut writer = Writer::new(seed);
        for _ in 0..160 {
            writer.step();
            check(&mut writer);
        }
    }
}

#[test]
fn a_read_begins_on_the_last_durable_commit() {
    for_each_step(|writer| assert!(served(&writer.db) == writer.durable));
}

#[test]
fn a_read_asked_for_the_newest_commit_is_given_it() {
    for_each_step(|writer| {
        let read = writer.db.begin_read_including_non_durable().unwrap();
        assert!(map(&read) == writer.newest);
    });
}

#[test]
fn a_program_that_opens_the_file_beside_the_writer_sees_the_last_durable_commit() {
    for_each_step(|writer| {
        let beside = engine_reader(writer.file.beside()).unwrap();
        assert!(served(&beside) == writer.durable);
    });
}

#[test]
fn a_commit_that_another_program_reads_stays_whole_through_later_groups() {
    for seed in 0..12 {
        let mut writer = Writer::new(seed);
        let mut held: Option<(ReadTransaction, Rows)> = None;
        for step in 0..160 {
            if step % 20 == 0 {
                let beside = engine_reader(writer.file.beside()).unwrap();
                let read = beside.begin_read().unwrap();
                *writer.held_beside.lock().unwrap() = Some(read.commit_id());
                held = Some((read, writer.durable.clone()));
            }
            writer.step();
            let (read, rows) = held.as_ref().unwrap();
            assert!(map(read) == *rows, "seed {seed}, step {step}");
        }
    }
}

#[test]
fn a_read_of_this_program_stays_whole_through_later_groups() {
    for seed in 0..12 {
        let mut writer = Writer::new(seed);
        let mut held = Vec::new();
        for step in 0..160 {
            if step % 20 == 0 {
                held = vec![
                    (writer.db.begin_read().unwrap(), writer.durable.clone()),
                    (
                        writer.db.begin_read_including_non_durable().unwrap(),
                        writer.newest.clone(),
                    ),
                ];
            }
            writer.step();
            for (read, rows) in &held {
                assert!(map(read) == *rows, "seed {seed}, step {step}");
            }
        }
    }
}

#[test]
fn a_kill_opens_on_the_last_durable_commit_and_writes_go_on() {
    for_each_step(|writer| {
        let mut after = open(&killed(&writer.file));
        assert!(!after.opened_past_damaged_commit());
        let mut rows = writer.durable.clone();
        assert!(served(&after) == rows);
        put(&after, &mut rows, &[1, 2, 3], writer.version);
        // The whole file is read by it, so not at every step
        if writer.version.is_multiple_of(8) {
            assert!(after.check_integrity().unwrap());
        }
        assert!(served(&after) == rows);
    });
}

/// A store that a kill left with many free pages, which are still to be found.
fn free_pages_unfound() -> (RecordingFile, Database, Rows) {
    let file = RecordingFile::default();
    let (db, mut rows) = (open(&file), Rows::new());
    put(&db, &mut rows, &(0..6_000).collect::<Vec<_>>(), 1);
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(ROWS).unwrap();
    for key in 300..6_000 {
        table.remove(key).unwrap();
        rows.remove(&key);
    }
    drop(table);
    write.commit().unwrap();
    let file = killed(&file);
    let db = open(&file);
    assert!(
        db.recovery_state().unwrap().0.is_some(),
        "free pages to find"
    );
    (file, db, rows)
}

#[test]
fn groups_are_kept_while_the_free_pages_after_a_kill_are_being_found() {
    let (file, mut db, mut newest) = free_pages_unfound();
    let mut durable = newest.clone();
    let mut version = 10;
    while db.recovery_state().unwrap().0.is_some() {
        for member in 0..5 {
            version += 1;
            put_in_group(&db, &mut newest, &[member, version, version + 1], version);
            db.recovery_step(20).unwrap();
        }
        assert!(served(&open(&killed(&file))) == durable);
        end_group(&db);
        durable = newest.clone();
        assert!(served(&open(&killed(&file))) == durable);
    }
    assert!(db.check_integrity().unwrap());
    assert!(served(&db) == durable);
}

/// A file whose syncs fail after the next `good` ones.
#[derive(Clone, Debug)]
struct FailingSync {
    file: RecordingFile,
    good: Arc<AtomicU64>,
}

impl StorageBackend for FailingSync {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        if self.good.load(SeqCst) == 0 {
            return Err(io::Error::other("the disk failed").into());
        }
        self.good.fetch_sub(1, SeqCst);
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.file.write(offset, data)
    }
}

/// What a group left whose durable commit found the disk failing.
struct AfterFailedSync {
    db: Database,
    file: RecordingFile,
    durable: Rows,
    newest: Rows,
}

/// A group of this many commits, and a durable one that has `good` syncs before the disk fails;
/// `None` where it needs no more syncs than that.
fn after_failed_sync(group: u64, good: u64) -> Option<AfterFailedSync> {
    let file = FailingSync {
        file: RecordingFile::default(),
        good: Arc::new(AtomicU64::new(u64::MAX)),
    };
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    let mut newest = Rows::new();
    put(&db, &mut newest, &(0..300).collect::<Vec<_>>(), 1);
    let durable = newest.clone();
    for version in 2..2 + group {
        put_in_group(&db, &mut newest, &[version, version + 100], version);
    }
    file.good.store(good, SeqCst);
    if db.begin_write().unwrap().commit().is_ok() {
        return None;
    }
    Some(AfterFailedSync {
        db,
        file: file.file,
        durable,
        newest,
    })
}

fn for_each_failed_sync(check: impl Fn(AfterFailedSync)) {
    for group in [1, 2, 8, MOST_COMMITS] {
        let mut good = 0;
        while let Some(after) = after_failed_sync(group, good) {
            check(after);
            good += 1;
        }
        assert!(good > 0, "a durable commit syncs");
    }
}

#[test]
fn after_a_failed_sync_the_file_opens_on_the_whole_group_or_on_none_of_it() {
    for_each_failed_sync(|after| {
        let opened = served(&open(&killed(&after.file)));
        assert!(opened == after.durable || opened == after.newest);
    });
}

#[test]
fn after_a_failed_sync_another_program_sees_none_of_the_group() {
    for_each_failed_sync(|after| {
        let beside = engine_reader(after.file.beside()).unwrap();
        assert!(served(&beside) == after.durable);
    });
}

#[test]
fn after_a_failed_sync_this_program_is_served_nothing_of_the_group_and_writes_no_more() {
    for_each_failed_sync(|after| {
        // A page that is not in the cache is refused
        let table = (after.db.begin_read().ok()).and_then(|read| read.open_table(ROWS).ok());
        let rows = table.and_then(|table| {
            let rows = table.iter().ok()?.map(|row| {
                let (key, value) = row?;
                Ok((key.value(), value.value().to_vec()))
            });
            rows.collect::<Result<Rows, StorageError>>().ok()
        });
        assert!(rows.is_none_or(|rows| rows == after.durable));
        assert!(after.db.begin_write().is_err());
    });
}

#[test]
fn a_non_durable_commit_is_pending_until_a_sync_ends_well() {
    let db = open(&RecordingFile::default());
    let mut rows = Rows::new();
    let pending = |db: &Database| db.has_pending_non_durable_commit().unwrap();
    assert!(!pending(&db), "nothing was written");
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    assert!(!pending(&db), "a durable commit does not wait");
    for version in 2..6 {
        put_in_group(&db, &mut rows, &[version], version);
        assert!(pending(&db), "commit {version} waits");
    }
    db.begin_write().unwrap().abort().unwrap();
    assert!(pending(&db), "an aborted write changes nothing");
    hold_length(&db);
    let refused = db.begin_write().unwrap();
    let mut table = refused.open_table(ROWS).unwrap();
    // Until a page is left, too few for the commit's own lists
    let mut key = 1_000;
    while refused.compaction_state().unwrap().0 > 1 {
        table.insert(key, &[7; 3_000][..]).unwrap();
        key += 1;
    }
    drop(table);
    assert!(refused.commit().is_err());
    db.set_file_size_limit(None);
    assert!(
        pending(&db),
        "a commit refused for room makes nothing durable"
    );
    end_group(&db);
    assert!(!pending(&db), "the group is durable");

    for_each_failed_sync(|after| assert!(pending(&after.db), "the sync did not end well"));
}

#[test]
fn a_clean_close_keeps_a_commit_that_left_its_sync() {
    let new = || {
        let file = RecordingFile::default();
        let (db, mut rows) = (open(&file), Rows::new());
        put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
        (file, db, rows)
    };
    let closed_before = || {
        let (file, db, rows) = new();
        db.close().unwrap();
        (file.clone(), open(&file), rows)
    };
    let starts: [(&str, Start); 3] = [
        ("a new store", &new),
        ("a store that was closed cleanly before", &closed_before),
        ("a store killed before", &free_pages_unfound),
    ];
    for (name, start) in starts {
        for group in [1, 5] {
            let (file, db, mut rows) = start();
            for version in 2..2 + group {
                put_in_group(&db, &mut rows, &[version], version);
            }
            db.close().unwrap();
            let after = open(&file);
            assert!(served(&after) == rows, "{name}, {group} commits wait");
        }
    }
}

#[test]
fn a_check_keeps_a_group_that_waits_and_finds_a_sound_store_sound() {
    let new = || {
        let file = RecordingFile::default();
        let (db, mut rows) = (open(&file), Rows::new());
        put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
        (file, db, rows)
    };
    let starts: [Start; 2] = [&new, &free_pages_unfound];
    for (at, start) in starts.into_iter().enumerate() {
        let (file, mut db, mut rows) = start();
        for round in 0..20 {
            for version in 2..6 {
                put_in_group(&db, &mut rows, &[version, 50 * version + round], version);
            }
            assert!(db.check_integrity().unwrap(), "start {at}, round {round}");
            assert!(served(&db) == rows);
            assert!(served(&open(&killed(&file))) == rows);
        }
    }
}

/// A store without a file, whose length tests set the limit by.
fn store_in_memory() -> Database {
    engine_options()
        .create_with_backend(InMemoryBackend::new())
        .unwrap()
}

fn free_pages(db: &Database) -> u64 {
    let write = db.begin_write().unwrap();
    let free = write.compaction_state().unwrap().0;
    write.abort().unwrap();
    free
}

fn taken_pages(db: &Database) -> u64 {
    let write = db.begin_write().unwrap();
    let (free, total, ..) = write.compaction_state().unwrap();
    write.abort().unwrap();
    total - free
}

/// Lets the file grow no more.
fn hold_length(db: &Database) {
    db.set_file_size_limit(Some(db.recovery_state().unwrap().1));
}

const BALLAST: TableDefinition<u64, &[u8]> = TableDefinition::new("ballast");
const PAIRS: TableDefinition<u64, &[u8]> = TableDefinition::new("pairs");

/// Rows of one page each, which take room away and give it back.
struct Ballast {
    keys: Vec<u64>,
    next: u64,
}

impl Ballast {
    fn new(db: &Database, rows: u64) -> Ballast {
        let mut ballast = Ballast {
            keys: Vec::new(),
            next: 0,
        };
        ballast.take(db, rows);
        ballast
    }

    fn take(&mut self, db: &Database, rows: u64) {
        let keys = self.next..self.next + rows;
        common::commit(db, |write| {
            common::fill(write, BALLAST, keys.clone(), &[1; 3_000])
        });
        self.keys.extend(keys);
        self.next += rows;
    }

    /// A few rows at a time, for a commit that removes rows needs pages too.
    fn give(&mut self, db: &Database, rows: u64, random: &mut StdRng) {
        for _ in 0..rows.div_ceil(5) {
            let mut write = db.begin_write().unwrap();
            write.release_freed().unwrap();
            let mut table = write.open_table(BALLAST).unwrap();
            for _ in 0..5 {
                let at = random.random_range(0..self.keys.len());
                table.remove(self.keys.swap_remove(at)).unwrap();
            }
            drop(table);
            write.commit().unwrap();
        }
    }

    /// Leaves about this many pages free.
    fn leave_free(&mut self, db: &Database, pages: u64, random: &mut StdRng) {
        for _ in 0..4 {
            drain(db, 3);
            let free = free_pages(db);
            match free.checked_sub(pages) {
                Some(0) => break,
                Some(over) => self.take(db, over),
                None => self.give(db, pages - free, random),
            }
        }
        drain(db, 3);
    }
}

/// Takes every two free pages that lie together, so that no block larger than a page is free.
fn leave_single_pages(db: &Database) {
    for key in 0.. {
        let write = db.begin_write().unwrap();
        let refused = {
            let mut table = write.open_table(PAIRS).unwrap();
            table.insert(key, &[2; 6_000][..]).is_err()
        };
        if refused {
            write.abort().unwrap();
            return;
        }
        write.commit().unwrap();
    }
}

/// What each commit of a group writes.
struct Shape {
    name: &'static str,
    tables: u64,
    /// The rows of each table that a commit writes, and the rows a table has.
    rows: u64,
    of: u64,
    /// The lengths of a value.
    bytes: (usize, usize),
    /// Whether the free pages lie apart.
    single_pages: bool,
}

const SHAPES: [Shape; 6] = [
    Shape {
        name: "short rows of one table",
        tables: 1,
        rows: 5,
        of: 5_000,
        bytes: (200, 201),
        single_pages: false,
    },
    Shape {
        name: "one row and its entries in nine indexes",
        tables: 10,
        rows: 1,
        of: 500,
        bytes: (100, 300),
        single_pages: false,
    },
    Shape {
        name: "two rows in each of 100 tables and indexes",
        tables: 100,
        rows: 2,
        of: 60,
        bytes: (20, 200),
        single_pages: false,
    },
    Shape {
        name: "a row in each of 1,000 tables, whose roots take pages at the commit",
        tables: 1_000,
        rows: 1,
        of: 2,
        bytes: (20, 200),
        single_pages: false,
    },
    Shape {
        name: "long values",
        tables: 2,
        rows: 2,
        of: 50,
        bytes: (1_000, 60_000),
        single_pages: false,
    },
    Shape {
        name: "free pages that lie apart",
        tables: 3,
        rows: 3,
        of: 1_000,
        bytes: (50, 900),
        single_pages: true,
    },
];

impl Shape {
    fn write(
        &self,
        write: &WriteTransaction,
        random: &mut StdRng,
        rows: Option<u64>,
    ) -> Result<(), StorageError> {
        for table in 0..self.tables {
            let name = format!("table {table:0>100}");
            let mut table = write
                .open_table(TableDefinition::<u64, &[u8]>::new(&name))
                .map_err(|error| match error {
                    redb::TableError::Storage(error) => error,
                    error => panic!("{error}"),
                })?;
            for row in 0..rows.unwrap_or(self.rows) {
                let key = rows.map_or_else(|| random.random_range(0..self.of), |_| row);
                let bytes = random.random_range(self.bytes.0..self.bytes.1);
                table.insert(key, vec![random.random(); bytes].as_slice())?;
            }
        }
        Ok(())
    }
}

/// A group that was made durable: this many commits waited, and this many pages were free for the
/// one that ended it.
struct Group {
    commits: u64,
    free: u64,
    /// Whether that was an empty one, as the last had no room of its own.
    by_empty_commit: bool,
}

/// Adds commits of this shape until one is refused, which leaves the group to an empty commit, or
/// syncs.
fn fill_group(db: &Database, shape: &Shape, random: &mut StdRng) -> Group {
    let mut commits = 0;
    let (free, by_empty_commit) = loop {
        let free = free_pages(db);
        let mut write = db.begin_write().unwrap();
        write.release_freed().unwrap();
        let written = shape.write(&write, random, None);
        let committed = match written {
            Ok(()) => write.commit_in_group(),
            Err(error) => write
                .abort()
                .map_err(CommitError::from)
                .and(Err(error.into())),
        };
        match committed {
            Ok(SyncedBy::NextCommit) => commits += 1,
            Ok(SyncedBy::ThisCommit) => break (free, false),
            Err(_) => {
                assert_eq!(
                    free_pages(db),
                    free,
                    "a refused commit gives its pages back"
                );
                end_group(db);
                break (free, true);
            }
        }
    };
    assert!(!db.has_pending_non_durable_commit().unwrap());
    Group {
        commits,
        free,
        by_empty_commit,
    }
}

/// The pages the last commit had taken at once at the most, of `free` ones at its start.
fn pages_used(db: &Database, free: u64) -> u64 {
    let write = db.begin_write().unwrap();
    let left = write.last_commit_low_mark().unwrap();
    write.abort().unwrap();
    free - left.expect("the file did not grow")
}

/// A store with rows of this shape, whose file is held at its length with about this many pages
/// free.
fn nearly_full(shape: &Shape, free: u64, random: &mut StdRng) -> Database {
    let db = store_in_memory();
    common::commit(&db, |write| {
        shape.write(write, random, Some(shape.of)).unwrap();
    });
    let mut ballast = Ballast::new(&db, 3_000);
    drain(&db, 3);
    if free_pages(&db) < 60 {
        ballast.give(&db, 60, random);
    }
    hold_length(&db);
    if shape.single_pages {
        ballast.leave_free(&db, 60, random);
        ballast.give(&db, free, random);
        drain(&db, 3);
        leave_single_pages(&db);
        drain(&db, 3);
    } else {
        ballast.leave_free(&db, free, random);
    }
    db
}

#[test]
fn a_group_is_saved_when_the_file_is_full() {
    for shape in &SHAPES {
        let mut random = StdRng::seed_from_u64(1);
        let mut groups = Vec::new();
        for round in 0..8 {
            let more = round * shape.tables.clamp(100, 350);
            let db = nearly_full(shape, ROOM + more, &mut random);
            let group = fill_group(&db, shape, &mut random);
            // All that waits was let in with the room, of which a commit takes a few pages itself
            assert!(
                group.commits == 0 || group.free >= ROOM - 16,
                "{}: {} commits wait and {} pages are free",
                shape.name,
                group.commits,
                group.free
            );
            groups.push((group.commits, group.free, group.by_empty_commit));
        }
        println!("{}: {groups:?}", shape.name);
        let ended_by_room = |group: &(u64, u64, bool)| (1..MOST_COMMITS).contains(&group.0);
        assert!(groups.iter().any(ended_by_room), "{}", shape.name);
    }
}

/// Rows are only added, so that nearly no page is freed, and each takes a page or a block of eight.
#[test]
fn a_group_that_took_many_pages_takes_in_no_more() {
    for (bytes, rows) in [(3_000, 300), (30_000, 40)] {
        let db = store_in_memory();
        let before = taken_pages(&db);
        for from in (0..).step_by(rows) {
            let write = db.begin_write().unwrap();
            fill(&write, ROWS, from..from + rows as u64, &vec![7; bytes]);
            if write.commit_in_group().unwrap() == SyncedBy::ThisCommit {
                break;
            }
        }
        let taken = taken_pages(&db) - before;
        assert!(
            (MOST_PAGES - 200..MOST_PAGES + 1_000).contains(&taken),
            "rows of {bytes} bytes: {taken} pages, those of the commit that synced among them"
        );
    }
}

#[test]
fn the_room_is_enough_for_a_group_as_large_as_groups_get() {
    let db = store_in_memory();
    commit(&db, |write| fill(write, ROWS, 0..60_000, &[7; 3_000]));
    drain(&db, 3);
    // With a savepoint a commit lists the pages it took beside those it freed
    let savepoint = db.begin_write().unwrap().ephemeral_savepoint().unwrap();
    let mut from = 0;
    for commit in 0..MOST_COMMITS {
        // A list has room for 400 pages: as many commits as may be take one page more
        let rows = if commit < 16 { 401 } else { 30 };
        let write = db.begin_write().unwrap();
        fill(&write, ROWS, from..from + rows, &[8; 3_000]);
        assert_eq!(write.commit_in_group().unwrap(), SyncedBy::NextCommit);
        from += rows;
    }
    let free = free_pages(&db);
    end_group(&db);
    println!("the durable commit took {} pages", pages_used(&db, free));
    drop(savepoint);
    assert!(pages_used(&db, free) <= ROOM);
}

#[test]
fn a_group_that_freed_many_pages_takes_in_no_more() {
    let db = store_in_memory();
    commit(&db, |write| fill(write, ROWS, 0..60_000, &[7; 3_000]));
    drain(&db, 3);
    let mut freed = 0;
    for from in (0..60_000).step_by(700) {
        let write = db.begin_write().unwrap();
        remove(&write, from..from + 700);
        if write.commit_in_group().unwrap() == SyncedBy::ThisCommit {
            break;
        }
        freed += 700;
    }
    assert!((MOST_PAGES - 1_000..=MOST_PAGES).contains(&freed));
}

#[test]
fn a_group_takes_in_at_most_64_commits() {
    let (db, mut rows) = (store_in_memory(), Rows::new());
    for _ in 0..3 {
        for version in 0..MOST_COMMITS {
            put_in_group(&db, &mut rows, &[version], version);
        }
        let write = db.begin_write().unwrap();
        write_rows(&write, &mut rows, &[1], 9);
        assert_eq!(write.commit_in_group().unwrap(), SyncedBy::ThisCommit);
        assert!(!db.has_pending_non_durable_commit().unwrap());
        assert!(served(&db) == rows);
    }
}

#[test]
fn groups_do_not_grow_the_file() {
    let mut random = StdRng::seed_from_u64(1);
    let db = store_in_memory();
    let shape = &SHAPES[0];
    common::commit(&db, |write| {
        shape.write(write, &mut random, Some(shape.of)).unwrap();
    });
    let mut lengths = Vec::new();
    for _ in 0..50 {
        let group = fill_group(&db, shape, &mut random);
        assert_eq!(group.commits, MOST_COMMITS);
        lengths.push(db.recovery_state().unwrap().1);
    }
    assert!(
        lengths[49] <= lengths[10] * 11 / 10,
        "{} bytes after 10 groups, {} after 50",
        lengths[10],
        lengths[49]
    );
}

#[test]
fn where_no_room_can_be_kept_a_commit_syncs_itself() {
    let (db, mut rows) = (store_in_memory(), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    drain(&db, 3);
    hold_length(&db);
    assert!(free_pages(&db) < ROOM, "less than the room is free");
    let write = db.begin_write().unwrap();
    write_rows(&write, &mut rows, &[1, 2, 3], 2);
    assert_eq!(write.commit_in_group().unwrap(), SyncedBy::ThisCommit);
    assert!(!db.has_pending_non_durable_commit().unwrap());
    assert!(served(&db) == rows);
}

/// A commit that syncs itself, for the bounds or for room, leaves the file as long as `commit`.
#[test]
fn asking_for_room_does_not_grow_the_file_for_a_commit_that_syncs_itself() {
    let length = |in_group: bool, waiting: u64, rows: u64, more: Option<u64>| {
        let db = store_in_memory();
        put(&db, &mut Rows::new(), &(0..300).collect::<Vec<_>>(), 1);
        for version in 0..waiting {
            put_in_group(&db, &mut Rows::new(), &[version], version);
        }
        let write = db.begin_write().unwrap();
        fill(&write, BALLAST, 0..rows, &[1; 3_000]);
        if let Some(more) = more {
            db.set_file_size_limit(Some(db.recovery_state().unwrap().1 + more));
        }
        if in_group {
            assert_eq!(write.commit_in_group().unwrap(), SyncedBy::ThisCommit);
        } else {
            write.commit().unwrap();
        }
        db.recovery_state().unwrap().1
    };
    for (waiting, rows, more) in [
        (MOST_COMMITS, 1, None),
        (0, MOST_PAGES + 500, None),
        (0, 1, Some(100 * 4_096)),
    ] {
        assert_eq!(
            length(true, waiting, rows, more),
            length(false, waiting, rows, more),
            "{waiting} commits wait, {rows} rows"
        );
    }
}

#[test]
fn a_reserve_refused_half_way_leaves_the_file_as_it_was() {
    let db = store_in_memory();
    put(&db, &mut Rows::new(), &(0..300).collect::<Vec<_>>(), 1);
    let length = db.recovery_state().unwrap().1;
    db.set_file_size_limit(Some(length + 100 * 4_096));
    let mut write = db.begin_write().unwrap();
    let before = write.compaction_state().unwrap().0;
    assert!(before > 0);
    assert!(write.reserve(100_000).is_err());
    assert_eq!(write.compaction_state().unwrap().0, before);
    assert_eq!(db.recovery_state().unwrap().1, length);
}

/// Writes rows of a page each until this many pages are free.
fn fill_until_free(write: &WriteTransaction, free: u64) {
    let mut table = write.open_table(BALLAST).unwrap();
    let mut key = 1_000_000;
    while write.compaction_state().unwrap().0 > free {
        table.insert(key, &[1; 3_000][..]).unwrap();
        key += 1;
    }
}

/// A row in each of these tables, whose names fill pages of the list of tables at the commit.
fn write_tables(write: &WriteTransaction, tables: u64, byte: u8) {
    for table in 0..tables {
        let name = format!("{table:0>300}");
        let mut table = write
            .open_table(TableDefinition::<u64, &[u8]>::new(&name))
            .unwrap();
        table.insert(1, &[byte; 10][..]).unwrap();
    }
}

/// Of three commits that a full file refuses, one had room until its table roots were written.
#[test]
fn a_commit_refused_for_room_leaves_the_group_waiting_and_the_store_in_use() {
    type Refused = fn(WriteTransaction) -> bool;
    let refused: [(&str, Refused); 3] = [
        ("a durable commit", |write| {
            fill_until_free(&write, 1);
            write.commit().is_err()
        }),
        ("a commit in the group", |write| {
            fill_until_free(&write, 1);
            write.commit_in_group().is_err()
        }),
        ("one with many table roots", |write| {
            write_tables(&write, 4_000, 2);
            fill_until_free(&write, ROOM + 4);
            write.commit_in_group().is_err()
        }),
    ];
    let file = RecordingFile::default();
    let (mut db, mut rows) = (open(&file), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    commit(&db, |write| write_tables(write, 4_000, 1));
    commit(&db, |write| fill(write, BALLAST, 0..5_000, &[1; 3_000]));
    commit(&db, |write| {
        let mut table = write.open_table(BALLAST).unwrap();
        (0..5_000).for_each(|key| drop(table.remove(key).unwrap()));
    });
    drain(&db, 4);
    let durable = rows.clone();
    put_in_group(&db, &mut rows, &[1, 2, 3], 2);
    hold_length(&db);
    for (name, refused) in refused {
        assert!(refused(db.begin_write().unwrap()), "{name}");
        assert!(db.has_pending_non_durable_commit().unwrap(), "{name}");
        assert!(served(&db) == durable, "{name}");
        assert!(served(&open(&killed(&file))) == durable, "{name}");
        put_in_group(&db, &mut rows, &[4, 5], 2);
    }
    end_group(&db);
    assert!(served(&open(&killed(&file))) == rows);
    assert!(db.check_integrity().unwrap());
}

/// With the commit's own save of the free pages, and with a limit set once the transaction began.
#[test]
fn a_commit_refused_for_room_ends_no_store_whatever_its_settings() {
    for (name, options, quick) in [
        ("quick repair", engine_options(), true),
        ("a limit set late", Database::builder(), false),
    ] {
        let mut refused = 0;
        for free in [2, 10, 40, 100, 200] {
            let file = RecordingFile::default();
            let mut db = options.create_with_backend(file.clone()).unwrap();
            let mut rows = Rows::new();
            put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
            drain(&db, 3);
            put_in_group(&db, &mut rows, &[1, 2, 3], 2);
            let mut write = db.begin_write().unwrap();
            write.set_quick_repair(quick);
            hold_length(&db);
            fill_until_free(&write, free);
            let committed = write.commit_in_group();
            db.set_file_size_limit(None);
            refused += u64::from(committed.is_err());
            assert_ne!(committed.ok(), Some(SyncedBy::NextCommit));
            commit(&db, |write| fill(write, BALLAST, [1], &[1; 100]));
            assert!(served(&db) == rows, "{name}, {free} pages free");
            let after = options.create_with_backend(killed(&file)).unwrap();
            assert!(served(&after) == rows, "{name}, {free} pages free");
            assert!(db.check_integrity().unwrap());
        }
        assert!(refused > 0, "{name}");
    }
}

/// Neither transaction calls `release_freed`, so its writes leave the freed pages to its commit.
#[test]
fn a_full_file_whose_freed_pages_are_due_takes_a_commit_in_the_group_as_it_takes_a_durable_one() {
    let committed = |in_group: bool| {
        let db = store_in_memory();
        commit(&db, |write| fill(write, BALLAST, 0..6_000, &[1; 3_000]));
        commit(&db, |write| write_tables(write, 100, 1));
        drain(&db, 4);
        commit(&db, |write| {
            let mut table = write.open_table(BALLAST).unwrap();
            (0..5_000).for_each(|key| drop(table.remove(key).unwrap()));
        });
        hold_length(&db);
        let write = db.begin_write().unwrap();
        write_tables(&write, 100, 2);
        fill_until_free(&write, 2);
        if in_group {
            write.commit_in_group().map(|_| ())
        } else {
            write.commit()
        }
    };
    committed(false).unwrap();
    committed(true).unwrap();
}

#[test]
fn a_commit_with_a_table_left_open_is_told_so_though_the_file_is_full() {
    let db = store_in_memory();
    commit(&db, |write| write_tables(write, 200, 1));
    drain(&db, 3);
    let write = db.begin_write().unwrap();
    write_tables(&write, 200, 2);
    hold_length(&db);
    fill_until_free(&write, 1);
    std::mem::forget(write.open_table(ROWS).unwrap());
    let committed = write.commit_in_group();
    assert!(
        matches!(committed, Err(CommitError::TransactionPoisoned)),
        "{committed:?}"
    );
}

/// Without a cache each page a commit takes is a write to the file.
#[test]
fn a_commit_that_finds_the_room_free_takes_no_pages_to_ask_for_it() {
    let file = RecordingFile::default();
    let mut options = engine_options();
    options.set_cache_size(0);
    let db = options.create_with_backend(file.clone()).unwrap();
    let mut rows = Rows::new();
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    put_in_group(&db, &mut rows, &[1], 2);
    assert!(free_pages(&db) > ROOM);
    let start = file.mark();
    put_in_group(&db, &mut rows, &[2], 2);
    let events = file.events_since(start);
    let writes = events.iter().filter(|e| matches!(e, Event::Write { .. }));
    assert!(writes.count() < 20);
}

/// Its trees and lists are written already, for a durable commit, though there is room to wait.
#[test]
fn a_commit_that_is_prepared_syncs_itself() {
    let (mut db, mut rows) = (store_in_memory(), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    commit(&db, |write| fill(write, BALLAST, 0..1_000, &[1; 3_000]));
    commit(&db, |write| {
        let mut table = write.open_table(BALLAST).unwrap();
        (0..1_000).for_each(|key| drop(table.remove(key).unwrap()));
    });
    drain(&db, 3);
    let mut write = db.begin_write().unwrap();
    write_rows(&write, &mut rows, &[1, 2, 3], 2);
    write.prepare_compaction_commit().unwrap();
    assert!(write.compaction_state().unwrap().0 > ROOM);
    assert_eq!(write.commit_in_group().unwrap(), SyncedBy::ThisCommit);
    assert!(served(&db) == rows);
    assert!(db.check_integrity().unwrap());
}

/// A file whose next read, or next growth, fails once when it is told to.
#[derive(Clone, Debug)]
struct Flaky {
    file: RecordingFile,
    read: Arc<AtomicBool>,
    growth: Arc<AtomicBool>,
}

impl StorageBackend for Flaky {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        if self.read.swap(false, SeqCst) {
            return Err(io::Error::other("the drive failed one read").into());
        }
        self.file.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        if self.growth.swap(false, SeqCst) {
            return Err(io::Error::other("the drive failed one growth").into());
        }
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.file.write(offset, data)
    }
}

fn flaky_store() -> (Flaky, Database) {
    let file = Flaky {
        file: RecordingFile::default(),
        read: Arc::default(),
        growth: Arc::default(),
    };
    let mut options: Builder = engine_options();
    options.set_cache_size(0);
    let db = options.create_with_backend(file.clone()).unwrap();
    put(&db, &mut Rows::new(), &(0..300).collect::<Vec<_>>(), 1);
    (file, db)
}

/// A file that panics at one of the calls to come, counted from 0.
#[derive(Clone, Debug)]
struct Panicking {
    file: RecordingFile,
    at: Arc<AtomicI64>,
}

impl Panicking {
    fn call(&self) -> &RecordingFile {
        assert!(self.at.fetch_sub(1, SeqCst) != 0, "the drive panicked");
        &self.file
    }
}

impl StorageBackend for Panicking {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.call().read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.call().set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        self.call().sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.call().write(offset, data)
    }
}

/// A panic while another unwinds would end the process, and this test with it.
#[test]
fn a_panic_in_any_call_of_a_commit_reaches_its_caller_and_loses_nothing_saved() {
    for full in [false, true] {
        let mut panics = 0;
        for at in 0.. {
            let file = Panicking {
                file: RecordingFile::default(),
                at: Arc::new(AtomicI64::new(-1)),
            };
            let mut options = engine_options();
            options.set_cache_size(0);
            let db = options.create_with_backend(file.clone()).unwrap();
            let mut rows = Rows::new();
            put(&db, &mut rows, &(0..100).collect::<Vec<_>>(), 1);
            commit(&db, |write| write_tables(write, 20, 1));
            drain(&db, 3);
            let durable = rows.clone();
            put_in_group(&db, &mut rows, &[1, 2, 3], 2);
            let group = rows.clone();
            let write = db.begin_write().unwrap();
            write_rows(&write, &mut rows, &[4, 5, 6], 3);
            write_tables(&write, 20, 2);
            if full {
                hold_length(&db);
                fill_until_free(&write, 60);
            }
            file.at.store(at, SeqCst);
            let committed = catch_unwind(AssertUnwindSafe(|| write.commit_in_group()));
            file.at.store(-1, SeqCst);
            // The store may refuse all after it, by a panic of its own locks too
            let saved = catch_unwind(AssertUnwindSafe(|| {
                let write = db.begin_write().ok()?;
                fill(&write, BALLAST, [9], &[9; 100]);
                write.commit().ok()
            }));
            let saved = matches!(saved, Ok(Some(())));
            let _ = catch_unwind(AssertUnwindSafe(|| drop(db)));
            let mut after = open(&killed(&file.file));
            assert!(after.check_integrity().unwrap(), "call {at}");
            let read = after.begin_read().unwrap();
            let served = map(&read);
            assert!([&durable, &group, &rows].contains(&&served), "call {at}");
            if saved {
                assert!(served != durable, "call {at}: the group is lost");
                let later = read.open_table(BALLAST).unwrap();
                assert!(
                    later.get(9).unwrap().is_some(),
                    "call {at}: the save is lost"
                );
            }
            match committed {
                Err(_) => panics += 1,
                Ok(committed) => {
                    let by = if full {
                        SyncedBy::ThisCommit
                    } else {
                        SyncedBy::NextCommit
                    };
                    assert_eq!(committed.unwrap(), by);
                    break;
                }
            }
        }
        println!("full {full}: {panics} calls");
        assert!(panics > 0);
    }
}

#[test]
fn a_failed_read_is_not_taken_for_want_of_room() {
    let (file, db) = flaky_store();
    let write = db.begin_write().unwrap();
    file.read.store(true, SeqCst);
    let read = write
        .open_table(ROWS)
        .map(|table| table.get(150).map(|_| ()));
    assert!(!matches!(read, Ok(Ok(()))), "the read fails");
    let committed = write.commit_in_group();
    assert!(
        matches!(
            committed,
            Err(CommitError::Storage(StorageError::PreviousIo))
        ),
        "{committed:?}"
    );
}

#[test]
fn a_failed_growth_is_not_taken_for_want_of_room() {
    let (file, db) = flaky_store();
    assert!(free_pages(&db) < ROOM, "the room needs a longer file");
    let write = db.begin_write().unwrap();
    write_rows(&write, &mut Rows::new(), &[1], 2);
    file.growth.store(true, SeqCst);
    let committed = write.commit_in_group();
    assert!(
        matches!(&committed, Err(CommitError::Storage(StorageError::Io(error)))
            if error.to_string().contains("one growth")),
        "{committed:?}"
    );
}

#[test]
fn a_commit_that_made_a_persistent_savepoint_syncs_itself() {
    let (db, mut rows) = (store_in_memory(), Rows::new());
    put(&db, &mut rows, &[1], 1);
    put_in_group(&db, &mut rows, &[2], 1);
    let write = db.begin_write().unwrap();
    write.persistent_savepoint().unwrap();
    assert_eq!(write.commit_in_group().unwrap(), SyncedBy::ThisCommit);
    assert!(served(&db) == rows);
}

/// The commit that makes the savepoint replaces the pages of the one that waited, which only the
/// savepoint names then. Its first sync is cut, and one page of all it wrote is missing.
#[test]
fn a_persistent_savepoint_of_a_commit_that_waits_is_whole_after_a_power_cut() {
    let file = RecordingFile::default();
    let (db, keys) = (open(&file), (0..300).collect::<Vec<_>>());
    let mut rows = Rows::new();
    put(&db, &mut rows, &keys, 1);
    put_in_group(&db, &mut rows, &keys, 2);
    let saved = rows.clone();
    let start = file.mark();
    let write = db.begin_write().unwrap();
    let savepoint = write.persistent_savepoint().unwrap();
    write_rows(&write, &mut rows, &keys, 3);
    write.commit().unwrap();
    std::mem::forget(db);

    // The last cut is after all of it, with nothing missing
    let events = file.events_since(start);
    let mut opened_on_it = false;
    for missing in 0..=events.len() {
        if matches!(
            events.get(missing),
            Some(Event::Sync | Event::Write { offset: 0, .. })
        ) {
            continue;
        }
        let later = events[missing..].iter().position(|e| *e == Event::Sync);
        let mut image = file.replay(start, true);
        for (at, event) in events[..later.map_or(events.len(), |sync| missing + sync)]
            .iter()
            .enumerate()
        {
            if at != missing {
                apply(&mut image, event);
            }
        }
        let db = open(&RecordingFile::from_image(image));
        opened_on_it = served(&db) == rows;
        if opened_on_it {
            let mut write = db.begin_write().unwrap();
            let savepoint = write.get_persistent_savepoint(savepoint).unwrap();
            write.restore_savepoint(&savepoint).unwrap();
            write.commit().unwrap();
            assert!(served(&db) == saved, "event {missing} is missing");
        }
    }
    assert!(opened_on_it, "after all of it");
}

/// A transaction may write its freed-page list to the file before its commit.
#[test]
fn pages_listed_before_a_commit_that_waits_are_given_back() {
    let left = |in_group: bool| {
        let mut db = store_in_memory();
        commit(&db, |write| fill(write, ROWS, 0..20_000, &[7; 3_000]));
        drain(&db, 12);
        let write = db.begin_write().unwrap();
        remove(&write, 0..5_000);
        write.flush_freed_pages().unwrap();
        remove(&write, 5_000..6_000);
        if in_group {
            assert_eq!(write.commit_in_group().unwrap(), SyncedBy::NextCommit);
        } else {
            write.commit().unwrap();
        }
        drain(&db, 20);
        assert!(db.check_integrity().unwrap());
        taken_pages(&db)
    };
    assert!(left(true).abs_diff(left(false)) < 10);
}

/// Under a size limit a commit that waits can release pages that a savepoint, dropped since, had
/// listed.
#[test]
fn a_check_after_a_commit_that_waits_released_a_savepoints_pages_finds_the_store_sound() {
    for options in [engine_options(), Database::builder()] {
        let backend = InMemoryBackend::new();
        let (mut db, mut rows) = (options.create_with_backend(backend).unwrap(), Rows::new());
        let keys = (0..300).collect::<Vec<_>>();
        put(&db, &mut rows, &keys, 1);
        let savepoint = db.begin_write().unwrap().ephemeral_savepoint().unwrap();
        put(&db, &mut rows, &keys, 2);
        put(&db, &mut rows, &keys, 3);
        drop(savepoint);
        db.set_file_size_limit(Some(100 << 20));
        put_in_group(&db, &mut rows, &[1], 4);
        assert!(db.check_integrity().unwrap());
        assert!(served(&db) == rows);
    }
}

/// Commits that keep no room, after which nothing more can be saved.
#[test]
fn a_close_that_cannot_save_a_commit_that_waits_says_so() {
    let file = RecordingFile::default();
    let (db, mut rows) = (open(&file), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    drain(&db, 3);
    hold_length(&db);
    for key in 0.. {
        if free_pages(&db) <= 2 {
            break;
        }
        let mut write = db.begin_write().unwrap();
        write.set_durability(Durability::None).unwrap();
        fill(&write, BALLAST, [key], &[1; 3_000]);
        write.commit().unwrap();
    }
    assert!(db.has_pending_non_durable_commit().unwrap());
    assert!(db.close().is_err());
    assert!(served(&open(&file)) == rows);
}

/// Such a commit, itself refused for room part way, while a kill has left free pages to find.
#[test]
fn a_close_after_a_commit_failed_part_way_answers_with_an_error() {
    let file = RecordingFile::default();
    let (db, mut rows) = (open(&file), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    let file = killed(&file);
    let db = open(&file);
    assert!(db.recovery_state().unwrap().0.is_some());
    let mut write = db.begin_write().unwrap();
    write_tables(&write, 200, 1);
    hold_length(&db);
    fill_until_free(&write, 1);
    write.set_durability(Durability::None).unwrap();
    assert!(write.commit().is_err());
    assert!(db.close().is_err());
    assert!(served(&open(&killed(&file))) == rows);
}

#[test]
fn a_savepoint_goes_back_to_the_newest_commit_though_it_waits() {
    let (mut db, mut rows) = (store_in_memory(), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    put_in_group(&db, &mut rows, &(0..200).collect::<Vec<_>>(), 2);
    let savepoint = db.begin_write().unwrap().ephemeral_savepoint().unwrap();
    put(&db, &mut Rows::new(), &[4, 5, 6], 3);
    let mut write = db.begin_write().unwrap();
    write.restore_savepoint(&savepoint).unwrap();
    write.commit().unwrap();
    drop(savepoint);
    assert!(served(&db) == rows);
    // The pages of the commit it went back to are not used again
    for version in 4..20 {
        put(&db, &mut rows, &[version], version);
    }
    assert!(served(&db) == rows);
    assert!(db.check_integrity().unwrap());
}

#[test]
fn a_full_file_closes_with_the_group_that_waits() {
    let mut random = StdRng::seed_from_u64(1);
    let file = RecordingFile::default();
    let (db, mut rows) = (open(&file), Rows::new());
    put(&db, &mut rows, &(0..300).collect::<Vec<_>>(), 1);
    // Enough pages that the free-page map a close saves is longer than a page
    let mut ballast = Ballast::new(&db, 40_000);
    drain(&db, 3);
    hold_length(&db);
    ballast.leave_free(&db, 60, &mut random);
    ballast.give(&db, 4 * ROOM, &mut random);
    leave_single_pages(&db);
    drain(&db, 3);
    put_in_group(&db, &mut rows, &[1, 2, 3], 2);
    db.close().unwrap();
    assert!(served(&open(&file)) == rows);
}

#[test]
fn without_fast_open_a_read_begins_on_the_newest_commit() {
    let db = engine::engine_builder()
        .create_with_backend(InMemoryBackend::new())
        .unwrap();
    let mut rows = Rows::new();
    put(&db, &mut rows, &[1, 2, 3], 1);
    put_in_group(&db, &mut rows, &[2], 3);
    assert!(served(&db) == rows);
}

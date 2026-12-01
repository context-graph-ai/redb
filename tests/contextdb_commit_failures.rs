//! What a program sees when a commit is refused for room before it publishes anything, when a
//! write or a sync fails with a disk-full error, when a sync panics, and what a commit reports
//! as the pages it freed.
#![cfg(unix)]

use redb::{BackendError, CommitError, Database, ReadableDatabase, StorageBackend, StorageError};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use common::{ROWS, commit_rows, fill, rows_at, rows_of, value};
use recording::{Event, RecordingFile};

const NOTHING: u64 = 0;
const FAIL_WRITE: u64 = 1;
const FAIL_SYNC: u64 = 2;

/// A backend that refuses growth after `room` more asks (`u64::MAX` never), with an error that is
/// not a disk-full one, and fails or panics once at the next write or sync it is told to.
#[derive(Debug)]
struct Hostile {
    file: RecordingFile,
    room: Arc<AtomicU64>,
    fail: Arc<AtomicU64>,
}

struct Handles {
    file: RecordingFile,
    room: Arc<AtomicU64>,
    fail: Arc<AtomicU64>,
}

fn hostile() -> (Database, Handles) {
    let handles = Handles {
        file: RecordingFile::default(),
        room: Arc::new(AtomicU64::new(u64::MAX)),
        fail: Arc::new(AtomicU64::new(NOTHING)),
    };
    let backend = Hostile {
        file: handles.file.clone(),
        room: handles.room.clone(),
        fail: handles.fail.clone(),
    };
    let db = engine::engine_builder()
        .create_with_backend(backend)
        .unwrap();
    (db, handles)
}

impl Hostile {
    fn fires(&self, kind: u64) -> bool {
        self.fail
            .compare_exchange(kind, NOTHING, Relaxed, Relaxed)
            .is_ok()
    }
}

impl StorageBackend for Hostile {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }
    fn admit_growth(&self, _len: u64) -> Result<(), BackendError> {
        match self.room.load(Relaxed) {
            u64::MAX => Ok(()),
            0 => Err(io::Error::other("the drive has no room, said in another way").into()),
            left => {
                self.room.store(left - 1, Relaxed);
                Ok(())
            }
        }
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        if self.fires(FAIL_SYNC) {
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        if self.fires(FAIL_WRITE) {
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        self.file.write(offset, data)
    }
}

/// The rows of the file as a power cut leaves it, opened as the engine opens it.
fn reopened(file: &RecordingFile) -> Database {
    engine::engine_builder()
        .create_with_backend(file.after_cut(file.mark(), false))
        .unwrap()
}

/// Takes the free pages of the transaction up, so the commit's own bookkeeping needs room.
fn use_the_free_pages_up(write: &redb::WriteTransaction) {
    let mut table = write.open_table(ROWS).unwrap();
    let mut row = 1_000;
    while write.compaction_state().unwrap().0 > 1 {
        row += 1;
        table.insert(row, [7u8; 2000].as_slice()).unwrap();
        assert!(row < 20_000, "the fixture must use the free pages up");
    }
}

/// A program is promised that a commit whose growth the backend refuses, whatever error it
/// refuses with, is refused as an ordinary abort before anything is published: the same handle
/// goes on. Meant to catch: the first stage of the commit switched off, where only a disk-full
/// refusal is undone and any other leaves the handle refusing writes.
#[test]
fn a_commit_refused_room_with_any_error_leaves_the_same_handle_usable() {
    let mut refused = 0;
    for (rows, after) in (1..=400u64)
        .step_by(7)
        .flat_map(|r| (0..4).map(move |a| (r, a)))
    {
        let case = format!("{rows} rows, {after} growths allowed");
        let (db, handles) = hostile();
        commit_rows(&db, 1..=200, 1);
        let write = db.begin_write().unwrap();
        fill(&write, ROWS, 1_000..1_000 + rows, &[5u8; 3000]);
        handles.room.store(after, Relaxed);
        let outcome = write.commit();
        handles.room.store(u64::MAX, Relaxed);
        if outcome.is_err() {
            refused += 1;
            assert_eq!(
                rows_of(&db.begin_read().unwrap()),
                rows_at(1..=200, 1),
                "{case}: a refused commit changes nothing that was committed"
            );
        }
        let next = db.begin_write();
        assert!(
            next.is_ok(),
            "{case}: a commit refused for room is an ordinary abort, whatever error refused: {:?}",
            next.err()
        );
        next.unwrap().abort().unwrap();
        commit_rows(&db, 1..=5, 2);
    }
    assert!(refused > 0, "no commit was refused, so this proves nothing");
}

/// The same promise for the commit that follows compaction steps: the preparation is where the
/// room is asked for, so it is where the refusal arrives, and the handle goes on. Meant to catch:
/// the compaction commit's preparation no longer doing the commit's first stage.
#[test]
fn a_compaction_commit_is_refused_for_room_in_its_preparation_and_the_handle_goes_on() {
    let (db, _) = hostile();
    commit_rows(&db, 1..=200, 1);
    let mut write = db.begin_write().unwrap();
    use_the_free_pages_up(&write);
    db.set_file_size_limit(Some(0));
    let refused = write.prepare_compaction_commit();
    assert!(
        matches!(&refused, Err(StorageError::Io(e)) if e.kind() == io::ErrorKind::StorageFull),
        "the preparation asks for the commit's own room, and a limit refuses it: {refused:?}"
    );
    drop(write);
    db.set_file_size_limit(None);
    assert_eq!(rows_of(&db.begin_read().unwrap()), rows_at(1..=200, 1));
    commit_rows(&db, 1..=5, 2);
}

/// A program is promised that a commit whose write or sync failed with a disk-full error is not
/// undone as if growth had been refused: the handle refuses further writes until it is reopened,
/// and the reopened file holds a whole commit. Meant to catch: a failed write or sync counted as
/// a refused growth, so the commit is undone and the handle goes on over a file in doubt.
#[test]
fn a_disk_full_write_or_sync_in_a_commit_stops_the_handle_until_reopened() {
    for (kind, what) in [(FAIL_WRITE, "write"), (FAIL_SYNC, "sync")] {
        let (db, handles) = hostile();
        commit_rows(&db, 1..=50, 1);
        let mut write = db.begin_write().unwrap();
        fill(&write, ROWS, 1..=50, &[3u8; 300]);
        // The room is taken and the pages are written ready; only the publishing is left.
        write.prepare_compaction_commit().unwrap();
        handles.fail.store(kind, Relaxed);
        let outcome = write.commit();
        assert!(
            matches!(outcome, Err(CommitError::Storage(_)))
                && handles.fail.load(Relaxed) == NOTHING,
            "the commit that met the failed {what} is refused: {outcome:?}"
        );
        assert!(
            db.begin_write().is_err(),
            "after a failed {what} the handle refuses further writes, it does not go on as after a refused growth"
        );
        drop(db);
        let rows = rows_of(&reopened(&handles.file).begin_read().unwrap());
        assert!(
            rows == rows_at(1..=50, 1) || rows.iter().all(|(_, v)| v == &[3u8; 300]),
            "after the failed {what}, a reopen finds a whole commit, not a mixture"
        );
    }
}

/// A commit reports the system tree's pages it freed among the pages it freed. Three rows fit
/// one page, so a commit that rewrites one of them frees one data page; the commit also replaces
/// the system tree's pages that record the free pages, and those are in the count too. Meant to
/// catch: the system tree's pages left out of the count the engine reads to decide on maintenance.
#[test]
fn a_commit_reports_the_system_tree_pages_it_freed_with_the_data_pages() {
    let (db, _) = hostile();
    for version in 1..=3 {
        commit_rows(&db, 1..=3, version);
    }
    let freed = db.begin_write().unwrap().compaction_state().unwrap().2;
    // 5 pages: the one data page (the old leaf) and four system-tree pages the commit replaced.
    // With the system tree's pages left out of the count it is 1.
    assert_eq!(
        freed, 5,
        "the one data page the last commit freed and the four system-tree pages it replaced: {freed}"
    );
}

/// A backend that panics at its `at`th call, of any kind, counted from when `at` was set; 0 never.
#[derive(Debug)]
struct Panicking {
    file: RecordingFile,
    calls: Arc<AtomicU64>,
    at: Arc<AtomicU64>,
    fired: Arc<AtomicBool>,
}

impl Panicking {
    /// A backend over this file, the number of the call it panics at (0 never), and whether it did.
    fn over(file: RecordingFile) -> (Self, Arc<AtomicU64>, Arc<AtomicBool>) {
        let (at, fired) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let calls = Arc::new(AtomicU64::new(0));
        let backend = Panicking {
            file,
            calls,
            at: at.clone(),
            fired: fired.clone(),
        };
        (backend, at, fired)
    }

    fn call(&self) {
        if self.at.load(Relaxed) != 0
            && self.calls.fetch_add(1, Relaxed) + 1 == self.at.load(Relaxed)
        {
            self.fired.store(true, Relaxed);
            panic!("a call this test makes panic");
        }
    }
}

impl StorageBackend for Panicking {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.call();
        self.file.read(offset, out)
    }
    fn admit_growth(&self, _len: u64) -> Result<(), BackendError> {
        self.call();
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.call();
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), BackendError> {
        self.call();
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.call();
        self.file.write(offset, data)
    }
}

/// A program is promised that after a panic inside the backend is caught, wherever in a commit,
/// a compaction step or the close it falls, dropping the database does not panic again, and a
/// reopen finds a whole commit. The backend panics at its first call, then its second, and so on
/// until a run has no call left to panic at. Meant to catch: a state poisoned by the panic met
/// again by an unwrap on close.
#[test]
fn a_panic_at_any_call_of_the_backend_is_caught_and_closing_does_not_panic_again() {
    let whole = [rows_at(1..=50, 1), rows_at(1..=50, 2), rows_at(1..=50, 3)];
    let mut runs = 0;
    for at in 1.. {
        let file = RecordingFile::default();
        let (backend, arm, fired) = Panicking::over(file.clone());
        let db = engine::engine_builder()
            .create_with_backend(backend)
            .unwrap();
        commit_rows(&db, 1..=50, 1);
        arm.store(at, Relaxed);
        let sequence = catch_unwind(AssertUnwindSafe(|| {
            commit_rows(&db, 1..=50, 2);
            let mut write = db.begin_write().unwrap();
            let _ = write.compact_pages_choosing(256, None, 0, 0, &mut false);
            let mut table = write.open_table(ROWS).unwrap();
            for row in 1..=50 {
                table.insert(row, value(row, 3).as_slice()).unwrap();
            }
            drop(table);
            drop(write.commit());
        }));
        assert_eq!(
            sequence.is_err(),
            fired.load(Relaxed),
            "call {at}: the sequence panics exactly when a call panics"
        );
        // The backend panics no more: a panic in the close now would be the library's own.
        arm.store(0, Relaxed);
        let closed = catch_unwind(AssertUnwindSafe(|| drop(db)));
        assert!(
            closed.is_ok(),
            "call {at}: closing does not panic a second time"
        );
        let rows = rows_of(&reopened(&file).begin_read().unwrap());
        assert!(
            whole.contains(&rows),
            "call {at}: a reopen finds the rows of one whole commit"
        );
        if !fired.load(Relaxed) {
            break;
        }
        runs += 1;
    }
    assert!(
        runs > 3,
        "the loop reached only {runs} calls, so it proves nothing"
    );
}

/// A program is promised that after a panic inside the backend is caught in the middle of a
/// step of the free-page sweep that follows a kill, closing or dropping the database does not
/// panic again, and writes nothing after the panic: the panic leaves the sweep's lock (and
/// perhaps the state lock) poisoned, and the close returns that as an error. The backend panics
/// at its first call of the sweep, then its second, and so on until a sweep has no call left to
/// panic at. Meant to catch: a poisoned lock of the sweep met by an unwrap on close.
#[test]
fn a_panic_in_a_sweep_step_is_caught_and_closing_does_not_panic_again_or_write() {
    const N: u64 = 2_048;
    let killed = RecordingFile::default();
    let db = engine::incremental_builder()
        .create_with_backend(killed.clone())
        .unwrap();
    commit_rows(&db, 1..=N, 1);
    common::commit(&db, |write| common::remove(write, 1..=N - 1));
    commit_rows(&db, N..=N, 2);
    let image = killed.image();
    std::mem::forget(db);

    for via_close in [false, true] {
        let mut reached = 0;
        for at in 1.. {
            let file = RecordingFile::from_image(image.clone());
            let (backend, arm, fired) = Panicking::over(file.clone());
            let db = engine::incremental_builder()
                .create_with_backend(backend)
                .unwrap();
            assert!(
                db.recovery_state().unwrap().0.is_some(),
                "an open after a kill has a sweep of the free pages to do"
            );
            arm.store(at, Relaxed);
            let sweep = catch_unwind(AssertUnwindSafe(|| {
                while db.recovery_state().unwrap().0.is_some() {
                    db.recovery_step(64).unwrap();
                }
            }));
            assert_eq!(
                sweep.is_err(),
                fired.load(Relaxed),
                "call {at}: the sweep panics exactly when a call panics"
            );
            // The backend panics no more: a panic in the close now would be the library's own.
            arm.store(0, Relaxed);
            let mark = file.mark();
            let closed = catch_unwind(AssertUnwindSafe(|| {
                if via_close {
                    db.close().is_err()
                } else {
                    drop(db);
                    false
                }
            }));
            assert!(
                closed.is_ok(),
                "call {at}: closing after a panic in the sweep does not panic a second time"
            );
            if fired.load(Relaxed) {
                reached += 1;
                assert!(
                    closed.unwrap() == via_close,
                    "call {at}: close() returns the poisoned lock as an error, drop returns nothing"
                );
                let written = file
                    .events_since(mark)
                    .into_iter()
                    .filter(|e| matches!(e, Event::Write { .. } | Event::SetLen(_)))
                    .count();
                assert_eq!(
                    written, 0,
                    "call {at}: closing after a panic writes nothing"
                );
            }
            let reopened = engine::incremental_builder()
                .create_with_backend(RecordingFile::from_image(file.replay(file.mark(), false)))
                .unwrap();
            assert_eq!(
                rows_of(&reopened.begin_read().unwrap()),
                rows_at(N..=N, 2),
                "call {at}: a reopen finds the last whole commit"
            );
            if !fired.load(Relaxed) {
                break;
            }
        }
        assert!(
            reached > 0,
            "no panic reached the sweep (close: {via_close}), so this proves nothing"
        );
    }
}

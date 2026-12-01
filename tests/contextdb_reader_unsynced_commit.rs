//! A reader beside the writer is given a whole, synced commit: the primary slot when it is whole and not marked unsynced,
//! otherwise the other slot when that is whole. A reader that catches the file after any header
//! write a commit makes before the sync that makes it durable is given the commit before, never
//! the one still unsynced and never a refusal; after the header write that follows that sync it
//! is given the new commit. A read transaction says the id of the commit it reads.
//! The writers here carry a held-commits callback, as the engine's does, which is what marks a
//! commit unsynced.
#![cfg(unix)]

use redb::{
    BackendError, DatabaseError, ReadOnlyDatabase, ReadableDatabase, StorageBackend, StorageError,
};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[path = "support/beside.rs"]
mod beside;
#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use beside::newest;
use common::{ROWS, commit_rows, rows_at, rows_of, value};
use engine::{engine_builder, engine_reader, engine_reader_builder, incremental_builder};
use recording::{Event, RecordingFile, is_header};

/// A writer over a recorded file after `warm` commits of the same rows, then one more commit;
/// returns the file, where that commit's events start, and the positions (counted from there) of
/// its header writes.
fn one_commit_beside() -> (RecordingFile, usize, Vec<usize>, u64) {
    let warm = 6;
    let file = RecordingFile::default();
    let db = engine_builder().create_with_backend(file.clone()).unwrap();
    for version in 1..=warm {
        commit_rows(&db, 1..=50, version);
    }
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    let headers = file
        .events_since(mark)
        .iter()
        .enumerate()
        .filter(|(_, e)| is_header(e))
        .map(|(at, _)| at)
        .collect();
    (file, mark, headers, warm)
}

/// Where, among the events of the commit that starts at `mark`, the sync that makes it durable
/// is: the first sync after the header write that makes it the primary.
fn durable_at(file: &RecordingFile, mark: usize) -> usize {
    let primary = file.replay(mark, true)[9] & 1;
    let events = file.events_since(mark);
    let swap = events
        .iter()
        .position(|e| matches!(e, Event::Write { offset: 0, data } if data[9] & 1 != primary))
        .expect("a commit writes the header that makes it the primary");
    (swap..events.len())
        .find(|at| events[*at] == Event::Sync)
        .expect("a durable commit syncs after the header write that makes it the primary")
}

/// A reader beside the writer, opened as the engine opens one.
fn given_by(file: &RecordingFile) -> beside::Given {
    let reader = engine_reader(file.clone()).map_err(redb::Error::from)?;
    newest(&reader)
}

#[test]
fn a_reader_that_catches_the_file_between_the_header_writes_of_a_commit_reads_the_commit_before() {
    let (file, mark, headers, warm) = one_commit_beside();
    let synced = durable_at(&file, mark);
    assert!(
        headers.first().is_some_and(|h| *h < synced) && headers.last().is_some_and(|h| *h > synced),
        "a commit that other readers can see writes its header before the sync that makes it durable, to make it primary and mark it unsynced, and after it, to clear the mark"
    );
    let (before, after) = (rows_at(1..=50, warm), rows_at(1..=50, warm + 1));
    // The disk, and so the reader's view of the file, holds every write made so far.
    for (nth, at) in headers.iter().enumerate() {
        let caught = file.after_cut(mark + at + 1, true);
        let (_, rows) = given_by(&caught).unwrap_or_else(|error| {
            panic!("a reader catching header write {nth} was refused: {error}")
        });
        let (wanted, said) = if *at < synced {
            (
                &before,
                "the commit is not synced yet, so the reader is given the commit before",
            )
        } else {
            (
                &after,
                "the commit is synced and its mark cleared, so the reader is given the new commit",
            )
        };
        assert!(
            rows == *wanted,
            "a reader that opens after header write {nth} of the commit: {said}"
        );
    }
}

#[test]
fn a_reader_opened_right_after_the_first_header_write_of_a_commit_answers_from_the_commit_before() {
    let (file, mark, headers, warm) = one_commit_beside();
    // That write puts the new commit into the other slot, which is newer, while the primary
    // slot still names the commit before. A reader must not take the newer slot.
    let caught = file.after_cut(mark + headers[0] + 1, true);
    let (id, rows) = given_by(&caught).expect("a file cut after the first header write opens");
    let before = given_by(&file.after_cut(mark, true)).unwrap();
    assert!(
        rows == rows_at(1..=50, warm) && id == before.0,
        "the commit is not synced and not primary yet: the reader gives the commit before, with its id"
    );
}

/// A power cut keeps the header writes of a commit up to the swap that marks it unsynced and
/// loses the page writes. Whatever the writer that reopens the file does to the header, no reader
/// beside it is given that commit: not while the writer repairs, not when the open returns.
#[test]
fn a_reader_is_never_given_a_commit_whose_pages_a_power_cut_lost_not_even_while_the_writer_reopens()
{
    let warm = 6;
    let file = RecordingFile::default();
    let db = incremental_builder()
        .create_with_backend(file.clone())
        .unwrap();
    for version in 1..=warm {
        commit_rows(&db, 1..=50, version);
    }
    let id_n = db.begin_read().unwrap().commit_id();
    let after_n = file.image();
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    let events = file.events_since(mark);
    let synced = durable_at(&file, mark);
    let headers: Vec<&Event> = events[..synced].iter().filter(|e| is_header(e)).collect();
    assert!(
        !headers.is_empty(),
        "a commit that other readers can see writes its header before the sync that makes it durable, to make it primary and mark it unsynced"
    );
    drop(db);

    // The file the cut leaves: as it was after the commit before, with every header write the
    // next commit made before its sync and none of its pages.
    let cut = RecordingFile::from_image(after_n);
    for event in headers {
        if let Event::Write { offset, data } = event {
            cut.write(*offset, data).unwrap();
        }
    }
    let lost = cut.image();
    let reopening = RecordingFile::from_image(lost.clone());
    let want = rows_at(1..=50, warm);
    let cannot = |when: &str, given: beside::Given| {
        let (id, rows) =
            given.unwrap_or_else(|error| panic!("a reader {when} was refused: {error}"));
        assert!(
            id == id_n && rows == want,
            "a reader {when} must be given the commit whose pages the file holds, with all its rows, never the commit whose pages were lost"
        );
    };
    cannot("on the file as the cut left it", given_by(&reopening));

    let db = incremental_builder()
        .create_with_backend(reopening.clone())
        .unwrap();
    // The image after each header write the reopen made, and after the open returned.
    let events = reopening.events_since(0);
    for (at, event) in events.iter().enumerate() {
        if is_header(event) {
            let moment = RecordingFile::from_image(reopening.replay(at + 1, true));
            cannot(
                &format!("after header write {at} of the reopen"),
                given_by(&moment),
            );
        }
    }
    cannot(
        "once the open returned",
        given_by(&RecordingFile::from_image(reopening.image())),
    );
    assert!(
        rows_of(&db.begin_read().unwrap()) == want,
        "the reopened writer answers from the commit whose pages the file holds"
    );
}

/// A kill that leaves the last commit whole on disk but still marked unsynced: every page and the
/// swap that marks it are written, the clearing header write is not. A reader beside the writer
/// answers from the commit before until the writer has reopened and proved the commit by its
/// page list; once the open has returned, with no commit of the writer's own, a reader opened
/// beside it answers from that last commit.
#[test]
fn after_a_kill_before_the_mark_was_cleared_a_reader_is_given_the_last_commit_once_the_writers_open_has_returned()
 {
    let (killed, _, (id_n, id_n1), warm) = killed_before_the_mark_was_cleared();
    let (before, after) = (rows_at(1..=50, warm), rows_at(1..=50, warm + 1));
    let (id, rows) =
        given_by(&killed).expect("a reader beside no writer on the killed file is not refused");
    assert!(
        id == id_n && rows == before,
        "the last commit is still marked unsynced, so a reader answers from the commit before"
    );

    let db = incremental_builder()
        .create_with_backend(killed.clone())
        .unwrap();
    // The writer has committed nothing since its open returned.
    let (id, rows) = given_by(&RecordingFile::from_image(killed.image()))
        .expect("a reader opened beside the reopened writer is not refused");
    assert!(
        id == id_n1 && rows == after,
        "the writer's open proved the last commit by its page list, so a reader opened beside it answers from that commit, with all its rows, without the writer committing anything"
    );
    let read = db.begin_read().unwrap();
    assert!(
        read.commit_id() == id_n1 && rows_of(&read) == after,
        "the reopened writer answers from the same commit as the reader beside it"
    );
}

/// A writer's last commit, whole on disk, and two files a kill leaves: one still marked unsynced
/// (every write before the header write that clears the mark, and not that one), one with the
/// mark cleared (every write of the commit). With the ids of the commit before and the last one,
/// and how many commits came before.
fn killed_before_the_mark_was_cleared() -> (RecordingFile, RecordingFile, (u64, u64), u64) {
    let warm = 6;
    let file = RecordingFile::default();
    let db = incremental_builder()
        .create_with_backend(file.clone())
        .unwrap();
    for version in 1..=warm {
        commit_rows(&db, 1..=50, version);
    }
    let id_n = db.begin_read().unwrap().commit_id();
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    let id_n1 = db.begin_read().unwrap().commit_id();
    assert!(id_n1 != id_n, "the last commit has an id of its own");
    let events = file.events_since(mark);
    let synced = durable_at(&file, mark);
    let clearing = (synced..events.len())
        .find(|at| is_header(&events[*at]))
        .expect("a commit that other readers can see clears its mark with a header write after the sync that makes it durable");
    let marked = RecordingFile::from_image(file.after_cut(mark + clearing, true).image());
    let cleared = RecordingFile::from_image(file.image());
    drop(db);
    (marked, cleared, (id_n, id_n1), warm)
}

/// The byte of the header that names the primary slot and carries its marks, and those marks.
const GOD_BYTE: usize = 9;
const PRIMARY: u8 = 1;
const NEEDS_RECOVERY: u8 = 2;
const TWO_PHASE: u8 = 4;
const UNSYNCED: u8 = 8;

/// Where the commit slot that `god` names, or the other one, starts in the header.
fn slot(god: u8, primary: bool) -> usize {
    64 + 128 * usize::from((god & PRIMARY != 0) == primary)
}

/// A file whose writer is gone, opened by a reader the caller states no writer can run beside, as
/// the engine opens a read session it has admitted alone; and the commit its first read serves.
fn alone(file: impl StorageBackend) -> beside::Given {
    let reader = engine_reader_builder()
        .open_alone_with_backend(file)
        .map_err(redb::Error::from)?;
    newest(&reader)
}

/// A power cut after a writer's two-phase commit N marked unsynced (its header write that makes
/// it the primary landed, the sync after it did not complete the clearing write), with the next
/// one-phase commit N+1 written into the other slot and none of N+1's pages: N's pages were
/// synced before its header, so N is whole, and N+1, though newer, is not. A reader opened alone
/// stands where the writer's own open would, on N, and its first read serves N with every row;
/// the newer slot, whose pages are missing, is never taken for being newer. And when a one-phase
/// commit's slot fails its checksum (with an id that reads lower than the other's), the reader
/// alone falls back to the other slot, the commit before, as the writer does, never comparing
/// against the failed slot's id.
#[test]
fn a_reader_alone_serves_a_marked_two_phase_commit_not_a_newer_slot_whose_pages_are_missing() {
    let warm = 6;
    let file = RecordingFile::default();
    let db = incremental_builder()
        .create_with_backend(file.clone())
        .unwrap();
    for version in 1..=warm {
        commit_rows(&db, 1..=50, version);
    }
    let mark_n = file.mark();
    let mut write = db.begin_write().unwrap();
    write.set_two_phase_commit(true);
    {
        let mut table = write.open_table(ROWS).unwrap();
        for row in 1..=50 {
            table.insert(row, value(row, warm + 1).as_slice()).unwrap();
        }
    }
    write.commit().unwrap();
    let id_n = db.begin_read().unwrap().commit_id();
    let mark_n1 = file.mark();
    commit_rows(&db, 1..=50, warm + 2);
    let header_writes = |from: usize, to: usize| -> Vec<(usize, Vec<u8>)> {
        file.events_since(0)[from..to]
            .iter()
            .enumerate()
            .filter_map(|(at, e)| match e {
                Event::Write { offset: 0, data } => Some((from + at, data.clone())),
                _ => None,
            })
            .collect()
    };
    let (marked_n, god_n) = header_writes(mark_n, mark_n1)
        .into_iter()
        .find(|(_, h)| h[GOD_BYTE] & (TWO_PHASE | UNSYNCED) == TWO_PHASE | UNSYNCED)
        .map(|(at, h)| (at, h[GOD_BYTE]))
        .expect("a two-phase commit under the free-page record writes a header that makes it the primary marked unsynced");
    let (_, marked_n1) = header_writes(mark_n1, file.mark())
        .into_iter()
        .find(|(_, h)| {
            h[GOD_BYTE] & (PRIMARY | TWO_PHASE | UNSYNCED) == (god_n & PRIMARY ^ PRIMARY) | UNSYNCED
        })
        .expect(
            "a one-phase commit under the free-page record makes it the primary marked unsynced",
        );
    drop(db);

    let mut cut = file.replay(marked_n + 1, true);
    assert!(
        cut[GOD_BYTE] & NEEDS_RECOVERY != 0,
        "the header a live writer wrote says the file needs recovery"
    );
    // N's clearing write lost, and of N+1's header writes only the bytes of its own slot landed.
    let other = slot(god_n, false);
    cut[other..other + 128].copy_from_slice(&marked_n1[other..other + 128]);
    let id_n1 = u64::from_le_bytes(cut[other + 104..other + 112].try_into().unwrap());
    assert!(id_n1 > id_n, "the other slot holds the newer commit N+1");
    let (id, rows) = alone(RecordingFile::from_image(cut)).unwrap_or_else(|error| {
        panic!("a reader alone on a whole two-phase commit N was refused: {error}")
    });
    assert!(
        id == id_n && rows == rows_at(1..=50, warm + 1),
        "a reader alone stands on the marked two-phase commit N, whose pages are whole, and serves every row of it, not the newer slot N+1 whose pages are missing (served commit {id})"
    );

    // N+1 made the primary, marked, its slot failing its checksum with an id below N's.
    let mut torn = file.replay(marked_n + 1, true);
    torn[..320].copy_from_slice(&marked_n1[..320]);
    let primary = slot(torn[GOD_BYTE], true);
    torn[primary + 104..primary + 112].fill(0);
    let (id, rows) = alone(RecordingFile::from_image(torn)).unwrap_or_else(|error| {
        panic!("a reader alone on a one-phase primary that fails its checksum was refused: {error}")
    });
    assert!(
        id == id_n && rows == rows_at(1..=50, warm + 1),
        "a one-phase primary that fails its checksum falls back to the other slot, commit N, with every row (served commit {id})"
    );
}

/// A backend over a recorded file whose sync is refused with one error, as a read-only medium or
/// a descriptor opened for reading only may refuse it; it counts the syncs asked of it.
struct SyncRefused {
    file: RecordingFile,
    error: fn() -> io::Error,
    syncs: Arc<AtomicUsize>,
}

impl std::fmt::Debug for SyncRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SyncRefused")
    }
}

impl StorageBackend for SyncRefused {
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
        self.syncs.fetch_add(1, Relaxed);
        Err((self.error)().into())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.file.write(offset, data)
    }
}

/// A way a backend refuses a sync, and the error it refuses with.
type Refusal = (&'static str, fn() -> io::Error);

/// A reader alone after a kill that left the last commit whole but still marked unsynced must
/// make it durable before serving it; when the backend refuses the sync (an invalid argument from
/// a file system that cannot sync, a file system mounted read-only, a descriptor without the
/// right), the open is refused with that error, and never falls back to the commit before, which
/// would go back past a commit that had returned. The same backend opens the file whose mark was
/// cleared without asking for any sync, and serves the last commit.
#[test]
fn a_reader_alone_whose_sync_is_refused_refuses_a_marked_commit_and_serves_an_unmarked_one_without_a_sync()
 {
    let refusals: [Refusal; 3] = [
        ("an invalid argument", || io::Error::from_raw_os_error(22)),
        ("a file system mounted read-only", || {
            io::Error::from_raw_os_error(30)
        }),
        ("a refused permission", || {
            io::Error::from(io::ErrorKind::PermissionDenied)
        }),
    ];
    let (marked, cleared, (id_n, id_n1), warm) = killed_before_the_mark_was_cleared();
    assert!(
        marked.image()[GOD_BYTE] & UNSYNCED != 0 && cleared.image()[GOD_BYTE] & UNSYNCED == 0,
        "one file has the last commit marked unsynced and the other has it cleared"
    );
    for (said, error) in refusals {
        let syncs = Arc::new(AtomicUsize::new(0));
        let over = |file: &RecordingFile| SyncRefused {
            file: file.beside(),
            error,
            syncs: syncs.clone(),
        };
        let opened: Result<ReadOnlyDatabase, DatabaseError> =
            engine_reader_builder().open_alone_with_backend(over(&marked));
        match opened {
            Err(DatabaseError::Storage(StorageError::Io(got))) => assert!(
                got.kind() == error().kind(),
                "{said}: the open is refused with the sync's own error, not {got}"
            ),
            Err(other) => {
                panic!("{said}: the open is refused with the sync's own error, not {other}")
            }
            Ok(reader) => {
                let given = newest(&reader).map(|(id, _)| id);
                panic!(
                    "{said}: a reader alone must not serve a marked commit it could not make durable, nor the commit before it ({id_n}); it opened and its first read gave {given:?}"
                )
            }
        }
        assert!(
            syncs.load(Relaxed) > 0,
            "{said}: the reader asked for the sync that makes the marked commit durable"
        );

        syncs.store(0, Relaxed);
        let reader = engine_reader_builder()
            .open_alone_with_backend(over(&cleared))
            .unwrap_or_else(|e| {
                panic!("{said}: a reader alone on a cleared commit was refused: {e}")
            });
        let (id, rows) = newest(&reader).unwrap();
        assert!(
            id == id_n1 && rows == rows_at(1..=50, warm + 1),
            "{said}: a reader alone on a commit whose mark was cleared serves it, every row"
        );
        assert!(
            syncs.load(Relaxed) == 0,
            "{said}: a reader alone on a commit whose mark was cleared asks for no sync"
        );
    }
}

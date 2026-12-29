//! The record of free pages is kept current in bounded pieces: each commit lists the pages it
//! took beside its header, so an open after a kill reads only the last commit's pages; a reader
//! checks a commit by its own size, never the file's; a close refused room still loses nothing.
#![cfg(unix)]

use redb::{
    Builder, Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    StorageBackend, SyncedBy, TableDefinition,
};
use std::collections::HashSet;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/beside.rs"]
mod beside;
#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/marked_commit.rs"]
mod marked_commit;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/power_cut.rs"]
mod power_cut;
#[path = "support/recording.rs"]
mod recording;

use beside::newest;
use common::{ROWS, commit, commit_rows, fill, folder, rows_at, rows_of, value};
use engine::{engine_options, incremental_builder as enabled};
use marked_commit::cached;
use plain_file::PlainFile;
use recording::{Event, RecordingFile, apply, is_header};

fn writing(path: &Path) -> Database {
    let file = PlainFile::open(path, Vec::new());
    enabled().create_with_backend(file).unwrap()
}

fn reading(path: &Path) -> ReadOnlyDatabase {
    let file = PlainFile::read_only(path);
    engine::engine_reader(file).unwrap()
}

/// The file offset of the first page of a commit's retained chain, from the header.
fn proof_page(bytes: &[u8]) -> usize {
    let page = field(bytes, slot(bytes, true) + 96);
    assert_ne!(page, u64::MAX, "the commit has no retained chain");
    page_at(bytes, page)
}

/// A commit whose pages a power cut lost is never proved by an older commit's list of pages, even
/// when that older list sits, whole, on the page where the lost commit's list was to be written.
/// The writer that opens the file, and a reader beside a writer, are both given the last whole
/// commit with every row.
#[test]
fn a_lost_commit_is_not_proved_by_an_older_commits_list_on_its_page() {
    let file = RecordingFile::default();
    let db = enabled().create_with_backend(file.clone()).unwrap();
    for version in 1..=6 {
        commit_rows(&db, 1..=50, version);
    }
    let id_n = db.begin_read().unwrap().commit_id();
    let image_n = file.image();
    let mark = file.mark();
    commit_rows(&db, 1..=50, 7);
    let image_next = file.image();
    let headers: Vec<Event> = file
        .events_since(mark)
        .into_iter()
        .filter(is_header)
        .collect();
    assert!(
        headers.len() >= 2,
        "a commit writes its header at least twice"
    );
    drop(db);

    let size = u32::from_le_bytes(image_n[12..16].try_into().unwrap()) as usize;
    let (head_n, head_next) = (proof_page(&image_n), proof_page(&image_next));
    assert_ne!(
        head_n, head_next,
        "the two commits keep their lists on different pages, so the copy is a forgery"
    );

    // The cut: the file after the commit before, the first two header writes of the next commit
    // and none of its pages, then the older list's head page where the next list was to be.
    let cut = RecordingFile::from_image(image_n.clone());
    for event in &headers[..2] {
        if let Event::Write { offset, data } = event {
            cut.write(*offset, data).unwrap();
        }
    }
    cut.write(head_next as u64, &image_n[head_n..head_n + size])
        .unwrap();
    let lost = cut.image();
    let want = rows_at(1..=50, 6);

    let reader = engine::engine_reader(RecordingFile::from_image(lost.clone()))
        .expect("a reader beside a writer opens the cut file without damage");
    let (id, rows) = newest(&reader).expect("a reader reads the cut file without damage");
    assert!(
        id == id_n && rows == want,
        "a reader is given the last whole commit with every row, not proved a lost commit by an older list"
    );
    let db = enabled()
        .create_with_backend(RecordingFile::from_image(lost))
        .expect("a writer opens the cut file on the last whole commit, returning no damage");
    let read = db.begin_read().unwrap();
    assert!(
        read.commit_id() == id_n && rows_of(&read) == want,
        "a writer opening the cut file continues from the last whole commit with every row"
    );
}

/// A power cut that keeps only the first header write of a commit, with none of its pages, leaves
/// the last whole commit to the writer that opens the file, to a reader beside a writer, and to
/// the writer that closes and opens again.
#[test]
fn a_cut_keeping_only_a_commits_first_header_write_opens_on_the_last_whole_commit() {
    let file = RecordingFile::default();
    let db = enabled().create_with_backend(file.clone()).unwrap();
    for version in 1..=6 {
        commit_rows(&db, 1..=50, version);
    }
    let id_n = db.begin_read().unwrap().commit_id();
    let image_n = file.image();
    let mark = file.mark();
    commit_rows(&db, 1..=50, 7);
    let first = file
        .events_since(mark)
        .into_iter()
        .find(is_header)
        .expect("a commit writes its header");
    drop(db);

    let cut = RecordingFile::from_image(image_n);
    let Event::Write { offset, data } = first else {
        unreachable!()
    };
    cut.write(offset, &data).unwrap();
    let lost = cut.image();
    let want = rows_at(1..=50, 6);

    let reader = engine::engine_reader(RecordingFile::from_image(lost.clone()))
        .expect("a reader beside a writer opens the cut file without damage");
    let (id, rows) = newest(&reader).expect("a reader reads the cut file without damage");
    assert!(
        id == id_n && rows == want,
        "a reader is given the last whole commit with every row, not the commit whose pages were lost"
    );
    let opened = RecordingFile::from_image(lost);
    let db = enabled().create_with_backend(opened.clone()).expect(
        "a writer opens a file cut after a commit's first header write on the last whole commit",
    );
    let read = db.begin_read().unwrap();
    assert!(
        read.commit_id() == id_n && rows_of(&read) == want,
        "the writer continues from the last whole commit with every row"
    );
    drop(read);
    db.close().expect("the writer closes");
    let db = enabled()
        .create_with_backend(RecordingFile::from_image(opened.image()))
        .expect("the file the writer closed opens again");
    assert!(
        rows_of(&db.begin_read().unwrap()) == want,
        "after a close and an open the store still serves the last whole commit"
    );
}

/// A reader opened on a copy of the file that a commit then damaged, in its data or in its list of
/// pages, while its mark was still set, and the writer that opens such a file, both give the last
/// whole commit.
#[test]
fn a_torn_commit_leaves_the_last_whole_commit_to_every_reader_and_writer() {
    const N: u64 = 12_288;
    let root = folder("chain-stops");
    let mut path = root.join("initial");
    let mut db = writing(&path);
    commit_rows(&db, 1..=N, 1);
    for version in 2..=3 {
        let stopped = root.join(format!("stop-{version}"));
        std::fs::write(&stopped, std::fs::read(&path).unwrap()).unwrap();
        let existing = reading(&stopped);
        assert_eq!(newest(&existing).unwrap().1, rows_at(1..=N, 1));
        commit_rows(&db, 1..=N, version);
        let whole = std::fs::read(&path).unwrap();
        let head = proof_page(&whole);
        assert_ne!(&whole[head..head + 8], &[255; 8], "multi-page proof");
        let body = value(N, version);
        let data = whole.windows(body.len()).position(|v| v == body).unwrap();
        for at in [data, head + 4095] {
            let mut torn = whole.clone();
            torn[at] ^= 1;
            torn[9] |= 8; // a commit that had not returned: its mark is still set
            std::fs::write(&stopped, torn).unwrap();
            assert_eq!(
                newest(&reading(&stopped)).unwrap().1,
                rows_at(1..=N, 1),
                "a reader opened on a commit damaged at byte {at} is given the last whole commit"
            );
            assert_eq!(
                newest(&existing).unwrap().1,
                rows_at(1..=N, 1),
                "a reader open already is given the last whole commit when the newest is damaged at byte {at}"
            );
        }
        drop(existing);
        drop(db);
        db = writing(&stopped);
        assert_eq!(
            rows_of(&db.begin_read().unwrap()),
            rows_at(1..=N, 1),
            "a writer opening the damaged file continues from the last whole commit"
        );
        path = stopped;
    }
    let mut write = db.begin_write().unwrap();
    write.set_two_phase_commit(true);
    let mut table = write.open_table(ROWS).unwrap();
    table.insert(N + 1, b"sealed".as_slice()).unwrap();
    drop(table);
    write.commit().unwrap();
    for version in 4..=5 {
        commit_rows(&db, 0..=0, version);
    }
    let stopped = root.join("after-two-phase");
    std::fs::write(&stopped, std::fs::read(&path).unwrap()).unwrap();
    drop(db);
    let mut db = writing(&stopped);
    assert!(
        db.check_integrity().unwrap(),
        "a file opened on the commits after a two-phase commit is healthy: its check passes and repairs nothing"
    );
    let mut wanted = rows_at(0..=N, 1);
    wanted[0].1 = value(0, 5);
    wanted.push((N + 1, b"sealed".to_vec()));
    assert_eq!(
        rows_of(&db.begin_read().unwrap()),
        wanted,
        "a file cut after commits that followed a two-phase commit keeps every row"
    );
    drop(db);
    assert!(
        writing(&stopped).check_integrity().unwrap(),
        "the reopened file passes its integrity check"
    );
}

/// A program is promised that `check_integrity()` answers true on a healthy database and repairs
/// nothing. The newest commit's list of pages is reached by no table, only by its header: the
/// check counts it as in use. So on a live handle, after ordinary commits and after commits that
/// free pages, every call answers true and leaves the file as it was, and the commits after it
/// leave the file the length, and in use the pages, that the same commits leave without a check.
#[test]
fn a_healthy_live_handle_passes_its_integrity_check_and_changes_nothing() {
    let root = folder("live-check");
    let steps: [fn(&Database); 3] = [
        |db| commit_rows(db, 1..=400, 1),
        |db| commit_rows(db, 1..=400, 2),
        |db| commit(db, |write| common::remove(write, 1..=300)),
    ];
    let mut kept = Vec::new();
    for checked in [false, true] {
        let path = root.join(format!("checked-{checked}"));
        let mut db = writing(&path);
        for (step, run) in steps.iter().enumerate() {
            run(&db);
            for call in (1..=2).filter(|_| checked) {
                let before = std::fs::read(&path).unwrap();
                assert!(
                    db.check_integrity().unwrap(),
                    "a healthy live handle passes its check: step {step}, call {call}"
                );
                assert!(
                    std::fs::read(&path).unwrap() == before,
                    "a check that passes repairs nothing, so the file is as it was: step {step}, call {call}"
                );
            }
        }
        for version in 3..=12 {
            commit_rows(&db, 301..=400, version);
        }
        kept.push((common::length(&path), in_use(&db)));
        drop(db);
        assert!(
            writing(&path).check_integrity().unwrap(),
            "the file passes its check after a reopen, checked live before or not: {checked}"
        );
    }
    assert_eq!(
        kept[0], kept[1],
        "(file length, pages in use): the commits after a passing check leave the file as the same commits without one, losing no page and freeing none twice"
    );
}

/// Writes `bytes` over the file at `at`, as damage from outside the library would.
fn overwrite(path: &Path, at: u64, bytes: &[u8]) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .write_all_at(bytes, at)
        .unwrap();
}

/// A check that finds damage repairs it and answers false, and leaves every reader correct: the
/// repair commit supersedes the newest commit, whose list of pages a reader beside the writer
/// still proves it by, so that list is freed behind the held commits as a write's would be. While
/// the commit is held its list keeps its bytes and a reader on it reads it whole; once released,
/// the list comes back, the next check passes and the file stays level.
#[test]
fn a_repairing_check_keeps_a_held_commits_list_until_it_is_released() {
    const N: u64 = 12_288;
    let path = folder("repair-under-held").join("data");
    let held = std::sync::Arc::new(std::sync::Mutex::new(None));
    let answer = held.clone();
    let mut builder = enabled();
    builder.set_held_commits_callback(move || *answer.lock().unwrap());
    let mut db = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    commit_rows(&db, 1..=N, 1);
    commit_rows(&db, 1..=N, 2);
    let held_id = db.begin_read().unwrap().commit_id();
    *held.lock().unwrap() = Some(held_id);
    let image = std::fs::read(&path).unwrap();
    let head = proof_page(&image);
    let size = u32::from_le_bytes(image[12..16].try_into().unwrap()) as usize;
    assert_ne!(&image[head..head + 8], &[255; 8], "multi-page proof");

    // Damage that leaves the roots as they are: the stored count of the trailing region's pages,
    // which the check recomputes from the file's length.
    let trailing = u32::from_le_bytes(image[28..32].try_into().unwrap());
    overwrite(&path, 28, &(trailing + 1).to_le_bytes());
    assert!(
        !db.check_integrity().unwrap(),
        "a check that finds damage repairs it and answers false"
    );
    (3..=4).for_each(|version| commit_rows(&db, 1..=N, version));
    assert!(
        std::fs::read(&path).unwrap()[head..head + size] == image[head..head + size],
        "while its commit is held, the list of pages that proves it keeps its bytes"
    );
    let served = std::sync::Arc::new(std::sync::Mutex::new(Some(image[..320].to_vec())));
    let reader = engine::engine_reader(PlainFile::serving(&path, served))
        .expect("a reader beside the writer opens on the held commit");
    let given = newest(&reader).unwrap_or_else(|error| {
        panic!("a reader on the held commit is not refused after a repair: {error}")
    });
    assert!(
        given == (held_id, rows_at(1..=N, 2)),
        "a reader on the held commit reads it whole after a repair and later commits"
    );
    drop(reader);

    *held.lock().unwrap() = None;
    (5..=6).for_each(|version| commit_rows(&db, 1..=50, version));
    assert!(
        db.check_integrity().unwrap(),
        "once the hold is lifted the list is released, not leaked: the next check passes"
    );
    let level = common::length(&path);
    (7..=26).for_each(|version| commit_rows(&db, 1..=50, version));
    assert!(
        common::length(&path) <= level,
        "after the repair and the release, freed pages are reused and the file stays level"
    );
}

/// Damage in the newest commit's list of pages alone is repaired, not an error: the check answers
/// false, and the commits and the check after it succeed with every row there.
#[test]
fn a_damaged_list_of_pages_is_repaired_by_the_check() {
    const N: u64 = 12_288;
    let path = folder("damaged-list").join("data");
    let mut db = writing(&path);
    commit_rows(&db, 1..=N, 1);
    commit_rows(&db, 1..=N, 2);
    let image = std::fs::read(&path).unwrap();
    let head = proof_page(&image);
    assert_ne!(&image[head..head + 8], &[255; 8], "multi-page proof");
    overwrite(&path, head as u64 + 20, &[image[head + 20] ^ 0x10]);
    let answer = db.check_integrity();
    assert!(
        matches!(answer, Ok(false)),
        "a damaged list of pages is repaired and the check answers false, not an error: {answer:?}"
    );
    commit_rows(&db, 1..=50, 3);
    assert!(
        db.check_integrity().unwrap(),
        "after the repair and a commit the store passes its check"
    );
    let mut want = rows_at(1..=50, 3);
    want.extend(rows_at(51..=N, 2));
    assert!(
        rows_of(&db.begin_read().unwrap()) == want,
        "every row is there after the repair"
    );
}

/// The pages in use, as a write transaction counts them.
fn in_use(db: &Database) -> u64 {
    let write = db.begin_write().unwrap();
    let pages = write.stats().unwrap().allocated_pages();
    write.abort().unwrap();
    pages
}

/// The file a kill left after rows were deleted: its sweep of the free pages is still to do.
fn killed_after_deletes(n: u64) -> Vec<u8> {
    let file = RecordingFile::default();
    let db = enabled().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=n, 1);
    commit(&db, |write| common::remove(write, 1..=n - 1));
    commit_rows(&db, n..=n, 2);
    let image = file.image();
    std::mem::forget(db);
    image
}

fn finish_sweep(db: &Database) {
    while db.recovery_state().unwrap().0.is_some() {
        db.recovery_step(64).unwrap();
    }
}

/// A write the program drops while a panic unwinds keeps the pages it took counted as taken. A
/// check after it finds them free and repairs the record of free pages, so it answers false,
/// whether the sweep after a kill was still finding the free pages or had finished. After the
/// check, and after a close and an open, the store has no more pages in use than the same store
/// whose write never panicked, and the reopened store passes its check.
#[test]
fn a_check_after_a_panicked_write_answers_false_and_no_page_stays_taken() {
    const FILLER: TableDefinition<u64, &[u8]> = TableDefinition::new("filler");
    let image = killed_after_deletes(2_048);
    for swept in [true, false] {
        let mut kept = Vec::new();
        for panicked in [false, true] {
            let file = RecordingFile::from_image(image.clone());
            let mut db = enabled().create_with_backend(file.clone()).unwrap();
            assert!(
                db.recovery_state().unwrap().0.is_some(),
                "an open after a kill has a sweep of the free pages to do"
            );
            if swept {
                finish_sweep(&db);
            } else {
                // Part way: the sweep has found most free pages, the last pages of the file wait
                while db.recovery_state().unwrap().0.is_some_and(|left| left > 64) {
                    db.recovery_step(64).unwrap();
                }
                assert!(
                    db.recovery_state().unwrap().0.is_some(),
                    "the sweep is still finding the free pages"
                );
            }
            if panicked {
                let length = db.recovery_state().unwrap().1;
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let write = db.begin_write().unwrap();
                    fill(&write, FILLER, 0..16, &[5; 3000]);
                    panic!("the program's own code panics inside a write");
                }));
                assert!(caught.is_err(), "the write panicked");
                assert_eq!(
                    db.recovery_state().unwrap().1,
                    length,
                    "the dropped write took only pages the sweep had found free, so the file's length does not tell the check of them"
                );
            }
            let answer = db.check_integrity().unwrap();
            assert_eq!(
                answer, !panicked,
                "sweep finished first: {swept}, a write panicked: {panicked}: the check answers true only when the record of free pages was right, false when it repaired the pages a dropped write left taken"
            );
            let checked = in_use(&db);
            db.close().unwrap();
            let mut db = enabled()
                .create_with_backend(RecordingFile::from_image(file.image()))
                .unwrap();
            let reopened = in_use(&db);
            assert!(
                db.check_integrity().unwrap(),
                "sweep finished first: {swept}, a write panicked: {panicked}: the store the check repaired, closed and opened again, passes its check"
            );
            kept.push((checked, reopened));
        }
        assert!(
            kept[1].0 <= kept[0].0 && kept[1].1 <= kept[0].1,
            "sweep finished first: {swept}: (pages in use after the check, after a reopen) {:?} with a panicked write, {:?} without: the check leaves no page of the dropped write taken",
            kept[1],
            kept[0]
        );
    }
}

/// A check that repairs answers false once. After a write the program drops while a panic
/// unwinds, having grown the file, the first check repairs and answers false; the next one, with
/// nothing done in between, answers true, and so does a check after a close and an open. So in a
/// store whose sweep after a kill had finished, one whose sweep was part way, and one opened clean.
#[test]
fn a_check_after_a_panicked_write_that_grew_the_file_repairs_once() {
    const FILLER: TableDefinition<u64, &[u8]> = TableDefinition::new("filler");
    let image = killed_after_deletes(2_048);
    let mut answers = Vec::new();
    for state in ["sweep finished", "sweep part way", "opened clean"] {
        let file = match state {
            "opened clean" => RecordingFile::default(),
            _ => RecordingFile::from_image(image.clone()),
        };
        let mut db = enabled().create_with_backend(file.clone()).unwrap();
        match state {
            "sweep finished" => finish_sweep(&db),
            "sweep part way" => {
                while db.recovery_state().unwrap().0.is_some_and(|left| left > 64) {
                    db.recovery_step(64).unwrap();
                }
            }
            _ => commit_rows(&db, 1..=400, 1),
        }
        let before = db.recovery_state().unwrap();
        assert_eq!(
            before.0.is_some(),
            state == "sweep part way",
            "{state}: the sweep is still finding the free pages only part way"
        );
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let write = db.begin_write().unwrap();
            fill(&write, FILLER, 0..256, &[5; 3000]);
            panic!("the program's own code panics inside a write");
        }));
        assert!(caught.is_err(), "{state}: the write panicked");
        let grown = db.recovery_state().unwrap().1;
        assert!(
            grown > before.1,
            "{state}: the dropped write grew the file: {} bytes before, {grown} after",
            before.1
        );
        let first = db.check_integrity().unwrap();
        let second = db.check_integrity().unwrap();
        db.close().unwrap();
        let mut db = enabled()
            .create_with_backend(RecordingFile::from_image(file.image()))
            .unwrap();
        let reopened = db.check_integrity().unwrap();
        answers.push((state, first, second, reopened));
    }
    assert!(
        answers
            .iter()
            .all(|&(_, first, second, reopened)| (first, second, reopened) == (false, true, true)),
        "(state, first check, second check with nothing between, check after a close and an open): {answers:?}. The check that repairs answers false once, and the store it repaired passes every check after"
    );
}

/// A commit asked to record the free-page state, made while the sweep after a kill is still
/// finding the free pages, then a check and a close: the store opened again counts as taken no
/// page that is free. Its pages in use are no more than those of the same steps with the sweep
/// finished before the commit, and its check passes and frees nothing.
#[test]
fn a_recorded_free_page_state_taken_mid_sweep_loses_no_page_across_a_reopen() {
    const N: u64 = 2_048;
    let image = killed_after_deletes(N);
    let mut kept = Vec::new();
    // (sweep finished before the commit, a check before the close)
    for (swept, checked) in [(true, true), (false, true), (false, false)] {
        let file = RecordingFile::from_image(image.clone());
        let mut db = enabled().create_with_backend(file.clone()).unwrap();
        if swept {
            finish_sweep(&db);
        }
        let mut write = db.begin_write().unwrap();
        write.set_quick_repair(true);
        fill(&write, ROWS, N + 1..=N + 50, &[9; 100]);
        write.commit().unwrap();
        let answer = checked.then(|| db.check_integrity().unwrap());
        db.close().unwrap();
        let mut db = enabled()
            .create_with_backend(RecordingFile::from_image(file.image()))
            .unwrap();
        let reopened = in_use(&db);
        let again = db.check_integrity().unwrap();
        let rebuilt = in_use(&db);
        kept.push((swept, answer, reopened, again, rebuilt));
    }
    let twin = kept[0].2;
    assert!(
        kept.iter().all(|&(_, _, reopened, again, rebuilt)| again
            && reopened == rebuilt
            && reopened <= twin),
        "(sweep finished first, the check's answer before the close, pages in use after the reopen, its check's answer, pages in use after that check): {kept:?}. The reopened store counts as taken no free page, so its check passes and frees nothing, and it holds no more pages than with the sweep finished first"
    );
}

/// A check that repairs retires the newest commit's list of pages under the repair's own commit.
/// When the next write restores a persistent savepoint made before that commit and commits, the
/// list's pages come back: the store's check then passes, and it has no more pages in use than the
/// same steps without the repairing check.
#[test]
fn a_list_retired_by_a_repairing_check_is_freed_after_a_savepoint_restore() {
    let root = folder("repair-then-restore");
    let mut kept = Vec::new();
    for repaired in [false, true] {
        let path = root.join(format!("repaired-{repaired}"));
        let mut db = writing(&path);
        commit_rows(&db, 1..=400, 1);
        let write = db.begin_write().unwrap();
        let savepoint = write.persistent_savepoint().unwrap();
        write.commit().unwrap();
        commit_rows(&db, 1..=400, 2);
        if repaired {
            // Damage that leaves the roots as they are: the stored count of the trailing region's
            // pages, which the check recomputes from the file's length.
            let image = std::fs::read(&path).unwrap();
            let trailing = u32::from_le_bytes(image[28..32].try_into().unwrap());
            overwrite(&path, 28, &(trailing + 1).to_le_bytes());
            assert!(
                !db.check_integrity().unwrap(),
                "a check that finds damage repairs it and answers false"
            );
        }
        let mut write = db.begin_write().unwrap();
        let restored = write.get_persistent_savepoint(savepoint).unwrap();
        write.restore_savepoint(&restored).unwrap();
        write.commit().unwrap();
        assert!(
            rows_of(&db.begin_read().unwrap()) == rows_at(1..=400, 1),
            "repaired first: {repaired}: the restore brings back the rows of the savepoint"
        );
        let pages = in_use(&db);
        let passed = db.check_integrity().unwrap();
        let after = in_use(&db);
        assert!(
            passed,
            "repaired first: {repaired}: after the restore's commit no page is left taken that nothing holds, so the check passes: {pages} pages in use before it, {after} after"
        );
        kept.push(pages);
    }
    assert!(
        kept[1] <= kept[0],
        "pages in use after the restore's commit, with a repairing check before it {} and without {}: the list the repair retired is freed",
        kept[1],
        kept[0]
    );
}

#[test]
fn a_whole_writing_open_reads_only_the_last_commit_pages() {
    const FILLER: TableDefinition<u64, &[u8]> = TableDefinition::new("filler");
    let mut reads = Vec::new();
    for n in [4096, 40_960] {
        let root = folder(&format!("whole-recovery-{n}"));
        let path = root.join("original");
        let db = writing(&path);
        commit_rows(&db, 1..=n, 1);
        // Rows deleted before the kill: their pages are free on disk, and only the rebuild of the
        // free-page map after the kill can find them again.
        commit(&db, |write| common::remove(write, 1..=n - 1));
        commit_rows(&db, n..=n, 2);
        let stopped = root.join("stopped");
        std::fs::write(&stopped, std::fs::read(&path).unwrap()).unwrap();
        let file = PlainFile::open(&stopped, Vec::new());
        let counted = file.read_pages.clone();
        let recovered = enabled().create_with_backend(file).unwrap();
        reads.push(counted.load(Relaxed));
        let read = recovered.begin_read().unwrap();
        let table = read.open_table(ROWS).unwrap();
        assert_eq!(table.get(n).unwrap().unwrap().value(), value(n, 2));
        drop(table);
        drop(read);

        // The rebuild of the free-page map: bounded steps find the free pages, and it finishes.
        let allowance = 64usize;
        let (left, _, _) = recovered.recovery_state().unwrap();
        let left = left.expect("an open after a kill has a rebuild of the free-page map to do");
        // Before it is done, no page of a table not yet swept is handed out: a commit made now
        // leaves every row of the table untouched.
        commit(&recovered, |write| {
            fill(write, FILLER, 0..64, &[3; 3000]);
        });
        let read = recovered.begin_read().unwrap();
        assert_eq!(
            read.open_table(ROWS)
                .unwrap()
                .get(n)
                .unwrap()
                .unwrap()
                .value(),
            value(n, 2),
            "a commit made before the rebuild is done handed out no page of the table the sweep has not reached"
        );
        drop(read);
        let bound = left.div_ceil(allowance as u64) + 2;
        let mut steps = 0u64;
        while recovered.recovery_state().unwrap().0.is_some() {
            steps += 1;
            assert!(
                steps <= bound,
                "the rebuild had {left} pages to look at, {allowance} a step, and did not finish in {bound} steps"
            );
            recovered.recovery_step(allowance).unwrap();
        }
        // What the rebuilt map is for: the pages of the rows deleted before the kill are found and
        // reused, so writing a quarter of those rows again does not lengthen the file.
        let length = common::length(&stopped);
        commit_rows(&recovered, 1..=n / 4, 3);
        assert_eq!(
            common::length(&stopped),
            length,
            "rewriting the rows deleted before the kill took the free pages the rebuild found, not new file"
        );
    }
    let extra = reads[1].saturating_sub(reads[0]);
    assert!(
        extra <= 8,
        "an open after a kill reads the last commit's pages, not the file's: {reads:?}"
    );
}

// What a reader's check allocates is set by the commit, never by the file: the same small
// commit costs the same at the top of a file of 3,000 pages and of 60,000, and the check of a
// commit of 60,000 pages stays inside the room of one check, 65,536 entries of 8 bytes and a bit.
#[test]
fn a_readers_check_allocates_by_its_commit_never_by_the_file() {
    const FILLER: TableDefinition<u64, &[u8]> = TableDefinition::new("filler");
    let checked = |reader: &ReadOnlyDatabase| {
        counting_allocator::peak_above_start(|| drop(reader.begin_read().unwrap()))
    };
    let mut small = Vec::new();
    for pages in [3_000, 60_000] {
        let path = folder(&format!("check-room-{pages}")).join("data");
        let db = writing(&path);
        commit_rows(&db, 1..=1, 1);
        let (reader, _, _) = cached(
            &engine::engine_reader_settings,
            PlainFile::read_only(&path),
            0,
        );
        commit(&db, |write| fill(write, FILLER, 0..pages, &[7; 3000]));
        let whole = checked(&reader);
        // 536,576 is 131 pages: upstream 5.0.0's read cache keeps a larger queue entry per stripe, a fixed cost of under one page that does not grow with the commit or the file.
        assert!(
            pages < 60_000 || whole <= 536_576,
            "the check of a commit of 60,000 pages stays inside one check's room: it took {whole} bytes"
        );
        commit_rows(&db, 2..=2, 1);
        small.push(checked(&reader));
    }
    assert_eq!(
        small[0], small[1],
        "the check of one small commit costs the same at the top of a small file and a large one"
    );
}

// A flush of the freed-page list with fewer than a batch to store has nothing to write, so it
// opens no table: it asks the heap for nothing, and the commit after it writes what the same
// commit without the flush writes.
#[test]
fn a_flush_with_nothing_freed_leaves_the_freed_table_as_it_was() {
    let (mut sent, mut asked) = (Vec::new(), 0);
    for flush in [false, true] {
        let file = PlainFile::open(&folder(&format!("flush-{flush}")).join("data"), Vec::new());
        let bytes = file.sent.clone();
        let db = enabled().create_with_backend(file).unwrap();
        (1..=2).for_each(|version| commit_rows(&db, 1..=50, version));
        let before = bytes.load(Relaxed);
        let write = db.begin_write().unwrap();
        if flush {
            asked = counting_allocator::allocations_during(|| write.flush_freed_pages().unwrap());
        }
        write.commit().unwrap();
        sent.push(bytes.load(Relaxed) - before);
    }
    assert_eq!(
        sent[0], sent[1],
        "the commit after a flush that stored nothing writes no more bytes than the same commit without it"
    );
    assert_eq!(
        asked, 0,
        "a flush in a transaction that freed nothing opens no table, so it asks the heap for nothing"
    );
}

// A commit past the longest list, 65,536 entries, is written with no list and its pages
// synced before the header naming them: a cut at any sync opens on the commit before or on it
// with every row, and a reader at the floor's cache beside it checks it by its roots. A close's
// commit, which writes no list either, cut at its first sync opens on the commit before it.
#[test]
fn a_commit_past_the_longest_list_has_none_and_every_cut_opens_whole() {
    let count = |reader: &ReadOnlyDatabase| -> Result<usize, redb::Error> {
        let read = reader.begin_read()?;
        let table = read.open_table(ROWS)?;
        Ok(table.iter()?.try_fold(0, |n, entry| entry.map(|_| n + 1))?)
    };
    for close in [false, true] {
        let path = folder(&format!("past-the-list-{close}")).join("data");
        let file = PlainFile::open(&path, Vec::new());
        let cuts = file.watch.clone();
        let db = enabled().create_with_backend(file).unwrap();
        commit_rows(&db, 1..=3, 1);
        commit_rows(&db, 1..=3, 2);
        let before = db.begin_read().unwrap().commit_id();
        let (reader, _, pages) = cached(
            &engine::engine_reader_settings,
            PlainFile::read_only(&path),
            8 << 20,
        );
        std::fs::copy(&path, path.with_extension("safe")).unwrap();
        *cuts.cuts.lock().unwrap() = Some((path.clone(), Vec::new()));
        if close {
            drop(db);
        } else {
            commit(&db, |write| fill(write, ROWS, 10..70_010, &[7; 3000]));
        }
        let images = cuts.cuts.lock().unwrap().take().unwrap().1;
        assert!(!images.is_empty(), "a commit and a close sync");
        for (at, image) in images.iter().enumerate() {
            let opened = reading(image);
            let id = opened.begin_read().unwrap().commit_id();
            let opened_on = (id == before, count(&opened).ok());
            if at == 0 {
                assert_eq!(opened_on, (true, Some(3)), "cut before the pages are safe");
            } else if !close && at + 1 == images.len() {
                assert_eq!(
                    opened_on,
                    (true, Some(3)),
                    "the image cut after the last sync still carries the unsynced mark, so a reader beside the writer answers from the commit before"
                );
                // A writer's open proves the commit by what the file holds and clears the mark;
                // a reader opened after that open returns is given the new commit.
                let writer = writing(image);
                let after = reading(image);
                let id = after.begin_read().unwrap().commit_id();
                assert_eq!(
                    (id == before, count(&after).ok()),
                    (false, Some(70_003)),
                    "once a writer's open has proved the commit, a reader opened beside it is given the commit with every row"
                );
                drop((after, writer));
            }
            let either = [(true, Some(3)), (false, Some(3)), (false, Some(70_003))];
            assert!(
                either.contains(&opened_on),
                "a cut at sync {at} opens on the commit before or on the commit with every row: {opened_on:?}"
            );
            drop(opened);
            std::fs::remove_file(image).unwrap();
        }
        if !close {
            let mut header = [0; 320];
            File::open(&path)
                .unwrap()
                .read_exact_at(&mut header, 0)
                .unwrap();
            let slot = 64 + usize::from(header[9] & 1) * 128;
            assert_eq!(
                header[slot + 96..slot + 104],
                [255; 8],
                "a commit past the longest list is written with no list"
            );
            let at = pages.load(Relaxed);
            drop(reader.begin_read().unwrap());
            let checked = pages.load(Relaxed) - at;
            // 4: a reader beside a writer reads the header until two reads agree, at least two reads.
            assert!(
                checked <= 4,
                "a reader checks a commit with no list by its roots; its check read {checked} pages"
            );
            assert_eq!(
                count(&reader).unwrap(),
                70_003,
                "the reader reads every row"
            );
        }
    }
}

/// A close refused room saves no map and succeeds, or returns the drive's failure when its flush
/// fails; either way the drive gets its sync and its close, the recovery mark stays and the next
/// open is the bounded one and loses nothing.
#[test]
fn a_close_refused_for_room_keeps_the_recovery_mark_and_loses_nothing() {
    const FILLER: TableDefinition<u64, &[u8]> = TableDefinition::new("filler");
    for fail in [false, true] {
        let path = folder(&format!("close-refused-room-{fail}")).join("data");
        let file = PlainFile::open(&path, Vec::new());
        let (synced, closes) = (file.synced.clone(), file.closes.clone());
        let refuse = file.refuse_sync.clone();
        let db = enabled().create_with_backend(file).unwrap();
        commit_rows(&db, 1..=256, 1);
        // Held across the last commit, it keeps that commit's freed pages from coming back.
        let reading = db.begin_read().unwrap();
        commit_rows(&db, 1..=256, 2);
        db.set_file_size_limit(Some(0)); // the file stays at its length
        // Use the free pages up: each commit adds one wide row to another table, until room
        // is refused.
        for row in 0.. {
            let write = db.begin_write().unwrap();
            let mut table = write.open_table(FILLER).unwrap();
            if table.insert(row, [1u8; 3000].as_slice()).is_err() {
                drop(table);
                drop(write);
                break;
            }
            drop(table);
            if write.commit().is_err() {
                break;
            }
        }
        let before = synced.load(Relaxed);
        refuse.store(fail, Relaxed);
        let closed = db
            .close()
            .err()
            .map(|e| e.to_string().contains("sync refused"));
        drop(reading);
        let got = (closed, synced.load(Relaxed) > before, closes.load(Relaxed));
        let said = "room refused: success or the drive's failure; the sync and the close reach it";
        assert_eq!(got, (fail.then_some(true), true, 1), "{said}");
        let mark = std::fs::read(&path).unwrap()[9] & 2; // the god byte, after the magic number
        let db = enabled()
            .create_with_backend(PlainFile::open(&path, Vec::new()))
            .unwrap();
        let table = db.begin_read().unwrap().open_table(ROWS).unwrap();
        let last = table.get(256).unwrap().unwrap().value() == value(256, 2).as_slice();
        let kept = db.recovery_state().unwrap().0.is_some();
        let after = (mark, kept, table.len().unwrap(), last);
        let said = "mark kept, no map saved: the next open is the bounded one and loses no row";
        assert_eq!(after, (2, true, 256, true), "{said}");
    }
}

/// A file whose drive stops answering syncs after a number of them, so that a call that never
/// finishes returns an error instead of hanging the test.
#[derive(Debug)]
struct Bounded {
    file: PlainFile,
    syncs_left: std::sync::atomic::AtomicU64,
}

impl redb::StorageBackend for Bounded {
    fn len(&self) -> Result<u64, redb::BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), redb::BackendError> {
        self.file.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), redb::BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), redb::BackendError> {
        let left = self.syncs_left.load(Relaxed);
        if left == 0 {
            return Err(
                std::io::Error::other("more syncs than any finite compaction needs").into(),
            );
        }
        self.syncs_left.store(left - 1, Relaxed);
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), redb::BackendError> {
        self.file.write(offset, data)
    }
}

/// A program is promised that after a kill, with the rebuild of the free-page map still pending,
/// `Database::compact` returns: it finishes the rebuild before it drains, and keeps every row.
#[test]
fn compact_after_a_kill_with_the_rebuild_pending_returns() {
    const N: u64 = 12_288;
    let root = folder("compact-after-kill");
    let path = root.join("original");
    let db = writing(&path);
    commit_rows(&db, 1..=N, 1);
    commit(&db, |write| common::remove(write, 1..=N - 1));
    commit_rows(&db, N..=N, 2);
    let stopped = root.join("stopped");
    std::fs::write(&stopped, std::fs::read(&path).unwrap()).unwrap();
    let mut recovered = enabled()
        .create_with_backend(Bounded {
            file: PlainFile::open(&stopped, Vec::new()),
            syncs_left: 5_000.into(),
        })
        .unwrap();
    assert!(
        recovered.recovery_state().unwrap().0.is_some(),
        "an open after a kill has a rebuild of the free-page map to do"
    );
    recovered
        .compact(redb::CompactionMode::Balanced)
        .expect("compact returns after a kill, with the rebuild pending");
    assert!(
        recovered.recovery_state().unwrap().0.is_none(),
        "the rebuild is done when compact returns"
    );
    assert_eq!(
        rows_of(&recovered.begin_read().unwrap()),
        rows_at(N..=N, 2),
        "compact kept the rows"
    );
}

// What an open finds of the newest saved commit. A commit whose mark was clear had returned: when
// its pages or its header slot are damaged the open falls back to the commit before it and
// `opened_past_damaged_commit()` says so. A commit still marked had not returned (a kill or a
// power cut cut it short): the open falls back without saying so. A writer and a reader beside
// one open the same file the same way, and no open ever stands on a newer commit than the newest
// it can prove, nor on an unprovable one.

type State = (u64, Vec<(u64, Vec<u8>)>);
/// What one open of a file gives: the commit it stands on with every row (or why reading failed)
/// and what `opened_past_damaged_commit()` answers, or why the open failed.
type Open = Result<(Result<State, redb::Error>, bool), redb::DatabaseError>;

/// A killed file, the numbers of its two commits, and the ways to damage what proves the newest.
type Proved = (Vec<u8>, [u64; 2], Vec<fn(&mut [u8])>);

/// The open of this file by the engine's writer after a kill, and by a reader beside a writer.
fn opens(image: &[u8]) -> [Open; 2] {
    let file = RecordingFile::from_image(image.to_vec());
    let writer = engine_options().create_with_backend(file).map(|db| {
        let open = (newest(&db), db.opened_past_damaged_commit());
        std::mem::forget(db);
        open
    });
    let file = RecordingFile::from_image(image.to_vec());
    let reader = engine::engine_reader(file).map(|r| (newest(&r), r.opened_past_damaged_commit()));
    [writer, reader]
}

fn brief(open: &Open) -> String {
    format!(
        "{:?}",
        open.as_ref()
            .map(|(got, said)| (got.as_ref().map(|s| s.0), said))
    )
}

/// Both opens stand on commit `want.0` with every row of version `want.1` and answer `want.2`,
/// or (`None`) both refuse the open with `Corrupted`.
fn check(image: &[u8], want: Option<(u64, u64, bool)>, what: &str) {
    for (who, open) in ["writer", "reader"].into_iter().zip(opens(image)) {
        let said = format!("{who}, {what}: got {}", brief(&open));
        match (want, open) {
            (Some((id, version, said_damage)), Ok((got, answer))) => {
                let got = got.map(|(at, rows)| (at, rows == rows_at(1..=50, version)));
                assert!(
                    got.is_ok_and(|g| g == (id, true)),
                    "serves the commit before with every row: {said}"
                );
                assert_eq!(answer, said_damage, "answers the question: {said}");
            }
            (None, Err(redb::DatabaseError::Storage(redb::StorageError::Corrupted(_)))) => {}
            _ => panic!("wrong: {said}, wanted {want:?}"),
        }
    }
}

fn write_rows(db: &Database, version: u64, two_phase: bool) {
    let mut write = db.begin_write().unwrap();
    write.set_two_phase_commit(two_phase);
    {
        let mut table = write.open_table(ROWS).unwrap();
        for row in 1..=50 {
            table.insert(row, value(row, version).as_slice()).unwrap();
        }
    }
    write.commit().unwrap();
}

/// A file a kill left after two one-phase commits (versions 1 and 2) and a third, version 3: its
/// bytes and the numbers of the commit before and of the newest.
fn killed(two_phase_last: bool) -> (Vec<u8>, [u64; 2]) {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    write_rows(&db, 1, false);
    write_rows(&db, 2, false);
    let before = db.begin_read().unwrap().commit_id();
    write_rows(&db, 3, two_phase_last);
    let newest = db.begin_read().unwrap().commit_id();
    let image = file.image();
    std::mem::forget(db);
    (image, [before, newest])
}

fn slot(image: &[u8], primary: bool) -> usize {
    64 + 128 * usize::from((image[9] & 1 == 1) == primary)
}

fn field(image: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(image[at..at + 8].try_into().unwrap())
}

fn page_at(image: &[u8], number: u64) -> usize {
    assert_eq!(number >> 20, 0, "first-region order-zero fixture");
    let size = u32::from_le_bytes(image[12..16].try_into().unwrap()) as usize;
    let header = u32::from_le_bytes(image[16..20].try_into().unwrap()) as usize;
    (1 + header + number as usize) * size
}

/// One byte inside the list page the primary (or the other) slot names.
fn damage_list(image: &mut [u8], primary: bool) {
    let at = page_at(image, field(image, slot(image, primary) + 96));
    image[at + 20] ^= 0x10;
}

/// One byte inside the table root page the primary (or the other) slot names.
fn damage_root(image: &mut [u8], primary: bool) {
    let at = page_at(image, field(image, slot(image, primary) + 8));
    image[at + 2] ^= 1;
}

/// One byte of the primary header slot itself.
fn damage_slot(image: &mut [u8]) {
    let at = slot(image, true) + 40;
    image[at] ^= 0x10;
}

/// One byte of a row the newest commit wrote.
fn damage_data(image: &mut [u8]) {
    let body = value(50, 3);
    let at = image.windows(body.len()).position(|w| w == body).unwrap();
    image[at] ^= 1;
}

/// A file a kill left whose newest commit is proved by its list of pages, and one whose newest is
/// proved by its roots alone (a two-phase commit with the bit cleared, which names no list), each
/// with the numbers of its two commits and the ways to damage what proves the newest.
fn proofs() -> [Proved; 2] {
    let (list, ids) = killed(false);
    let (mut roots, root_ids) = killed(true);
    roots[9] &= !4;
    let by_list = vec![
        (|i: &mut [u8]| damage_list(i, true)) as fn(&mut [u8]),
        damage_data,
    ];
    let by_roots = vec![(|i: &mut [u8]| damage_root(i, true)) as fn(&mut [u8])];
    [(list, ids, by_list), (roots, root_ids, by_roots)]
}

/// A commit that had returned and was then damaged on disk, in its list, its data or its roots:
/// the open drops it, stands on the commit before with every row, and says so.
#[test]
fn a_damaged_synced_commit_opens_on_the_one_before_and_says_so() {
    for (image, ids, damages) in proofs() {
        for (n, damage) in damages.iter().enumerate() {
            let mut hurt = image.clone();
            damage(&mut hurt);
            check(
                &hurt,
                Some((ids[0], 2, true)),
                &format!("damage {n}, mark clear"),
            );
        }
    }
}

/// A commit proved by its roots that had not returned (its mark still set) and is damaged: the open
/// drops it and does not say damage, because a cut-short commit is no damage.
#[test]
fn a_torn_commit_opens_on_the_one_before_without_saying_so() {
    // The rows of a list or data byte damaged under a set mark are pinned by the torn-commit test
    // above; this test pins the answer, and a commit proved by its roots.
    let (image, ids, damages) = proofs().into_iter().nth(1).unwrap();
    for (n, damage) in damages.iter().enumerate() {
        let mut torn = image.clone();
        damage(&mut torn);
        torn[9] |= 8;
        check(
            &torn,
            Some((ids[0], 2, false)),
            &format!("damage {n}, mark set"),
        );
    }
}

/// A damaged header slot of the newest one-phase commit is the same: reported when its mark is
/// clear, silent when it is set.
#[test]
fn a_damaged_header_slot_opens_on_the_one_before_and_says_so() {
    for (image, ids, _) in proofs() {
        let mut hurt = image.clone();
        damage_slot(&mut hurt);
        check(&hurt, Some((ids[0], 2, true)), "slot damaged, mark clear");
        hurt[9] |= 8;
        check(&hurt, Some((ids[0], 2, false)), "slot damaged, mark set");
    }
}

/// Upstream does not trust the slot before a two-phase commit, and a peer may be reading it: a
/// primary slot of a two-phase commit that fails is refused, never fallen back past, for a store
/// closed cleanly and one a kill left, marked or not.
#[test]
fn a_damaged_two_phase_slot_refuses_the_open() {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    write_rows(&db, 1, false);
    write_rows(&db, 2, false);
    db.close().unwrap();
    let mut closed = file.image();
    assert_ne!(closed[9] & 4, 0, "a close commits two-phase");
    damage_slot(&mut closed);
    check(&closed, None, "closed store, slot damaged");
    let (mut two, _) = killed(true);
    damage_slot(&mut two);
    check(&two, None, "two-phase kill, slot damaged, mark clear");
    two[9] |= 8;
    check(&two, None, "two-phase kill, slot damaged, mark set");
}

/// A two-phase commit is not read at open: its damaged root page is no reason to drop it; the
/// damage is `Corrupted` when the rows are read.
#[test]
fn a_two_phase_commit_is_not_read_at_open() {
    let (mut two, _) = killed(true);
    damage_root(&mut two, true);
    for (who, open) in ["writer", "reader"].into_iter().zip(opens(&two)) {
        let said = format!("{who}: got {}", brief(&open));
        let (got, answer) =
            open.unwrap_or_else(|_| panic!("the open does not read a two-phase commit: {said}"));
        assert!(!answer, "nothing was dropped: {said}");
        assert!(
            matches!(got, Err(redb::Error::Corrupted(_))),
            "the damage is met when read: {said}"
        );
    }
}

/// The god byte still names the commit before while the newer slot holds a commit that never
/// returned: the open promotes it marked, finds it damaged and goes back to the commit before
/// without saying so.
#[test]
fn a_promoted_commit_is_dropped_without_saying_so() {
    let (mut promoted, ids) = killed(true);
    promoted[9] ^= 1;
    promoted[9] &= !4;
    damage_root(&mut promoted, false);
    check(
        &promoted,
        Some((ids[0], 2, false)),
        "promoted commit damaged",
    );
}

/// A damaged newest commit over a damaged commit before it leaves nothing whole: damage, not a
/// commit to stand on.
#[test]
fn a_damaged_commit_over_a_damaged_one_before_is_damage() {
    let (mut hurt, _) = killed(false);
    damage_list(&mut hurt, true);
    damage_list(&mut hurt, false);
    check(&hurt, None, "both commits damaged");
}

/// A reader beside a writer takes a commit still marked only by the commit before it; when that
/// one is damaged the reader is returned the damage, never the newest rows. The writer proves the
/// newest itself and serves it.
#[test]
fn a_reader_never_steps_forward_to_a_commit_not_yet_synced() {
    let (mut hurt, ids) = killed(false);
    hurt[9] |= 8;
    damage_list(&mut hurt, false);
    let [writer, reader] = opens(&hurt);
    let (got, said) = writer.expect("a writer that proves the newest commit opens");
    assert!(
        !said && got.is_ok_and(|(id, rows)| id == ids[1] && rows == rows_at(1..=50, 3)),
        "the writer stands on the newest commit it proved, with nothing dropped"
    );
    let refused = match reader {
        Err(redb::DatabaseError::Storage(redb::StorageError::Corrupted(_))) => true,
        Ok((got, _)) => matches!(got, Err(redb::Error::Corrupted(_))),
        Err(_) => false,
    };
    assert!(
        refused,
        "the reader beside a writer is returned the damage of the commit before, not the newest rows"
    );
}

/// An open that dropped a damaged commit says so once: the file it leaves, opened again, stands
/// on the commit before and says nothing.
#[test]
fn a_later_open_does_not_repeat_the_report() {
    for (image, ids, damages) in proofs() {
        let mut hurt = image.clone();
        damages[0](&mut hurt);
        let file = RecordingFile::from_image(hurt);
        let db = engine_options().create_with_backend(file.clone()).unwrap();
        assert!(db.opened_past_damaged_commit(), "the first open says so");
        std::mem::forget(db);
        check(
            &file.image(),
            Some((ids[0], 2, false)),
            "second open after a kill",
        );
    }
}

/// Both opens succeed, say no damage, and serve every row of one of the two states.
fn whole(cut: &[u8], ok: &[Vec<(u64, Vec<u8>)>; 2], what: &str) {
    for (who, open) in ["writer", "reader"].into_iter().zip(opens(cut)) {
        let good = matches!(&open, Ok((Ok((_, rows)), false)) if ok.contains(rows));
        assert!(
            good,
            "{who} on a cut ({what}) opens on the commit before or the commit with every row, reporting no damage: {}",
            brief(&open)
        );
    }
}

/// Every header write of a commit torn at every byte (the first k bytes new, or the last k), over
/// a file where every earlier write landed, where only what the last sync made safe
/// and the earlier header writes landed, and where only the last sync's did. A torn header write
/// is a cut, not damage: no open reports damage, fails, or stands on a commit older than the last
/// one that returned. The writer opens twice, the second time on what the first left.
#[test]
fn a_torn_header_write_never_reports_or_refuses() {
    let mut seen = HashSet::new();
    for two_phase in [false, true] {
        let file = RecordingFile::default();
        let db = engine_options().create_with_backend(file.clone()).unwrap();
        write_rows(&db, 0, false);
        for v in 1..=6u64 {
            write_rows(&db, 2 * v, false);
            let before = file.image();
            let mark = file.mark();
            write_rows(&db, 2 * v + 1, two_phase);
            let events = file.events_since(mark);
            let ok = [rows_at(1..=50, 2 * v), rows_at(1..=50, 2 * v + 1)];
            let headers: Vec<usize> = (0..events.len())
                .filter(|&i| is_header(&events[i]) && matches!(events[i], Event::Write { .. }))
                .collect();
            assert!(
                headers.iter().any(|&h| matches!(&events[h], Event::Write { data, .. } if data[9] & 1 != before[9] & 1)),
                "one of the commit's header writes makes it the primary, and that write is torn here"
            );
            for &h in &headers {
                let Event::Write { data: new, .. } = &events[h] else {
                    unreachable!()
                };
                let from = events[..h]
                    .iter()
                    .rposition(|e| *e == Event::Sync)
                    .map_or(0, |s| s + 1);
                let (mut every, mut safe) = (before.clone(), before.clone());
                events[..h].iter().for_each(|e| apply(&mut every, e));
                events[..from].iter().for_each(|e| apply(&mut safe, e));
                let mut headers_since = safe.clone();
                for e in events[from..h]
                    .iter()
                    .filter(|e| is_header(e) || matches!(e, Event::SetLen(_)))
                {
                    apply(&mut headers_since, e);
                }
                for base in [every, headers_since, safe] {
                    for k in 0..=new.len() {
                        let mut first = base.clone();
                        first[..k].copy_from_slice(&new[..k]);
                        let mut last = base.clone();
                        last[new.len() - k..new.len()].copy_from_slice(&new[new.len() - k..]);
                        for cut in [first, last] {
                            if !seen.insert(cut.clone()) {
                                continue;
                            }
                            whole(
                                &cut,
                                &ok,
                                &format!("version {v}, two-phase {two_phase}, {k} bytes"),
                            );
                            let file = RecordingFile::from_image(cut.clone());
                            let db = engine_options().create_with_backend(file.clone()).unwrap();
                            std::mem::forget(db);
                            whole(&file.image(), &ok, "a second open of what the first left");
                        }
                    }
                }
            }
        }
    }
}

/// A program is promised that a power cut at any point of a commit, a close or a compaction (the
/// disk keeps what the last sync made safe, the header writes since, and any prefix of the page
/// writes since, or every prefix of the writes) leaves a file that opens, for the writer and for a
/// reader beside one, on the state before or after, with every row and no report of damage.
#[test]
fn a_two_phase_commit_after_a_one_phase_one_survives_a_power_cut() {
    type Run = Box<dyn FnOnce(Database)>;
    let runs: [(&str, Run); 3] = [
        (
            "a two-phase commit",
            Box::new(|db| {
                write_rows(&db, 3, true);
                std::mem::forget(db);
            }),
        ),
        ("a close", Box::new(drop)),
        (
            "a compaction",
            Box::new(|mut db| {
                db.compact(redb::CompactionMode::Balanced).unwrap();
                std::mem::forget(db);
            }),
        ),
    ];
    for (name, run) in runs {
        let file = RecordingFile::default();
        let db = engine_options().create_with_backend(file.clone()).unwrap();
        commit_rows(&db, 1..=400, 1);
        commit(&db, |write| common::remove(write, 1..=350));
        write_rows(&db, 2, false);
        let before = newest(&db).unwrap().1;
        let mark = file.mark();
        run(db);
        let after =
            newest(&engine::engine_reader(RecordingFile::from_image(file.image())).unwrap())
                .unwrap()
                .1;
        let ok = [before, after];
        let events = file.events_since(0);
        let mut seen = HashSet::new();
        for n in mark..=events.len() {
            let safe = file.replay(n, false);
            let from = events[..n]
                .iter()
                .rposition(|e| *e == Event::Sync)
                .map_or(0, |s| s + 1);
            let mut with_headers = safe;
            for e in events[from..n]
                .iter()
                .filter(|e| is_header(e) || matches!(e, Event::SetLen(_)))
            {
                apply(&mut with_headers, e);
            }
            let mut cuts = vec![file.replay(n, true), with_headers.clone()];
            let mut cut = with_headers;
            for e in events[from..n]
                .iter()
                .filter(|e| matches!(e, Event::Write { .. }) && !is_header(e))
            {
                apply(&mut cut, e);
                cuts.push(cut.clone());
            }
            for cut in cuts.into_iter().filter(|c| seen.insert(c.clone())) {
                whole(&cut, &ok, &format!("{name}, after {n} writes"));
            }
        }
    }
}

/// One store's recorded file, and each operation on it with the commits around it.
struct Recorder {
    file: RecordingFile,
    old: power_cut::Commit,
    ops: Vec<power_cut::Operation>,
}

impl Recorder {
    fn new(file: &RecordingFile, db: &Database) -> Recorder {
        let now = power_cut::commit_of(db);
        Recorder {
            file: file.clone(),
            old: now,
            ops: Vec::new(),
        }
    }

    /// Takes the commit `db` serves now as the newest, without recording how it was made.
    fn settle(&mut self, db: &Database) {
        self.old = power_cut::commit_of(db);
    }

    fn record(&mut self, name: &'static str, start: usize, new: power_cut::Commit) {
        self.ops.push(power_cut::Operation {
            name,
            base: self.file.replay(0, true),
            events: self.file.events_since(0),
            start,
            old: std::mem::replace(&mut self.old, new.clone()),
            new,
        });
    }

    fn commit(&mut self, db: &Database, name: &'static str, change: impl FnOnce(&Database)) {
        let start = self.file.mark();
        change(db);
        self.record(name, start, power_cut::commit_of(db));
    }

    fn last(&self) -> &power_cut::Operation {
        self.ops.last().unwrap()
    }
}

/// Commits these rows and leaves their sync to the next commit.
fn commit_rows_in_group(db: &Database, rows: std::ops::RangeInclusive<u64>, version: u64) {
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for row in rows {
            table.insert(row, value(row, version).as_slice()).unwrap();
        }
    }
    assert_eq!(write.commit_in_group().unwrap(), SyncedBy::NextCommit);
}

/// The commits that end a group: one that four before it left their sync to, which grows the file,
/// and one with nothing of its own to write.
fn cut_groups() -> Vec<power_cut::Operation> {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=300, 1);
    let mut store = Recorder::new(&file, &db);
    commit_rows(&db, 1..=50, 2);
    store.settle(&db);
    store.commit(
        &db,
        "a commit that four before it left their sync to",
        |db| {
            for version in 21..=24 {
                commit_rows_in_group(db, 1..=60 * (version - 20), version);
            }
            commit_rows(db, 30..=1500, 25)
        },
    );
    assert!(store.last().grows(), "this commit grows the file");
    store.commit(
        &db,
        "a commit of nothing that four before it left their sync to",
        |db| {
            for version in 31..=34 {
                commit_rows_in_group(db, version..=version + 40, version);
            }
            commit(db, |_| ());
        },
    );
    std::mem::forget(db);
    store.ops
}

/// A close that makes a group of two durable, on a store that has saved nothing else since a clean
/// open, so its header still says that the last commit was two-phase.
fn cut_close_of_a_group() -> power_cut::Operation {
    let (file, db) = opened_after_a_clean_close();
    let mut store = Recorder::new(&file, &db);
    let start = file.mark();
    let old = store.old.clone();
    close_with_a_group(db);
    let after = engine::engine_reader(RecordingFile::from_image(file.image())).unwrap();
    let after = power_cut::commit_of(&after);
    let new = power_cut::Commit {
        ids: *old.ids.end() + 1..=*after.ids.end(),
        rows: after.rows,
    };
    assert_ne!(old.rows, new.rows, "the close keeps the group");
    store.record("a close with a group that waits", start, new);
    store.ops.pop().unwrap()
}

fn opened_after_a_clean_close() -> (RecordingFile, Database) {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=200, 1);
    commit_rows(&db, 1..=200, 2);
    db.close().unwrap();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    (file, db)
}

fn close_with_a_group(db: Database) {
    for group in 0..2 {
        commit_rows_in_group(&db, 1 + 20 * group..=20 + 20 * group, 3 + group);
    }
    db.close().unwrap();
}

/// The commits the power-cut model cuts, each recorded with every event of its file before it:
/// on one store, an ordinary one-row commit; a commit that grows the file and writes pages
/// earlier commits wrote; a commit while a reader beside holds a commit; a commit while a read in
/// the writer's own process holds one; a two-phase commit that grows the file; a one-phase commit
/// right after it; the close. Then an open of the closed file and the first commit after it, the
/// commits and the close that end a group, and a commit while the free-space rebuild after a kill is part way. All
/// on the engine's options.
fn cut_commits() -> Vec<power_cut::Operation> {
    let held: std::sync::Arc<std::sync::Mutex<Option<u64>>> = Default::default();
    let asked = held.clone();
    let mut builder = engine_options();
    builder.set_held_commits_callback(move || *asked.lock().unwrap());
    let file = RecordingFile::default();
    let db = builder.create_with_backend(file.clone()).unwrap();
    for version in 1..=5 {
        commit_rows(&db, 1..=50, version);
    }
    let mut store = Recorder::new(&file, &db);
    commit_rows(&db, 1..=50, 6);
    store.settle(&db);

    store.commit(&db, "an ordinary one-row commit", |db| {
        commit_rows(db, 1..=1, 7)
    });
    assert!(!store.last().grows(), "an ordinary commit finds room");
    store.commit(&db, "a growing commit that reuses freed pages", |db| {
        commit_rows(db, 1..=2050, 8)
    });
    assert!(
        store.last().grows() && store.last().rewrites_a_page(),
        "this commit grows the file and writes pages earlier commits wrote"
    );
    let reader = engine::engine_reader(file.beside()).unwrap();
    let read = reader.begin_read().unwrap();
    *held.lock().unwrap() = Some(read.commit_id());
    store.commit(&db, "a commit while a reader beside holds one", |db| {
        commit_rows(db, 1..=50, 9)
    });
    drop((read, reader));
    *held.lock().unwrap() = None;
    let read = db.begin_read().unwrap();
    store.commit(
        &db,
        "a commit while a read in the writer's process holds one",
        |db| commit_rows(db, 1..=50, 14),
    );
    drop(read);
    store.commit(&db, "a two-phase commit that grows the file", |db| {
        let mut write = db.begin_write().unwrap();
        write.set_two_phase_commit(true);
        {
            let mut table = write.open_table(ROWS).unwrap();
            for row in 1..=4100 {
                table.insert(row, value(row, 10).as_slice()).unwrap();
            }
        }
        write.commit().unwrap();
    });
    assert!(store.last().grows(), "this two-phase commit grows the file");
    store.commit(&db, "a one-phase commit after a two-phase one", |db| {
        commit_rows(db, 1..=6000, 11)
    });
    assert!(store.last().grows(), "this one-phase commit grows the file");

    let start = file.mark();
    db.close().unwrap();
    let closed = file.image();
    let after = power_cut::served(
        &engine::engine_reader(RecordingFile::from_image(closed.clone())).unwrap(),
    )
    .unwrap();
    assert_eq!(after.all, store.old.rows, "a close changes no row");
    let new = power_cut::Commit {
        ids: *store.old.ids.start()..=after.id,
        rows: after.all,
    };
    store.record("the close", start, new.clone());
    let mut ops = store.ops;

    let file = RecordingFile::from_image(closed);
    let mut store = Recorder {
        file: file.clone(),
        old: new,
        ops: Vec::new(),
    };
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=50, 12);
    store.record(
        "an open and the first commit after it",
        0,
        power_cut::commit_of(&db),
    );
    drop(db);
    ops.append(&mut store.ops);

    ops.append(&mut cut_groups());
    ops.push(cut_close_of_a_group());

    // A kill after rows were deleted leaves the rebuild of the free space to the next open.
    let file = RecordingFile::default();
    let db = enabled().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=2000, 1);
    commit(&db, |write| common::remove(write, 1..=1999));
    commit_rows(&db, 2000..=2000, 2);
    let old = power_cut::commit_of(&db);
    let killed = file.image();
    std::mem::forget(db);
    let file = RecordingFile::from_image(killed);
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    db.recovery_step(16).unwrap();
    assert!(
        db.recovery_state().unwrap().0.is_some(),
        "the free-space rebuild after the kill is part way"
    );
    let mut store = Recorder {
        file: file.clone(),
        old,
        ops: Vec::new(),
    };
    store.commit(
        &db,
        "a commit while the free-space rebuild is part way",
        |db| commit_rows(db, 1..=50, 13),
    );
    std::mem::forget(db);
    ops.append(&mut store.ops);
    ops
}

/// A commit of more than 65,536 pages, which keeps no list of them: 66,000 rows of 3,000 bytes,
/// one to a page.
fn cut_large_commit() -> power_cut::Operation {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=3, 1);
    let mut store = Recorder::new(&file, &db);
    commit_rows(&db, 1..=3, 2);
    store.settle(&db);
    store.commit(&db, "a commit too large for a list of its pages", |db| {
        commit(db, |write| fill(write, ROWS, 10..66_010, &[7; 3000]))
    });
    let image = file.image();
    let slot = 64 + usize::from(image[9] & 1) * 128;
    assert_eq!(
        image[slot + 96..slot + 104],
        [255; 8],
        "a commit past the longest list is written with no list"
    );
    drop(db);
    store.ops.pop().unwrap()
}

/// The writer's open of a cut: it stands on a commit it may, with every row of it; it commits,
/// closes, opens again and passes its check, and serves that commit's rows with rows 1 to 3
/// rewritten.
fn writer_cut(image: Vec<u8>, may: &[power_cut::Commit]) -> power_cut::Opened {
    use power_cut::Verdict::{Refused, Right, Wrong};
    let file = power_cut::CutFile::new(image);
    let verdict = power_cut::judged(|| {
        let db = match engine_options().create_with_backend(file.clone()) {
            Ok(db) => db,
            Err(error) => return Refused(format!("the writer's open refused: {error}")),
        };
        let at = match power_cut::served(&db) {
            Ok(at) => at,
            Err(error) => return Wrong(format!("the writer opened but its read failed: {error}")),
        };
        if let Some(wrong) = power_cut::stands_on(may, at.id, at.all) {
            return Wrong(format!("the writer {wrong}"));
        }
        let written = (|| -> Result<(), redb::Error> {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(ROWS)?;
                for row in 1..=3 {
                    table.insert(row, value(row, 99).as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })();
        if let Err(error) = written {
            return Wrong(format!(
                "the writer's commit after the open failed: {error}"
            ));
        }
        let mut db = db;
        match db.check_integrity() {
            Ok(true) => {}
            other => {
                return Wrong(format!(
                    "the check after the writer's commit answered {other:?}"
                ));
            }
        }
        if let Err(error) = db.close() {
            return Wrong(format!("the writer's close failed: {error}"));
        }
        let plain = Builder::new()
            .open_read_only_with_backend(file.clone())
            .map_err(redb::Error::from)
            .and_then(|db| power_cut::served(&db));
        match plain {
            Ok(now) if now.rest == at.rest && now.first == rows_at(1..=3, 99) => {}
            Ok(_) => return Wrong("a plain read-only open after the clean close is not served the writer's last commit".into()),
            Err(error) => return Wrong(format!("a plain read-only open after the clean close failed: {error}")),
        }
        let mut db = match engine_options().create_with_backend(file.clone()) {
            Ok(db) => db,
            Err(error) => return Wrong(format!("the open after a clean close failed: {error}")),
        };
        match db.check_integrity() {
            Ok(true) => {}
            other => return Wrong(format!("the check after the reopen answered {other:?}")),
        }
        match power_cut::served(&db) {
            Ok(now) if now.rest == at.rest && now.first == rows_at(1..=3, 99) => Right,
            Ok(_) => Wrong("after a commit, a close and an open the rows are not the commit's with rows 1 to 3 rewritten".into()),
            Err(error) => Wrong(format!("the read after the reopen failed: {error}")),
        }
    });
    (verdict, file.reads())
}

/// A reader opening a cut alone, before any writer has, as the engine opens a read session that
/// holds the store with no writer: it stands on a commit it may, with every row of it.
fn reader_cut(verify: bool) -> impl Fn(Vec<u8>, &[power_cut::Commit]) -> power_cut::Opened + Sync {
    use power_cut::Verdict::{Refused, Right, Wrong};
    move |image, may| {
        let file = power_cut::CutFile::new(image);
        let verdict = power_cut::judged(|| {
            let mut builder = Builder::new();
            builder.set_incremental_recovery(true);
            builder.set_verify_on_read(verify);
            let reader = match builder.open_alone_with_backend(file.clone()) {
                Ok(reader) => reader,
                Err(error) => return Refused(format!("the reader's open refused: {error}")),
            };
            match power_cut::served(&reader) {
                Err(error) => Refused(format!("the reader opened but refused the read: {error}")),
                Ok(at) => match power_cut::stands_on(may, at.id, at.all) {
                    Some(wrong) => Wrong(format!("the reader {wrong}")),
                    None => Right,
                },
            }
        });
        (verdict, file.reads())
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// The commits a store's safety rests on: an ordinary commit, where a reader alone could go back
/// a commit; each commit that grows the file, where its end can fall inside a page; the commits
/// that others left their sync to, which save all of them or none; and the close, which shrinks the
/// file and leaves it clean.
const RESTS_ON: [&str; 8] = [
    "an ordinary one-row commit",
    "a growing commit that reuses freed pages",
    "a two-phase commit that grows the file",
    "a one-phase commit after a two-phase one",
    "a commit that four before it left their sync to",
    "a commit of nothing that four before it left their sync to",
    "a close with a group that waits",
    "the close",
];

/// Every cut of `set` of these commits opened by `open`; a line per commit, and how many cuts
/// failed. The core set cuts only the commits the store's safety rests on.
fn cut_all(who: power_cut::Who, open: &power_cut::Open, set: power_cut::CutSet) -> (String, usize) {
    let (mut report, mut failed) = (String::new(), 0);
    let every = set == power_cut::CutSet::Every;
    let ops = cut_commits()
        .into_iter()
        .filter(|op| every || RESTS_ON.contains(&op.name))
        .map(|op| (op, threads()));
    // Each cut of the large commit holds the whole file, so fewer of its cuts run at once.
    let large = every.then(|| (cut_large_commit(), threads().min(8)));
    for (op, threads) in ops.chain(large) {
        let started = std::time::Instant::now();
        let tally = power_cut::run(std::slice::from_ref(&op), who, open, threads, set).remove(0);
        assert_eq!(
            tally.cuts,
            power_cut::model_size(&op, set),
            "{}: every cut the model holds is judged, by an open or by an open that read none of the bytes it differs in",
            op.name
        );
        assert!(
            tally.cuts > op.own().len(),
            "{}: the model cuts after every event of the commit",
            op.name
        );
        failed += tally.refused + tally.wrong;
        let mut line = format!(
            "{}: {} events, {} cuts, {} opened; {} right, {} refused, {} wrong, {} of those at a length inside a page\n",
            op.name,
            op.own().len(),
            tally.cuts,
            tally.opened,
            tally.right,
            tally.refused,
            tally.wrong,
            tally.inside_a_page
        );
        for failure in tally.failures.iter().chain(&tally.failures_inside_a_page) {
            line += &format!("    {failure}\n");
        }
        eprintln!("{line}    ({:?})", started.elapsed());
        report += &line;
    }
    (report, failed)
}

/// A power cut at any moment of any commit (after any write, length change or sync, with the
/// writes since the last sync kept, lost, torn and reordered as the model in `power_cut` says,
/// and the file's length anywhere a length change could leave it) leaves a file that the writer
/// opens on the commit before or the new one, with every row of it, and never on one older than a
/// commit whose sync had returned. After the open the writer commits, closes and opens again, and
/// the check answers true. The core set judges the cuts the store's safety rests on.
#[test]
fn a_power_cut_after_any_write_or_sync_of_a_growing_commit_opens_on_a_whole_commit() {
    writer_cuts(power_cut::CutSet::Core);
}

/// The same promise at every cut the model holds, of every commit.
#[test]
#[ignore = "exhaustive power-cut model; run with --ignored"]
fn a_power_cut_at_every_cut_of_the_model_opens_the_writer_on_a_whole_commit() {
    writer_cuts(power_cut::CutSet::Every);
}

fn writer_cuts(set: power_cut::CutSet) {
    let (report, failed) = cut_all(power_cut::Who::Writer, &writer_cut, set);
    assert!(
        failed == 0,
        "a writer opening a file a power cut left stands on a whole commit it may, every row of it, and then commits, closes, reopens and passes its check:\n{report}"
    );
}

/// A reader opened beside the writer's folder after a power cut, before any writer has opened the
/// file, is served a whole commit (the newest durable one or the one before it, with every row of
/// it) and is never refused, whether or not it checks each page as it reads it. The core set judges
/// the cuts the store's safety rests on.
#[test]
fn a_reader_opened_after_a_power_cut_before_any_writer_is_served_a_whole_commit() {
    reader_cuts(power_cut::CutSet::Core);
}

/// The same promise at every cut the model holds, of every commit.
#[test]
#[ignore = "exhaustive power-cut model; run with --ignored"]
fn a_reader_opened_alone_at_every_cut_of_the_model_is_served_a_whole_commit() {
    reader_cuts(power_cut::CutSet::Every);
}

fn reader_cuts(set: power_cut::CutSet) {
    let mut said = String::new();
    let mut failed = 0;
    for verify in [true, false] {
        let open = reader_cut(verify);
        let (report, count) = cut_all(power_cut::Who::Reader, &open, set);
        failed += count;
        said += &format!("checking each page read {verify}:\n{report}");
    }
    assert!(
        failed == 0,
        "a reader opening a file a power cut left, before any writer, is served a whole commit with every row, never refused:\n{said}"
    );
}

/// What a kill or a first power cut can leave of the events from `start` on: the file after each of
/// them, and each header write with only its first or only its last bytes.
fn first_cuts(file: &RecordingFile, start: usize) -> Vec<Vec<u8>> {
    let mut images = Vec::new();
    for (at, event) in file.events_since(start).iter().enumerate() {
        let before = file.replay(start + at, true);
        if let Event::Write { offset: 0, data } = event {
            for part in [0..64, 64..data.len()] {
                let mut image = before.clone();
                image[part.clone()].copy_from_slice(&data[part]);
                images.push(image);
            }
        }
        images.push(before);
    }
    images.push(file.image());
    images.dedup();
    images
}

/// The open of a file that a cut left, and the first commit after it.
fn first_commit_after(image: Vec<u8>) -> power_cut::Operation {
    let file = RecordingFile::from_image(image);
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    let mut store = Recorder {
        file: file.clone(),
        old: power_cut::commit_of(&db),
        ops: Vec::new(),
    };
    commit_rows(&db, 1..=1, 40);
    store.record("an open after a cut", 0, power_cut::commit_of(&db));
    std::mem::forget(db);
    store.ops.pop().unwrap()
}

/// The cuts of the first commit after each open that follows a cut of `change`, which is made on a
/// store opened after a clean close.
fn cuts_after_a_cut_of(change: impl FnOnce(Database)) {
    let (file, db) = opened_after_a_clean_close();
    let start = file.mark();
    change(db);
    let ops: Vec<_> = first_cuts(&file, start)
        .into_iter()
        .map(first_commit_after)
        .collect();
    let core = power_cut::CutSet::Core;
    let tallies = power_cut::run(&ops, power_cut::Who::Writer, &writer_cut, threads(), core);
    let wrong: Vec<_> = tallies
        .iter()
        .flat_map(|tally| tally.failures.iter().chain(&tally.failures_inside_a_page))
        .collect();
    assert!(
        wrong.is_empty(),
        "an open after a kill or a power cut may leave a commit behind and use its pages again; after another cut the store opens on the commit that open stood on or on the new one, never on the one left behind:\n{wrong:#?}"
    );
}

#[test]
fn a_kill_of_a_close_with_a_group_and_then_a_power_cut_open_on_a_whole_commit() {
    cuts_after_a_cut_of(close_with_a_group);
}

#[test]
fn a_cut_of_a_commit_that_ends_a_group_and_then_a_power_cut_open_on_a_whole_commit() {
    cuts_after_a_cut_of(|db| {
        commit_rows_in_group(&db, 1..=100, 3);
        commit_rows(&db, 50..=150, 4);
        std::mem::forget(db);
    });
}

/// It writes no list, so an open that left it behind would prove it by its roots alone.
#[test]
fn a_cut_of_a_commit_with_a_persistent_savepoint_and_then_a_power_cut_open_on_a_whole_commit() {
    cuts_after_a_cut_of(|db| {
        commit_rows_in_group(&db, 1..=100, 3);
        let write = db.begin_write().unwrap();
        write.persistent_savepoint().unwrap();
        fill(&write, ROWS, 50..=150, &[4; 200]);
        write.commit().unwrap();
        std::mem::forget(db);
    });
}

#[test]
fn a_cut_of_a_two_phase_commit_and_then_a_power_cut_open_on_a_whole_commit() {
    cuts_after_a_cut_of(|db| {
        let mut write = db.begin_write().unwrap();
        write.set_two_phase_commit(true);
        fill(&write, ROWS, 1..=300, &[3; 200]);
        write.commit().unwrap();
        std::mem::forget(db);
    });
}

/// The same of a commit past the longest list, which a torn header write left behind. Its pages are
/// proved by its roots alone, so one that is used again below them would not be noticed.
#[test]
fn a_cut_of_a_commit_past_the_longest_list_and_then_a_power_cut_open_on_a_whole_commit() {
    let (file, db) = opened_after_a_clean_close();
    let start = file.mark();
    commit(&db, |write| fill(write, ROWS, 1..=66_000, &[7; 3000]));
    std::mem::forget(db);
    let events = file.events_since(start);
    let header = events.iter().position(is_header).unwrap();
    let Event::Write { data, .. } = &events[header] else {
        unreachable!()
    };
    let mut image = file.replay(start + header, true);
    image[64..data.len()].copy_from_slice(&data[64..]);
    drop((file, events));

    let op = first_commit_after(image);
    let mut disk = op.base.clone();
    for (at, event) in op.events.iter().enumerate() {
        if let Event::Write { offset: 0, data } = event {
            let mut torn = disk.clone();
            torn[..64].copy_from_slice(&data[..64]);
            let (verdict, _) = writer_cut(torn, &[op.old.clone(), op.new.clone()]);
            assert_eq!(verdict, power_cut::Verdict::Right, "event {at} torn");
        }
        apply(&mut disk, event);
    }
}

/// Every row a read serves; none when the table was never made.
fn rows_or_none(read: &impl ReadableDatabase) -> Result<Vec<(u64, Vec<u8>)>, redb::Error> {
    let read = read.begin_read()?;
    let table = match read.open_table(ROWS) {
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        table => table?,
    };
    table
        .iter()?
        .map(|entry| {
            let (key, value) = entry?;
            Ok((key.value(), value.value().to_vec()))
        })
        .collect()
}

/// A power cut can stop the header write of a commit after any of its bytes: inside the byte
/// that names the primary slot, inside either slot, or between them. On a store's first commits
/// (from the write that makes the file a database, which carries its whole identifying first
/// bytes; a file cut before that never was one) and on a later commit, with or without the writes
/// since the last sync, under held commits with and without the free-page record: the writer
/// opens on the commit before or the new one, commits (or not), and closes cleanly; then a plain
/// read-only open and a reader beside the writer's folder are each served the writer's last
/// commit, never refused.
#[test]
fn a_header_write_torn_after_any_byte_leaves_a_store_every_open_serves_after_a_clean_close() {
    let mut failures = std::collections::BTreeMap::<String, (usize, usize, usize)>::new();
    let mut cuts = 0;
    let options = [
        ("held commits", engine::engine_builder as fn() -> Builder),
        ("the engine's options", engine_options),
    ];
    for ((named, options), later) in options.into_iter().flat_map(|o| [(o, false), (o, true)]) {
        let file = RecordingFile::default();
        let db = options().create_with_backend(file.clone()).unwrap();
        if later {
            for version in 1..=6 {
                commit_rows(&db, 1..=50, version);
            }
        }
        let old = rows_or_none(&db).unwrap();
        let mark = if later {
            file.mark()
        } else {
            let first = file.image()[..9].to_vec();
            let made = file.events_since(0).iter().position(
                |e| matches!(e, Event::Write { offset: 0, data } if data.starts_with(&first)),
            );
            made.expect("the creation writes the file's identifying first bytes") + 1
        };
        commit_rows(&db, 1..=50, 7);
        let new = rows_at(1..=50, 7);
        let events = file.events_since(mark);
        drop(db);
        let which = if later {
            format!("{named}, a later commit")
        } else {
            format!("{named}, the first commits of a store")
        };
        let headers: Vec<usize> = (0..events.len())
            .filter(|at| is_header(&events[*at]))
            .collect();
        assert!(!headers.is_empty(), "{which} writes the header");
        for &h in &headers {
            let Event::Write { data, .. } = &events[h] else {
                unreachable!()
            };
            for kept in [true, false] {
                for k in 1..data.len() {
                    cuts += 2;
                    let mut image = file.replay(mark + h, kept);
                    let end = image.len().max(k);
                    image.resize(end, 0);
                    image[..k].copy_from_slice(&data[..k]);
                    for commits in [true, false] {
                        let Err(said) =
                            torn_header_opens(options, image.clone(), &old, &new, commits)
                        else {
                            continue;
                        };
                        let cut = format!(
                            "{which}, header write {} of {} (event {h}) torn, the writes since the last sync {}, the writer {}: {said}",
                            headers.iter().position(|x| *x == h).unwrap() + 1,
                            headers.len(),
                            if kept { "kept" } else { "lost" },
                            if commits { "commits" } else { "only opens" }
                        );
                        let (count, low, high) = failures.entry(cut).or_insert((0, k, k));
                        (*count, *low, *high) = (*count + 1, k.min(*low), k.max(*high));
                    }
                }
            }
        }
    }
    let failed: usize = failures.values().map(|(count, _, _)| count).sum();
    let listed: Vec<String> = failures
        .iter()
        .map(|(cut, (count, low, high))| {
            format!("{count} cuts, after {low} to {high} bytes: {cut}")
        })
        .collect();
    assert!(
        failures.is_empty(),
        "every open of a store whose header write was torn, then opened by the writer and closed cleanly, is served the writer's last commit; {failed} of {cuts} cuts were not: {listed:#?}"
    );
}

/// The writer's open, commit and clean close of `image`, then a plain read-only open and a reader
/// beside: what went wrong first, if anything.
fn torn_header_opens(
    options: fn() -> Builder,
    image: Vec<u8>,
    old: &[(u64, Vec<u8>)],
    new: &[(u64, Vec<u8>)],
    commits: bool,
) -> Result<(), String> {
    let file = power_cut::CutFile::new(image);
    let db = options()
        .create_with_backend(file.clone())
        .map_err(|e| format!("the writer's open refused: {e}"))?;
    let stood = rows_or_none(&db).map_err(|e| format!("the writer's read failed: {e}"))?;
    if stood != old && stood != new {
        return Err(format!(
            "the writer stood on {} rows that are neither the commit before nor the new one",
            stood.len()
        ));
    }
    let written = (|| -> Result<Vec<(u64, Vec<u8>)>, redb::Error> {
        if !commits {
            return Ok(stood);
        }
        let write = db.begin_write()?;
        {
            let mut table = write.open_table(ROWS)?;
            for row in 1..=3 {
                table.insert(row, value(row, 99).as_slice())?;
            }
        }
        write.commit()?;
        rows_or_none(&db)
    })();
    let last = written.map_err(|e| format!("the writer's commit after the open failed: {e}"))?;
    db.close()
        .map_err(|e| format!("the writer's close failed: {e}"))?;
    let plain = Builder::new()
        .open_read_only_with_backend(file.clone())
        .map_err(|e| format!("a plain read-only open refused: {e}"))?;
    if rows_or_none(&plain).map_err(|e| format!("a plain read-only open's read failed: {e}"))?
        != last
    {
        return Err("a plain read-only open is not served the writer's last commit".into());
    }
    drop(plain);
    let mut builder = Builder::new();
    builder.set_incremental_recovery(true);
    let beside = builder
        .open_beside_writer_with_backend(file)
        .map_err(|e| format!("a reader beside refused: {e}"))?;
    if rows_or_none(&beside).map_err(|e| format!("a reader beside's read failed: {e}"))? != last {
        return Err("a reader beside is not served the writer's last commit".into());
    }
    Ok(())
}

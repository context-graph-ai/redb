//! What a commit does to the file, in order: every page the header names is in the file before
//! the header is written, the commit takes one sync, and a reader opened beside the writer
//! never answers from a commit the writer has not yet synced. Every database here is opened with
//! a held-commits callback, as the engine opens its own, since that switches these rules on.
#![cfg(unix)]

use redb::{Database, ReadableDatabase};
use std::sync::{Arc, Mutex};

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
use common::{commit_rows, rows_at, rows_of};
use engine::{engine_builder, engine_options, engine_reader};
use recording::{Event, PAGE, RecordingFile, is_header};

/// What each reader asked while a sync was pending was given.
type Seen = Vec<(&'static str, beside::Given)>;

/// A writer over a recorded file that has taken `warm` commits of the same 50 rows, so that the
/// next commit finds free pages and does not have to grow the file.
fn warmed(warm: u64) -> (RecordingFile, Database) {
    let file = RecordingFile::default();
    let db = engine_builder().create_with_backend(file.clone()).unwrap();
    for version in 1..=warm {
        commit_rows(&db, 1..=50, version);
    }
    (file, db)
}

/// The events of one more commit of the same rows, after `warm` commits, and where they start.
fn one_more_commit(warm: u64) -> (RecordingFile, Vec<Event>, usize) {
    let (file, db) = warmed(warm);
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    let events = file.events_since(mark);
    (file, events, mark)
}

fn opens_with(file: RecordingFile) -> Vec<(u64, Vec<u8>)> {
    let mut db = engine_builder().create_with_backend(file).unwrap();
    assert!(
        db.check_integrity().unwrap(),
        "a file cut at any point of a commit passes its integrity check once opened"
    );
    rows_of(&db.begin_read().unwrap())
}

#[test]
fn every_page_of_a_commit_is_written_before_the_header_that_names_it() {
    for warm in [6, 7, 12] {
        let (_, events, _) = one_more_commit(warm);
        assert!(
            !events.iter().any(|e| matches!(e, Event::SetLen(_))),
            "after {warm} commits the next one needs no growth, or this test would prove less"
        );
        let first_header = events
            .iter()
            .position(is_header)
            .expect("a commit writes the header");
        for (at, event) in events.iter().enumerate() {
            let Some((from, to)) = event.span() else {
                continue;
            };
            assert!(
                !(from < PAGE && to > PAGE),
                "after {warm} commits: {event:?} carries header bytes and page bytes together, so the order between them cannot be told"
            );
            if from >= PAGE {
                assert!(
                    at < first_header,
                    "after {warm} commits: {event:?} (event {at}) comes after the header write (event {first_header}); a header must not name pages the file does not hold yet"
                );
            }
        }
    }
}

#[test]
fn a_file_cut_right_after_the_header_write_holds_the_whole_commit() {
    let warm = 6;
    let (file, events, mark) = one_more_commit(warm);
    let first_header = events
        .iter()
        .position(is_header)
        .expect("a commit writes the header");
    // The disk may have taken in every write before the sync, and nothing the sync would add.
    let cut = file.after_cut(mark + first_header + 1, true);
    assert!(
        opens_with(cut) == rows_at(1..=50, warm + 1),
        "every page the header names was already in the file, so the cut file opens on the commit with all its rows"
    );
}

#[test]
fn a_power_cut_at_any_point_of_a_commit_opens_on_the_commit_before_or_on_it() {
    let warm = 6;
    let (file, db) = warmed(warm);
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    let all = file.mark();
    let (old, new) = (rows_at(1..=50, warm), rows_at(1..=50, warm + 1));
    for events in mark..=all {
        for keep_unsynced in [false, true] {
            let rows = opens_with(file.after_cut(events, keep_unsynced));
            assert!(
                rows == old || rows == new,
                "a cut after {} of the commit's events (unsynced writes kept: {keep_unsynced}) must open on the commit before or on the commit, never on a mixture",
                events - mark
            );
        }
    }
}

#[test]
fn a_commit_that_needs_no_growth_takes_exactly_one_sync() {
    for warm in [6, 9] {
        let (_, events, _) = one_more_commit(warm);
        assert!(
            !events.iter().any(|e| matches!(e, Event::SetLen(_))),
            "after {warm} commits the next one needs no growth, or its extra sync would be upstream's"
        );
        let syncs = events.iter().filter(|e| **e == Event::Sync).count();
        assert_eq!(
            syncs, 1,
            "after {warm} commits: a commit takes one sync to disk, not one for the pages and one for the header"
        );
    }
}

#[test]
fn a_reader_beside_the_writer_never_answers_from_a_commit_that_is_not_synced() {
    let warm = 6;
    let (file, db) = warmed(warm);
    let outside = file.beside();
    let open = |disk: &RecordingFile| engine_reader(disk.clone()).map_err(redb::Error::from);
    let standing = Arc::new(open(&outside).unwrap());
    let before = db.begin_read().unwrap().commit_id();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (hook_seen, hook_standing, hook_outside) =
        (seen.clone(), standing.clone(), outside.clone());
    file.set_before_sync(move || {
        // The writer has written every page and the header, and has not synced yet.
        let fresh = open(&hook_outside).and_then(|reader| newest(&reader));
        let open_already = newest(&*hook_standing);
        let mut seen = hook_seen.lock().unwrap();
        seen.push(("a reader opened while the sync is pending", fresh));
        seen.push(("a reader opened before the commit began", open_already));
    });
    let mark = file.mark();
    commit_rows(&db, 1..=50, warm + 1);
    file.clear_before_sync();
    assert!(
        !file
            .events_since(mark)
            .iter()
            .any(|e| matches!(e, Event::SetLen(_))),
        "the commit needs no growth, so its one sync is the one the readers are watched at"
    );
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty(), "the commit synced, so readers were asked");
    for (who, given) in seen.iter() {
        let (id, rows) = given
            .as_ref()
            .unwrap_or_else(|error| panic!("{who} was refused: {error}"));
        assert!(
            (*id, rows) == (before, &rows_at(1..=50, warm)),
            "{who} must be given the last commit that is synced, not the one still waiting for its sync"
        );
    }
    let (id, rows) = newest(&*standing).unwrap();
    assert!(
        id > before && rows == rows_at(1..=50, warm + 1),
        "once the sync is done a reader is given the new commit"
    );
}

/// Whether these events make the file longer than `before`.
fn lengthens(events: &[Event], before: u64) -> bool {
    events
        .iter()
        .any(|e| matches!(e, Event::SetLen(len) if *len > before))
}

fn syncs(events: &[Event]) -> usize {
    events.iter().filter(|e| **e == Event::Sync).count()
}

fn header_writes(events: &[Event]) -> usize {
    events.iter().filter(|e| is_header(e)).count()
}

/// The events of one commit of `rows` at `version`, one-phase or two-phase.
fn commit_events(
    file: &RecordingFile,
    db: &Database,
    rows: std::ops::RangeInclusive<u64>,
    version: u64,
    two_phase: bool,
) -> Vec<Event> {
    let mark = file.mark();
    let mut write = db.begin_write().unwrap();
    write.set_two_phase_commit(two_phase);
    {
        let mut table = write.open_table(common::ROWS).unwrap();
        for row in rows {
            table
                .insert(row, common::value(row, version).as_slice())
                .unwrap();
        }
    }
    write.commit().unwrap();
    file.events_since(mark)
}

/// The growing one-phase commits on the engine's options: one after commits that freed pages,
/// one right after a two-phase commit, and the first after an open. Each with its name.
fn growing_commits(builder: impl Fn() -> redb::Builder) -> Vec<(&'static str, Vec<Event>)> {
    let file = RecordingFile::default();
    let db = builder().create_with_backend(file.clone()).unwrap();
    for version in 1..=6 {
        commit_rows(&db, 1..=50, version);
    }
    let mut found = Vec::new();
    let len = file.image().len() as u64;
    let events = commit_events(&file, &db, 1..=2050, 7, false);
    assert!(
        lengthens(&events, len),
        "a commit of 2,050 rows grows the file"
    );
    found.push(("a commit after commits that freed pages", events));
    commit_events(&file, &db, 1..=4100, 8, true);
    let len = file.image().len() as u64;
    let events = commit_events(&file, &db, 1..=8000, 9, false);
    assert!(
        lengthens(&events, len),
        "a commit of 8,000 rows grows the file"
    );
    found.push(("a commit right after a two-phase one", events));
    db.close().unwrap();
    let file = RecordingFile::from_image(file.image());
    let db = builder().create_with_backend(file.clone()).unwrap();
    let len = file.image().len() as u64;
    let events = commit_events(&file, &db, 1..=16000, 10, false);
    assert!(
        lengthens(&events, len),
        "a commit of 16,000 rows grows the file"
    );
    found.push(("the first commit after an open", events));
    found
}

/// A durable one-phase commit on the engine's options takes one sync, also when it grows the
/// file: the commit is durable with that one sync, so a sync after each growth is spent for
/// nothing a power cut can see.
#[test]
fn a_growing_commit_on_the_fork_path_syncs_once() {
    let counted: Vec<(&str, usize)> = growing_commits(engine_options)
        .into_iter()
        .map(|(name, events)| (name, syncs(&events)))
        .collect();
    assert!(
        counted.iter().all(|(_, syncs)| *syncs == 1),
        "a growing one-phase commit on the engine's options takes one sync: {counted:?}"
    );
}

/// A database opened without the engine's options keeps upstream's order: each growth of the
/// file is synced before anything else is written.
#[test]
fn a_plain_growing_commit_syncs_after_each_growth() {
    for (name, events) in growing_commits(redb::Database::builder) {
        let growths: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, Event::SetLen(_)))
            .map(|(at, _)| at)
            .collect();
        assert!(
            !growths.is_empty(),
            "{name}: the commit grows the file, so the test sees its growth"
        );
        for at in growths {
            let Event::SetLen(to) = events[at] else {
                unreachable!()
            };
            let before = events[..at].iter().rev().find_map(|e| match e {
                Event::SetLen(len) => Some(*len),
                _ => None,
            });
            if before.is_some_and(|before| to < before) {
                continue;
            }
            assert_eq!(
                events.get(at + 1),
                Some(&Event::Sync),
                "{name}: the growth to {to} bytes (event {at}) is synced before anything else is written"
            );
        }
    }
}

/// A close on the engine's options syncs five times.
#[test]
fn a_close_syncs_five_times_on_the_fork_path() {
    let file = RecordingFile::default();
    let db = engine_options().create_with_backend(file.clone()).unwrap();
    for version in 1..=6 {
        commit_rows(&db, 1..=50, version);
    }
    commit_rows(&db, 1..=2050, 7);
    let mark = file.mark();
    db.close().unwrap();
    let events = file.events_since(mark);
    assert_eq!(syncs(&events), 5, "a close syncs five times: {events:?}");
}

/// A one-phase commit under held commits writes its header twice: the write that carries the new
/// commit into the other slot, makes it primary and marks it unsynced, and the write that clears
/// the mark after the sync. A separate first write of the slot is a third write for nothing: a
/// reader is not given the slot the header does not name.
#[test]
fn a_one_phase_commit_under_held_commits_writes_its_header_twice() {
    let builders = [
        ("held commits", engine_builder as fn() -> redb::Builder),
        ("the engine's options", engine_options),
    ];
    let mut counted = Vec::new();
    for (options, builder) in builders {
        let file = RecordingFile::default();
        let db = builder().create_with_backend(file.clone()).unwrap();
        for version in 1..=6 {
            commit_rows(&db, 1..=50, version);
        }
        let ordinary = commit_events(&file, &db, 1..=50, 7, false);
        assert!(
            !lengthens(&ordinary, file.image().len() as u64),
            "a commit of 50 rows after 6 finds room"
        );
        counted.push((options, "ordinary", header_writes(&ordinary)));
        let len = file.image().len() as u64;
        let growing = commit_events(&file, &db, 1..=2050, 8, false);
        assert!(
            lengthens(&growing, len),
            "a commit of 2,050 rows grows the file"
        );
        counted.push((options, "growing", header_writes(&growing)));
    }
    assert!(
        counted.iter().all(|(_, _, writes)| *writes == 2),
        "a one-phase commit under held commits writes its header twice: {counted:?}"
    );
}

/// A commit whose leaves the cache wrote out before the commit (a large transaction under a
/// small cache) writes no leaf a second time with the same bytes: computing the checksums its
/// branches keep changes no leaf.
#[test]
fn the_checksum_pass_writes_no_leaf_twice() {
    const LEAF: u8 = 1;
    let mut builder = engine_options();
    builder.set_cache_size(64 << 10);
    let file = RecordingFile::default();
    let db = builder.create_with_backend(file.clone()).unwrap();
    commit_rows(&db, 1..=50, 1);
    let mark = file.mark();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(common::ROWS).unwrap();
        for row in 1..=4000 {
            table
                .insert(row, common::value(row, 2).repeat(5).as_slice())
                .unwrap();
        }
    }
    let before_commit = file.mark();
    write.commit().unwrap();
    let events = file.events_since(mark);
    // Every page each write carries, by its offset.
    let pages: Vec<(usize, u64, &[u8])> = events
        .iter()
        .enumerate()
        .filter_map(|(at, e)| match e {
            Event::Write { offset, data } if *offset >= PAGE => Some((at, *offset, data)),
            _ => None,
        })
        .flat_map(|(at, offset, data)| {
            data.chunks(PAGE as usize)
                .enumerate()
                .map(move |(n, page)| (at, offset + n as u64 * PAGE, page))
        })
        .collect();
    assert!(
        pages
            .iter()
            .any(|(at, _, page)| mark + at < before_commit && page[0] == LEAF),
        "the cache wrote leaves out before the commit, or this test would prove less"
    );
    let mut seen = std::collections::HashMap::new();
    let mut again = Vec::new();
    for (_, offset, page) in pages.iter().filter(|(_, _, page)| page[0] == LEAF) {
        if seen.insert(*offset, *page) == Some(*page) {
            again.push(*offset);
        }
    }
    assert!(
        again.is_empty(),
        "no leaf is written twice with the same bytes in one commit; {} were, at {:?}",
        again.len(),
        &again[..again.len().min(8)]
    );
}

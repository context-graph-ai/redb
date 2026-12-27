//! Compaction in bounded, resumable steps: a step moves a page only down, is charged each page
//! it reads and writes against one allowance, always moves the first movable page, and ends a
//! pass when a whole walk moves nothing; deleting a table, releasing committed pages and a
//! checkpoint before commit stay within a bounded amount of memory and reads.
#![cfg(unix)]

use redb::{
    Database, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    StorageError, TableDefinition,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/manual.rs"]
mod manual;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit, commit_rows, drain, fill, folder, length, remove, rows_at, rows_of};
use manual::manual_builder;
use plain_file::PlainFile;

fn page_store(name: &str) -> (PathBuf, Database, Arc<AtomicU64>, Arc<AtomicU64>) {
    let path = folder(name).join("data");
    let backend = PlainFile::open(&path, Vec::new());
    let counters = (backend.reads.clone(), backend.sent.clone());
    let db = manual_builder().create_with_backend(backend).unwrap();
    (path, db, counters.0, counters.1)
}
fn page_rows(read: &ReadTransaction, count: u64) {
    let table = read.open_table(ROWS).unwrap();
    assert_eq!(table.len().unwrap(), count);
    for row in 0..count {
        assert_eq!(table.get(row).unwrap().unwrap().value(), &[7; 3000][..]);
    }
}
#[test]
fn a_step_that_moves_a_branch_can_move_its_leaves_too() {
    const HOLE: TableDefinition<u64, &[u8]> = TableDefinition::new("hole");
    let (_, db, _, _) = page_store("move-below-branch");
    // The whole tree fits in one step above a hole larger than the tree. A writer
    // between steps could replace its root every time, hiding all the leaves.
    commit(&db, |write| fill(write, HOLE, 0..300, &[1; 3000]));
    commit(&db, |write| fill(write, ROWS, 0..80, &[7; 3000]));
    commit(&db, |write| assert!(write.delete_table(HOLE).unwrap()));
    drain(&db, 2);
    // Allow one step for the catalog and one for the table.
    let mut moved = 0;
    for round in 0..2 {
        if round == 1 {
            commit(&db, |write| fill(write, ROWS, 0..1, &[7; 3000]));
        }
        let mut write = db.begin_write().unwrap();
        let place = write.compaction_position(false).unwrap().0;
        let (step, _) = write
            .compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false)
            .unwrap();
        assert!(step.read + step.written <= 256, "{step:?}");
        moved += step.moved;
        write.commit().unwrap();
    }
    assert!(moved >= 80, "only {moved} pages moved in two steps");
    page_rows(&db.begin_read().unwrap(), 80);
}

#[test]
fn a_tidy_up_step_moves_pages_only_down_within_its_allowance() {
    // A step moves a page only to the lowest place wholly below it, is charged each
    // page it reads and writes once against one allowance, always moves the first movable page,
    // and a whole walk that moves nothing ends the pass. Each block is the one value of its own
    // table, so the file holds one copy of it until a step moves it.
    const BLOCKS: [TableDefinition<u64, &[u8]>; 6] = [
        TableDefinition::new("b0"),
        TableDefinition::new("b1"),
        TableDefinition::new("b2"),
        TableDefinition::new("b3"),
        TableDefinition::new("b4"),
        TableDefinition::new("b5"),
    ];
    let path = folder("tidy-up-step").join("data");
    let opened = || {
        let backend = PlainFile::open(&path, Vec::new());
        let counters = (backend.read_pages.clone(), backend.sent.clone());
        (
            manual_builder().create_with_backend(backend).unwrap(),
            counters,
        )
    };
    // The first and last pages of the file that end in each block's bytes: a page is copied
    // whole, so its copy ends in them too.
    let places = || {
        let file = std::fs::read(&path).unwrap();
        let tails = file.chunks_exact(4096).map(|page| &page[4032..]);
        let tails: Vec<&[u8]> = tails.collect();
        (0..6u8)
            .map(|b| {
                let at = |w: &&[u8]| w.iter().all(|&x| x == 0xB0 + b);
                (
                    tails.iter().position(at).unwrap(),
                    tails.iter().rposition(at).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    // One step as the engine takes it, from the stored place in its own commit, with the pages
    // the file was asked for during it.
    let step = |db: &Database, read_pages: &AtomicU64| {
        let was = places();
        let mut write = db.begin_write().unwrap();
        let place = write.compaction_position(false).unwrap().0;
        let before = read_pages.load(Relaxed);
        let (step, _) = write
            .compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false)
            .unwrap();
        let file_reads = read_pages.load(Relaxed) - before;
        write.commit().unwrap();
        // Each moved page is read and written; past the allowance of 256 a step took only its
        // first movable block after discovery, with the block's copy and the pages above it.
        let (now, pages) = (places(), |b: usize| if b == 5 { 128 } else { 64 });
        // A block stays where it was or moves whole into a place wholly below the one it left.
        // The lowest copy is the block itself (a moved block's old pages keep its bytes until
        // they are written again); its value fills 50 pages, or 100 for the last.
        for (b, (now, was)) in now.iter().zip(&was).enumerate() {
            let last = now.0 + if b == 5 { 99 } else { 49 };
            assert!(
                now.0 == was.0 || last < was.0,
                "block {b} moved from {was:?} to pages {}..={last}, not wholly below where it was",
                now.0
            );
        }
        let lower: Vec<usize> = (0..6).filter(|&b| now[b].0 < was[b].0).collect();
        let known: u64 = lower.iter().map(|&b| pages(b)).sum();
        let over = (step.read + step.written).saturating_sub(256);
        assert!(
            step.read >= known
                && step.written >= known
                && (over == 0
                    || lower.len() == 1
                        && step.moved == pages(lower[0])
                        && over <= step.moved + step.written),
            "uncharged, or past 256 for more than its first block: {step:?} {lower:?}"
        );
        (step, file_reads)
    };
    let (db, (read_pages, _)) = opened();
    commit(&db, |write| fill(write, ROWS, 0..800, &[7; 3000]));
    for (b, table) in BLOCKS.iter().enumerate() {
        // Five blocks of 64 pages and one of 128 pages, above 800 one-page leaves.
        let bytes = if b == 5 { 400 << 10 } else { 200 << 10 };
        commit(&db, |write| {
            fill(write, *table, [0], &vec![0xB0 + b as u8; bytes])
        });
    }
    // More one-page leaves take every free page left between the blocks, beside the pages the
    // commits wrote for themselves: a step releases freed pages first, so once
    // those pages are rewritten a place wholly free would otherwise open below a block.
    let free = db.begin_write().unwrap().compaction_state().unwrap().0;
    let leaves = 800 + free;
    commit(&db, |write| fill(write, ROWS, 800..leaves, &[7; 3000]));
    let start = places();
    // Every other leaf freed: the walk moves small pages down into the holes and a block into a
    // place they leave wholly below it, each step within its allowance, and reaches rest with
    // the file no longer than before it.
    commit(&db, |write| remove(write, (0..800).step_by(2)));
    drain(&db, 2);
    let before = length(&path);
    while !step(&db, &read_pages).0.ended {}
    assert!(
        length(&path) <= before,
        "a walk that moves pages only down grew the file"
    );
    // Every leaf freed: the pass moves all six blocks below where any of them began, across a
    // reopen that it goes on from.
    commit(&db, |write| {
        remove(write, (1..800).step_by(2).chain(800..leaves))
    });
    drain(&db, 2);
    // Two small commits write the catalog's page again, now low in the file, so the first page
    // past the cut in tree order is a block.
    for row in 0..2 {
        commit(&db, |write| {
            fill(write, TableDefinition::new("after"), [row], &[1])
        });
    }
    let (first, _) = step(&db, &read_pages);
    assert!(
        first.moved >= 64,
        "the first movable page always moves: {first:?}"
    );
    drop(db);
    let (db, (read_pages, sent)) = opened();
    let place = db
        .begin_write()
        .unwrap()
        .compaction_position(false)
        .unwrap()
        .0;
    assert!(
        place.is_some() || first.ended,
        "the pass's place is stored in the step's commit"
    );
    let (mut moved, mut ends) = (first.moved, u64::from(first.ended));
    while ends == 0 {
        let (taken, _) = step(&db, &read_pages);
        moved += taken.moved;
        ends += u64::from(taken.ended);
        for (b, (now, then)) in places().iter().zip(&start).enumerate() {
            assert!(
                now.1 <= then.1,
                "block {b} rose from {then:?} to {now:?} in {taken:?}"
            );
        }
    }
    let low = start.iter().map(|s| s.0).min().unwrap();
    for (b, now) in places().iter().enumerate() {
        assert!(
            now.0 < low,
            "block {b} of 64 or 128 pages did not move below {low}: {now:?}"
        );
    }
    let written = sent.load(Relaxed) / 4096;
    assert!(
        written <= 3 * moved,
        "the pass wrote {written} pages to move {moved}"
    );
    // A second pass moves nothing.
    loop {
        let (taken, file_reads) = step(&db, &read_pages);
        assert_eq!(taken.moved, 0, "a second pass moved pages: {taken:?}");
        let reads = "a step where nothing can move read";
        assert!(file_reads <= 256, "{reads} {file_reads} pages");
        if taken.ended {
            break;
        }
    }
    // One more commit cuts the file to its pages in use and at most one growth step, which is
    // never less than twice the largest allocation (`page_manager.rs` grow).
    drain(&db, 1);
    let (free, total, _, _) = db.begin_write().unwrap().compaction_state().unwrap();
    let used = (total - free) * 4096;
    let slack = length(&path) - used;
    assert!(
        slack <= (length(&path) / 16).max(2 * (512 << 10)),
        "{slack} bytes past {used} in use"
    );
    // The low mark: the free pages at a commit's start less the most it had taken. A commit
    // that takes 200 pages while 200 that earlier commits freed come back at its end has a low
    // mark at least 200 below its end count; a commit that lengthened the file has none.
    commit(&db, |write| fill(write, ROWS, 0..600, &[7; 3000]));
    commit(&db, |write| remove(write, 200..600));
    drain(&db, 2);
    commit(&db, |write| remove(write, 0..200));
    commit(&db, |write| fill(write, ROWS, 1000..1200, &[7; 3000]));
    let next = db.begin_write().unwrap();
    let (end, _, _, _) = next.compaction_state().unwrap();
    let mark = next.last_commit_low_mark().unwrap();
    assert!(
        mark.is_some_and(|mark| end >= mark + 200),
        "end count {end}, low mark {mark:?}"
    );
    drop(next);
    let grown = length(&path);
    commit(&db, |write| fill(write, BLOCKS[0], [1], &vec![1; 8 << 20]));
    assert!(length(&path) > grown);
    let mark = db.begin_write().unwrap().last_commit_low_mark().unwrap();
    assert_eq!(
        mark, None,
        "a commit that lengthened the file has no low mark"
    );
}
fn fill_pages(write: &redb::WriteTransaction, count: u64) {
    fill(write, ROWS, 0..count, &[7; 3000]);
    let table = write.open_table(ROWS).unwrap();
    assert!(table.stats().unwrap().leaf_pages() >= count);
}

fn peek_and_reserve(
    db: &Database,
    path: &Path,
    sent: &AtomicU64,
    mut write: redb::WriteTransaction,
    count: u64,
) {
    let mut table = write.open_table(ROWS).unwrap();
    assert!(matches!(
        write.peek_table(ROWS),
        Err(redb::TableError::TableAlreadyOpen(..))
    ));
    table.insert(0, &[9][..]).unwrap();
    table.remove(1).unwrap();
    drop(table);
    assert!(
        write
            .peek_table(TableDefinition::<&str, &[u8]>::new("rows"))
            .is_err()
    );
    let table = write.peek_table(ROWS).unwrap();
    assert_eq!(table.get(0).unwrap().unwrap().value(), &[9]);
    assert!(table.get(1).unwrap().is_none());
    assert_eq!(
        table.get(count - 1).unwrap().unwrap().value(),
        &[7; 3000][..]
    );
    assert_eq!(table.len().unwrap(), count - 1);
    drop(table);
    assert!(sent.load(Relaxed) > 2 << 20, "uncommitted pages must spill");
    write.reserve(0).unwrap();
    write.reserve(128).unwrap();
    assert!(write.compaction_state().unwrap().0 >= 128);
    let reserved_length = length(path);
    db.set_file_size_limit(Some(reserved_length));
    write
        .open_table(ROWS)
        .unwrap()
        .insert(count + 1, &[9][..])
        .unwrap();
    write.commit().unwrap();
    assert_eq!(length(path), reserved_length);
    let mut write = db.begin_write().unwrap();
    assert!(matches!(write.reserve(100000), Err(StorageError::Io(ref e))
        if e.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>())));
    write.abort().unwrap();
    db.set_file_size_limit(None);
    commit_rows(db, count + 2..=count + 2, 2);
    let table = db.begin_read().unwrap().open_table(ROWS).unwrap();
    assert_eq!(table.len().unwrap(), count + 1);
    commit(db, |write| assert!(write.delete_table(ROWS).unwrap()));
}

#[test]
fn native_page_contracts() {
    for committed in [false, true] {
        for count in [512, 5120, 51200] {
            let (path, db, reads, sent) = page_store(&format!("native-pages-{committed}-{count}"));
            let mut write = db.begin_write().unwrap();
            assert!(matches!(
                write.peek_table(ROWS),
                Err(redb::TableError::TableDoesNotExist(_))
            ));
            fill_pages(&write, count);
            if !committed && count == 51200 {
                peek_and_reserve(&db, &path, &sent, write, count);
                write = db.begin_write().unwrap();
                fill_pages(&write, count);
            }
            if committed {
                write.commit().unwrap();
                write = db.begin_write().unwrap();
            }
            let free = write.compaction_state().unwrap().0;
            reads.store(0, Relaxed);
            let mut deleted = false;
            let peak = counting_allocator::peak_above_start(|| {
                deleted = write.delete_table(ROWS).unwrap();
            });
            assert!(deleted, "the table exists");
            assert!(
                reads.load(Relaxed) < count / 8,
                "read branches plus one discovery leaf"
            );
            // Committed pages need one pending-free address each; fresh pages need none.
            assert!(peak <= 64 * 1024 + if committed { 16 * count as isize } else { 0 });
            if !committed {
                assert!(write.compaction_state().unwrap().0 >= free + count);
            }
            write.abort().unwrap();
            drop(db);
            let db = manual_builder().open(&path).unwrap();
            assert_eq!(db.begin_read().unwrap().open_table(ROWS).is_ok(), committed);
            if committed {
                page_rows(&db.begin_read().unwrap(), count);
                commit(&db, |write| assert!(write.delete_table(ROWS).unwrap()));
                drop(db);
                let reopened = manual_builder().open(&path).unwrap();
                assert!(reopened.begin_read().unwrap().open_table(ROWS).is_err());
            }
        }
    }
}
#[test]
fn checkpoint_writes_before_commit_and_abort_restores_rows() {
    let (_, db, _, sent) = page_store("checkpoint-abort");
    commit(&db, |write| fill_pages(write, 13500));
    let write = db.begin_write().unwrap();
    assert!(write.delete_table(ROWS).unwrap());
    let written = sent.load(Relaxed);
    write.flush_freed_pages().unwrap();
    let written = sent.load(Relaxed) - written;
    assert!(
        written > 0,
        "checkpoint must write pages before commit, even when memory release is already observable"
    );
    write.abort().unwrap();
    page_rows(&db.begin_read().unwrap(), 13500);
}
#[test]
fn whole_file_compaction_terminates_and_the_next_write_commits() {
    let path = folder("small-whole-compaction").join("data");
    let mut db = Database::create(&path).unwrap();
    commit_rows(&db, 0..=0, 0);
    drain(&db, 2);
    db.set_file_size_limit(Some(0));
    db.compact(redb::CompactionMode::Balanced)
        .expect("no relocation room must stop cleanly");
    db.set_file_size_limit(None);
    commit_rows(&db, 1..=1, 1);
}
#[test]
fn committed_pages_read_and_release_within_their_allowance() {
    // A small write releases bounded debt; large imports release enough to reuse their space.
    // The release build runs the 1,000,000-page (4 GiB) step; the debug build runs steps up to one tenth of it.
    let retired_counts: &[u64] = if cfg!(debug_assertions) {
        &[10_000, 100_000]
    } else {
        &[10_000, 100_000, 1_000_000]
    };
    for &retired in retired_counts {
        let import = (retired / 4).min(3 * 4096);
        let (path, db, reads, sent) = page_store(&format!("pending-release-import-{retired}"));
        let write = db.begin_write().unwrap();
        {
            fill(&write, ROWS, 0..retired, &[7; 3000]);
            let table = write.open_table(ROWS).unwrap();
            let stats = table.stats().unwrap();
            assert!(stats.leaf_pages() >= retired);
            assert_eq!(
                stats.stored_bytes() + stats.metadata_bytes() + stats.fragmented_bytes(),
                (stats.leaf_pages() + stats.branch_pages()) * 4096,
                "the pending addresses each name a single base page"
            );
        }
        write.commit().unwrap();
        commit(&db, |write| assert!(write.delete_table(ROWS).unwrap()));
        let write = db.begin_write().unwrap();
        let (free, total, pending, _, _) = write.compaction_space(&mut (retired as usize)).unwrap();
        assert!(
            pending >= retired,
            "only {pending} one-page addresses are pending"
        );
        drop(write);
        let (before, before_reads) = (sent.load(Relaxed), reads.load(Relaxed));
        commit(&db, |write| fill(write, ROWS, 0..1, &[9; 3000]));
        let (after, same_total, _, _) = db.begin_write().unwrap().compaction_state().unwrap();
        assert_eq!(same_total, total, "the small commit reuses pending space");
        // Full-page writes overestimate new allocations, including header and metadata writes.
        let written = (sent.load(Relaxed) - before).div_ceil(4096);
        let read_pages = (reads.load(Relaxed) - before_reads).div_ceil(4096);
        assert!(read_pages <= 4096 + 400);
        let released_upper = after.saturating_sub(free) + written;
        assert!(after > free, "the small commit must release pending space");
        assert!(
            released_upper <= 4096 + 400,
            "one-row commit released up to {released_upper} pages, including its metadata"
        );
        let before = length(&path);
        for first in (1..=4 * import).step_by(import as usize) {
            commit(&db, |write| {
                fill(write, ROWS, first..first + import, &[7; 3000])
            });
        }
        let growth = length(&path).saturating_sub(before);
        assert!(
            growth < 2 * import * 4096,
            "four imports grew by {growth} bytes: at least two commits of pages"
        );
        let table = db.begin_read().unwrap().open_table(ROWS).unwrap();
        assert_eq!(table.len().unwrap(), 1 + 4 * import);
        assert_eq!(table.get(0).unwrap().unwrap().value(), &[9u8; 3000][..]);
        assert_eq!(
            table.get(4 * import).unwrap().unwrap().value(),
            &[7u8; 3000][..]
        );
    }
}

/// With `set_manual_compaction(true)` a plain commit never shortens the file; only the commit of
/// a compaction pass does. The same deletes on a store that trims on every commit are the proof
/// that there was a tail to cut.
#[test]
fn a_plain_commit_in_manual_mode_never_shortens_the_file() {
    const TAIL: TableDefinition<u64, &[u8]> = TableDefinition::new("tail");
    let shortened = |manual: bool| {
        let path = folder(&format!("manual-never-trims-{manual}")).join("data");
        let backend = PlainFile::open(&path, Vec::new());
        let mut builder = manual_builder();
        builder.set_manual_compaction(manual);
        let db = builder.create_with_backend(backend).unwrap();
        commit(&db, |write| fill(write, ROWS, 0..100, &[7; 3000]));
        commit(&db, |write| fill(write, TAIL, 0..4000, &[7; 3000]));
        drain(&db, 2);
        let before = length(&path);
        commit(&db, |write| assert!(write.delete_table(TAIL).unwrap()));
        drain(&db, 8);
        let after_plain_commits = length(&path);
        if manual {
            assert_eq!(
                after_plain_commits, before,
                "plain commits left the file exactly as long as before"
            );
            let mut ended = false;
            for _ in 0..10_000 {
                let mut write = db.begin_write().unwrap();
                let place = write.compaction_position(false).unwrap().0;
                ended = write
                    .compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false)
                    .unwrap()
                    .0
                    .ended;
                write.commit().unwrap();
                if ended {
                    break;
                }
            }
            assert!(ended, "the pass ends");
            drain(&db, 1);
            assert!(
                length(&path) < before,
                "the compaction commits shortened the file"
            );
        }
        after_plain_commits < before
    };
    assert!(
        shortened(false),
        "a store that trims on every commit is shorter after the same deletes, so there was a tail to cut"
    );
    assert!(
        !shortened(true),
        "in manual mode a plain commit does not shorten the file"
    );
}

/// A pass goes on where the last step stopped: a step given the place the one before ended at
/// reads no more pages than a step that began from the start of the same store, and some step reads
/// fewer, because it does not read again what an earlier step passed; the pass ends in a
/// bounded number of steps.
#[test]
fn a_compaction_step_resumes_where_the_last_one_stopped() {
    const LATE: TableDefinition<u64, &[u8]> = TableDefinition::new("z_late");
    const HOLE: TableDefinition<u64, &[u8]> = TableDefinition::new("m_hole");
    let (path, db, _, _) = page_store("compaction-resumes");
    commit(&db, |write| fill(write, ROWS, 0..3000, &[7; 3000]));
    commit(&db, |write| fill(write, HOLE, 0..300, &[1; 3000]));
    commit(&db, |write| fill(write, LATE, 0..1, &vec![2; 400 << 10]));
    commit(&db, |write| assert!(write.delete_table(HOLE).unwrap()));
    drain(&db, 2);
    let allowance = 256usize;
    let bound = 2 * length(&path) / 4096 / allowance as u64 + 4;
    let (mut steps, mut fewer) = (0, 0);
    loop {
        steps += 1;
        assert!(
            steps <= bound,
            "{steps} steps and the pass has not ended: each step must go on from the place of the one before"
        );
        let place = db
            .begin_write()
            .unwrap()
            .compaction_position(false)
            .unwrap()
            .0;
        // The same store, walked from its start: the step abandons its work.
        let mut fresh = db.begin_write().unwrap();
        let (from_start, _) = fresh
            .compact_pages_choosing(allowance, None, 0, 0, &mut false)
            .unwrap();
        fresh.abort().unwrap();
        let mut write = db.begin_write().unwrap();
        let (step, _) = write
            .compact_pages_choosing(allowance, place.as_deref(), 0, 0, &mut false)
            .unwrap();
        write.commit().unwrap();
        if place.is_some() {
            assert!(
                step.read <= from_start.read || step.moved > 0,
                "step {steps} began from its place and read {}, more than the {} of a step from the start",
                step.read,
                from_start.read
            );
            fewer += u64::from(step.read < from_start.read);
        }
        if step.ended {
            break;
        }
    }
    assert!(
        fewer > 0,
        "no step that went on from a place read fewer pages than a step from the start, so none resumed"
    );
}

/// A program is promised that with the free-page record or manual compaction on, a session that
/// writes nothing and closes leaves the file byte for byte as it was.
#[test]
fn a_session_that_writes_nothing_leaves_the_file_as_it_was() {
    for (setting, manual) in [("the free-page record", false), ("manual compaction", true)] {
        let build = || {
            let mut builder = manual_builder();
            builder.set_manual_compaction(manual);
            builder.set_incremental_recovery(!manual);
            builder
        };
        let path = folder(&format!("empty-session-{manual}")).join("data");
        let session = |write_rows: bool| {
            let db = build()
                .create_with_backend(PlainFile::open(&path, Vec::new()))
                .unwrap();
            if write_rows {
                commit_rows(&db, 1..=300, 1);
            }
            db.begin_read().unwrap();
            drop(db);
            std::fs::read(&path).unwrap()
        };
        let first = session(true);
        for session_number in 2..=3 {
            assert!(
                session(false) == first,
                "with {setting}, session {session_number} wrote nothing and closed, and the file changed"
            );
        }
    }
}

/// A backend that panics in the next read once `panic_in` counts down to one.
#[derive(Debug)]
struct Panicking {
    file: PlainFile,
    panic_in: Arc<AtomicU64>,
}

impl redb::StorageBackend for Panicking {
    fn len(&self) -> Result<u64, redb::BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), redb::BackendError> {
        if self.panic_in.load(Relaxed) == 1 {
            self.panic_in.store(0, Relaxed);
            panic!("the drive fell over inside the step");
        }
        self.file.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), redb::BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), redb::BackendError> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), redb::BackendError> {
        self.file.write(offset, data)
    }
}

/// A program is promised that when a panic is caught inside a compaction step, the handle refuses
/// the next write transaction, rather than going on with an allocator that may hand a page out
/// twice.
#[test]
fn a_panic_caught_inside_a_compaction_step_leaves_the_handle_refusing_the_next_write() {
    let path = folder("panic-in-step").join("data");
    let panic_in = Arc::new(AtomicU64::new(0));
    let backend = Panicking {
        file: PlainFile::open(&path, Vec::new()),
        panic_in: panic_in.clone(),
    };
    let mut builder = manual_builder();
    builder.set_cache_size(0);
    let db = builder.create_with_backend(backend).unwrap();
    commit(&db, |write| fill(write, ROWS, 0..2000, &[7; 3000]));
    commit(&db, |write| remove(write, 1..2000));
    drain(&db, 2);
    let mut write = db.begin_write().unwrap();
    let place = write.compaction_position(false).unwrap().0;
    panic_in.store(1, Relaxed);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        write
            .compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false)
            .map(|_| ())
    }));
    assert!(
        caught.is_err(),
        "the step read pages to release freed ones, so the first read was inside it and panicked"
    );
    drop(write);
    let next = db.begin_write();
    assert!(
        next.is_err(),
        "the handle refuses the next write after a panic inside the step, as it does after any failed commit of the allocator"
    );
}

/// A backend that, once armed, serves eight bytes at one offset as others.
#[derive(Debug)]
struct Redirecting {
    file: PlainFile,
    at: u64,
    to: [u8; 8],
    armed: Arc<AtomicU64>,
}

impl redb::StorageBackend for Redirecting {
    fn len(&self) -> Result<u64, redb::BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), redb::BackendError> {
        self.file.read(offset, out)?;
        if self.armed.load(Relaxed) > 0 {
            for (n, byte) in self.to.iter().enumerate() {
                let at = self.at + n as u64;
                if (offset..offset + out.len() as u64).contains(&at) {
                    out[(at - offset) as usize] = *byte;
                }
            }
        }
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), redb::BackendError> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Result<(), redb::BackendError> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), redb::BackendError> {
        self.file.write(offset, data)
    }
}

/// A program is promised that deleting a table whose root page names a child that is not the
/// child it was written with reports the damage and frees nothing: the page the damaged pointer
/// now names, which belongs to another table, is not freed and handed out again.
#[test]
fn deleting_a_table_with_a_damaged_child_pointer_reports_damage_and_frees_nothing() {
    const KEEP: TableDefinition<u64, &[u8]> = TableDefinition::new("keep");
    let path = folder("delete-damaged-pointer").join("data");
    {
        let db = common::writer(&path);
        commit(&db, |write| fill(write, ROWS, 0..100, &[7; 3000]));
        commit(&db, |write| fill(write, KEEP, 0..1, &[0xAB; 3000]));
    }
    let bytes = std::fs::read(&path).unwrap();
    let (size, header) = (
        u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize,
        u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize,
    );
    let page_at = |index: usize| (1 + header + index) * size;
    let pages = (bytes.len() / size).saturating_sub(1 + header);
    let count = |at: usize| {
        usize::from(u16::from_le_bytes(
            bytes[at + 2..at + 4].try_into().unwrap(),
        )) + 1
    };
    // The branch with the most children is the root of the table of 100 rows.
    let root = (0..pages)
        .map(page_at)
        .filter(|at| bytes[*at] == 2)
        .max_by_key(|at| count(*at))
        .expect("the table of 100 rows has a branch page for a root");
    let children = count(root);
    let keep_leaf = (0..pages)
        .find(|i| {
            bytes[page_at(*i)..page_at(*i) + size].starts_with(&[1])
                && bytes[page_at(*i)..page_at(*i) + size].contains(&0xAB)
        })
        .expect("the page of the kept table");
    let armed = Arc::new(AtomicU64::new(0));
    let backend = Redirecting {
        file: PlainFile::open(&path, Vec::new()),
        at: (root + 8 + 16 * children) as u64,
        to: (keep_leaf as u64).to_le_bytes(),
        armed: armed.clone(),
    };
    let db = Database::builder()
        .set_verify_on_read(true)
        .create_with_backend(backend)
        .unwrap();
    armed.store(1, Relaxed);
    let write = db.begin_write().unwrap();
    let deleted = write.delete_table(ROWS);
    assert!(
        matches!(
            deleted,
            Err(redb::TableError::Storage(StorageError::Corrupted(_)))
        ),
        "the first child of the table's root is not the page it was written with, and that is reported as damage: {deleted:?}"
    );
    let refused = write.commit();
    assert!(
        matches!(refused, Err(redb::CommitError::TransactionPoisoned)),
        "a transaction that met damage while changing a tree refuses to commit, so nothing it did reaches the file: {refused:?}"
    );
    armed.store(0, Relaxed);
    let read = db.begin_read().unwrap();
    let kept = read
        .open_table(KEEP)
        .ok()
        .and_then(|table| table.get(0).ok().flatten().map(|v| v.value().to_vec()));
    assert_eq!(
        kept,
        Some(vec![0xAB; 3000]),
        "the kept table is whole after the refused delete"
    );
    let listed = read.open_table(ROWS).map(|table| table.len().unwrap());
    assert_eq!(
        listed.ok(),
        Some(100),
        "the damaged table is still listed with every row after the refused delete"
    );
}

/// With the free-page record on, each commit files the list of pages the commit it supersedes
/// took, beside the system pages that commit freed, and a later release frees the list: a long
/// run of commits keeps the file's pages level, and once the file is closed and opened again every
/// page is either in a table or free, as the integrity check counts them.
#[test]
fn a_commit_files_the_superseded_page_list_and_its_freed_pages_in_one_open() {
    let path = folder("superseded-lists").join("data");
    let mut builder = Database::builder();
    builder.set_incremental_recovery(true);
    let db = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    // A commit that writes rows, one that removes a row, and one that changes nothing.
    let rounds = |db: &Database, versions: std::ops::RangeInclusive<u64>| {
        for version in versions {
            commit_rows(db, 1..=50, version);
            commit(db, |write| remove(write, [50]));
            drain(db, 1);
        }
    };
    let pages = |db: &Database| db.begin_write().unwrap().compaction_state().unwrap().1;
    rounds(&db, 1..=10);
    let level = pages(&db);
    rounds(&db, 11..=50);
    let after = pages(&db);
    assert!(
        after < level + 60,
        "120 more commits grew the file from {level} pages to {after}: a list kept after its commit was superseded would add one page a commit"
    );
    drop(db);
    let mut db = builder
        .create_with_backend(PlainFile::open(&path, Vec::new()))
        .unwrap();
    assert!(
        db.check_integrity().unwrap(),
        "every superseded list was filed and released once: the pages in use agree with the tables and the freed record"
    );
    let rows = rows_of(&db.begin_read().unwrap());
    assert_eq!(rows, rows_at(1..=49, 50), "every row of the last commits");
}

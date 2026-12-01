//! Room under a large block: a compaction pass clears the aligned run under a block of several
//! pages that has no place below, so the block moves down and the file's tail is cut; each look
//! for such a run is charged to the step's allowance, and a step whose transaction is aborted
//! leaves the pass as if it never ran.
#![cfg(unix)]

use redb::{
    CompactionStep, Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, StorageError,
    TableDefinition,
};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/manual.rs"]
mod manual;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, commit, drain, fill, folder, length, remove};
use manual::manual_builder;
use plain_file::PlainFile;

fn page_store(name: &str) -> (PathBuf, Database, Arc<AtomicU64>, Arc<AtomicU64>) {
    let path = folder(name).join("data");
    let backend = PlainFile::open(&path, Vec::new());
    let counters = (backend.read_pages.clone(), backend.sent.clone());
    let db = manual_builder().create_with_backend(backend).unwrap();
    (path, db, counters.0, counters.1)
}

/// A program that takes compaction steps until one says the pass ended is promised that the loop
/// returns, on a store whose walk takes many steps, when a block of many pages lies past the
/// length the data packs to and no aligned place of its size is free below it. Where the smaller
/// pages in the aligned run under the block can move lower, the pass clears the run, moves the
/// block into it and the file shortens, and a second pass moves nothing; a larger block whose run
/// cannot be cleared does not keep a smaller one from moving; and where no run can be cleared the
/// pass ends having moved nothing. Every row reads back whole.
#[test]
fn a_compaction_pass_ends_with_a_large_block_at_the_end_of_the_file() {
    // Walked in this order: rows met before the blocks, the blocks, then most of the rows
    const TABLES: [TableDefinition<u64, &[u8]>; 3] = [
        TableDefinition::new("a"),
        TableDefinition::new("b"),
        TableDefinition::new("c"),
    ];
    const BLOCKS: usize = 1;
    // Fewer pages than one walk reads, so a walk takes many steps, as on a large store
    const ALLOWANCE: usize = 4;
    const SPARE: u64 = 8;
    type Kept = [BTreeMap<u64, Vec<u8>>; 3];
    // A row of one page: a mark, its number, then its table's byte, so a page tells whose it is
    let row = |table: usize, id: u64| {
        [&[0xEE][..], &id.to_le_bytes(), &[0xA0 + table as u8; 2991]].concat()
    };
    let put = |db: &Database, kept: &mut Kept, table: usize, rows: Vec<(u64, Vec<u8>)>| {
        let write = db.begin_write().unwrap();
        let mut open = write.open_table(TABLES[table]).unwrap();
        for (id, value) in rows {
            open.insert(id, value.as_slice()).unwrap();
            kept[table].insert(id, value);
        }
        drop(open);
        write.commit().unwrap();
        drain(db, 2);
    };
    let take = |db: &Database, kept: &mut Kept, table: usize, ids: Vec<u64>| {
        let write = db.begin_write().unwrap();
        let mut open = write.open_table(TABLES[table]).unwrap();
        for id in ids {
            open.remove(id).unwrap();
            kept[table].remove(&id);
        }
        drop(open);
        write.commit().unwrap();
        drain(db, 2);
    };
    // The place of a block's first page: the first page of the file that ends in its bytes, as a
    // page of the file less the header page and the region's header pages before the first place
    let pages = |path: &Path| {
        let file = std::fs::read(path).unwrap();
        let header = u32::from_le_bytes(file[16..20].try_into().unwrap()) as usize;
        let pages: Vec<Vec<u8>> = file.chunks_exact(4096).map(Vec::from).collect();
        pages[1 + header..].to_vec()
    };
    let block_at = |path: &Path, byte: u8| {
        let pages = pages(path);
        let first = pages
            .iter()
            .position(|p| p[4032..].iter().all(|&x| x == byte));
        first.unwrap() as u64
    };
    // The places in `run` that hold a row still kept: a page with the mark, a kept number and
    // that table's bytes after it
    let rows_in = |path: &Path, kept: &Kept, run: Range<u64>| -> Vec<u64> {
        let pages = pages(path);
        run.filter(|&at| {
            let page = &pages[at as usize];
            (0..4096 - 2999).any(|i| {
                let id = u64::from_le_bytes(page[i + 1..i + 9].try_into().unwrap());
                page[i] == 0xEE
                    && (0..3).any(|t| {
                        t != BLOCKS && kept[t].get(&id) == Some(&page[i..i + 3000].to_vec())
                    })
            })
        })
        .collect()
    };
    let state = |db: &Database| {
        let (free, total, _, _) = db.begin_write().unwrap().compaction_state().unwrap();
        (free, total)
    };
    // Steps of `allowance` until one ends the pass, at most `bound`: whether it ended, and the
    // pages moved
    let pass = |db: &Database, allowance: usize, bound: u64| {
        let mut moved = 0;
        for _ in 0..bound {
            let mut write = db.begin_write().unwrap();
            let place = write.compaction_position(false).unwrap().0;
            let step =
                match write.compact_pages_choosing(allowance, place.as_deref(), 0, 0, &mut false) {
                    Ok((step, _)) => step,
                    // A step holds the file at its length; refused for room, with no size limit
                    // set, nothing is left to move without lengthening the file, and the pass is over
                    Err(StorageError::Io(e))
                        if e.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>()) =>
                    {
                        write.abort().unwrap();
                        return (true, moved);
                    }
                    Err(e) => panic!("the step failed: {e:?}"),
                };
            write.prepare_compaction_commit().unwrap();
            write.commit().unwrap();
            moved += step.moved;
            if step.ended {
                return (true, moved);
            }
        }
        (false, moved)
    };
    let (opens, beside, none) = ("a place opens", "a larger block beside", "no place opens");
    for case in [opens, beside, none] {
        let (path, db, _, _) = page_store(&format!("block-at-the-end-{}", case.len()));
        let mut kept: Kept = Default::default();
        // Rows of one page each, then rows in every page left free, so none is free below
        put(
            &db,
            &mut kept,
            2,
            (0..600).map(|id| (id, row(2, id))).collect(),
        );
        let (free, _) = state(&db);
        put(
            &db,
            &mut kept,
            2,
            (600..600 + free).map(|id| (id, row(2, id))).collect(),
        );
        let block = |kib: usize, byte: u8| vec![byte; kib << 10];
        // A value of 200 KiB takes an aligned block of 64 pages, one of 100 KiB one of 32, each
        // past the pages in use
        let target = if case == opens {
            // Rows of the first table, then the block past them: the run under it holds them
            put(
                &db,
                &mut kept,
                0,
                (0..64).map(|id| (id, row(0, id))).collect(),
            );
            put(&db, &mut kept, BLOCKS, vec![(0, block(200, 0xB5))]);
            0xB5
        } else if case == beside {
            // A block of 32 pages at the start of an aligned run of 64 (a second one when the
            // first does not start one), rows of the first table in the rest of the run, then
            // a block of 64 past them and a block of 32 past that
            for (key, byte) in [(1, 0x51), (2, 0x52)] {
                put(&db, &mut kept, BLOCKS, vec![(key, block(100, byte))]);
                if block_at(&path, byte) % 64 == 0 {
                    break;
                }
            }
            put(
                &db,
                &mut kept,
                0,
                (0..16).map(|id| (id, row(0, id))).collect(),
            );
            put(&db, &mut kept, BLOCKS, vec![(3, block(200, 0xB6))]);
            put(&db, &mut kept, BLOCKS, vec![(4, block(100, 0x55))]);
            0xB6
        } else {
            // A block of 32 pages, then a block of 64 past it: the run under the larger holds the
            // smaller, which has no aligned place of its size below it either
            put(&db, &mut kept, BLOCKS, vec![(1, block(100, 0x51))]);
            put(&db, &mut kept, BLOCKS, vec![(0, block(200, 0xB5))]);
            0xB5
        };
        // Every other row of the first table, and every eighth of the last from its first until
        // the block lies past the pages in use by a few, as the pass's own commits take some,
        // leave single free pages, no two side by side
        let early: Vec<u64> = kept[0].keys().copied().step_by(2).collect();
        take(&db, &mut kept, 0, early);
        let mut next = 0;
        loop {
            let ((free, total), at) = (state(&db), block_at(&path, target));
            if at + free >= total + SPARE {
                break;
            }
            let ids: Vec<u64> = (next..)
                .step_by(8)
                .take((total + SPARE - free - at) as usize)
                .collect();
            next = ids.last().unwrap() + 8;
            assert!(next < 600, "setup: {case}: rows enough to free");
            take(&db, &mut kept, 2, ids);
        }
        if case == none {
            // Passes whose walk is one step move first what they can, the smaller pages in the
            // run under the block among them, until one moves nothing
            let settled = (0..8).any(|_| {
                let (ended, moved) = pass(&db, 1 << 30, 64);
                assert!(ended, "setup: a pass whose walks are one step each ends");
                drain(&db, 2);
                moved == 0
            });
            assert!(settled, "setup: a pass moves nothing");
        }
        // A program opens the store and takes steps, remembering nothing of an earlier pass
        drop(db);
        let backend = PlainFile::open(&path, Vec::new());
        let mut db = manual_builder().create_with_backend(backend).unwrap();
        let start = block_at(&path, target);
        let (free, total) = state(&db);
        let cut = total - free;
        assert!(
            start >= cut,
            "setup: {case}: the block, at {start}, lies past the {cut} pages the data packs to"
        );
        let run = start - 64..start;
        if case == none {
            let smaller = block_at(&path, 0x51);
            assert!(
                run.contains(&smaller),
                "setup: the run under the block, {run:?}, holds the block of 32 at {smaller}"
            );
        } else {
            // The run the block would clear holds rows of the first table, below the pages in
            // use, so the pass moves them only to clear it
            let clear = if case == beside {
                let first = block_at(&path, 0x51).max(block_at(&path, 0x52));
                assert_eq!(
                    first, run.start,
                    "setup: the block of 32 that cannot move fills the low half of the run under the block of 64"
                );
                start - 32..start
            } else {
                run
            };
            let rows = rows_in(&path, &kept, clear.clone());
            assert!(
                !rows.is_empty() && rows.iter().all(|&at| at < cut),
                "setup: {case}: rows {rows:?} in {clear:?} lie below the {cut} pages in use"
            );
        }
        let moving = if case == beside { 0x55 } else { target };
        let from = block_at(&path, moving);
        // A walk is charged each page it reads once and each page it moves twice, so it takes at
        // most 2 * pages / ALLOWANCE + 2 steps; a block takes at most three walks: one clears
        // the run under it, one moves it, or one moves nothing in a run that cannot be cleared;
        // one more walk meets the first block and one moves nothing at the end
        let before = length(&path);
        let walk = 2 * (before / 4096) / ALLOWANCE as u64 + 2;
        let blocks = if case == beside { 2 } else { 1 };
        let bound = if case == none {
            // Nothing moves: one walk meets the block, one fails to clear it, one is spare
            3 * ((before / 4096) / ALLOWANCE as u64 + 2)
        } else {
            (2 + 3 * blocks) * walk
        };
        let (ended, moved) = pass(&db, ALLOWANCE, bound);
        assert!(
            ended,
            "{case}: {bound} steps and the pass has not ended, though a whole walk that moves nothing ends it"
        );
        let after = length(&path);
        assert!(
            after <= before,
            "{case}: a pass that moves pages only down grew the file"
        );
        if case == none {
            assert_eq!(
                moved, 0,
                "no run under the block can be cleared, so nothing moves"
            );
            assert_eq!(
                block_at(&path, target),
                start,
                "the block has no place to go"
            );
        } else {
            assert!(
                block_at(&path, moving) < from && after < before,
                "{case}: the run under the block of {} at {from} could be cleared, so the block moved down to {} and the file shortened from {before} to {after}",
                if case == beside { 32 } else { 64 },
                block_at(&path, moving)
            );
        }
        if case == opens {
            let (ended, moved) = pass(&db, ALLOWANCE, 3 * walk);
            assert!(
                ended && moved == 0,
                "a pass after one that ended moves nothing ({moved} pages) and ends ({ended})"
            );
        }
        let read = db.begin_read().unwrap();
        for (table, rows) in TABLES.iter().zip(&kept) {
            let open = read.open_table(*table).unwrap();
            assert_eq!(
                open.len().unwrap(),
                rows.len() as u64,
                "every row left is kept"
            );
            for (id, value) in rows {
                assert_eq!(
                    open.get(id).unwrap().unwrap().value(),
                    &value[..],
                    "{case}: row {id} of {table} reads back whole"
                );
            }
        }
        drop(read);
        assert!(
            db.check_integrity().unwrap(),
            "{case}: the store checks whole"
        );
    }
}

/// A program is promised that a compaction step's work stays within its allowance however many
/// blocks of several pages lie past the length the data packs to with no place below them: each
/// look for room under such a block is charged to the allowance and counted in `read`, though it
/// reads no page of the file. On a store with hundreds of them, the first step reads the file
/// within its allowance, every step counts its reads, looks and writes within it, the pass counts
/// more reads than it made of the file by a look under each, and the pass ends.
#[test]
fn a_step_looks_under_many_stuck_blocks_within_its_allowance() {
    const PAIRS: TableDefinition<u64, &[u8]> = TableDefinition::new("pairs");
    const BLOCKS: TableDefinition<u64, &[u8]> = TableDefinition::new("blocks");
    const ALLOWANCE: usize = 256;
    let (path, db, read_pages, _) = page_store("looks-within-allowance");
    // A value of 5,000 bytes takes a leaf of two pages, one of 12,000 bytes a leaf of four; each
    // begins with its table's mark and its key. A leaf larger than a page is never read by a walk
    // that does not move it, so the walk's reads are its branch pages.
    let value = |mark: u8, key: u64, len: usize| {
        let mut value = [[mark; 8], key.to_le_bytes()].concat();
        value.resize(len, mark);
        value
    };
    let put = |table, len, mark, keys: Range<u64>| {
        commit(&db, |write| {
            let mut open = write.open_table(table).unwrap();
            for key in keys {
                open.insert(key, value(mark, key, len).as_slice()).unwrap();
            }
        })
    };
    put(PAIRS, 5000, 0xAA, 0..2000);
    put(BLOCKS, 12000, 0xBB, 0..800);
    // Each leaf's place, as a page of the file less its header pages, by its mark and key
    let places = || {
        let file = std::fs::read(&path).unwrap();
        let header = u32::from_le_bytes(file[16..20].try_into().unwrap()) as usize;
        let mut places = BTreeMap::new();
        for (at, page) in file.chunks_exact(4096).skip(1 + header).enumerate() {
            for mark in [0xAA, 0xBB] {
                if let Some(i) = page.windows(8).position(|w| w == [mark; 8]) {
                    let key = u64::from_le_bytes(page[i + 8..i + 16].try_into().unwrap());
                    places.entry((mark, key)).or_insert(at as u64);
                }
            }
        }
        places
    };
    // The pairs in the low half of each aligned run of four freed: the free pages below the
    // blocks are pairs, and no run of four is free
    let low: Vec<u64> = places()
        .into_iter()
        .filter(|&((mark, _), at)| mark == 0xAA && at.is_multiple_of(4))
        .map(|((_, key), _)| key)
        .collect();
    commit(&db, |write| {
        let mut open = write.open_table(PAIRS).unwrap();
        for key in low {
            open.remove(key).unwrap();
        }
    });
    drain(&db, 2);
    let (free, total, _, _) = db.begin_write().unwrap().compaction_state().unwrap();
    let cut = total - free;
    let past = places()
        .into_iter()
        .filter(|&((mark, _), at)| mark == 0xBB && at >= cut)
        .count() as u64;
    assert!(
        past > ALLOWANCE as u64,
        "setup: {past} blocks of four pages lie past the {cut} pages in use"
    );
    let (mut steps, mut looked) = (0, 0);
    loop {
        steps += 1;
        assert!(steps < 10_000, "the pass ends");
        let mut write = db.begin_write().unwrap();
        let place = write.compaction_position(false).unwrap().0;
        let before = read_pages.load(Relaxed);
        let (step, _) = write
            .compact_pages_choosing(ALLOWANCE, place.as_deref(), 0, 0, &mut false)
            .unwrap();
        let file_reads = read_pages.load(Relaxed) - before;
        write.prepare_compaction_commit().unwrap();
        write.commit().unwrap();
        // A later step also releases what the one before freed, within an allowance of its own
        assert!(
            step.read + step.written <= ALLOWANCE as u64
                && (steps > 1 || file_reads <= ALLOWANCE as u64),
            "step {steps} worked past its allowance: {step:?}, {file_reads} reads of the file"
        );
        looked += step.read.saturating_sub(file_reads);
        if step.ended {
            break;
        }
    }
    assert!(
        looked >= past,
        "the pass counted {looked} reads beyond those of the file, fewer than the {past} blocks it looked under"
    );
}

/// A program is promised that a compaction step whose transaction is aborted, or dropped after
/// a refusal, leaves the pass as if it never ran: a pass that runs and aborts a step before each
/// step it commits takes the same steps, to the same file length, as one that only commits them,
/// on a store whose pass clears the run under a block at the tail and cuts the tail.
#[test]
fn an_aborted_step_leaves_the_pass_as_if_it_never_ran() {
    const BLOCK: TableDefinition<u64, &[u8]> = TableDefinition::new("block");
    for allowance in [256usize, 4] {
        let (path, db, _, _) = page_store(&format!("aborted-step-{allowance}"));
        // One-page rows, a block of 64 pages past them, then every other row freed: the free
        // pages below the block are single, so it has no place below until a run is cleared
        commit(&db, |write| fill(write, ROWS, 0..300, &[7; 3000]));
        commit(&db, |write| fill(write, BLOCK, [0], &[0xB5; 200 << 10]));
        commit(&db, |write| remove(write, (0..300).step_by(2)));
        drain(&db, 2);
        drop(db);
        let copy = path.with_file_name("copy");
        std::fs::copy(&path, &copy).unwrap();
        let before = length(&path);
        let step = |db: &Database| {
            let mut write = db.begin_write().unwrap();
            let place = write.compaction_position(false).unwrap().0;
            let (step, _) = write
                .compact_pages_choosing(allowance, place.as_deref(), 0, 0, &mut false)
                .unwrap();
            write.prepare_compaction_commit().unwrap();
            (write, step)
        };
        let pass = |path: &Path, aborting: bool| {
            let backend = PlainFile::open(path, Vec::new());
            let db = manual_builder().create_with_backend(backend).unwrap();
            let mut steps: Vec<CompactionStep> = Vec::new();
            while steps.last().is_none_or(|s| !s.ended) {
                assert!(steps.len() < 10_000, "the pass ends");
                if aborting {
                    // Aborted, or dropped as the transaction of a refused step is
                    let (write, _) = step(&db);
                    if steps.len().is_multiple_of(2) {
                        write.abort().unwrap();
                    }
                }
                let (write, taken) = step(&db);
                write.commit().unwrap();
                steps.push(taken);
            }
            let read = db.begin_read().unwrap();
            let rows = read.open_table(ROWS).unwrap();
            assert_eq!(rows.len().unwrap(), 150, "every row left is kept");
            for (_, value) in rows.iter().unwrap().map(Result::unwrap) {
                assert_eq!(value.value(), &[7; 3000][..], "rows read back whole");
            }
            let block = read.open_table(BLOCK).unwrap();
            assert_eq!(
                block.get(0).unwrap().unwrap().value(),
                &[0xB5; 200 << 10][..],
                "the block reads back whole"
            );
            (steps, length(path))
        };
        let plain = pass(&path, false);
        assert!(
            plain.1 < before,
            "setup: allowance {allowance}: the pass clears the run under the block and cuts the tail"
        );
        assert_eq!(
            pass(&copy, true),
            plain,
            "allowance {allowance}: a pass with aborted steps differs from one without"
        );
    }
}

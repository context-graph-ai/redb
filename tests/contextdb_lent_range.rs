//! `lent_range` walks a table forward and lends each pair as `Range::next_lent` does, with both
//! ends found when the walk is made. It gives exactly the pairs `range` gives, asks the heap for
//! nothing to hold its ends and nothing for each pair it lends.
#![cfg(unix)]

use redb::{
    BackendError, Database, LentRange, ReadOnlyDatabase, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, StorageBackend, StorageError, TableDefinition,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, Shape, body, commit_rows, folder, key, shapes, value, writer};
use counting_allocator::allocations_during;
use plain_file::{PlainFile, Watch};

/// Enough pairs, at this length of value, for a tree of three levels: leaves under more than one
/// branch below the root.
const PAIRS: u64 = 3_000;
const BODY: usize = 200;
const LEAF: u8 = 1;
/// The kind of a leaf whose keys share leading bytes it keeps once (`SHARING_LEAF` in the library).
const SHARING_LEAF: u8 = 0x81;
const BRANCH: u8 = 2;
const PAGE: u64 = 4096;

/// A table small enough that its root is its one leaf.
const ONE_LEAF: TableDefinition<&[u8], &[u8]> = TableDefinition::new("one leaf");

type Bytes = TableDefinition<'static, &'static [u8], &'static [u8]>;
type Model = BTreeMap<Vec<u8>, Vec<u8>>;
type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
type Ends<'b> = (Bound<&'b [u8]>, Bound<&'b [u8]>);

/// Writes these keys, each with its body, 1,000 to a commit, and returns what the table holds.
fn commit_keys(db: &Database, table: Bytes, keys: impl Iterator<Item = Vec<u8>>) -> Model {
    let model: Model = keys.map(|k| (k.clone(), body(&k, BODY))).collect();
    let all: Vec<_> = model.iter().collect();
    for batch in all.chunks(1000) {
        let write = db.begin_write().unwrap();
        let mut open = write.open_table(table).unwrap();
        for (k, v) in batch {
            open.insert(k.as_slice(), v.as_slice()).unwrap();
        }
        drop(open);
        write.commit().unwrap();
    }
    model
}

/// The file opened with no cache, so every page a call needs is read from the file and noted.
fn uncached(file: PlainFile, verify: bool) -> (Database, Arc<Watch>) {
    let watch = file.watch.clone();
    let mut builder = Database::builder();
    builder.set_cache_size(0);
    builder.set_verify_on_read(verify);
    (builder.create_with_backend(file).unwrap(), watch)
}

/// The file pages `work` reads.
fn pages_read(watch: &Watch, work: impl FnOnce()) -> BTreeSet<u64> {
    *watch.read.lock().unwrap() = Some(BTreeSet::new());
    work();
    watch.read.lock().unwrap().take().unwrap()
}

/// The branch pages and the one leaf among `pages`, told apart by the kind byte each begins with.
fn branches_and_leaf(file: &[u8], pages: &BTreeSet<u64>) -> (BTreeSet<u64>, u64) {
    let of = |kinds: &[u8]| -> BTreeSet<u64> {
        let kind_of = |p: &u64| kinds.contains(&file[(p * PAGE) as usize]);
        pages.iter().copied().filter(kind_of).collect()
    };
    let leaves = of(&[LEAF, SHARING_LEAF]);
    assert_eq!(leaves.len(), 1, "a read of one key reads one leaf");
    (of(&[BRANCH]), leaves.into_iter().next().unwrap())
}

/// For each key of `model`, in order, the branches read to reach it below the root, and its leaf.
fn layout(path: &Path, table: Bytes, model: &Model) -> Vec<(BTreeSet<u64>, u64)> {
    let (db, watch) = uncached(PlainFile::open(path, Vec::new()), false);
    let file = std::fs::read(path).unwrap();
    let read = db.begin_read().unwrap();
    let open = read.open_table(table).unwrap();
    model
        .keys()
        .map(|k| {
            let pages = pages_read(&watch, || {
                open.get(k.as_slice()).unwrap().expect("a stored key");
            });
            branches_and_leaf(&file, &pages)
        })
        .collect()
}

/// A store of both shapes and of a table of one leaf, with what each holds and, for the two
/// shapes, the place of each key in its tree.
struct Store {
    db: Database,
    shapes: Vec<(Shape, Model)>,
    layouts: Vec<Vec<(BTreeSet<u64>, u64)>>,
    one_leaf: Model,
}

fn store(name: &str) -> Store {
    let path: PathBuf = folder(name).join("data");
    let db = writer(&path);
    let shaped: Vec<_> = shapes()
        .into_iter()
        .map(|shape| (shape, commit_keys(&db, shape.1, (0..PAIRS).map(shape.2))))
        .collect();
    let one_leaf = commit_keys(&db, ONE_LEAF, (0..5).map(key));
    drop(db);
    let layouts: Vec<_> = shaped
        .iter()
        .map(|((_, table, _), model)| layout(&path, *table, model))
        .collect();
    for (((said, ..), _), places) in shaped.iter().zip(&layouts) {
        let leaves: BTreeSet<_> = places.iter().map(|p| p.1).collect();
        let branches: BTreeSet<_> = places.iter().map(|p| p.0.clone()).collect();
        assert!(
            leaves.len() > 2 && branches.len() > 1,
            "the {said} table has leaves under more than one branch, so a walk can cross a leaf's end and a branch's"
        );
    }
    let db = writer(&path);
    let read = db.begin_read().unwrap();
    let stats = read.open_table(ONE_LEAF).unwrap().stats().unwrap();
    assert!(
        stats.leaf_pages() == 1 && stats.branch_pages() == 0,
        "the small table is one leaf, which is its root"
    );
    drop(read);
    Store {
        db,
        shapes: shaped,
        layouts,
        one_leaf,
    }
}

/// The ends a generated range is made of: before every key, a head shorter than the keys, the
/// first keys, the last key of a leaf, of a branch and of the table with the key after each and a
/// bound between them that is no key, a bound one byte short of a stored key, and past every key.
fn marks(model: &Model, places: &[(BTreeSet<u64>, u64)]) -> Vec<Vec<u8>> {
    let keys: Vec<&Vec<u8>> = model.keys().collect();
    let (mid, last) = (keys.len() / 2, keys.len() - 1);
    let leaf_end = (0..last).find(|&i| places[i].1 != places[i + 1].1).unwrap();
    let branch_end = (0..last).find(|&i| places[i].0 != places[i + 1].0).unwrap();
    let mut marks = vec![Vec::new(), keys[0][..1].to_vec(), keys[mid][..3].to_vec()];
    for i in [
        0,
        1,
        leaf_end,
        leaf_end + 1,
        branch_end,
        branch_end + 1,
        mid,
        last,
    ] {
        marks.push(keys[i].clone());
    }
    for i in [leaf_end, branch_end, last] {
        marks.push([&keys[i][..], &[0]].concat());
    }
    marks.push(keys[mid][..keys[mid].len() - 1].to_vec());
    marks.push(vec![0xff; 4]);
    marks
}

/// What the model holds between these ends; nothing when the ends are reversed or meet outside
/// both.
fn inside(model: &Model, (low, high): Ends<'_>) -> Pairs {
    let ordered = match (low, high) {
        (Unbounded, _) | (_, Unbounded) => true,
        (Included(a), Included(b)) => a <= b,
        (Included(a) | Excluded(a), Included(b) | Excluded(b)) => a < b,
    };
    if !ordered {
        return Vec::new();
    }
    model
        .range::<[u8], _>((low, high))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn lent_pairs(mut walk: LentRange<'_, &'static [u8], &'static [u8]>) -> Pairs {
    let mut pairs = Vec::new();
    while let Some((k, v)) = walk.next_lent().unwrap() {
        pairs.push((k.to_vec(), v.to_vec()));
    }
    assert!(
        walk.next_lent().unwrap().is_none(),
        "asking again after the end still answers no pair"
    );
    pairs
}

fn range_pairs(range: redb::Range<'_, &'static [u8], &'static [u8]>) -> Pairs {
    range
        .map(|e| {
            let (k, v) = e.unwrap();
            (k.value().to_vec(), v.value().to_vec())
        })
        .collect()
}

fn kinds(b: &[u8]) -> [Bound<&[u8]>; 3] {
    [Included(b), Excluded(b), Unbounded]
}

/// Every range of every two marks, with each kind of end on each side, reversed ones included:
/// the lent walk gives exactly the pairs `range` gives, which are the pairs the model holds there.
fn check_ranges(
    said: &str,
    model: &Model,
    marks: &[Vec<u8>],
    lent: impl Fn(Ends<'_>) -> Pairs,
    range: impl Fn(Ends<'_>) -> Pairs,
) {
    for a in marks {
        for b in marks {
            for low in kinds(a) {
                for high in kinds(b) {
                    let ends = (low, high);
                    let (got, upstream) = (lent(ends), range(ends));
                    assert!(
                        got == upstream,
                        "{said}: the lent walk from {low:?} to {high:?} gives the pairs range gives: {} against {}",
                        got.len(),
                        upstream.len()
                    );
                    assert!(
                        got == inside(model, ends),
                        "{said}: the walk from {low:?} to {high:?} gives every stored pair inside both ends, in order, whole"
                    );
                }
            }
        }
    }
}

#[test]
fn a_lent_walk_gives_every_pair_between_its_bounds_in_order() {
    let store = store("lent-walk-model");
    for (((said, table, make), model), places) in store.shapes.iter().zip(&store.layouts) {
        let marks = marks(model, places);
        let read = store.db.begin_read().unwrap();
        let open = read.open_table(*table).unwrap();
        check_ranges(
            &format!("{said}, read"),
            model,
            &marks,
            |ends| lent_pairs(open.lent_range::<&[u8]>(ends).unwrap()),
            |ends| range_pairs(open.range(ends).unwrap()),
        );
        drop((open, read));

        // Inside a write, over a tree this transaction has changed, read through a peeked table.
        let write = store.db.begin_write().unwrap();
        let mut changed = model.clone();
        let added = make(PAIRS);
        write
            .open_table(*table)
            .unwrap()
            .insert(added.as_slice(), body(&added, BODY).as_slice())
            .unwrap();
        changed.insert(added.clone(), body(&added, BODY));
        let open = write.peek_table(*table).unwrap();
        check_ranges(
            &format!("{said}, written"),
            &changed,
            &marks,
            |ends| lent_pairs(open.lent_range::<&[u8]>(ends).unwrap()),
            |ends| range_pairs(open.range(ends).unwrap()),
        );
        drop(open);
        write.abort().unwrap();
    }

    let keys: Vec<Vec<u8>> = store.one_leaf.keys().cloned().collect();
    let mut marks = vec![Vec::new(), vec![0xff; 4], [&keys[2][..], &[0]].concat()];
    marks.extend(keys.iter().cloned());
    let read = store.db.begin_read().unwrap();
    let open = read.open_table(ONE_LEAF).unwrap();
    check_ranges(
        "a tree of one leaf",
        &store.one_leaf,
        &marks,
        |ends| lent_pairs(open.lent_range::<&[u8]>(ends).unwrap()),
        |ends| range_pairs(open.range(ends).unwrap()),
    );
}

/// Heap requests made while the walk over `ends` is made, and while it is made and lends its
/// first two pairs, and while it is made and lends every pair. A leaf keeps its first key whole,
/// so the second pair is where the walk's one key buffer is first needed. The table's pages are
/// read once before, so no count holds a page read from the file.
fn heap_requests(
    open: &redb::ReadOnlyTable<&'static [u8], &'static [u8]>,
    ends: Ends<'_>,
) -> (u64, u64, u64) {
    for entry in open.iter().unwrap() {
        entry.unwrap();
    }
    let made = allocations_during(|| drop(open.lent_range::<&[u8]>(ends).unwrap()));
    let first = allocations_during(|| {
        let mut walk = open.lent_range::<&[u8]>(ends).unwrap();
        walk.next_lent().unwrap();
        walk.next_lent().unwrap();
    });
    let mut lent = 0;
    let every = allocations_during(|| {
        let mut walk = open.lent_range::<&[u8]>(ends).unwrap();
        while walk.next_lent().unwrap().is_some() {
            lent += 1;
        }
    });
    assert!(lent > 1, "the walk lends more than one pair");
    (made, first, every)
}

#[test]
fn a_lent_walk_asks_the_heap_nothing_for_its_ends_and_nothing_per_pair() {
    let store = store("lent-walk-heap");
    let read = store.db.begin_read().unwrap();
    for (((said, table, _), model), places) in store.shapes.iter().zip(&store.layouts) {
        let open = read.open_table(*table).unwrap();
        let keys: Vec<&Vec<u8>> = model.keys().collect();
        // Six keys of one leaf: ranges among them end inside that leaf, before its last key.
        let i = (0..keys.len() - 5)
            .find(|&i| (i..i + 5).all(|j| places[j].1 == places[j + 1].1))
            .unwrap();
        for ends in [
            (Included(&keys[i][..]), Included(&keys[i + 4][..])),
            (Excluded(&keys[i][..]), Excluded(&keys[i + 5][..])),
        ] {
            let (made, first, every) = heap_requests(&open, ends);
            assert_eq!(
                made, 0,
                "{said}: a walk whose ends lie in one leaf is made with no heap request: the ends are the caller's bytes and nothing else is kept ({ends:?})"
            );
            assert_eq!(
                every, first,
                "{said}: lending every pair of a one-leaf walk asks the heap no more than lending the first two ({ends:?})"
            );
        }

        // Across every leaf: the bounded walk costs what the walk with no ends costs.
        let between = [&keys[0][..], &[0]].concat();
        let (unbounded, ..) = heap_requests(&open, (Unbounded, Unbounded));
        for ends in [
            (Included(&keys[0][..]), Included(&keys[keys.len() - 2][..])),
            (Excluded(&between[..]), Excluded(&[0xff; 4][..])),
        ] {
            let (made, first, every) = heap_requests(&open, ends);
            assert_eq!(
                made, unbounded,
                "{said}: a walk across leaves asks the heap no more for its two ends than a walk with none: the ends are not copied ({ends:?})"
            );
            assert_eq!(
                every,
                first,
                "{said}: lending all {} pairs across every leaf asks the heap no more than lending the first two: nothing per pair and nothing per leaf ({ends:?})",
                keys.len() - 2
            );
        }
    }

    let open = read.open_table(ONE_LEAF).unwrap();
    let keys: Vec<&Vec<u8>> = store.one_leaf.keys().collect();
    for ends in [
        (Unbounded, Unbounded),
        (Included(&keys[1][..]), Excluded(&keys[4][..])),
        (Included(b"".as_slice()), Included(&[0xff; 4][..])),
    ] {
        let (made, first, every) = heap_requests(&open, ends);
        assert_eq!(
            made, 0,
            "a walk over a tree of one leaf is made with no heap request ({ends:?})"
        );
        assert_eq!(
            every, first,
            "lending every pair of a tree of one leaf asks the heap no more than lending the first two ({ends:?})"
        );
    }
}

const ROW_COUNT: u64 = 3_000;

/// A store of rows 1 to `ROW_COUNT`, a tree of three levels.
fn rows_store(name: &str) -> PathBuf {
    let path = folder(name).join("data");
    commit_rows(&writer(&path), 1..=ROW_COUNT, 1);
    path
}

/// For each of these rows, the branches read to reach it below the root, and its leaf.
fn places_of_rows(path: &Path, rows: &[u64]) -> Vec<(BTreeSet<u64>, u64)> {
    let (db, watch) = uncached(PlainFile::open(path, Vec::new()), false);
    let file = std::fs::read(path).unwrap();
    let read = db.begin_read().unwrap();
    let open = read.open_table(ROWS).unwrap();
    rows.iter()
        .map(|&row| {
            let pages = pages_read(&watch, || {
                open.get(row).unwrap().expect("a stored row");
            });
            branches_and_leaf(&file, &pages)
        })
        .collect()
}

/// The leaf that holds `row`, and the first row it holds.
fn leaf_holding(path: &Path, row: u64) -> (u64, u64) {
    let window: Vec<u64> = (row - 40..=row).collect();
    let places = places_of_rows(path, &window);
    let leaf = places.last().unwrap().1;
    let at = places.iter().position(|p| p.1 == leaf).unwrap();
    assert!(at > 0, "a leaf of these rows holds fewer than 40");
    (leaf, window[at])
}

/// The rows a walk lends until it ends or errs, and its error.
fn walk_rows(
    walk: &mut LentRange<'_, u64, &'static [u8]>,
) -> (Vec<(u64, Vec<u8>)>, Option<StorageError>) {
    let mut lent = Vec::new();
    loop {
        match walk.next_lent() {
            Ok(Some((k, v))) => lent.push((k, v.to_vec())),
            Ok(None) => return (lent, None),
            Err(error) => return (lent, Some(error)),
        }
    }
}

/// A program is promised that damage on the way to either end of a walk is reported when the walk
/// is made, reading only the pages on the way to its two ends. Here the damage is in the branch
/// above the last row only, far from the first.
#[test]
fn a_lent_walk_reports_damage_under_its_far_end_when_it_is_made() {
    let path = rows_store("lent-walk-far-damage");
    let places = places_of_rows(&path, &[1, ROW_COUNT]);
    let ((start_branches, start_leaf), (far_branches, _)) = (&places[0], &places[1]);
    let far: Vec<u64> = far_branches.difference(start_branches).copied().collect();
    assert_eq!(
        far.len(),
        1,
        "the first row and the last lie under different branches below the root"
    );
    // A byte of the branch's record of its first child's checksum: where the branch leads is
    // unchanged, so only the check of the branch against its parent sees the damage.
    let (db, watch) = uncached(PlainFile::open(&path, vec![far[0] * PAGE + 8]), true);
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    let mut made = None;
    let pages = pages_read(&watch, || {
        made = Some(table.lent_range(1..=ROW_COUNT).map(drop));
    });
    assert!(
        matches!(made, Some(Err(StorageError::Corrupted(_)))),
        "making the walk reports the damaged branch under its far end as damage: {made:?}"
    );
    let on_the_way: BTreeSet<u64> = start_branches
        .iter()
        .chain(&far)
        .copied()
        .chain([*start_leaf])
        .collect();
    assert!(
        pages.is_subset(&on_the_way),
        "making the walk reads the pages on the way to its two ends and no leaf between them: read {pages:?}, on the way {on_the_way:?}"
    );
    // The damage lies away from the start: range, which reads as it walks, lends the first row.
    let first = table.range(1..=ROW_COUNT).unwrap().next().unwrap().unwrap();
    assert_eq!(first.0.value(), 1, "the start of the range is sound");
}

/// A program that asks for the check on read is promised that a walk refuses a page whose bytes
/// do not match the checksum its parent holds.
#[test]
fn a_lent_walk_honours_verify_on_read() {
    let path = rows_store("lent-walk-verify");
    let middle = ROW_COUNT / 2;
    let (leaf, first) = leaf_holding(&path, middle);
    let file = std::fs::read(&path).unwrap();
    let stored = value(middle, 1);
    let page = &file[(leaf * PAGE) as usize..((leaf + 1) * PAGE) as usize];
    let at = page
        .windows(stored.len())
        .position(|w| w == stored.as_slice())
        .expect("the row's value is in its leaf");
    let damaged = vec![leaf * PAGE + (at + stored.len() / 2) as u64];

    let (db, _) = uncached(PlainFile::open(&path, damaged.clone()), false);
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    let (lent, error) = walk_rows(&mut table.lent_range(1..=ROW_COUNT).unwrap());
    assert!(
        error.is_none() && lent.len() as u64 == ROW_COUNT,
        "with no check asked for, the damaged byte is inside a value and the walk lends every row"
    );
    assert!(
        lent[(middle - 1) as usize].1 != stored,
        "the damage reaches the walk: unchecked, the row comes back with its flipped byte"
    );
    drop((table, read, db));

    let (db, _) = uncached(PlainFile::open(&path, damaged), true);
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    let (lent, error) = walk_rows(&mut table.lent_range(1..=ROW_COUNT).unwrap());
    assert!(
        matches!(error, Some(StorageError::Corrupted(_))),
        "with the check asked for, the step onto the damaged leaf is refused as damage: {error:?}"
    );
    assert!(
        lent == common::rows_at(1..=first - 1, 1),
        "every row before the damaged leaf is lent, whole and in order, and none of the damaged leaf"
    );
}

/// A file whose read of the page at `at` fails once, and which keeps the handle after a failure.
#[derive(Debug)]
struct FailsOnce {
    file: PlainFile,
    at: Arc<AtomicU64>,
}

impl StorageBackend for FailsOnce {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        if self
            .at
            .compare_exchange(offset, u64::MAX, Relaxed, Relaxed)
            .is_ok()
        {
            return Err(std::io::Error::other("the drive failed one read").into());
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

/// A program is promised that once a step of a walk fails, the walk keeps failing even when the
/// drive answers again: it never skips the leaf it could not read and never claims an end.
#[test]
fn a_lent_walk_that_fails_a_step_keeps_failing() {
    let path = rows_store("lent-walk-latch");
    let (leaf, first) = leaf_holding(&path, ROW_COUNT / 2);
    let at = Arc::new(AtomicU64::new(u64::MAX));
    let file = FailsOnce {
        file: PlainFile::open(&path, Vec::new()),
        at: at.clone(),
    };
    let mut builder = Database::builder();
    builder.set_cache_size(0);
    let db = builder.create_with_backend(file).unwrap();
    let read = db.begin_read().unwrap();
    let table = read.open_table(ROWS).unwrap();
    let mut walk = table.lent_range(1..=ROW_COUNT).unwrap();
    at.store(leaf * PAGE, Relaxed);
    let (lent, error) = walk_rows(&mut walk);
    assert!(
        matches!(error, Some(StorageError::Io(_))),
        "the failed read of the leaf is returned as the drive's error: {error:?}"
    );
    assert_eq!(
        at.load(Relaxed),
        u64::MAX,
        "the read that failed was the leaf's"
    );
    assert!(
        lent == common::rows_at(1..=first - 1, 1),
        "every row before the unread leaf is lent, whole and in order"
    );
    for call in 1..=3 {
        assert!(
            walk.next_lent().is_err(),
            "call {call} after the failed step errs, though the drive answers again"
        );
    }
    let (again, error) = walk_rows(&mut table.lent_range(1..=ROW_COUNT).unwrap());
    assert!(
        error.is_none() && again.len() as u64 == ROW_COUNT,
        "the failure is the walk's own: a new walk over the same handle lends every row"
    );
}

const LOOPED: TableDefinition<u64, u64> = TableDefinition::new("t");

/// Points every child of the branch at `offset` back at the branch itself, so a descent through
/// it never reaches a leaf.
fn loop_branch(data: &mut [u8], offset: usize) {
    let region_header_pages = u64::from(u32::from_le_bytes(data[16..20].try_into().unwrap()));
    let region_data_pages = u64::from(u32::from_le_bytes(data[20..24].try_into().unwrap()));
    let region_size = (region_header_pages + region_data_pages) * PAGE;
    let relative = offset as u64 - PAGE;
    let itself = ((relative / region_size) << 20) | ((relative % region_size) / PAGE);
    let page = &mut data[offset..offset + PAGE as usize];
    let keys = u16::from_le_bytes([page[2], page[3]]) as usize;
    let children = 8 + 16 * (keys + 1);
    for child in 0..=keys {
        let at = children + 8 * child;
        page[at..at + 8].copy_from_slice(&itself.to_le_bytes());
    }
}

/// A program is promised that a walk over a tree deeper than the library's limit, here a branch
/// that leads back to itself, is refused as damage when it is made, never followed without end.
#[test]
fn a_lent_walk_over_a_tree_deeper_than_the_limit_is_refused() {
    let path = folder("lent-walk-depth").join("data");
    let db = Database::create(&path).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(LOOPED).unwrap();
        for i in 0..5_000u64 {
            table.insert(i, i).unwrap();
        }
    }
    write.commit().unwrap();
    drop(db);
    let pristine = std::fs::read(&path).unwrap();
    let opens = |data: &[u8]| {
        std::fs::write(&path, data).unwrap();
        let Ok(db) = ReadOnlyDatabase::open(&path) else {
            return false;
        };
        let Ok(read) = db.begin_read() else {
            return false;
        };
        read.open_table(LOOPED).is_ok()
    };
    // Every branch the table's open does not walk, looped back on itself at once.
    let mut data = pristine.clone();
    let mut looped = 0;
    for offset in (PAGE as usize..=pristine.len() - PAGE as usize).step_by(PAGE as usize) {
        let page = &pristine[offset..offset + PAGE as usize];
        let keys = u16::from_le_bytes([page[2], page[3]]) as usize;
        if page[0] != BRANCH || keys == 0 || 8 + 24 * (keys + 1) > PAGE as usize {
            continue;
        }
        let mut one = pristine.clone();
        loop_branch(&mut one, offset);
        if opens(&one) {
            loop_branch(&mut data, offset);
            looped += 1;
        }
    }
    assert!(looped > 0, "a branch of the table was looped");
    std::fs::write(&path, &data).unwrap();
    let db = ReadOnlyDatabase::open(&path).unwrap();
    let read = db.begin_read().unwrap();
    let table = read.open_table(LOOPED).unwrap();
    for (said, made) in [
        ("with no ends", table.lent_range::<u64>(..).map(drop)),
        (
            "from one row to another",
            table.lent_range(10..=4_000u64).map(drop),
        ),
        ("inside one leaf", table.lent_range(10..=11u64).map(drop)),
    ] {
        assert!(
            matches!(made, Err(StorageError::Corrupted(_))),
            "a walk {said} over a looped branch is refused as damage when made: {made:?}"
        );
    }
}

/// A program is promised that a table read inside a write counts as open while a lent walk taken
/// from it lives, as it does for the table itself.
#[test]
fn a_lent_walk_kept_from_a_peeked_table_keeps_it_counted_as_open() {
    let path = folder("lent-walk-peeked").join("data");
    let db = writer(&path);
    commit_rows(&db, 1..=10, 1);
    let write = db.begin_write().unwrap();
    let peeked = write.peek_table(ROWS).unwrap();
    let mut walk = peeked.lent_range::<u64>(..).unwrap();
    drop(peeked);
    assert!(
        matches!(
            write.open_table(ROWS),
            Err(redb::TableError::TableAlreadyOpen(..))
        ),
        "open_table is refused while a walk from the peeked table lives"
    );
    assert_eq!(
        walk.next_lent().unwrap().map(|(k, _)| k),
        Some(1),
        "the kept walk still reads the table it was taken from"
    );
    drop(walk);
    assert!(
        write.open_table(ROWS).is_ok(),
        "open_table goes on once the walk is dropped"
    );
    write.abort().unwrap();

    let write = db.begin_write().unwrap();
    let peeked = write.peek_table(ROWS).unwrap();
    let walk = peeked.lent_range::<u64>(..).unwrap();
    drop(peeked);
    assert!(
        matches!(write.commit(), Err(redb::CommitError::TransactionPoisoned)),
        "commit is refused while a walk from the peeked table lives"
    );
    drop(walk);
}

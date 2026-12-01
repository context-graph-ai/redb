//! Where a leaf is cut and joined: a table written in key order, in runs, backwards or at random
//! has full leaves, a run of removals beside another run sends no page again, and every pair comes
//! back whole and in order after cuts, joins, deletes, `extract_if` and `retain_in`.
#![cfg(unix)]

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{SLICES, assert_slices_are, body, commit, commit_slices, folder, key, writer};
use plain_file::PlainFile;

#[test]
fn a_table_written_in_key_order_has_full_leaves_and_every_pair_whole() {
    // 16,000 keys of 40 bytes, 8 bytes each; a leaf has 4 header bytes and 8 a pair: 73 pairs.
    const PAIRS: u64 = 16_000;
    let whole = PAIRS.div_ceil(4092 / (40 + 8 + 8));
    let numbers = |f: fn(u64) -> u64| (0..PAIRS).map(f).collect::<Vec<_>>();
    let (ordered, random) = (numbers(|i| i), numbers(|i| i * 7919 % PAIRS));
    let runs = numbers(|i| i / 50 % 20 * 1_000_000 + i / 1000 * 50 + i % 50);
    let falling = numbers(|i| (19 - i / 800) * 1_000_000 + i % 800);
    // Runs: twenty of 800 keys, 50 a round. Shared bytes kept once take at most 67% of the
    // leaves whole keys would; random arrival (near 69% full under any cut): 145%.
    let names = ["ordered", "runs", "falling", "random"];
    for (name, order) in names.into_iter().zip([ordered, runs, falling, random]) {
        let most = whole * if name == "random" { 145 } else { 67 } / 100;
        let path = folder(&format!("a-table-written-{name}")).join("data");
        let db = writer(&path);
        commit_slices(&db, &order, 8);
        let mut want: BTreeSet<Vec<u8>> = order.iter().map(|&n| key(n)).collect();
        let leaves = db.begin_write().unwrap().stats().unwrap().leaf_pages();
        assert!(
            leaves <= most,
            "{name}: {leaves} leaves, at most {most}: a leaf is cut where the keys that were just inserted end, so a table written in key order has full leaves"
        );
        assert_slices_are(&db, &want, 8);
        // Deletes run last to first; one block is cut to ten keys (`at % 100`), so its leaves
        // fall under a third and join others; new keys come in between.
        let block = want.iter().nth(want.len() / 2).unwrap()[..36].to_vec();
        let write = db.begin_write().unwrap();
        let mut table = write.open_table(SLICES).unwrap();
        for (at, key) in want.clone().iter().enumerate().rev() {
            if at % 7 == 3 {
                let added = [&**key, b"m"].concat();
                table.insert(&*added, &*body(&added, 8)).unwrap();
                want.insert(added);
            }
            if [at % 50 < 20, at % 100 != 0][key.starts_with(&block) as usize] {
                table.remove(&**key).unwrap();
                want.remove(key);
            }
        }
        drop(table);
        write.commit().unwrap();
        assert_slices_are(&db, &want, 8);
        // `extract_if` from a 4-byte bound, `retain_in` between 3 and 20 bytes.
        let pick = |n| want.iter().nth(want.len() / n).unwrap();
        let (low, high) = (pick(3)[..4].to_vec(), pick(2)[..20].to_vec());
        let (near, held) = (low[..3].to_vec(), want.clone());
        let gone = |k: &[u8]| k[k.len() - 1].is_multiple_of(3);
        let seen = |by: &str, k: &[u8]| assert!(held.contains(k), "{by} gave {k:?}, no stored key");
        let write = db.begin_write().unwrap();
        let mut table = write.open_table(SLICES).unwrap();
        let out = table.extract_if(&*low.., |k, _| (seen("extract_if", k), gone(k)).1);
        out.unwrap().for_each(|entry| drop(entry.unwrap()));
        want.retain(|k| *k < low || !gone(k));
        let kept = table.retain_in(&*near..&*high, |k, _| (seen("retain_in", k), !gone(k)).1);
        kept.unwrap();
        want.retain(|k| !(*k >= near && *k < high && gone(k)));
        drop(table);
        write.commit().unwrap();
        assert_slices_are(&db, &want, 8);
        drop(db);
        assert_slices_are(&writer(&path), &want, 8);
    }
    // 195 removals in key order beside a leaf of another run: no join may send pages again.
    let file = PlainFile::open(&folder("removals-in-key-order").join("data"), Vec::new());
    let sent = file.sent.clone();
    let db = Database::builder().create_with_backend(file).unwrap();
    let key = |c: u8, n: u32| [&[c; 57][..], format!("{n:03}").as_bytes()].concat();
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(SLICES).unwrap();
    for (c, count) in [(b'p', 150), (b'q', 200)] {
        (0..count).for_each(|n| drop(table.insert(&*key(c, n), &[][..])));
    }
    drop(table);
    write.commit().unwrap();
    let leaves = db.begin_write().unwrap().stats().unwrap().leaf_pages();
    assert_eq!(leaves, 2, "one leaf for each run");
    let mut bytes = Vec::new();
    for n in 0..195 {
        let (write, before) = (db.begin_write().unwrap(), sent.load(Relaxed));
        let _ = write.open_table(SLICES).unwrap().remove(&*key(b'q', n));
        write.commit().unwrap();
        bytes.push(sent.load(Relaxed) - before);
    }
    let sum = |r: std::ops::Range<usize>| bytes[r].iter().sum::<u64>();
    let (control, thin, early, last) = (sum(10..50), sum(90..130), sum(10..30), sum(175..195));
    let said = format!("control {control}, thin {thin}, early {early}, last {last} bytes sent");
    assert!(
        thin <= control + 32_768 && last <= early + 32_768,
        "pages sent again: {said}"
    );
}

/// Pairs of a fixed 16 bytes: a leaf holds 4 header bytes and 255 of them in its 4,096.
const NUMBERS: TableDefinition<u64, u64> = TableDefinition::new("numbers");

/// Keys `0..pairs`, written in key order in one commit, so the left leaf is full.
fn numbers(path: &Path, pairs: u64) -> Database {
    let db = writer(path);
    commit(&db, |write| {
        let mut table = write.open_table(NUMBERS).unwrap();
        (0..pairs).for_each(|n| drop(table.insert(n, n * 3).unwrap()));
    });
    db
}

fn shape(db: &Database) -> (u64, u32) {
    let stats = db
        .begin_read()
        .unwrap()
        .open_table(NUMBERS)
        .unwrap()
        .stats();
    let stats = stats.unwrap();
    (stats.leaf_pages(), stats.tree_height())
}

fn remove_numbers(db: &Database, keys: std::ops::Range<u64>) {
    commit(db, |write| {
        let mut table = write.open_table(NUMBERS).unwrap();
        keys.for_each(|n| drop(table.remove(n).unwrap()));
    });
}

fn assert_numbers_are(db: &Database, keys: std::ops::Range<u64>) {
    let table = db.begin_read().unwrap().open_table(NUMBERS).unwrap();
    let got = table
        .iter()
        .unwrap()
        .map(|e| e.unwrap())
        .map(|(k, v)| (k.value(), v.value()));
    assert!(
        got.eq(keys.map(|n| (n, n * 3))),
        "every pair left reads back, in key order"
    );
}

#[test]
fn removals_that_thin_a_leaf_beside_a_full_one_leave_the_sibling_and_the_shape_as_they_were() {
    let path = folder("thin-beside-full").join("data");
    let db = numbers(&path, 510);
    assert_eq!(shape(&db), (2, 2), "510 pairs fill two leaves of 255");
    // The full right leaf in the file: a leaf page of 255 pairs whose first key is 255.
    let sibling = || {
        let file = std::fs::read(&path).unwrap();
        let first = |p: &[u8]| p[0] == 1 && p[2..4] == [255, 0] && p[4..12] == 255u64.to_le_bytes();
        file.chunks(4096).filter(|p| first(p)).count()
    };
    assert_eq!(sibling(), 1, "the right leaf is on one page");
    // 200 removals leave 55 pairs on the left: under a third of a page, and with the 255 of
    // its sibling more than one page holds, so the two are not joined.
    remove_numbers(&db, 0..200);
    assert_eq!(
        shape(&db),
        (2, 2),
        "a thin leaf that cannot join its full sibling stays a leaf of its own"
    );
    assert_eq!(
        sibling(),
        1,
        "the full sibling is not written again: the file holds no second copy of it"
    );
    assert_numbers_are(&db, 200..510);
}

#[test]
fn removals_that_thin_a_leaf_beside_one_with_room_join_them() {
    let db = numbers(&folder("thin-beside-room").join("data"), 355);
    assert_eq!(shape(&db).0, 2, "355 pairs take two leaves of at most 255");
    // 170 removals leave 85 on the left: under a third, and 185 with the sibling fit one page.
    remove_numbers(&db, 0..170);
    assert_eq!(
        shape(&db).0,
        1,
        "a thin leaf whose sibling has room for it is joined to it"
    );
    assert_numbers_are(&db, 170..355);
}

#[test]
fn a_removal_from_a_thin_leaf_beside_a_full_one_builds_no_page() {
    let db = numbers(&folder("thin-beside-full-cost").join("data"), 510);
    assert_eq!(shape(&db), (2, 2), "510 pairs fill two leaves of 255");
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(NUMBERS).unwrap();
    // The left leaf down to 80 pairs, thin; one removal on the right. Both leaves are now this
    // transaction's own, so a removal can change either in place.
    (0..175)
        .chain([509])
        .for_each(|n| drop(table.remove(n).unwrap()));
    let mut asked = |keys: std::ops::Range<u64>| {
        counting_allocator::allocations_during(|| {
            keys.for_each(|n| drop(table.remove(n).unwrap()));
        })
    };
    let enough = asked(479..509);
    let thin = asked(175..205);
    assert!(
        thin < enough + 30,
        "30 removals from a thin leaf beside a full one asked the heap {thin} times, from a leaf with enough pairs {enough}: \
         the thin leaf is changed in place as the other is, and neither it nor its parent is built on a new page, \
         which takes at least one request each"
    );
    drop(table);
    write.commit().unwrap();
    assert_numbers_are(&db, 205..479);
}

//! What the tests of this library share: folders of their own, one writer over a plain file,
//! rows that are a function of their number, and the table checks. Every row is a function of
//! its number, so a test never carries a number copied from a run.
#![allow(dead_code)]

use super::plain_file::PlainFile;
use redb::{
    AccessGuard, Database, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition,
};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const ROWS: TableDefinition<u64, &[u8]> = TableDefinition::new("rows");

/// An empty folder of this test's own, under the build's temporary one.
pub fn folder(test: &str) -> PathBuf {
    tempfile::Builder::new()
        .prefix(&format!("storage-{test}-"))
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .keep()
}

/// Opens the file as its one writer, without this library's lock on it.
pub fn writer(path: &Path) -> Database {
    Database::builder()
        .create_with_backend(PlainFile::open(path, Vec::new()))
        .unwrap()
}

/// The 200 bytes row `row` holds after it was written for the `version`th time.
pub fn value(row: u64, version: u64) -> Vec<u8> {
    format!("row {row:06} version {version:06} ")
        .into_bytes()
        .into_iter()
        .cycle()
        .take(200)
        .collect()
}

/// Writes these rows at this version in one commit.
pub fn commit_rows(db: &Database, rows: RangeInclusive<u64>, version: u64) {
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for row in rows {
            table.insert(row, value(row, version).as_slice()).unwrap();
        }
    }
    write.commit().unwrap();
}

/// Every row a reader sees, in key order.
pub fn rows_of(read: &ReadTransaction) -> Vec<(u64, Vec<u8>)> {
    let table = read.open_table(ROWS).unwrap();
    table
        .iter()
        .unwrap()
        .map(|entry| {
            let (key, value) = entry.unwrap();
            (key.value(), value.value().to_vec())
        })
        .collect()
}

/// These rows, all at one version.
pub fn rows_at(rows: RangeInclusive<u64>, version: u64) -> Vec<(u64, Vec<u8>)> {
    rows.map(|row| (row, value(row, version))).collect()
}

pub fn length(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

pub fn fill(
    write: &redb::WriteTransaction,
    definition: TableDefinition<u64, &[u8]>,
    rows: impl IntoIterator<Item = u64>,
    body: &[u8],
) {
    let mut table = write.open_table(definition).unwrap();
    for row in rows {
        table.insert(row, body).unwrap();
    }
}

pub fn commit(db: &Database, change: impl FnOnce(&redb::WriteTransaction)) {
    let write = db.begin_write().unwrap();
    change(&write);
    write.commit().unwrap();
}

pub fn remove(write: &redb::WriteTransaction, rows: impl IntoIterator<Item = u64>) {
    let mut table = write.open_table(ROWS).unwrap();
    for row in rows {
        table.remove(row).unwrap();
    }
}

/// Empty commits, so pages freed by earlier ones come back to the free list.
pub fn drain(db: &Database, count: usize) {
    for _ in 0..count {
        commit(db, |_| {});
    }
}

/// Index entries, which compare as their bytes.
pub const SLICES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("slices");

/// The key of number `n`: 33 bytes that every key of one million numbers begins with.
pub fn key(n: u64) -> Vec<u8> {
    let (group, place) = (n / 1_000_000, n % 1_000_000);
    format!("g{group:02}/index-entry-with-a-long-text/{place:07}").into_bytes()
}

pub fn body(key: &[u8], len: usize) -> Vec<u8> {
    key.iter().copied().cycle().take(len).collect()
}

/// Keys whose first byte differs from pair to pair, so a leaf's keys share no leading byte.
pub const SCATTERED: TableDefinition<&[u8], &[u8]> = TableDefinition::new("scattered");

pub fn scattered_key(n: u64) -> Vec<u8> {
    let mut key = vec![(n % 256) as u8];
    key.extend_from_slice(&(n / 256).to_le_bytes());
    key
}

/// A key shape: its name, its table, and the key of each number.
pub type Shape = (
    &'static str,
    TableDefinition<'static, &'static [u8], &'static [u8]>,
    fn(u64) -> Vec<u8>,
);

/// The two kinds of leaf a walk passes: keys whose long common start the leaf keeps once
/// (`key`), and keys with none.
pub fn shapes() -> [Shape; 2] {
    [
        ("shared prefix", SLICES, key),
        ("no shared prefix", SCATTERED, scattered_key),
    ]
}

/// Writes `len` bytes under the key of each of these numbers in this order, 1,000 to a commit.
pub fn commit_slices(db: &Database, order: &[u64], len: usize) {
    for batch in order.chunks(1000) {
        let write = db.begin_write().unwrap();
        let mut table = write.open_table(SLICES).unwrap();
        for &n in batch {
            let key = key(n);
            table.insert(&*key, &*body(&key, len)).unwrap();
        }
        drop(table);
        write.commit().unwrap();
    }
}

type Guard<'a> = AccessGuard<'a, &'static [u8]>;

pub fn name(entry: redb::Result<(Guard<'_>, Guard<'_>)>) -> Vec<u8> {
    entry.unwrap().0.value().to_vec()
}

/// Asserts no page is over 4,096 bytes and the table holds exactly `want`, `len` bytes each.
pub fn assert_slices_are(db: &Database, want: &BTreeSet<Vec<u8>>, len: usize) {
    let read = db.begin_read().unwrap();
    let table = read.open_table(SLICES).unwrap();
    let s = table.stats().unwrap();
    let bytes = s.stored_bytes() + s.metadata_bytes() + s.fragmented_bytes();
    let pages = s.leaf_pages() + s.branch_pages();
    assert_eq!(
        bytes,
        pages * 4096,
        "a page holds more than its 4,096 bytes"
    );
    assert_eq!(table.len().unwrap(), want.len() as u64, "pairs held");
    let (forward, back) = (table.iter().unwrap(), table.iter().unwrap().rev());
    assert!(
        forward.map(name).eq(want.iter().cloned()),
        "keys come back in order"
    );
    assert!(
        back.map(name).eq(want.iter().rev().cloned()),
        "keys come back in reverse order"
    );
    for (got, edge) in [(table.first(), want.first()), (table.last(), want.last())] {
        let got = got.unwrap().map(|(k, _)| k.value().to_vec());
        assert_eq!(got.as_ref(), edge, "first and last key are the table's");
    }
    let ends = |k: &Vec<u8>| [0, 1, 3, 4, 20].map(|n| k[..n].to_vec());
    for b in want.iter().flat_map(ends).collect::<BTreeSet<_>>() {
        let found = table.get(&*b).unwrap();
        assert!(found.is_none(), "a bound {b:?} that is no key is not found");
        let up = table.range(&*b..).unwrap();
        let down = table.range(..&*b).unwrap().rev();
        let (up_want, down_want) = (want.range(b.clone()..), want.range(..b.clone()).rev());
        assert!(up.map(name).eq(up_want.cloned()), "range from {b:?}");
        assert!(down.map(name).eq(down_want.cloned()), "range below {b:?}");
    }
    for key in want {
        let found = table.get(&**key).unwrap().expect("a stored key");
        assert!(found.value() == body(key, len), "value of {key:?}");
        for probe in [[&**key, &[0]].concat(), key[..key.len() - 1].to_vec()] {
            let next = table.range(&*probe..).unwrap().next().map(name);
            let expected = want.range(probe.clone()..).next().cloned();
            assert_eq!(next, expected, "the first key from {probe:?}");
        }
    }
}

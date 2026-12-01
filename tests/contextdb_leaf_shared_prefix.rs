//! Leading key bytes shared inside a leaf are kept once, and a pair whose value grows in place,
//! pairs inserted, replaced and removed in place, or a multimap of byte-string values, still come
//! back whole and in order.
#![cfg(unix)]

use redb::{
    MultimapTableDefinition, ReadableDatabase, ReadableMultimapTable, ReadableTable,
    ReadableTableMetadata, TableDefinition,
};

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{SLICES, folder, writer};

#[test]
fn a_value_grown_in_place_in_a_leaf_of_shared_keys_leaves_every_pair_whole() {
    // An update to 2,500 bytes in a leaf of 210-byte keys sharing 200: every pair back whole.
    for at in [0u32, 69, 137] {
        let db = writer(&folder(&format!("an-update-at-{at}")).join("data"));
        let k = |n: u32| [&[b'p'; 200][..], format!("{n:010}").as_bytes()].concat();
        for (n, len) in [(0..138, 10), (at..at + 1, 2500)] {
            let write = db.begin_write().unwrap();
            let mut t = write.open_table(SLICES).unwrap();
            n.for_each(|n| drop(t.insert(&*k(n), &*vec![b'v'; len]).unwrap()));
            drop(t);
            write.commit().unwrap();
        }
        let t = db.begin_read().unwrap().open_table(SLICES).unwrap();
        let s = t.stats().unwrap();
        let pages = s.leaf_pages() + s.branch_pages();
        let bytes = s.stored_bytes() + s.metadata_bytes() + s.fragmented_bytes();
        let wide = if at == 69 { 4096 } else { 0 }; // no one-page cut fits
        assert_eq!(
            bytes,
            pages * 4096 + wide,
            "update at {at}: a page over 4,096 bytes"
        );
        assert_eq!(t.len().unwrap(), 138, "update at {at}: pairs held");
        let got = t
            .iter()
            .unwrap()
            .map(|e| e.unwrap().1.value().len())
            .collect::<Vec<_>>();
        let want = (0..138)
            .map(|n| if n == at { 2500 } else { 10 })
            .collect::<Vec<_>>();
        assert_eq!(got, want, "update at {at}: every pair whole, in key order");
    }
}

#[test]
fn a_multimap_of_byte_string_values_gives_each_back_whole() {
    let long = |n: u64| [&[b'x'; 200][..], format!("{n:010}").as_bytes()].concat();
    let db = writer(&folder("a-multimap-of-byte-string-values").join("data"));
    let set: MultimapTableDefinition<&[u8], &[u8]> = MultimapTableDefinition::new("set");
    for adding in [true, false] {
        let write = db.begin_write().unwrap();
        let mut table = write.open_multimap_table(set).unwrap();
        for n in (0..60).filter(|n| adding || ![7, 31, 58].contains(n)) {
            let (k, v) = (&b"k"[..], long(n));
            let held = if adding {
                table.insert(k, &*v)
            } else {
                table.remove(k, &*v)
            };
            assert_eq!(
                held.unwrap(),
                !adding,
                "value {n}: an inserted value is held"
            );
        }
        drop(table);
        write.commit().unwrap();
    }
    let table = db.begin_read().unwrap().open_multimap_table(set).unwrap();
    let get = || {
        table
            .get(&b"k"[..])
            .unwrap()
            .map(|g| g.unwrap().value().to_vec())
    };
    assert!(get().eq([7, 31, 58].map(long)), "forwards, each whole");
    assert!(
        get().rev().eq([58, 31, 7].map(long)),
        "backwards, each whole"
    );
}

/// Inserts, replaces and removes `pairs` in one leaf that this transaction wrote, so each change
/// is made in place, and after each one reads the table back against what it should hold.
fn in_place<K: redb::Key + 'static, V: redb::Value + 'static>(
    shape: &str,
    key: impl Fn(u64) -> Vec<u8>,
    value: impl Fn(u64, u64) -> Vec<u8>,
) {
    let db = writer(&folder(&format!("in-place-{shape}")).join("data"));
    let definition: TableDefinition<K, V> = TableDefinition::new("pairs");
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(definition).unwrap();
    let mut want = std::collections::BTreeMap::new();
    let first = (10..=400).step_by(10).map(|n| (n, 0));
    let inserts = [(5, 0), (205, 0), (1000, 0)];
    let replaces = [(10, 1), (200, 1), (1000, 1), (205, 2)];
    for (step, (n, version)) in first.chain(inserts).chain(replaces).enumerate() {
        let (k, v) = (key(n), value(n, version));
        table.insert(K::from_bytes(&k), V::from_bytes(&v)).unwrap();
        want.insert(n, version);
        if step >= 40 {
            check(&table, &want, &key, &value, shape);
        }
    }
    for n in [5, 210, 1000] {
        table.remove(K::from_bytes(&key(n))).unwrap();
        want.remove(&n);
        check(&table, &want, &key, &value, shape);
    }
    drop(table);
    write.commit().unwrap();
    let read = db.begin_read().unwrap();
    check(
        &read.open_table(definition).unwrap(),
        &want,
        &key,
        &value,
        shape,
    );
}

fn check<K: redb::Key + 'static, V: redb::Value + 'static>(
    table: &impl ReadableTable<K, V>,
    want: &std::collections::BTreeMap<u64, u64>,
    key: &impl Fn(u64) -> Vec<u8>,
    value: &impl Fn(u64, u64) -> Vec<u8>,
    shape: &str,
) {
    let got = table.iter().unwrap().map(|entry| {
        let (k, v) = entry.unwrap();
        (
            K::as_bytes(&k.value()).as_ref().to_vec(),
            V::as_bytes(&v.value()).as_ref().to_vec(),
        )
    });
    let wanted = want
        .iter()
        .map(|(&n, &version)| (key(n), value(n, version)));
    assert!(
        got.eq(wanted),
        "{shape}: after each change made in place every key and value is whole, in key order: \
         the ends of the other pairs moved by exactly the bytes the change added or took"
    );
}

#[test]
fn in_place_insert_replace_and_remove_leave_every_pair_whole() {
    // Keys of a fixed 8 bytes or of 7 to 10 bytes in key order; values of 8 bytes or 1 to 30.
    let fixed = |n: u64| n.to_le_bytes().to_vec();
    let sized = |n: u64| {
        [
            format!("k{n:05}").as_bytes(),
            &b"---"[..(n / 10 % 4) as usize],
        ]
        .concat()
    };
    let fixed_value = |n: u64, version: u64| (n * 100 + version).to_le_bytes().to_vec();
    let sized_value =
        |n: u64, version: u64| vec![b'v'; ((n / 10 + version * 13) % 30 + 1) as usize];
    in_place::<u64, &[u8]>("fixed keys, sized values", fixed, sized_value);
    in_place::<&[u8], u64>("sized keys, fixed values", sized, fixed_value);
    in_place::<&[u8], &[u8]>("sized keys and values", sized, sized_value);
    in_place::<u64, u64>("fixed keys and values", fixed, fixed_value);
}

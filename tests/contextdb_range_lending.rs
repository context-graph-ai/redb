//! `Range::next_lent` answers the next pair borrowed until the walk moves on, with no key copied
//! to the heap, and gives the same pairs, in the same order, as walking the range by iterator.
#![cfg(unix)]

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::BTreeSet;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{SLICES, body, commit_slices, folder, key, name, shapes, writer};

const PAIRS: u64 = 5_000;

fn commit_shape(
    db: &Database,
    table: TableDefinition<&'static [u8], &'static [u8]>,
    key: fn(u64) -> Vec<u8>,
) {
    for batch in (0..PAIRS).collect::<Vec<u64>>().chunks(1000) {
        let write = db.begin_write().unwrap();
        let mut open = write.open_table(table).unwrap();
        for &n in batch {
            let key = key(n);
            open.insert(&*key, &*body(&key, 40)).unwrap();
        }
        drop(open);
        write.commit().unwrap();
    }
}

#[test]
fn a_lent_walk_gives_the_pairs_of_the_iterator_in_order_whole() {
    let db = writer(&folder("lent-same-pairs").join("data"));
    let order: Vec<u64> = (0..PAIRS).collect();
    commit_slices(&db, &order, 40);
    let read = db.begin_read().unwrap();
    let table = read.open_table(SLICES).unwrap();
    let want: Vec<(Vec<u8>, Vec<u8>)> = table
        .iter()
        .unwrap()
        .map(|e| {
            let (k, v) = e.unwrap();
            (k.value().to_vec(), v.value().to_vec())
        })
        .collect();
    assert_eq!(want.len() as u64, PAIRS);
    let mut range = table.range(..).unwrap();
    let mut seen = 0;
    while let Some((k, v)) = range.next_lent().unwrap() {
        assert!(
            k.to_vec() == want[seen].0 && v.to_vec() == want[seen].1,
            "pair {seen} of the lent walk is the pair the iterator gives, whole: the key is {:?}",
            k
        );
        assert!(
            v == body(&key(seen as u64), 40).as_slice(),
            "the value lent with a key is the one stored under it"
        );
        seen += 1;
    }
    assert_eq!(
        seen,
        want.len(),
        "the lent walk ends where the iterator ends, after every pair"
    );
    assert!(
        range.next_lent().unwrap().is_none(),
        "asking again after the end still answers no pair"
    );
}

#[test]
fn a_lent_walk_copies_no_key_to_the_heap() {
    let db = writer(&folder("lent-no-copy").join("data"));
    for (shape, definition, make) in shapes() {
        commit_shape(&db, definition, make);
        let read = db.begin_read().unwrap();
        let table = read.open_table(definition).unwrap();
        // Past every key: a walk to a far end compares each key with it.
        let far = [0xff; 9];
        for (end, bounds) in [
            ("no end", (Unbounded, Unbounded)),
            ("a far end", (Unbounded, Excluded(&far[..]))),
        ] {
            let mut range = table.range(bounds).unwrap();
            let mut seen = 0u64;
            let allocations = counting_allocator::allocations_during(|| {
                while let Some((k, _)) = range.next_lent().unwrap() {
                    seen += 1;
                    assert!(!k.is_empty());
                }
            });
            assert_eq!(seen, PAIRS, "the walk to {end} lent every pair ({shape})");
            assert!(
                allocations < PAIRS / 10,
                "a walk of {PAIRS} pairs with {shape} to {end} asked the heap {allocations} times: a key borrowed from the page, or rebuilt in the one buffer the range owns, and compared with the end where it lies, needs far fewer than one request a pair"
            );
        }
    }
}

#[test]
fn a_lent_walk_over_a_bounded_range_stops_at_the_bound() {
    let db = writer(&folder("lent-bounded").join("data"));
    let order: Vec<u64> = (0..PAIRS).collect();
    commit_slices(&db, &order, 40);
    let read = db.begin_read().unwrap();
    let table = read.open_table(SLICES).unwrap();
    let (low, high) = (key(1000), key(2000));
    let mut range = table.range(&*low..&*high).unwrap();
    let mut count = 0u64;
    let mut first = None;
    while let Some((k, _)) = range.next_lent().unwrap() {
        first.get_or_insert(k.to_vec());
        assert!(
            k >= low.as_slice() && k < high.as_slice(),
            "a key outside the range was lent"
        );
        count += 1;
    }
    assert_eq!(count, 1000, "every key of the range, none beyond it");
    assert_eq!(first, Some(low), "the walk starts at the range's low bound");
}

#[test]
fn a_lent_range_over_shared_prefix_leaves_stops_at_each_kind_of_end() {
    let db = writer(&folder("lent-ends").join("data"));
    let order: Vec<u64> = (0..1500).chain(1_000_000..1_001_500).collect();
    commit_slices(&db, &order, 40);
    let keys: BTreeSet<Vec<u8>> = order.iter().map(|&n| key(n)).collect();
    let (stored, last) = (key(700), key(1_001_499));
    // A stored key, one a byte longer and one a byte shorter that are none, the last key, and
    // heads of 20 and 3 bytes, shorter than the 36 or more bytes the keys of a leaf share.
    let marks = [
        stored[..20].to_vec(),
        stored.clone(),
        [&stored[..], &[0]].concat(),
        b"g01".to_vec(),
        key(1_000_900)[..key(0).len() - 1].to_vec(),
        last,
    ];
    let read = db.begin_read().unwrap();
    let table = read.open_table(SLICES).unwrap();
    let kinds = |b: &[u8]| [Included(b.to_vec()), Excluded(b.to_vec()), Unbounded];
    let inside = |k: &Vec<u8>, low: &Bound<Vec<u8>>, high: &Bound<Vec<u8>>| {
        (match low {
            Included(b) => k >= b,
            Excluded(b) => k > b,
            Unbounded => true,
        }) && match high {
            Included(b) => k <= b,
            Excluded(b) => k < b,
            Unbounded => true,
        }
    };
    for (at, a) in marks.iter().enumerate() {
        for b in &marks[at..] {
            for (low, high) in kinds(a)
                .into_iter()
                .flat_map(|l| kinds(b).map(move |h| (l.clone(), h)))
            {
                let want: Vec<Vec<u8>> = keys
                    .iter()
                    .filter(|k| inside(k, &low, &high))
                    .cloned()
                    .collect();
                let bounds = (borrowed(&low), borrowed(&high));
                let mut range = table.range(bounds).unwrap();
                let mut lent = Vec::new();
                while let Some((k, _)) = range.next_lent().unwrap() {
                    lent.push(k.to_vec());
                }
                let said = format!("from {low:?} to {high:?}");
                assert!(
                    lent == want,
                    "the lent walk {said} gives the keys inside both ends"
                );
                let forward = table.range(bounds).unwrap().map(name);
                assert!(
                    forward.eq(want.iter().cloned()),
                    "the walk {said}, forwards"
                );
                let back = table.range(bounds).unwrap().rev().map(name);
                assert!(
                    back.eq(want.iter().rev().cloned()),
                    "the walk {said}, backwards"
                );
            }
        }
    }
}

fn borrowed(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    bound.as_ref().map(Vec::as_slice)
}

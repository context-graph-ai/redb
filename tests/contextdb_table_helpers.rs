//! `Table::insert_discard` replaces a value without handing the old bytes back, and what it
//! stores is the new value for every later reader.
#![cfg(unix)]

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

#[path = "support/common.rs"]
mod common;
#[path = "support/counting_allocator.rs"]
mod counting_allocator;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::folder;
use plain_file::PlainFile;

// A record replaced in the transaction that wrote it lets its old bytes go under
// `insert_discard`: the replace allocates less than the value, where a plain insert hands the old
// value back and allocates at least its length. The file then holds the last value alone.
#[test]
fn replacing_a_dirty_record_discards_its_old_bytes() {
    const LEN: usize = 200 << 10;
    const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("wide");
    let rise = |replace: &mut dyn FnMut()| counting_allocator::peak_above_start(replace) as usize;
    let (a, b, c) = (vec![1_u8; LEN], vec![2_u8; LEN], vec![3_u8; LEN]);
    let path = folder("dirty-replace").join("data");
    let db = Database::create(&path).unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut table = tx.open_table(TABLE).unwrap();
        table.insert(1, a.as_slice()).unwrap();
        let discard = rise(&mut || table.insert_discard(1, b.as_slice()).unwrap());
        let keep = rise(&mut || {
            assert_eq!(table.insert(1, c.as_slice()).unwrap().unwrap().value(), b);
        });
        assert!(
            discard < LEN && keep >= LEN,
            "insert_discard must not copy the old value ({discard} bytes held), insert hands it back ({keep} bytes held), the value is {LEN}"
        );
        assert_eq!(table.len().unwrap(), 1);
        assert_eq!(table.get(1).unwrap().unwrap().value(), c);
    }
    tx.commit().unwrap();
    drop(db);
    let db = Database::open(path).unwrap();
    let table = db.begin_read().unwrap().open_table(TABLE).unwrap();
    assert_eq!(
        table.len().unwrap(),
        1,
        "a replaced record is one record after reopening"
    );
    assert_eq!(
        table.get(1).unwrap().unwrap().value(),
        c,
        "the file holds the last value"
    );
}

#[test]
fn a_record_replaced_by_insert_discard_is_the_new_value_for_every_later_reader() {
    const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("small");
    let db = Database::builder()
        .create_with_backend(PlainFile::open(
            &folder("discard-visible").join("data"),
            Vec::new(),
        ))
        .unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut table = tx.open_table(TABLE).unwrap();
        table.insert(1, b"old".as_slice()).unwrap();
    }
    tx.commit().unwrap();
    let before = db.begin_read().unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut table = tx.open_table(TABLE).unwrap();
        table.insert_discard(1, b"new".as_slice()).unwrap();
        table.insert_discard(2, b"added".as_slice()).unwrap();
    }
    tx.commit().unwrap();
    let after = db.begin_read().unwrap().open_table(TABLE).unwrap();
    assert_eq!(after.get(1).unwrap().unwrap().value(), b"new");
    assert_eq!(
        after.get(2).unwrap().unwrap().value(),
        b"added",
        "insert_discard of a new key adds it"
    );
    assert_eq!(
        before
            .open_table(TABLE)
            .unwrap()
            .get(1)
            .unwrap()
            .unwrap()
            .value(),
        b"old",
        "a reader of the commit before still reads the old value"
    );
}

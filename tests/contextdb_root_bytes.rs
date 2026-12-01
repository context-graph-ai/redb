//! `ReadTransaction::root_bytes` says what opening a table will keep, from the table's header
//! alone.
#![cfg(unix)]

use redb::{Builder, ReadableDatabase, TableDefinition};
use std::sync::atomic::Ordering::Relaxed;

#[path = "support/common.rs"]
mod common;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::folder;
use plain_file::PlainFile;

#[test]
fn root_bytes_is_the_size_of_the_root_page_a_table_keeps_and_reads_no_table_page() {
    const EMPTY: TableDefinition<u64, &[u8]> = TableDefinition::new("empty");
    const SMALL: TableDefinition<u64, &[u8]> = TableDefinition::new("small");
    const WIDE: TableDefinition<u64, &[u8]> = TableDefinition::new("wide");
    const LEN: usize = 200 << 10;
    let path = folder("root-bytes").join("data");
    let file = PlainFile::open(&path, Vec::new());
    let read_pages = file.read_pages.clone();
    let db = Builder::new()
        .set_cache_size(0)
        .create_with_backend(file)
        .unwrap();
    let write = db.begin_write().unwrap();
    let page_size = write.stats().unwrap().page_size() as u64;
    write.open_table(EMPTY).unwrap();
    write
        .open_table(SMALL)
        .unwrap()
        .insert(1, b"a few bytes".as_slice())
        .unwrap();
    write
        .open_table(WIDE)
        .unwrap()
        .insert(1, vec![5u8; LEN].as_slice())
        .unwrap();
    write.commit().unwrap();

    let read = db.begin_read().unwrap();
    assert_eq!(
        read.root_bytes(EMPTY).unwrap(),
        0,
        "a table with no row has no root page for its open to keep"
    );
    assert_eq!(
        read.root_bytes(SMALL).unwrap(),
        page_size,
        "a table of one small row has one page for its root"
    );
    let before = read_pages.load(Relaxed);
    let wide = read.root_bytes(WIDE).unwrap();
    let pages_read = read_pages.load(Relaxed) - before;
    assert!(
        wide >= LEN as u64,
        "a root that holds one {LEN}-byte value is at least that large, it was {wide}"
    );
    assert!(
        pages_read < wide / page_size,
        "root_bytes reads the table's header, not the root page it measures: it read {pages_read} pages, the root has {}",
        wide / page_size
    );
}

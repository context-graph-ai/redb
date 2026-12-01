//! A plain database, opened with no option set: a write the program drops while a panic unwinds,
//! after it grew the file, is repaired by the next integrity check once. The check after that,
//! with nothing done in between, passes, and so does the check after a close and an open.

use redb::{Database, TableDefinition};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

const ROWS: TableDefinition<u64, &[u8]> = TableDefinition::new("rows");

fn length(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

/// A program is promised that a check that repairs answers false once: the next check on the same
/// store answers true, and so does a check after a close and an open.
#[test]
fn a_check_after_a_panicked_write_that_grew_the_file_repairs_once() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("data");
    let mut db = Database::create(&path).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for row in 0..64u64 {
            table.insert(row, [1u8; 200].as_slice()).unwrap();
        }
    }
    write.commit().unwrap();
    let before = length(&path);
    let caught = catch_unwind(AssertUnwindSafe(|| {
        let write = db.begin_write().unwrap();
        let mut table = write.open_table(ROWS).unwrap();
        for row in 1_000..1_256u64 {
            table.insert(row, [5u8; 3000].as_slice()).unwrap();
        }
        panic!("the program's own code panics inside a write");
    }));
    assert!(caught.is_err(), "the write panicked");
    assert!(
        length(&path) > before,
        "the dropped write grew the file: {before} bytes before, {} after",
        length(&path)
    );
    let first = db.check_integrity().unwrap();
    let second = db.check_integrity().unwrap();
    drop(db);
    let mut db = Database::create(&path).unwrap();
    let reopened = db.check_integrity().unwrap();
    assert_eq!(
        (first, second, reopened),
        (false, true, true),
        "(first check, second check with nothing between, check after a close and an open): the check that repairs answers false once, and the store it repaired passes every check after"
    );
}

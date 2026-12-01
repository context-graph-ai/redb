//! This library on files written by the redb release it is built on, unchanged: it reads every
//! row of such a file back as written, writes to it, and that release reads the rows of leaves
//! keeping no shared bytes and stops, never answering wrong, at a leaf that keeps them; its first
//! durable commit on such a file succeeds with and without fast open after a crash; a compaction
//! step taken while a savepoint exists leaves a store that restores whole; and a maximum
//! compaction of leaves keeping shared key bytes keeps every row and the file whole.
#![cfg(unix)]

use redb::{
    Builder, CompactionMode, Database, ReadableDatabase, ReadableTable, Savepoint, StorageError,
};
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

#[path = "support/common.rs"]
mod common;
#[path = "support/manual.rs"]
mod manual;
#[path = "support/plain_file.rs"]
mod plain_file;

use common::{ROWS, SCATTERED, SLICES, body, folder, key, rows_of, scattered_key, value};
use manual::manual_builder;

/// The same tables as the released library declares them.
const STOCK_SLICES: redb5::TableDefinition<&[u8], &[u8]> = redb5::TableDefinition::new("slices");
const STOCK_ROWS: redb5::TableDefinition<u64, &[u8]> = redb5::TableDefinition::new("rows");
const STOCK_SCATTERED: redb5::TableDefinition<&[u8], &[u8]> =
    redb5::TableDefinition::new("scattered");

/// The kind byte the released library begins each leaf with.
const STOCK_LEAF: u8 = 1;

type Pairs = BTreeMap<Vec<u8>, Vec<u8>>;

/// The table of numbered rows, open in a write.
type RowsTable<'t> = redb::Table<'t, u64, &'static [u8]>;

/// The key of number `n`: a third begin with 120 equal bytes, a third with the 33 bytes of an
/// index key, and a third are short and share little.
fn stock_key(n: u64) -> Vec<u8> {
    match n % 3 {
        0 => [&[b'p'; 120][..], format!("{n:06}").as_bytes()].concat(),
        1 => key(n),
        _ => format!("k{n:06}").into_bytes(),
    }
}

fn stock_value(n: u64) -> Vec<u8> {
    body(&stock_key(n), 40 + 10 * (n % 7) as usize)
}

/// Writes 3,000 rows with the released library in three commits and removes every tenth in a
/// fourth, so pages are freed and taken again; with no `rows`, makes one commit that holds no
/// table. With `killed`, the file is copied while the writer still has it open, as a crash leaves
/// it. Returns the file and the rows it holds.
fn stock_file(name: &str, killed: bool, rows: bool) -> (PathBuf, Pairs) {
    let dir = folder(name);
    let path = dir.join("data");
    let mut pairs = Pairs::new();
    let db = redb5::Database::create(&path).unwrap();
    for part in (0..3u64).filter(|_| rows) {
        let write = db.begin_write().unwrap();
        {
            let mut table = write.open_table(STOCK_SLICES).unwrap();
            for n in (part * 1000)..((part + 1) * 1000) {
                table.insert(&*stock_key(n), &*stock_value(n)).unwrap();
                pairs.insert(stock_key(n), stock_value(n));
            }
        }
        write.commit().unwrap();
    }
    let write = db.begin_write().unwrap();
    if rows {
        let mut table = write.open_table(STOCK_SLICES).unwrap();
        for n in (0..3000u64).filter(|n| rows && n % 10 == 9) {
            table.remove(&*stock_key(n)).unwrap();
            pairs.remove(&stock_key(n));
        }
    }
    write.commit().unwrap();
    if killed {
        let copy = dir.join("killed");
        std::fs::copy(&path, &copy).unwrap();
        drop(db);
        return (copy, pairs);
    }
    drop(db);
    (path, pairs)
}

fn pairs_of(db: &Database) -> Pairs {
    let read = db.begin_read().unwrap();
    let table = read.open_table(SLICES).unwrap();
    let pairs = table.iter().unwrap().map(|entry| {
        let (k, v) = entry.unwrap();
        (k.value().to_vec(), v.value().to_vec())
    });
    pairs.collect()
}

fn stock_pairs_of(db: &redb5::Database) -> Pairs {
    use redb5::{ReadableDatabase, ReadableTable};
    let read = db.begin_read().unwrap();
    let table = read.open_table(STOCK_SLICES).unwrap();
    let pairs = table.iter().unwrap().map(|entry| {
        let (k, v) = entry.unwrap();
        (k.value().to_vec(), v.value().to_vec())
    });
    pairs.collect()
}

/// Inserts rows 3,000 to 3,599 and removes every tenth row ending in 3, in one durable commit.
fn write_more(db: &Database, pairs: &mut Pairs) -> Result<(), String> {
    let write = db.begin_write().map_err(|e| format!("begin: {e}"))?;
    {
        let mut table = write.open_table(SLICES).map_err(|e| format!("open: {e}"))?;
        for n in 3000..3600u64 {
            table
                .insert(&*stock_key(n), &*stock_value(n))
                .map_err(|e| format!("insert {n}: {e}"))?;
            pairs.insert(stock_key(n), stock_value(n));
        }
        for n in (0..3600u64).filter(|n| n % 10 == 3) {
            table
                .remove(&*stock_key(n))
                .map_err(|e| format!("remove {n}: {e}"))?;
            pairs.remove(&stock_key(n));
        }
    }
    write.commit().map_err(|e| format!("commit: {e}"))
}

#[test]
fn a_file_written_by_the_released_library_reads_back_whole() {
    let (path, pairs) = stock_file("released-file-read", false, true);
    let db = Builder::new()
        .open(&path)
        .expect("a file of the released library opens");
    assert_eq!(
        pairs_of(&db),
        pairs,
        "every row the released library wrote reads back equal, keys sharing long beginnings too"
    );
}

#[test]
fn this_library_writes_to_a_file_written_by_the_released_library() {
    let (path, mut pairs) = stock_file("released-file-write", false, true);
    let mut db = Builder::new().open(&path).unwrap();
    write_more(&db, &mut pairs)
        .expect("a durable commit on a file the released library last committed succeeds");
    assert_eq!(
        pairs_of(&db),
        pairs,
        "the rows after the commit are its rows"
    );
    assert!(
        db.check_integrity().unwrap(),
        "the file is whole after the commit"
    );
}

/// Writes rows of number keys and of byte keys whose first bytes all differ, none of them sharing
/// a leading byte with its neighbours, in one commit; returns what each table holds.
fn write_unshared(db: &Database) -> (Vec<(u64, Vec<u8>)>, Pairs) {
    let write = db.begin_write().unwrap();
    {
        let mut rows = write.open_table(ROWS).unwrap();
        let mut scattered = write.open_table(SCATTERED).unwrap();
        for n in 0..256u64 {
            rows.insert(n, value(n, 1).as_slice()).unwrap();
            scattered
                .insert(&*scattered_key(n), &*body(&scattered_key(n), 200))
                .unwrap();
        }
    }
    write.commit().unwrap();
    let rows = (0..256u64).map(|n| (n, value(n, 1))).collect();
    let scattered = (0..256u64)
        .map(|n| (scattered_key(n), body(&scattered_key(n), 200)))
        .collect();
    (rows, scattered)
}

/// Every row of `rows` and `scattered` as the released library reads them.
fn stock_unshared_of(db: &redb5::Database) -> (Vec<(u64, Vec<u8>)>, Pairs) {
    use redb5::{ReadableDatabase, ReadableTable};
    let read = db.begin_read().unwrap();
    let rows = read.open_table(STOCK_ROWS).unwrap();
    let rows = rows.iter().unwrap().map(|entry| {
        let (k, v) = entry.unwrap();
        (k.value(), v.value().to_vec())
    });
    let scattered = read.open_table(STOCK_SCATTERED).unwrap();
    let scattered = scattered.iter().unwrap().map(|entry| {
        let (k, v) = entry.unwrap();
        (k.value().to_vec(), v.value().to_vec())
    });
    (rows.collect(), scattered.collect())
}

#[test]
fn the_released_library_reads_a_file_this_library_wrote_keys_sharing_nothing_to() {
    // Leaves whose keys share no leading byte are written as the released library writes them,
    // and a slot written without fast open is the released library's, so nothing it reads is ours
    let (path, pairs) = stock_file("released-file-read-back-unshared", false, true);
    let db = Builder::new().open(&path).unwrap();
    let (rows, scattered) = write_unshared(&db);
    drop(db);
    let mut stock = redb5::Database::open(&path)
        .expect("the released library opens a file this library committed to without fast open");
    assert_eq!(
        stock_pairs_of(&stock),
        pairs,
        "the released library reads back every row it wrote itself, equal"
    );
    assert_eq!(
        stock_unshared_of(&stock),
        (rows, scattered),
        "the released library reads back every row this library wrote with keys sharing nothing, \
         equal"
    );
    assert!(
        stock.check_integrity().unwrap(),
        "the released library finds the file whole: every leaf and slot in it is one it writes"
    );
}

/// What the released library answered before it stopped, and whether it ran to the end.
struct Answers<T> {
    seen: Vec<T>,
    finished: bool,
}

/// Opens the file with the released library and runs `call` on it. Each answer the call gives is
/// kept, also when the library later returns an error or panics, so an answer given before a stop
/// is judged too.
fn ask_stock<T>(
    path: &Path,
    call: impl FnOnce(&mut redb5::Database, &mut Vec<T>) -> Result<(), String>,
) -> Answers<T> {
    let mut seen = Vec::new();
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut db = redb5::Database::open(path).map_err(|e| e.to_string())?;
        call(&mut db, &mut seen)
    }));
    let finished = matches!(caught, Ok(Ok(())));
    Answers { seen, finished }
}

#[test]
fn the_released_library_never_returns_a_wrong_row_from_a_file_this_library_wrote_shared_keys_to() {
    // Keys beginning with 120 equal bytes go into leaves keeping those bytes once, a leaf kind the
    // released library has no reading for: each of its calls answers rightly or stops with an
    // error or a panic, and never answers with a row, a count or a name that is not the file's
    use redb5::{ReadableDatabase, ReadableTable, ReadableTableMetadata, TableHandle};
    let (path, mut pairs) = stock_file("released-file-shared-keys", false, true);
    let db = Builder::new().open(&path).unwrap();
    write_more(&db, &mut pairs).expect("this library commits to the file");
    assert_eq!(
        pairs_of(&db),
        pairs,
        "this library reads back what it wrote"
    );
    drop(db);

    let got = ask_stock(&path, |db, seen| {
        let read = db.begin_read().map_err(|e| e.to_string())?;
        let table = read.open_table(STOCK_SLICES).map_err(|e| e.to_string())?;
        for k in pairs.keys() {
            let v = table.get(k.as_slice()).map_err(|e| e.to_string())?;
            seen.push((k.clone(), v.map(|v| v.value().to_vec())));
        }
        Ok(())
    });
    for (k, v) in &got.seen {
        assert_eq!(
            v.as_ref(),
            pairs.get(k),
            "a get by the released library answers a stored key with its value or stops; \
             answering none or another value is a wrong row"
        );
    }

    let lo = stock_key(1500);
    let hi = stock_key(2500);
    let ranges = [
        (true, "the whole table"),
        (false, "a range inside the table"),
    ];
    for (whole, said) in ranges {
        let inside = |k: &Vec<u8>| whole || (lo.as_slice()..hi.as_slice()).contains(&k.as_slice());
        let got = ask_stock(&path, |db, seen| {
            let read = db.begin_read().map_err(|e| e.to_string())?;
            let table = read.open_table(STOCK_SLICES).map_err(|e| e.to_string())?;
            let walk = if whole {
                table.iter()
            } else {
                table.range(lo.as_slice()..hi.as_slice())
            };
            for entry in walk.map_err(|e| e.to_string())? {
                let (k, v) = entry.map_err(|e| e.to_string())?;
                seen.push((k.value().to_vec(), v.value().to_vec()));
            }
            Ok(())
        });
        let want: Pairs = pairs
            .iter()
            .filter(|(k, _)| inside(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let want: Vec<_> = want.into_iter().collect();
        assert!(
            want.starts_with(&got.seen),
            "a walk over {said} by the released library gives the file's rows in order up to \
             where it stops, never a row that is not there or a wrong value"
        );
        assert!(
            !got.finished || got.seen.len() == want.len(),
            "a walk over {said} by the released library that runs to its end gives every row: \
             {} of {}",
            got.seen.len(),
            want.len()
        );
    }

    let got = ask_stock(&path, |db, seen| {
        let read = db.begin_read().map_err(|e| e.to_string())?;
        let table = read.open_table(STOCK_SLICES).map_err(|e| e.to_string())?;
        seen.push(table.len().map_err(|e| e.to_string())?);
        Ok(())
    });
    for len in &got.seen {
        assert_eq!(
            *len,
            pairs.len() as u64,
            "the released library counts the rows this library left, or stops"
        );
    }

    let got = ask_stock(&path, |db, seen| {
        let read = db.begin_read().map_err(|e| e.to_string())?;
        for table in read.list_tables().map_err(|e| e.to_string())? {
            seen.push(table.name().to_string());
        }
        Ok(())
    });
    assert!(
        ["slices".to_string()].starts_with(&got.seen) && (!got.finished || got.seen.len() == 1),
        "the released library lists the file's one table by its name, or stops: {:?}",
        got.seen
    );

    let got = ask_stock(&path, |db, seen| {
        seen.push(db.check_integrity().map_err(|e| e.to_string())?);
        Ok(())
    });
    assert!(
        got.seen.is_empty(),
        "the released library cannot read a leaf keeping shared bytes once, so its integrity \
         check stops with an error or a panic and never reports the file as whole or repaired: \
         {:?}",
        got.seen
    );
}

#[test]
fn this_library_with_fast_open_reads_a_file_the_released_library_committed_to_after_it() {
    // A slot the released library writes carries no mark, so its bytes 96..104 claim no list of
    // this library's: the open proves the newest commit by its whole tree, and every row is there
    let path = folder("released-commit-after-fast-open").join("data");
    let fast = || {
        let mut builder = Builder::new();
        builder.set_incremental_recovery(true);
        builder
    };
    let db = fast().create(&path).unwrap();
    let mut rows: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for n in 0..2000u64 {
            table.insert(n, value(n, 1).as_slice()).unwrap();
            rows.insert(n, value(n, 1));
        }
    }
    write.commit().unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(ROWS).unwrap();
        for n in (0..2000u64).filter(|n| n % 5 == 0) {
            table.remove(n).unwrap();
            rows.remove(&n);
        }
    }
    write.commit().unwrap();
    drop(db);

    let stock = redb5::Database::open(&path)
        .expect("the released library opens a file this library committed to with fast open");
    let write = stock.begin_write().unwrap();
    {
        let mut table = write.open_table(STOCK_ROWS).unwrap();
        for n in 2000..3000u64 {
            table.insert(n, value(n, 2).as_slice()).unwrap();
            rows.insert(n, value(n, 2));
        }
        for n in (0..3000u64).filter(|n| n % 7 == 0) {
            table.remove(n).unwrap();
            rows.remove(&n);
        }
    }
    write.commit().unwrap();
    drop(stock);

    let mut db = fast()
        .open(&path)
        .expect("this library opens a file the released library last committed to");
    let rows: Vec<_> = rows.into_iter().collect();
    assert_eq!(
        rows_of(&db.begin_read().unwrap()),
        rows,
        "this library with fast open reads every row of the released library's last commit"
    );
    assert!(
        db.check_integrity().unwrap(),
        "the file is whole: a slot without the mark names no list, so none is followed"
    );
}

#[test]
fn a_leaf_of_the_released_library_with_a_byte_after_its_kind_is_read_with_its_keys_whole() {
    // The byte after a leaf's kind is the released library's to fill as it likes: its debug build
    // fills it with 0xFF, its release build leaves whatever a reused buffer held. This library
    // reads a count of shared bytes there only in a leaf of its own kind
    let path = folder("released-leaf-byte-one").join("data");
    let marker = b"stock-leaf-key-";
    let key = |n: u64| [&marker[..], format!("{n:06}").as_bytes()].concat();
    let mut pairs = Pairs::new();
    let stock = redb5::Database::create(&path).unwrap();
    let write = stock.begin_write().unwrap();
    {
        let mut table = write.open_table(STOCK_SLICES).unwrap();
        for n in 0..2000u64 {
            table.insert(&*key(n), &*body(&key(n), 40)).unwrap();
            pairs.insert(key(n), body(&key(n), 40));
        }
    }
    write.commit().unwrap();
    drop(stock);

    // Every page of the released library's leaf kind holding these keys gets 7 after its kind,
    // fewer than the bytes its keys share; read checks are left off, so nothing else is looked at
    let mut file = std::fs::read(&path).unwrap();
    let mut changed = 0;
    for page in file.chunks_mut(4096).skip(1) {
        if page[0] == STOCK_LEAF && page.windows(marker.len()).any(|w| w == marker) {
            page[1] = 7;
            changed += 1;
        }
    }
    assert!(
        changed > 1,
        "2,000 pairs of about 60 bytes fill more than one leaf of 4,096 bytes"
    );
    std::fs::write(&path, &file).unwrap();

    let db = Builder::new()
        .open(&path)
        .expect("a file of the released library opens");
    assert_eq!(
        pairs_of(&db),
        pairs,
        "every key of a leaf of the released library's kind reads back whole whatever the byte \
         after its kind holds"
    );
}

/// Opens the file with fast open after a crash set or not, checks the released library's last
/// commit is there, commits, and opens it again.
fn first_durable_commit(name: &str, fast_open: bool, killed: bool, rows: bool) {
    let (path, mut pairs) = stock_file(name, killed, rows);
    let builder = || {
        let mut builder = Builder::new();
        builder.set_incremental_recovery(fast_open);
        builder
    };
    let case = format!("fast open {fast_open}, file left by a crash {killed}, rows {rows}");
    let db = builder().open(&path).unwrap();
    if rows {
        assert_eq!(
            pairs_of(&db),
            pairs,
            "{case}: the open keeps the released library's last commit, which is whole on disk"
        );
    }
    if let Err(e) = write_more(&db, &mut pairs) {
        panic!(
            "{case}: the first durable commit on a file the released library last committed fails: {e}"
        );
    }
    drop(db);
    let mut db = builder().open(&path).unwrap();
    assert_eq!(
        pairs_of(&db),
        pairs,
        "{case}: the commit is there after a reopen"
    );
    assert!(db.check_integrity().unwrap(), "{case}: the file is whole");
}

#[test]
fn the_first_durable_commit_on_a_released_file_succeeds_without_fast_open() {
    first_durable_commit("first-commit-plain-closed", false, false, true);
}

#[test]
fn the_first_durable_commit_on_a_released_file_succeeds_with_fast_open() {
    first_durable_commit("first-commit-fast-closed", true, false, true);
}

#[test]
fn the_first_durable_commit_on_a_released_file_left_by_a_crash_succeeds_without_fast_open() {
    first_durable_commit("first-commit-plain-killed", false, true, true);
}

#[test]
fn the_first_durable_commit_on_a_released_file_left_by_a_crash_succeeds_with_fast_open() {
    first_durable_commit("first-commit-fast-killed", true, true, true);
}

#[test]
fn the_first_durable_commit_on_a_released_file_holding_no_table_succeeds_without_fast_open() {
    // No leaf on such a file, so only the commit's own header is read
    first_durable_commit("first-commit-plain-no-table", false, false, false);
}

#[test]
fn the_first_durable_commit_on_a_released_file_holding_no_table_succeeds_with_fast_open() {
    first_durable_commit("first-commit-fast-no-table", true, false, false);
}

#[test]
fn the_first_durable_commit_on_a_released_file_holding_no_table_left_by_a_crash_succeeds_with_fast_open()
 {
    first_durable_commit("first-commit-fast-no-table-killed", true, true, false);
}

enum Kept {
    Persistent(u64),
    Ephemeral(Savepoint),
}

/// Rows 0 to 2,999 are written, the first 2,000 removed and their pages released, a savepoint
/// is taken, rows change, with `steps` compaction steps run until the pass ends or a step
/// refuses, new rows are written into whatever was freed, and the savepoint is restored: the rows
/// are those of the savepoint and the file is whole, also after a reopen.
fn step_beside_a_savepoint(persistent: bool, manual: bool, steps: bool) {
    let case = format!("persistent savepoint {persistent}, manual compaction {manual}");
    let name = format!("step-beside-savepoint-{persistent}-{manual}-{steps}");
    let path = folder(&name).join("data");
    let builder = || {
        if manual {
            manual_builder()
        } else {
            Builder::new()
        }
    };
    let db = builder().create(&path).unwrap();
    let commit = |change: &dyn Fn(&mut RowsTable<'_>)| {
        let write = db.begin_write().unwrap();
        change(&mut write.open_table(ROWS).unwrap());
        write.commit().unwrap();
    };
    commit(&|t| {
        for row in 0..3000 {
            t.insert(row, value(row, 1).as_slice()).unwrap();
        }
    });
    commit(&|t| {
        for row in 0..2000 {
            t.remove(row).unwrap();
        }
    });
    for _ in 0..8 {
        commit(&|_| {});
    }
    let kept = {
        let write = db.begin_write().unwrap();
        let kept = if persistent {
            Kept::Persistent(write.persistent_savepoint().unwrap())
        } else {
            Kept::Ephemeral(write.ephemeral_savepoint().unwrap())
        };
        write.commit().unwrap();
        kept
    };
    let saved = rows_of(&db.begin_read().unwrap());
    commit(&|t| {
        for row in 2000..2500 {
            t.insert(row, value(row, 2).as_slice()).unwrap();
        }
        for row in 2500..2600 {
            t.remove(row).unwrap();
        }
    });
    // Steps until the pass ends; a step refused for room ends it too, any other refusal is kept
    let (mut moved, mut refused) = (0, None);
    for _ in (0..1000).filter(|_| steps) {
        let mut write = db.begin_write().unwrap();
        let place = write.compaction_position(false).unwrap().0;
        match write.compact_pages_choosing(256, place.as_deref(), 0, 0, &mut false) {
            Ok((step, _)) => {
                write.prepare_compaction_commit().unwrap();
                write.commit().unwrap();
                moved += step.moved;
                if step.ended {
                    break;
                }
            }
            Err(StorageError::Io(e))
                if e.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>()) =>
            {
                write.abort().unwrap();
                break;
            }
            Err(e) => {
                write.abort().unwrap();
                refused = Some(e.to_string());
                break;
            }
        }
    }
    assert!(
        !steps || refused.is_some() || moved > 0,
        "{case}: rows above 2,000 removed rows' pages have a lower place, so a step moves a page \
         or refuses"
    );
    commit(&|t| {
        for row in 10_000..10_400 {
            t.insert(row, value(row, 3).as_slice()).unwrap();
        }
    });
    {
        let mut write = db.begin_write().unwrap();
        match &kept {
            Kept::Persistent(id) => {
                let savepoint = write.get_persistent_savepoint(*id).unwrap();
                write.restore_savepoint(&savepoint).unwrap();
            }
            Kept::Ephemeral(savepoint) => write.restore_savepoint(savepoint).unwrap(),
        }
        write.commit().unwrap();
    }
    let refusal = refused.as_deref().unwrap_or("none, it moved pages");
    assert_eq!(
        rows_of(&db.begin_read().unwrap()),
        saved,
        "{case}: the restored store holds the rows of the savepoint (step refusal: {refusal})"
    );
    drop(kept);
    let mut db = db;
    assert!(
        db.check_integrity().unwrap(),
        "{case}: the store is whole after the restore (step refusal: {refusal})"
    );
    drop(db);
    let mut db = builder().open(&path).unwrap();
    assert_eq!(
        rows_of(&db.begin_read().unwrap()),
        saved,
        "{case}: the restored rows after a reopen"
    );
    assert!(
        db.check_integrity().unwrap(),
        "{case}: the store is whole after a reopen"
    );
}

#[test]
fn a_savepoint_restored_without_a_compaction_step_leaves_the_store_whole() {
    // The same writes and restore with no step, so a failure of the cases with steps is theirs
    step_beside_a_savepoint(true, false, false);
    step_beside_a_savepoint(false, false, false);
}

#[test]
fn a_compaction_step_beside_a_persistent_savepoint_leaves_a_store_that_restores_whole() {
    step_beside_a_savepoint(true, false, true);
}

#[test]
fn a_manual_compaction_step_beside_a_persistent_savepoint_leaves_a_store_that_restores_whole() {
    step_beside_a_savepoint(true, true, true);
}

#[test]
fn a_compaction_step_beside_an_ephemeral_savepoint_leaves_a_store_that_restores_whole() {
    step_beside_a_savepoint(false, false, true);
}

#[test]
fn a_manual_compaction_step_beside_an_ephemeral_savepoint_leaves_a_store_that_restores_whole() {
    step_beside_a_savepoint(false, true, true);
}

/// Keys beginning with 32 equal bytes and eight digits, each with an 8-byte value.
fn packed_key(n: u64) -> Vec<u8> {
    [&[b'p'; 32][..], format!("{n:08}").as_bytes()].concat()
}

/// Every pair of `SLICES` as this library reads it.
fn packed_pairs(n: impl Iterator<Item = u64>) -> Pairs {
    n.map(|n| (packed_key(n), body(&packed_key(n), 8)))
        .collect()
}

#[test]
fn a_maximum_compaction_of_leaves_keeping_shared_key_bytes_keeps_every_row_and_the_file_whole() {
    // A maximum compaction packs as the released library does, into leaves of its kind holding
    // whole keys: no row is lost or misread, the file stays whole, and writes go on after it
    let path = folder("maximum-compaction-shared-keys").join("data");
    let mut db = Database::create(&path).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(SLICES).unwrap();
        for (k, v) in packed_pairs(0..20_000) {
            table.insert(&*k, &*v).unwrap();
        }
    }
    write.commit().unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(SLICES).unwrap();
        for (k, _) in packed_pairs((0..20_000).filter(|n| n % 2 == 1)) {
            table.remove(&*k).unwrap();
        }
    }
    write.commit().unwrap();
    let mut pairs = packed_pairs((0..20_000).step_by(2));
    db.compact(CompactionMode::Maximum).unwrap();
    assert_eq!(
        pairs_of(&db),
        pairs,
        "every row reads back equal after a maximum compaction"
    );
    assert!(
        db.check_integrity().unwrap(),
        "the file is whole after a maximum compaction"
    );
    drop(db);
    let mut db = Builder::new().open(&path).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut table = write.open_table(SLICES).unwrap();
        for (k, v) in packed_pairs((20_000..21_000).chain((0..20_000).step_by(6))) {
            table.insert(&*k, &*v).unwrap();
            pairs.insert(k, v);
        }
    }
    write.commit().unwrap();
    assert_eq!(
        pairs_of(&db),
        pairs,
        "a write after a maximum compaction is read back with every row before it"
    );
    assert!(
        db.check_integrity().unwrap(),
        "the file is whole after a write following a maximum compaction"
    );
}

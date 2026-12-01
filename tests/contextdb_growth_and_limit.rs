//! The file grows in small steps, a backend is asked before the file grows, and a size limit
//! refuses the one write that needs room while the store carries on.
#![cfg(unix)]

use redb::{
    BackendError, Database, ReadableDatabase, ReadableTableMetadata, StorageBackend, StorageError,
    TableDefinition,
};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[path = "support/common.rs"]
mod common;
#[path = "support/engine.rs"]
mod engine;
#[path = "support/plain_file.rs"]
mod plain_file;
#[path = "support/recording.rs"]
mod recording;

use common::{
    ROWS, assert_slices_are, commit_rows, commit_slices, folder, length, rows_at, rows_of, value,
    writer,
};
use recording::{Event, RecordingFile};

#[test]
fn a_file_is_at_most_a_sixteenth_longer_than_its_pages() {
    let path = folder("a-file-is-at-most-a-sixteenth-longer").join("data");
    let db = writer(&path);
    let in_order: Vec<u64> = (0..40_000).collect();
    commit_slices(&db, &in_order, 243);
    let stats = db.begin_write().unwrap().stats().unwrap();
    let pages = stats.allocated_pages() * stats.page_size() as u64;
    assert!(pages > 40_000 * 243, "slices are in {pages} bytes of pages");
    // Seventeen sixteenths of the pages, and 64 KiB.
    let most = pages * 17 / 16 + (64 << 10);
    let check = |when: &str| {
        let length = length(&path);
        let said = format!("{when} the file is {length} bytes, its pages {pages}, at most {most}");
        assert!(
            length <= most,
            "a file grows in steps of a sixteenth, so it is never much longer than its pages: {said}"
        );
    };
    check("after the last commit");
    drop(db);
    check("after the database was dropped");
    let want = in_order.iter().map(|&n| common::key(n)).collect();
    assert_slices_are(&writer(&path), &want, 243);
}

/// What a power cut at any point of a commit that grows the file leaves must open for writing,
/// on the commit before or on the commit, and take a commit of its own.
#[test]
fn a_power_cut_during_a_commit_that_grows_the_file_leaves_a_file_that_opens_for_writing() {
    let file = RecordingFile::default();
    let db = engine::engine_builder()
        .create_with_backend(file.clone())
        .unwrap();
    commit_rows(&db, 1..=3, 1);
    let (before_len, mark) = (file.image().len(), file.mark());
    commit_rows(&db, 1..=2000, 2);
    let all = file.mark();
    assert!(
        file.events_since(mark)
            .iter()
            .any(|event| matches!(event, Event::SetLen(len) if *len as usize > before_len)),
        "the second commit must make the file longer, or this test says nothing about growth"
    );
    let (old, new) = (rows_at(1..=3, 1), rows_at(1..=2000, 2));
    for events in mark..=all {
        for keep_unsynced in [false, true] {
            let cut = file.after_cut(events, keep_unsynced);
            let said = format!(
                "a cut after {} of the commit's events (unsynced writes kept: {keep_unsynced})",
                events - mark
            );
            let db = engine::engine_builder()
                .create_with_backend(cut)
                .unwrap_or_else(|error| panic!("{said} must open for writing: {error}"));
            let rows = rows_of(&db.begin_read().unwrap());
            assert!(
                rows == old || rows == new,
                "{said} must open on the commit before or on the commit, never on a mixture"
            );
            commit_rows(&db, 1..=3, 3);
            assert!(
                rows_of(&db.begin_read().unwrap())[..3] == rows_at(1..=3, 3)[..],
                "{said}: the reopened file must take a commit of its own"
            );
        }
    }
}

/// A backend that can refuse to let the file grow, and counts how often it was asked.
#[derive(Debug)]
struct Admitting {
    file: RecordingFile,
    refuse: Arc<AtomicU64>,
    asked: Arc<AtomicU64>,
}

impl StorageBackend for Admitting {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }
    fn admit_growth(&self, _len: u64) -> Result<(), BackendError> {
        self.asked.fetch_add(1, Relaxed);
        if self.refuse.load(Relaxed) > 0 {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "no room granted").into());
        }
        Ok(())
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

#[test]
fn the_backend_is_asked_before_the_file_grows_and_a_refusal_changes_nothing() {
    let file = RecordingFile::default();
    let (refuse, asked) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let backend = Admitting {
        file: file.clone(),
        refuse: refuse.clone(),
        asked: asked.clone(),
    };
    let db = Database::builder().create_with_backend(backend).unwrap();
    commit_rows(&db, 1..=3, 1);

    refuse.store(1, Relaxed);
    let (mark, asked_before) = (file.mark(), asked.load(Relaxed));
    let write = db.begin_write().unwrap();
    let refused = {
        let mut table = write.open_table(ROWS).unwrap();
        let big = vec![7u8; 4 << 20];
        table.insert(100, big.as_slice()).map(|_| ())
    };
    assert!(
        refused.is_err(),
        "a value that needs a longer file is refused when the backend refuses the growth"
    );
    assert!(
        asked.load(Relaxed) > asked_before,
        "the backend is asked before the file is made longer"
    );
    assert!(
        !file
            .events_since(mark)
            .iter()
            .any(|event| matches!(event, Event::SetLen(_))),
        "a refused growth leaves the file at its length"
    );
    write.abort().unwrap();

    refuse.store(0, Relaxed);
    commit_rows(&db, 4..=4, 1);
    let rows = rows_of(&db.begin_read().unwrap());
    assert!(
        rows.len() == 4 && rows[3] == (4, value(4, 1)),
        "after a refused growth the same handle commits and holds every committed row"
    );
}

/// A limit equal to the file's length refuses the write that would need room, as a storage-full
/// error naming the limit; the transaction takes a smaller write, commits, and the store goes on.
#[test]
fn a_size_limit_refuses_one_write_and_the_store_carries_on() {
    const WIDE: TableDefinition<u64, &[u8]> = TableDefinition::new("wide");
    let path = folder("a-size-limit-refuses-one-write").join("data");
    let db = writer(&path);
    commit_rows(&db, 1..=3, 1);
    db.set_file_size_limit(Some(length(&path)));
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(WIDE).unwrap();
    let refused = table.insert(1, vec![9u8; 2 << 20].as_slice()).map(|_| ());
    assert!(
        matches!(
            &refused,
            Err(StorageError::Io(e))
                if e.kind() == io::ErrorKind::StorageFull
                    && e.get_ref().is_some_and(|e| e.is::<redb::FileSizeLimit>())
        ),
        "no room under the limit is a storage-full error that names the limit: {refused:?}"
    );
    table
        .insert(2, b"small".as_slice())
        .expect("a write that fits under the limit still succeeds after a refusal");
    drop(table);
    write.commit().unwrap();
    db.set_file_size_limit(None);
    commit_rows(&db, 4..=4, 1);
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.open_table(WIDE).unwrap().len().unwrap(),
        1,
        "only the write that fitted is in the table"
    );
    assert_eq!(
        rows_of(&read).len(),
        4,
        "the rows committed before and after the refusal are all there"
    );
    drop(read);
    drop(db);
    let db = writer(&path);
    assert_eq!(
        rows_of(&db.begin_read().unwrap()).len(),
        4,
        "a reopened store holds the same rows"
    );
}

/// A backend that lets the file grow `left` more times, then refuses every ask; `u64::MAX` never
/// refuses.
#[derive(Debug)]
struct Counting {
    file: RecordingFile,
    left: Arc<AtomicU64>,
}

impl StorageBackend for Counting {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }
    fn admit_growth(&self, _len: u64) -> Result<(), BackendError> {
        match self.left.load(Relaxed) {
            u64::MAX => Ok(()),
            0 => Err(io::Error::new(io::ErrorKind::StorageFull, "no room granted").into()),
            left => {
                self.left.store(left - 1, Relaxed);
                Ok(())
            }
        }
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

/// A program is promised that a commit refused for room, wherever in the commit the refusal falls
/// (the flush of its tables, the write of its page list), leaves the same handle usable: the next
/// write transaction begins and commits, and the rows are those of the last commit that held.
#[test]
fn a_commit_refused_for_room_at_any_point_leaves_the_same_handle_usable() {
    for recovery in [false, true] {
        let mut refused = 0;
        // Writes of every size, so that some leave the file with no room for the commit's own
        // records, and a backend that lets the commit grow the file `after` times, then refuses.
        for (rows, after) in (1..=400u64)
            .step_by(7)
            .flat_map(|r| (0..4).map(move |a| (r, a)))
        {
            let case = format!("recovery {recovery}, {rows} rows, {after} growths allowed");
            let left = Arc::new(AtomicU64::new(u64::MAX));
            let backend = Counting {
                file: RecordingFile::default(),
                left: left.clone(),
            };
            // Opened as the engine does, with a held-commits callback: a refused commit is undone
            // on a database opened with any of the library's options.
            let mut builder = engine::engine_builder();
            builder.set_incremental_recovery(recovery);
            let db = builder.create_with_backend(backend).unwrap();
            commit_rows(&db, 1..=200, 1);
            let write = db.begin_write().unwrap();
            {
                let mut table = write.open_table(ROWS).unwrap();
                for row in 1..=rows {
                    table.insert(row, [5u8; 3000].as_slice()).unwrap();
                }
            }
            left.store(after, Relaxed);
            let outcome = write.commit();
            left.store(u64::MAX, Relaxed);
            if outcome.is_err() {
                refused += 1;
                assert_eq!(
                    rows_of(&db.begin_read().unwrap()),
                    rows_at(1..=200, 1),
                    "{case}: a refused commit changes nothing that was committed"
                );
            }
            let next = db.begin_write();
            assert!(
                next.is_ok(),
                "{case}: the same handle begins a write transaction after the refusal: {:?}",
                next.err()
            );
            next.unwrap().abort().unwrap();
            commit_rows(&db, 1..=5, 2);
            assert_eq!(
                rows_of(&db.begin_read().unwrap())[..5],
                rows_at(1..=5, 2)[..],
                "{case}: the next commit on the same handle holds"
            );
        }
        assert!(
            refused > 0,
            "recovery {recovery}: no commit was refused for room, so this scene proves nothing about it"
        );
    }
}

/// Who opens, and the builder it opens with.
type Opener = (&'static str, fn() -> redb::Builder);

/// A file shorter than one page that holds a header with the identifying first bytes and says it
/// needs recovery (anything from the 320 bytes of the header to one byte short of a page) holds
/// no store a writer can stand on. The writer's open refuses it as corrupted, plain or with the
/// engine's options, and leaves the file as long as it was: a store's file is never cut to
/// nothing or made a new store because its end lies inside the first page.
#[test]
fn a_writer_refuses_a_file_shorter_than_a_page_that_needs_recovery_and_leaves_its_length() {
    let file = RecordingFile::default();
    let db = engine::engine_builder()
        .create_with_backend(file.clone())
        .unwrap();
    commit_rows(&db, 1..=50, 1);
    let image = file.image();
    drop(db);
    assert!(
        image[9] & 2 != 0,
        "the header a live writer wrote says the file needs recovery"
    );
    let openers: [Opener; 2] = [
        ("a plain writer", Database::builder),
        ("the engine's writer", engine::engine_builder),
    ];
    for len in [320, 321, 512, 2048, 4095] {
        for (who, builder) in openers {
            let cut = RecordingFile::from_image(image[..len].to_vec());
            let opened = builder().create_with_backend(cut.clone());
            assert!(
                matches!(
                    opened,
                    Err(redb::DatabaseError::Storage(StorageError::Corrupted(_)))
                ),
                "{who} refuses a {len}-byte file that needs recovery as corrupted, not {:?}",
                opened.map(|_| "an open store")
            );
            assert!(
                cut.len().unwrap() == len as u64,
                "{who} leaves a {len}-byte file it refused at its length, not {}",
                cut.len().unwrap()
            );
        }
    }
}

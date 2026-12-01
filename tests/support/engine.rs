//! Openers that ask which commits are held, as the engine's own do, which switches on the
//! file-order rules the engine relies on. Only the test files that need a held-commits callback
//! include this file.
#![allow(dead_code)]

use super::plain_file::PlainFile;
use redb::{Builder, Database, ReadOnlyDatabase, StorageBackend};
use std::path::Path;

/// A builder that asks which commits are held and checks each page it reads against its
/// checksum, as the engine's always does; nothing is held. This switches on the file-order rules
/// the engine relies on.
pub fn engine_builder() -> redb::Builder {
    let mut builder = Database::builder();
    builder.set_held_commits_callback(|| None);
    builder.set_verify_on_read(true);
    builder
}

/// The engine's builder with the free-page record on.
pub fn incremental_builder() -> Builder {
    let mut builder = engine_builder();
    builder.set_incremental_recovery(true);
    builder
}

/// The engine's options: held commits, each page checked as it is read, the free-page record and
/// compaction only when asked.
pub fn engine_options() -> Builder {
    let mut builder = incremental_builder();
    builder.set_manual_compaction(true);
    builder
}

/// Opens the file as its one writer the way the engine does: with a held-commits callback.
pub fn engine_writer(path: &Path) -> Database {
    engine_builder()
        .create_with_backend(PlainFile::open(path, Vec::new()))
        .unwrap()
}

/// The settings the engine opens every reader beside a writer with: the free-page record on, and
/// every page checked against its checksum as it is read.
pub fn engine_reader_settings(builder: &mut Builder) {
    builder.set_incremental_recovery(true);
    builder.set_verify_on_read(true);
}

/// A builder with the engine's reader settings, for a test that adds its own (a cache size).
pub fn engine_reader_builder() -> Builder {
    let mut builder = Builder::new();
    engine_reader_settings(&mut builder);
    builder
}

/// Opens a reader beside a writer the way the engine does. Every test of a reader beside a writer
/// opens it through this, because the engine's reader has the free-page record on.
pub fn engine_reader(
    backend: impl StorageBackend,
) -> Result<ReadOnlyDatabase, redb::DatabaseError> {
    engine_reader_builder().open_beside_writer_with_backend(backend)
}

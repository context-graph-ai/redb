//! A reader that opens a file beside the writer that holds it, and what it is given.
#![allow(dead_code)]

use super::common::ROWS;
use super::plain_file::PlainFile;
use redb::{ReadOnlyDatabase, ReadableDatabase, ReadableTable};
use std::path::Path;

/// Opens the file as a reader beside its writer does: through its own handle on the file,
/// opened for reading only, with no lock on it.
pub fn reader(path: &Path) -> ReadOnlyDatabase {
    super::engine::engine_reader(PlainFile::read_only(path))
        .expect("a file its writer holds must open for reading, with nothing to mend")
}

/// The id and the rows of the commit a reader is given now, or why it was given none.
pub type Given = Result<(u64, Vec<(u64, Vec<u8>)>), redb::Error>;

pub fn newest(reader: &impl ReadableDatabase) -> Given {
    let read = reader.begin_read()?;
    let table = read.open_table(ROWS)?;
    let mut rows = Vec::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        rows.push((key.value(), value.value().to_vec()));
    }
    Ok((read.commit_id(), rows))
}

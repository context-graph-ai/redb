//! A builder for a store that is tidied by hand.
#![allow(dead_code)]

use redb::Builder;

pub fn manual_builder() -> Builder {
    let mut builder = Builder::new();
    builder.set_manual_compaction(true);
    builder.set_cache_size(64 * 1024);
    builder
}

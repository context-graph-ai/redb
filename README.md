# contextdb-redb

This is `contextdb-redb 1.0.0+redb.5.0.0`. The crate is a part of contextdb and not a library for
others to depend on.

redb 5.0.0 with changes for contextdb. Upstream version: [redb](https://github.com/cberner/redb)
5.0.0 (tag `v5.0.0`). The package is named `contextdb-redb`; the library is still named `redb`, and
programs import it as `redb`.

A database that asks for none of this fork's options behaves as upstream 5.0.0 does, apart from the
changes marked always on. Each change below says whether it is always on or switched on by an option
or a call. Files written by redb 2.6 and by upstream open as they were written (see "Files from
other builds").

## What a program gets

- Damage to a page is reported as damage, not trusted.
- The file grows in small steps. This is always on. Once its usable bytes pass 1 MiB, the file grows
  by a sixteenth of them, and never by less than twice the allocation that needed the room. Upstream
  doubles the file while it has one region, and adds a whole region at a time after that. A file
  under 1 MiB still doubles, and a region is still filled before the next one is started.
## Checking pages when they are read

Promise: damage is reported as damage.

- `Builder::set_verify_on_read(true)` is new. Each tree page read from the file is checked, before it
  is cached or returned, against the checksum that its parent page or the root of its tree holds for
  it. A mismatch is `StorageError::Corrupted`. Data read from the file without such a check is not
  kept in the page cache while this is on, so the cache holds only pages that were checked or that
  were written through the same handle. Upstream compares these checksums only during repair.
- Page copies made while a tree is changed and while its pages are moved are checked the same way.

Switched on by: `set_verify_on_read(true)`. It defaults to `false`, and then reads are as upstream's.
It applies to `open_beside_writer_with_backend` and to read-only opens as well as to writing opens.
It is an opt-in option on the builder and changes nothing for a program that does not call it.

Bytes 3840 to 4095 of page 0 are contextdb's. The header ends at byte 320 and the first region starts
at the page size, 4096 by default; this fork never writes or reads the bytes between, and contextdb
keeps its store format lines there.

## Staying current with upstream

The base is upstream's tag `v5.0.0`. Most changes are behind one of the builder's options or a
call, and a database that sets none behaves as upstream does, except for the changes this page marks
as always on. contextdb names this crate by this repository's address and an exact commit, and once
the crate is published by its exact version; no copy of it lives in the contextdb repository.

How the fork is kept on a moving upstream:

- Fork code goes in the fork's own files and functions. Five files are the fork's alone
  (`newest_commit.rs`, `commit_pages.rs`, `sweep.rs`, `btree_cursor/lent_range.rs`,
  `btree_mutator/leaf_delete.rs`). Most other added lines are whole functions or types the fork
  adds to upstream's files.
- Inside upstream's own functions the fork keeps as few lines as it can, since those are the lines
  a merge of a new upstream release meets. Each belongs to a change upstream could take; if it did,
  those lines would go. The changes with lines there are: pages checked when read; fuller leaves
  that share key bytes; a refused growth that does not end the handle; growth in small steps;
  compaction in bounded steps; fast open after a kill; the builder options these read; reading
  beside a writer, `peek_table` and `insert_discard`.

The lines added under `src`, and of those the lines inside upstream's own functions, may not pass
the two numbers in `contextdb/line-limits`; `contextdb/check-line-count.py` counts them and fails
when either does. An added line is counted inside an upstream function when the innermost `fn` that
holds it in the fork's file, found by matching braces, is one `v5.0.0` has.

The set of pages a write transaction has taken since its last commit is one shard, where upstream
has 64, so that a commit drains one set. The shard type and its lookup stay, so the count is one
constant (`UNCOMMITTED_SHARDS`).

---

## Upstream's README

Everything below is upstream's own text, unchanged.

# redb

![CI](https://github.com/cberner/redb/actions/workflows/ci.yml/badge.svg)
[![Crates.io](https://img.shields.io/crates/v/redb.svg)](https://crates.io/crates/redb)
[![Documentation](https://docs.rs/redb/badge.svg)](https://docs.rs/redb)
[![License](https://img.shields.io/crates/l/redb)](https://crates.io/crates/redb)
[![dependency status](https://deps.rs/repo/github/cberner/redb/status.svg)](https://deps.rs/repo/github/cberner/redb)

A simple, portable, high-performance, ACID, embedded key-value store.

redb is written in pure Rust and is loosely inspired by [lmdb](http://www.lmdb.tech/doc/). Data is stored in a collection
of copy-on-write B+trees. For more details, see the [design doc](docs/design.md)

```rust
use redb::{Database, Error, ReadableDatabase, ReadableTable, TableDefinition};

const TABLE: TableDefinition<&str, u64> = TableDefinition::new("my_data");

fn main() -> Result<(), Error> {
    let db = Database::create("my_db.redb")?;
    let write_txn = db.begin_write()?;
    {
        let mut table = write_txn.open_table(TABLE)?;
        table.insert("my_key", &123)?;
    }
    write_txn.commit()?;

    let read_txn = db.begin_read()?;
    let table = read_txn.open_table(TABLE)?;
    assert_eq!(table.get("my_key")?.unwrap().value(), 123);

    Ok(())
}
```

## Status
Stable and maintained.

The file format is stable, and a reasonable effort will be made to provide an upgrade path if there
are any future changes to it.

## Features
* Zero-copy, thread-safe, `BTreeMap` based API
* Fully ACID-compliant transactions
* MVCC support for concurrent readers & writer, without blocking
* Crash-safe by default
* Savepoints and rollbacks
* Multi-process access to one database, with a single or several writer processes

## `no_std`

Turning off the `std` feature builds redb without the standard
library. It needs `alloc`, `panic = "abort"`, and a target with atomic compare-and-swap -- Cortex-M3
and above, but not Cortex-M0. Embedded targets abort on panic by default. Tests always unwind, so
tests run on the host need the `std` feature, which a dev-dependency on redb can enable. There is no
filesystem, so storage is supplied by implementing `StorageBackend`, which reports failures with
`BackendError::Other`, and passing it to `Builder::create_with_backend()` or
`Builder::open_read_only_with_backend()`. The `uuid` feature requires std, and `cache_metrics`
requires a target with 64-bit atomics.

## Development

[`just`](https://github.com/casey/just) and rootless
[`podman`](https://podman.io/) are required.
Toolchain setup, dependency vendoring, and `cargo-deny` checks may use network access without
compiling project dependencies. Other development recipes continue to run on
the host. Cargo build artifacts are cached in the `redb-sandbox-target` Podman
volume; remove that volume to force a clean sandbox build.

## Benchmarks
redb has similar performance to other top embedded key-value stores such as lmdb and rocksdb

|                                   | redb       | lmdb       | rocksdb        | fjall    | sqlite     |
|-----------------------------------|------------|------------|----------------|----------|------------|
| bulk load (key/s)                 | **608K**   | 593K       | 365K           | 390K     | 386K       |
| individual writes (txn/s)         | **1.11K**  | 620        | 408            | 414      | 142        |
| small batch writes (key/s)        | 79.2K      | 70.7K      | 205K           | **254K** | 37.6K      |
| sorted inserts (key/s)            | 4.38M      | **7.74M**  | 518K           | 570K     | 868K       |
| nosync writes (txn/s)             | 88.9K      | 125K       | 382K           | **595K** | 58.3K      |
| len()                             | **0ms**    | **0ms**    | 701ms          | 972ms    | 25ms       |
| random reads (key/s)              | 1.18M      | **1.59M**  | 423K           | 360K     | 370K       |
| random range reads (scan/s)       | 522K       | **933K**   | 155K           | 190K     | 85.5K      |
| random reads (4 threads) (key/s)  | 4.41M      | **6.01M**  | 1.46M          | 1.44M    | 1.77M      |
| random reads (8 threads) (key/s)  | 8.28M      | **12.3M**  | 2.53M          | 2.81M    | 3.38M      |
| random reads (16 threads) (key/s) | 13.7M      | **23.9M**  | 2.12M          | 4.52M    | 2.72M      |
| random reads (32 threads) (key/s) | 20.3M      | **33.6M**  | 2.07M          | 6.55M    | 2.26M      |
| removals (key/s)                  | 434K       | 361K       | 367K           | **513K** | 282K       |
| retain (key/s)                    | 2.22M      | **2.29M**  | 549K           | 271K     | 189K       |
| extract_if (key/s)                | 1.92M      | **3.50M**  | 544K           | 327K     | 105K       |
| pop (key/s)                       | 1.73M      | **6.36M**  | 1.94K          | 2.63K    | 110K       |
| uncompacted size                  | 4.00 GiB   | 3.35 GiB   | **558.01 MiB** | 1.85 GiB | 1.10 GiB   |
| compacted size                    | 650.89 MiB | 741.61 MiB | **459.28 MiB** | 1.85 GiB | 562.30 MiB |

Source code for benchmark [here](./crates/redb-bench-compare/benches/lmdb_benchmark.rs). Results collected on a Ryzen 9950X3D with Samsung 9100 PRO NVMe.

## License

Licensed under either of

* [Apache License, Version 2.0](LICENSE-APACHE)
* [MIT License](LICENSE-MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.

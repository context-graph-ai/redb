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
- A size limit refuses the one write that needs room while the store carries on.
- A program can read a table's size, a write transaction's own uncommitted tables, and a range of
  keys without copying more than it needs.

## Refusing growth, and failed reads

Promise: a size limit refuses one write and the store carries on.

For a store of 100,000 rows with 768-dimension vectors (417 MB of content), the file is 1.053 times
its content at rest, at most 1.10 times during an import while a reader holds one commit throughout,
and 1.43 times after erasing half its rows and adding as many back, until maintenance brings it to
between 1.068 and 1.092. The figures are for that store.

- The file grows in small steps. This is always on. Once its usable bytes pass 1 MiB, the file grows
  by a sixteenth of them, and never by less than twice the allocation that needed the room. Upstream
  doubles the file while it has one region, and adds a whole region at a time after that. A file
  under 1 MiB still doubles, and a region is still filled before the next one is started.
- After a writer stopped without a clean close, the open takes the file's end to be the end of its
  last whole page. This is always on. A kill or a power cut while the file grew can leave part of a
  page at the end, and no commit that returned reaches into it. A writer's open cuts that part off.
  A plain read-only open of such a file is refused with `DatabaseError::RepairAborted`.
- `StorageBackend::admit_growth` is new, with a default that accepts. Before the file is resized, the
  library asks the backend through it. A backend may refuse, and a refusal leaves the transaction
  usable.
- `Database::set_file_size_limit(Option<u64>)` is new. It sets a ceiling for the file's length, and
  `None` removes it. Existing pages stay usable. When a write needs room beyond the limit, the file
  grows only up to the limit, and if no block of the size asked for then fits, that one write is
  refused. With the `std` feature the error is a `StorageError::Io` of kind `StorageFull` that
  carries a `FileSizeLimit(file length, limit)`; without it, a `StorageError::Backend` that carries
  the same value. `FileSizeLimit` is a new public type, exported from the crate root.
- `StorageBackend::failed_read_ends_handle` is new, with a default that answers `true`. By default a
  failed read ends the handle as upstream's does: every later call fails. A backend that answers
  `false` has a failed read returned to its caller and nothing more, and the handle stays usable.
  The library does not keep the drive's first error. A read that reaches past the end of the file is
  refused as `StorageError::Corrupted`.
- `WriteTransaction::reserve(pages)` is new. It allocates that many pages and frees them again
  within the same transaction, so later work in the transaction can reuse them and does not meet a
  refusal half way. Growth to make the room is subject to the size limit.
Switched on by: the growth steps are always on. `admit_growth` takes effect only when a backend
overrides it. Refusal takes effect only after `set_file_size_limit` is called with a limit. A write
transaction that begins while a limit is set does not run the pass that frees pages after
publication, because that pass commits again and a limit could refuse it.

A durable commit without quick repair that is refused for room before it is published is undone,
as an abort undoes it, and the error is returned to the caller; the handle stays usable. This holds
on a database opened with any of the options `set_held_commits_callback`,
`set_incremental_recovery`, `set_manual_compaction` or `set_file_size_limit`. A database with none
of them commits as upstream does.

Boundary: a failed write or sync, the header's among them, fails the backend, even when its error
is of kind `StorageFull`. The commit is then not undone, and the handle refuses writes until the
next open. A refused growth does not fail the backend.

Boundary: a growth that fails, whether the backend refused it or the limit did, is returned once to
the write that needed it, and the store carries on. It is not remembered, so the next attempt asks
the backend and the limit again. Upstream remembers a failed resize as a past I/O
failure and fails every later operation with it.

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

## Reading and writing without copying

Promise: a program does not pay for bytes it does not use.

- `Range::next_lent` is new. It returns the next key and value
  borrowed until the range is used again, so no key is copied to the heap. A key of a leaf that
  shares leading bytes (below) is rebuilt in one buffer that the range owns.
- `ReadOnlyTable::lent_range` is new. It returns a `LentRange`, a walk forward whose `next_lent`
  lends each pair in the same way. Both ends of the range are found when it is made, so damage
  under either end is reported then.
- `Table::insert_discard` is new. It inserts as `insert` does, without returning or copying the
  old value.
- `ReadTransaction::root_bytes(table)` is new. It returns the size in bytes of the root page of a
  table, read from the table's header alone; a table with no root gives 0.
- `WriteTransaction::peek_table` is new. It opens a table for reading at its current, uncommitted
  state without opening it for writing, and fails with `TableAlreadyOpen` when the table is open
  for writing in the transaction.

These are plain additions. A program that does not call them gets what upstream gives.

Boundary: while a peeked table lives, opening it or deleting it for writing, peeking it again, and
committing the transaction are refused. A peeked table kept past the end of its transaction, and
every guard taken from it, is the caller's duty: drop them before the transaction ends.

## Smaller leaves

In that store, bytes left unused inside the pages in use are 3.2% of them at rest, 4.7%
after three rounds of erasing half the rows and adding as many, and free pages are 0.2% of the
file.

These changes are always on. They change how leaves are written, so they change the bytes of the
file, not the API.

- `Key::compares_as_bytes` is new, with a default of `false`. It says whether a key type orders keys
  exactly as their bytes. Only `&[u8]` answers `true`.
- A leaf of such keys keeps once the leading bytes that all its keys share, at most 255. Such a
  leaf has a page type of its own, and its byte 1 holds their count. The first key is kept whole and
  every later key without them. A tree whose values are the unit type, such as the value sets of a
  multimap table, shares nothing and is written as upstream writes it. An edit in place leaves the
  shared bytes where they are; a key that no longer begins with them rebuilds the leaf instead.
- A leaf that must split is cut at whichever of three places gives two halves that take the fewest
  pages; the first of the three wins a tie. The three are after the pair just inserted, before it,
  and where half the bytes are. For a new pair that ends a run of inserted keys (so a table written
  in key order has full leaves) they are tried in that order; otherwise half the bytes comes first.
- A leaf left under a third of a page by a deletion is joined with its neighbour on the left (on the
  right, for the first leaf), but only when the two fit one page together; the joined leaf then
  replaces both. When they do not fit, the thin leaf is rebuilt alone and the neighbour is kept as it
  is.
- A compaction in `CompactionMode::Maximum` writes every leaf it packs as a plain redb leaf,
  without shared key bytes, so a table whose keys have long shared beginnings can take more bytes
  after it. Ordinary writes share again as they rewrite leaves.

Boundary: see "Files from other builds" for what untouched redb does with these leaves.

## Files from other builds

This fork reads files written by redb 2.6 and by upstream redb as they wrote them. The two things it
writes that upstream does not each carry a mark, so that upstream never reads them wrong:

- A leaf whose keys share leading bytes (see "Smaller leaves") has page type 0x81, where upstream
  writes 1. Byte 1 holds the count of shared bytes and is read only on that type. Upstream does not
  know the type: it opens the file and reads the rows of every other leaf, and a call that reaches
  such a leaf fails with an error or a panic, never with a wrong row.
A file whose keys share nothing, or that holds no `&[u8]` keys, stays readable and writable by
upstream. Do not expect this fork's file to match upstream's byte for byte.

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

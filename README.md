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

- With one option, pages are written before the header that names them, so a reader in another
  process can follow a writer that is still running.
- Damage to a page is reported as damage, not trusted.
- A size limit refuses the one write that needs room while the store carries on.
- With one option, compaction runs in bounded, resumable steps, and an ordinary commit neither trims
  the file nor frees pages after publication.
- With one option, an open after a kill proves the last commit from a list of the pages it took,
  instead of reading the whole file.
- A program can read a table's size, a write transaction's own uncommitted tables, and a range of
  keys without copying more than it needs.

## Reading a file while its writer has it open

Promise: a reader in another process works while the writer runs, and never sees a commit that is
not yet synced.

- `Builder::open_beside_writer_with_backend` is new. It opens an existing database for reading
  through a backend, whether or not another handle, in this process or another, has it open for
  writing. It takes no lock and repairs and writes nothing; whoever supplies the backend answers for
  there being at most one writer. Each `begin_read()` on the returned `ReadOnlyDatabase` reads the
  newest commit that is synced on disk when it is called. When the newest commit is not synced yet,
  or its header is damaged, it reads the commit before it. It is never given a commit that is still
  marked as not yet synced, whatever options it was opened with.
- `Builder::open_alone_with_backend` is new. It opens as `open_beside_writer_with_backend` does,
  for a caller that states that no writer has the file open, or starts one, while the open runs. It
  takes no lock and writes nothing, so the caller must keep writers out itself. It takes the newest
  commit as a writer's open after a kill would, and proves it. A commit still marked as not yet
  synced is synced first, and the open is refused if that sync fails.
- `ReadTransaction::commit_id` is new. It returns the id of the commit a read transaction reads.
  Ids rise with every commit of a file, and two transactions that read the same commit give the same
  id.
- `Builder::set_held_commits_callback` is new. It tells a database opened for writing which commits
  readers it cannot see still hold. Before the writer reuses pages that a commit freed, it calls the
  given function, which answers the id of the oldest commit such a reader holds, or `None` when none
  is held. No page that this commit or a later one can reach is reused. The function is called while
  a commit is in progress, so it must not wait on that commit.

Switched on by: `Builder::set_held_commits_callback`. A database opened without it does none of the
following. With it:

- the writer asks which commits are held before it reuses freed pages;
- a commit writes all its pages to the file before it writes the header that names them, and then
  syncs once; a commit that grows the file also syncs after each growth, as upstream does;
- the header is written twice: first marked "not yet synced", which makes a reader serve the
  previous commit meanwhile, then with the mark cleared once the sync is done;
- the pages of the system tables that a commit frees are freed by a later commit, behind the held
  commits, as any other freed page is;
- a write transaction does not run the pass that frees pages after publication, because that pass
  would free what readers outside the process may still hold.

`Builder::open_beside_writer_with_backend` and `ReadTransaction::commit_id` need no option. Opening
beside a writer is a call a program makes on purpose.

Boundary: the held-commits callback is for a database with one exclusive writer. The open refuses
it together with upstream's shared-file modes (`ConcurrencyMode::SingleWriter` and
`ConcurrencyMode::MultiWriter`).

Boundary: a reader beside the writer reads the file's header until two reads in a row agree, at most
four reads. If none agree it stays on the commit it has. Opening beside a writer on a file that has
no header returns an error.

Boundary: a program that reads beside a writer announces its hold through the held-commits callback
before it begins the read. A reader that begins first can be given the commit before, or a damage
error, if the writer frees that commit's pages meanwhile.

Boundary: the "not yet synced" mark is written only by a commit of a database with a held-commits
callback, with incremental recovery (see "Fast open after a kill"), or in a shared-file mode. After a kill that left the mark set, readers beside the
writer answer from the commit before it. They go on doing so until a writer has opened the file and
proved the commit (see "Fast open after a kill"), which syncs it and clears the mark in the file.
From then on readers answer from that commit, without the writer committing anything. A reader
opened with `open_alone_with_backend` does not wait: it syncs the marked
commit and answers from it, and leaves the mark in the file.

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
  refusal half way. Growth to make the room is subject to the size limit; refused, it leaves every
  page free that was free before, and the file as long.
- `WriteTransaction::release_freed()` is new. While a size limit is set, it gives the transaction
  the pages earlier commits freed that no reader holds, up to `RELEASE_PAGES`, so a write that fits
  in them is served instead of refused; without a limit it does nothing. Call it before writing.
  The commit releases what is left, and an abort takes the pages back.

Switched on by: the growth steps are always on. `admit_growth` takes effect only when a backend
overrides it. Refusal takes effect only after `set_file_size_limit` is called with a limit. A write
transaction that begins while a limit is set does not run the pass that frees pages after
publication, because that pass commits again and a limit could refuse it.

A durable commit that is refused for room before it is published is undone, as an abort undoes it,
and the error is returned to the caller; the handle stays usable. This holds on a database opened
with any of the options `set_held_commits_callback`, `set_incremental_recovery` or
`set_manual_compaction`, for a transaction that begins while a limit is set, and for every
`commit_in_group`. Otherwise a commit is as upstream's.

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
- A header slot written with fast open on (see "Fast open after a kill") holds the eight bytes
  `pagelist` at bytes 88 to 95, then the first page of the commit's page list, or eight bytes of
  0xFF when it has none. Upstream writes zeros there and ignores them. A slot without the mark names
  no list, so with fast open this fork proves a commit upstream wrote by every page it reaches.

A file whose keys share nothing, or that holds no `&[u8]` keys, stays readable and writable by
upstream. Do not expect this fork's file to match upstream's byte for byte.

Bytes 3840 to 4095 of page 0 are contextdb's. The header ends at byte 320 and the first region starts
at the page size, 4096 by default; this fork never writes or reads the bytes between, and contextdb
keeps its store format lines there.

## Fast open after a kill

Promise: after a kill, the database opens at once on the last commit it can prove, and the free
pages are found afterwards, a bounded step at a time.

- `Builder::set_incremental_recovery(true)` is new. Each commit that is not two-phase writes the
  list of the pages it took, in pages of its own, and its header names the first of them. The commit
  writes its pages, the list among them, to the file before it writes the header, and still takes
  one sync; a growth of the file takes no sync of its own. Without a held-commits callback the new
  header slot is first written on its own, so the header is written three times. Each list page's
  checksum is tied to its commit, so an older commit's list never proves a newer one.
- An open of a file that has no saved free-page map checks the last commit by the pages on its
  list, instead of reading every page of the file. If a page on the list fails its checksum, the
  list is damaged, or a list entry is repeated or out of order, or the chain of list pages loops,
  the open falls back to the commit before it. When the dropped commit's mark was clear, it had
  returned, and `Database::opened_past_damaged_commit()` answers true for the life of the handle.
- An open that leaves a commit behind takes it out of the header before any of its pages is used
  again, so that no later cut can bring it back.
- Every page of the file then counts as taken until `Database::recovery_step(allowance)` has
  found the free ones. Each call looks at up to `allowance` pages, waits for a write transaction
  to end, and returns how many are left; it returns 0 when none are. The sweep first marks every
  page the commit reaches: its tables, the pages its freed-page tables hold back, and its list.
  Only when that is done does it free the pages nothing reaches. So until the marking has ended,
  none of the pages the file held at the open is handed out; new writes meanwhile take new room,
  and the file grows in steps of 4 MiB. Pages freed by earlier commits are not released
  while the sweep runs.
- `Database::recovery_state()` returns the pages left to look at (`None` when no sweep runs), the
  file's length, and the length it may grow to (`u64::MAX` when there is no size limit).
- `Database::check_integrity` also checks the newest commit's list: a damaged list makes it answer
  false and repair. While the sweep runs, a whole store answers true; a write that a panic dropped
  during the sweep makes it answer false. Its repair ends the sweep.
- A sweep that meets damage returns `StorageError::Corrupted` and does so again on every later call;
  it frees nothing, because pages are freed only after the marking has ended.
- A clean close finishes the sweep before it saves the free-page map. A close writes no commit when
  nothing is pending. Commits that wait for a durable one are made durable before that save, by a
  commit of their own; if the size limit refuses that one, the close returns the error, and the
  commits that waited are lost. If it refuses the room that save needs, the close succeeds and
  leaves the file to the next open's sweep.
- A reader opened with `open_beside_writer_with_backend` and this option checks each new commit it
  is given by its list before reading it, and falls back to the commit before it in the same way.
  It never moves to a newer commit still marked. Its own `opened_past_damaged_commit()` can answer
  true with nothing damaged when a writer had the file open during the check, since a commit the
  writer replaced meanwhile fails the same way, and the answer then stays until the reader checks
  a newer commit, after the writer has closed too. It means damage when the caller knows no writer
  had the file open.
- A durable commit also lists the pages of the `Durability::None` commits before it, which it makes
  durable. Until then `begin_read` begins on the last durable commit, in this program as beside it,
  and a kill opens on that one. `Database::begin_read_including_non_durable()` begins on the newest,
  and `Database::has_pending_non_durable_commit()` says whether one waits.
- `WriteTransaction::commit_in_group()` makes such a commit, once its own pages are written and 256
  more are free for the durable commit that is to follow, so that a full file does not refuse that
  one. Otherwise it syncs, and with it those that wait: where the size limit leaves no such room,
  where 64 commits or 8,192 pages would wait, and where the transaction changed a persistent
  savepoint or is prepared. It returns which of the two it did, `SyncedBy`. Refused for room, it
  leaves the commits that wait as they were, and the handle takes writes. It works without this
  option too. `Durability::None` keeps no room: a full file can refuse such a commit part way, and
  then the handle takes no more writes, or the one that is to make it durable.
- A commit that made or deleted a persistent savepoint writes no list and syncs its pages before its
  header, since the savepoint can be of a commit that waited.
- A write transaction does not run the pass that frees pages after publication. The pages of the
  list of the commit a commit supersedes are freed like the system tables' pages: by a later commit.

Switched on by: `set_incremental_recovery(true)`; it defaults to `false`. Without it none of this
is done. A commit that is two-phase writes no list, and an open that finds a saved free-page map
uses it as upstream does. The option is refused with a shared-file mode
(`ConcurrencyMode::SingleWriter` or `ConcurrencyMode::MultiWriter`), on the writer's open and on
every read-only open.

Boundary: only a commit whose mark was clear is reported, a damaged header slot among them; a
marked commit is dropped silently, and so is a commit that returned just before a power cut whose
clearing write was lost. A two-phase commit is not read at open, and a damaged two-phase header
slot refuses the open with `StorageError::Corrupted`, as does a commit before that cannot be
proved. Damage below what an open reads is reported when the page is read only with
`Builder::set_verify_on_read(true)`; with it off, the default, the page is handed out as it is.

Boundary: a commit that names no list syncs its pages before its header, one sync more than
without this option. That is a commit that took more than 65,536 pages (the list's own pages
counted), and a two-phase commit, such as the one a close writes to save the free-page map.

## Bounded compaction

Promise: a program can bring a file back to the size of its data in steps, each of which does a
bounded amount of work and can be resumed, and a commit does not trim the file or free pages on its
own meanwhile.

- `Builder::set_manual_compaction(true)` is new. A commit then does not trim the file, does not run
  the pass that frees pages after publication, and frees pages only at its own end. It releases the
  pages freed by earlier commits, which no reader holds, within an allowance of about the pages it
  took: at least `RELEASE_PAGES` (4,096) and at most 131,072, and at most 4,096 where the file is held
  at its length (below), less what an earlier release in the same transaction already spent. The
  rest waits for a later commit. The file is trimmed by a compaction step and by a clean close.
  `RELEASE_PAGES` is a public constant. `WriteTransaction::DRAIN_BYTES` is the most memory a commit
  holds for the freed-page lists it reads, writes and releases.
- `WriteTransaction::compact_pages_choosing(allowance, from, stop, skip, selected)` is new. It is one step of the pass. First it
  releases freed pages that no reader holds, up to `RELEASE_PAGES`. Then, in tree order, it moves
  each page that lies at or past the length the data packs to into the lowest place wholly below
  it, with the pages above it copied within the file, and passes by a page that has no such place.
  One `allowance` is charged for each page read and each page written; the first movable block
  moves whatever its size. It returns a `CompactionStep` (`read`,
  `moved`, `written`, `ended`) and an opaque position to go on from. A block of several pages
  with no free place wholly below it has the next whole walk hold the aligned run of its size
  nearest under it, within the 256 pages under it, so the smaller pages in that run move out and
  the block can follow; the run is held only inside each step. Each look for such a run is charged
  to the allowance and counted in `read` as one page. A walk that holds a run and moves nothing
  ends the pass, and so does a walk that moves nothing and meets no block it has not tried, so a
  pass always ends. A block whose nearest clearable run lies further down stays where it is, so a
  pass run straight after erasing much of a store can leave the file longer than the shortest it
  could be. While the free-page sweep of an open after a kill is running, a step does
  nothing. While a persistent or ephemeral savepoint exists, a step refuses, as `Database::compact`
  does, with the same `CompactionError` carried in `StorageError::Backend`.
- It also takes a number of free pages under
  which the pass ends, and a retry count that passes by the first `skip - 1` candidates and takes
  the next alone; `selected` says whether the step had chosen a page, also when it fails.
- The step holds the file at its length: growth is limited to the file's length until the
  transaction ends, then the limit is restored. `prepare_compaction_commit()` does the same, sets the
  commit to trim fully, and releases freed pages up to `RELEASE_PAGES`; call it after the step's
  changes. A growth the commit is then refused undoes the commit.
- `compaction_position(moved)` returns the place of the pass under way, if any, and whether its
  walk has moved a page. The place is kept in a system table.
  `compaction_state()` returns the free pages, the total pages, the pages the last commit freed, and
  whether the store rests: no pass is under way and nothing waits for release.
  `compaction_space(&mut allowance)` adds the pages waiting for release that no reader holds,
  counted up to the last commit's freed pages and read within the allowance.
- `compaction_mark()` returns the last committed id and the oldest commit a reader holds, held
  commits included, clamped to it. `readers_hold_freed_pages()` says whether a live reader holds back
  freed pages that would otherwise be released. `last_commit_low_mark()` returns the free pages the
  last commit began with, less the most pages it had taken and not committed at any moment; `None`
  when the commit lengthened the file or manual compaction is off.
- `WriteTransaction::flush_freed_pages()` writes the freed-page list of the tables to the file once
  it holds `RELEASE_PAGES` pages, so the list is not held in memory. It may be called while a table
  is open. Abort the transaction if it returns an error.
- `Database::compact` returns `TransactionInProgress` while a read transaction of the handle exists,
  and, when a held-commits callback is set, while the callback names a held commit. If a rebuild of
  the free-page map after a kill is pending, it finishes that before it drains.

Switched on by: `set_manual_compaction(true)`; it defaults to `false`. The compaction calls above
work on any database, and `RELEASE_PAGES` bounds a step's release on every database. The bounded
release of an ordinary commit applies with `set_manual_compaction` or `set_incremental_recovery`.

Boundary: a panic caught inside a compaction step, inside the first stage of a commit, or in a
transaction that released pages, leaves the handle refusing writes until the next open. After a panic that poisons the library's state, close
returns an error and writes nothing, and the file is left for the next open to recover.

Boundary: open only files that this library or upstream wrote. A crafted file whose branch pages
share children, with valid checksums, can make one step of the rebuild after a kill slow without
bound, and deleting a table on it frees a shared child twice. A failing disk does not produce such
a file.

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

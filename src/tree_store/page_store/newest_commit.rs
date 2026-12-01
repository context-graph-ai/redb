//! What an open after a kill finds of the newest saved commit, decided in one table.
use super::TransactionalMemory;
use super::cached_file::PagedCachedFile;
use super::commit_pages::Listing;
use super::header::{DatabaseHeader, UnrepairedDatabaseHeader};
use crate::db::Database;
use crate::{DatabaseError, Result, StorageError};
use alloc::string::ToString;
use alloc::sync::Arc;

/// What an open knows of a writer of the same file
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opening {
    /// It takes the file's locks: the writer's own open, or a plain read-only one
    Locked,
    /// A writer may be committing while it reads: it takes no lock and repairs nothing
    BesideWriter,
    /// Its caller states that no writer runs while it opens: it takes no lock and writes nothing
    Alone,
}

/// How the open proves the commit a header slot names
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    /// By the list of the pages it took, written for that commit alone
    List,
    /// By its roots alone: it names no list, so its pages were synced before its header
    Roots,
    /// By every page its trees reach: redb wrote its slot, which names no list
    Whole,
    /// Not read: a two-phase commit synced its pages before the header that names it as such
    TwoPhase,
}

/// What the proof of a commit gave
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    Passed,
    Failed,
}

/// What an open found of the newest saved commit
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// It is whole, and the open stands on it
    Kept,
    /// A kill or a power cut cut it short before it returned: dropped for the commit before it
    DroppedCut,
    /// It had been synced and was damaged on disk since: dropped for the commit before it
    DroppedDamaged,
    /// Neither it nor a commit before it that is still whole: the open is refused
    NothingWhole,
}

impl Proof {
    /// How a commit naming `list` is proved, `two_phase` when the header says it was two-phase
    pub(super) fn of(two_phase: bool, list: Listing) -> Proof {
        match (two_phase, list) {
            (true, _) => Proof::TwoPhase,
            (false, Listing::At(_)) => Proof::List,
            (false, Listing::Unlisted) => Proof::Roots,
            (false, Listing::Redb) => Proof::Whole,
        }
    }

    // Reads the newest commit's pages as this says; a two-phase commit is not read
    fn check(self, mem: &Arc<TransactionalMemory>) -> Result<Check> {
        if self == Proof::TwoPhase {
            return Ok(Check::Passed);
        }
        let roots = (mem.get_data_root(), mem.get_system_root());
        let listed = match self {
            Proof::Whole => Ok(None),
            _ => mem.listed_commit_pages().map(Some),
        };
        match listed.and_then(|listed| {
            Database::verify_checksums(mem.clone(), roots.0, roots.1, listed.as_ref())
        }) {
            Ok(true) => Ok(Check::Passed),
            Ok(false) | Err(StorageError::Corrupted(_)) => Ok(Check::Failed),
            Err(error) => Err(error),
        }
    }
}

impl Found {
    /// The open's one decision. The mark is cleared only after the sync that makes a commit
    /// whole, so a marked commit had not returned and one with the mark clear had. A two-phase
    /// commit is never dropped: the commit before it is not kept whole, and another process may
    /// be reading its slot
    pub(crate) fn of(proof: Proof, marked: bool, check: Check) -> Found {
        use Check::{Failed, Passed};
        match (proof, marked, check) {
            (_, _, Passed) => Found::Kept,
            (Proof::TwoPhase, _, Failed) => Found::NothingWhole,
            (Proof::List | Proof::Roots | Proof::Whole, true, Failed) => Found::DroppedCut,
            (Proof::List | Proof::Roots | Proof::Whole, false, Failed) => Found::DroppedDamaged,
        }
    }
}

impl DatabaseHeader {
    /// Called when the slot the god byte names failed its checksum, before the other is taken
    pub(super) fn past_failed_slot(&mut self) -> Result {
        let proof = Proof::of(self.two_phase_commit, self.primary_slot().listing);
        match Found::of(proof, self.primary_unflushed, Check::Failed) {
            Found::NothingWhole => Err(StorageError::Corrupted(
                "Primary is corrupted despite 2-phase commit".to_string(),
            )),
            found => {
                self.found = found;
                self.primary_unflushed = false;
                Ok(())
            }
        }
    }
}

impl TransactionalMemory {
    /// Syncs a growth of the file before the commit that grew it goes on. With the free-page
    /// record every open after a kill takes the layout from the file's whole pages, so the
    /// commit's one sync covers the growth
    pub(super) fn sync_growth(&self) -> Result {
        if !self.incremental_recovery {
            self.storage.sync_file()?;
        }
        Ok(())
    }

    /// The file's end a header is read against. A cut while the file grew can leave it inside a
    /// page, and no commit that returned reaches past the last whole page, so where the last
    /// writer did not close cleanly the end is that page's
    pub(super) fn whole_pages(
        storage: &PagedCachedFile,
        header: &UnrepairedDatabaseHeader,
        page_size: usize,
    ) -> Result<u64> {
        let len = storage.raw_file_len()?;
        Ok(if header.unclean() {
            len - len % page_size as u64
        } else {
            len
        })
    }

    /// The header the open reads against the file's end, and whether it needs recovery, which a
    /// read-only open refuses. A part page a cut left is cut off only once the header has made
    /// a layout of the whole pages, so a file too short to hold one is never cut
    pub(super) fn finalize_whole_pages(
        storage: &PagedCachedFile,
        unrepaired: UnrepairedDatabaseHeader,
        page_size: usize,
        read_only: bool,
    ) -> Result<(DatabaseHeader, bool), DatabaseError> {
        let end = Self::whole_pages(storage, &unrepaired, page_size)?;
        let needs_recovery = unrepaired.recovery_required(end) || unrepaired.primary_unflushed();
        if needs_recovery && read_only {
            return Err(DatabaseError::RepairAborted);
        }
        let (header, _) = unrepaired.finalize(end)?;
        if end < storage.raw_file_len()? {
            storage.resize(end)?;
        }
        Ok((header, needs_recovery))
    }

    /// Whether a commit naming `list` syncs its pages before its first header write: were only
    /// that write to land, an open after a kill would prove it by its roots alone. Otherwise a
    /// reader outside this process may follow the header as soon as it lands, so every page it
    /// names reaches the file first; the one sync after the header then covers them all
    pub(super) fn syncs_first(list: Listing) -> bool {
        Proof::of(false, list) == Proof::Roots
    }

    /// Whether a one-phase commit writes its slot before the write that makes it the primary.
    /// Under held commits the swap carries the slot with the mark; a torn swap leaves the slot
    /// the god byte does not name, or names it marked
    pub(super) fn writes_slot_first(&self, two_phase: bool) -> bool {
        two_phase || self.held_commits.is_none()
    }

    /// Proves the newest commit; one that fails is dropped for the commit before it, never for a
    /// newer one, and what the open found stays on the handle. The header has already taken the
    /// commit before when the newest one's slot failed its checksum
    pub(crate) fn prove_newest(self: &Arc<Self>) -> Result {
        let mut found = self.found();
        loop {
            let (proof, marked) = self.newest_commit();
            match (found, Found::of(proof, marked, proof.check(self)?)) {
                (_, Found::Kept) => break,
                (Found::Kept, dropped @ (Found::DroppedCut | Found::DroppedDamaged))
                    if self.step_back() =>
                {
                    found = dropped;
                }
                _ => {
                    return Err(StorageError::Corrupted(
                        "All roots are corrupted".to_string(),
                    ));
                }
            }
        }
        self.header(|h| h.found = found);
        // A commit still marked unsynced is served only once a sync has made it durable
        if self.header(|h| h.primary_unflushed) {
            self.storage.flush()?;
            self.header(|h| h.primary_unflushed = false);
        }
        Ok(())
    }

    /// Beside the writer, each new commit is proved before it is read
    pub(crate) fn prove_new_commit(self: &Arc<Self>) -> Result {
        if self.beside_writer && self.incremental_recovery && self.load_newest_commit()? {
            self.prove_newest()?;
        }
        Ok(())
    }

    /// How the newest commit is proved, and whether its header still marks it unsynced
    fn newest_commit(&self) -> (Proof, bool) {
        self.header(|h| {
            let proof = Proof::of(h.two_phase_commit, h.primary_slot().listing);
            (proof, h.primary_unflushed)
        })
    }

    /// Takes the commit before the newest one, never a newer one; false when there is none. That
    /// commit was synced before the newest one was written, so it is not marked
    fn step_back(&self) -> bool {
        let older =
            self.header(|h| h.secondary_slot().transaction_id < h.primary_slot().transaction_id);
        self.clear_read_cache();
        older && self.repair_primary_corrupted()
    }

    /// What the open found, for the life of the handle
    pub(crate) fn found(&self) -> Found {
        self.header(|h| h.found)
    }
}

#[cfg(test)]
mod tests {
    use super::{Check, Found, Proof};

    #[test]
    fn every_case_of_the_open_decision() {
        use Found::{DroppedCut, DroppedDamaged, Kept, NothingWhole};
        let rows = [
            (Proof::List, true, [Kept, DroppedCut]),
            (Proof::List, false, [Kept, DroppedDamaged]),
            (Proof::Roots, true, [Kept, DroppedCut]),
            (Proof::Roots, false, [Kept, DroppedDamaged]),
            (Proof::Whole, true, [Kept, DroppedCut]),
            (Proof::Whole, false, [Kept, DroppedDamaged]),
            (Proof::TwoPhase, true, [Kept, NothingWhole]),
            (Proof::TwoPhase, false, [Kept, NothingWhole]),
        ];
        for (proof, marked, found) in rows {
            let checks = [Check::Passed, Check::Failed];
            for (check, found) in checks.into_iter().zip(found) {
                let got = Found::of(proof, marked, check);
                assert_eq!(got, found, "{proof:?}, marked {marked}, {check:?}");
            }
        }
    }
}

//! The list of the pages a commit took, written in pages of their own that its header names. An
//! open after a kill checks only the pages on the list, and a reader beside the writer checks each
//! new commit the same way.
use super::header::TransactionHeader;
use super::{Page, PageHint, PageImpl, PageNumber, TransactionalMemory, xxh3_checksum};
use crate::error::LockResultExt;
use crate::sync::Mutex;
use crate::transaction_tracker::TransactionId;
use crate::transactions::{
    CHAIN_PAGINATION, PageList, SystemFreedTree, TransactionIdWithPagination,
};
use crate::tree_store::BtreeHeader;
use crate::{Result, StorageError};
use alloc::vec::Vec;
use core::cell::RefCell;

/// The most entries a list holds, its own pages among them: a check holds 8 bytes and a bit each.
pub(super) const LONGEST: usize = 65_536;

/// Entries a list page holds: 8 bytes for the next page, 2 for the count, 16 for the checksum.
pub(super) fn capacity(page_size: usize) -> usize {
    (page_size - 26) / 8
}

/// A commit's list as it was written, in rising order of place, 8 bytes a page: its key, whose
/// last bit is set once a check has read the page, which catches a tree that loops.
pub(crate) struct Listed(RefCell<Vec<u64>>);

/// A page's place, then its order, then that bit: rising with the place for pages that do not
/// overlap.
fn key(page: PageNumber) -> u64 {
    ((u64::from(page.region) << 32 | u64::from(page.page_index) << page.page_order) << 6)
        | u64::from(page.page_order) << 1
}

impl Listed {
    /// `None` for a page the commit does not list, else whether this is its first read.
    pub(crate) fn first(&self, page: PageNumber) -> Option<bool> {
        let mut pages = self.0.borrow_mut();
        let at = pages.binary_search_by(|listed| (listed | 1).cmp(&(key(page) | 1)));
        let listed = &mut pages[at.ok()?];
        let first = *listed & 1 == 0;
        *listed |= 1;
        Some(first)
    }
}

pub(super) fn next(bytes: &[u8]) -> Option<PageNumber> {
    (bytes[..8] != [255; 8]).then(|| PageNumber::from_le_bytes(bytes[..8].try_into().unwrap()))
}

/// Bytes 88..96 of a slot this library wrote with fast open, which redb leaves zero
const LISTED: [u8; 8] = *b"pagelist";

/// The list a header slot names, in bytes 88..104: none in a slot redb wrote, or this library with
/// fast open off; none in one whose commit synced its pages first; or the list's first page
#[derive(Clone, Copy)]
pub(super) enum Listing {
    Redb,
    Unlisted,
    At(PageNumber),
}

impl Listing {
    pub(super) fn of(fast_open: bool, list: Option<PageNumber>) -> Self {
        match (fast_open, list) {
            (false, _) => Listing::Redb,
            (true, None) => Listing::Unlisted,
            (true, Some(head)) => Listing::At(head),
        }
    }

    pub(super) fn read(bytes: &[u8]) -> Self {
        Self::of(bytes[..8] == LISTED, next(&bytes[8..]))
    }

    /// Leaves zero what redb leaves zero
    pub(super) fn write(self, bytes: &mut [u8]) {
        let head = match self {
            Listing::Redb => return,
            Listing::Unlisted => [255; 8],
            Listing::At(head) => head.to_le_bytes(),
        };
        bytes.copy_from_slice([LISTED, head].as_flattened());
    }
}

fn entries(bytes: &[u8]) -> impl Iterator<Item = PageNumber> + '_ {
    let len = usize::from(u16::from_le_bytes(bytes[8..10].try_into().unwrap()));
    (bytes[10..10 + 8 * len].chunks_exact(8))
        .map(|entry| PageNumber::from_le_bytes(entry.try_into().unwrap()))
}

/// Mixed into each list page's checksum: a page that still holds another commit's list never
/// checks, so it cannot prove this one
pub(super) fn tie(id: TransactionId, roots: [Option<BtreeHeader>; 2]) -> u128 {
    let roots = roots.into_iter().flatten();
    roots.fold(id.raw_id().into(), |tie, root| {
        tie.rotate_left(1) ^ root.checksum
    })
}

/// The list the slot's commit names, and what ties each of its pages to that commit
pub(super) fn list(slot: &TransactionHeader) -> (Option<PageNumber>, u128) {
    let roots = [slot.user_root, slot.system_root];
    let head = match slot.listing {
        Listing::Redb | Listing::Unlisted => None,
        Listing::At(head) => Some(head),
    };
    (head, tie(slot.transaction_id, roots))
}

/// Holds a retired list's pages, which a freed-table entry under the chain's pagination names, for
/// the system pages freed after this commit; false for any other entry
pub(crate) fn hold_retired(
    key: TransactionIdWithPagination,
    list: &PageList,
    allowance: &mut usize,
    later: &Mutex<Vec<PageNumber>>,
) -> Result<bool> {
    if key.pagination_id != CHAIN_PAGINATION {
        return Ok(false);
    }
    let pages = list.pages()?;
    *allowance = allowance.saturating_sub(pages.len());
    later.lock().unwrap().extend(pages);
    Ok(true)
}

fn read(mem: &TransactionalMemory, number: PageNumber, tie: u128) -> Result<PageImpl> {
    mem.validate_page(number)?;
    if number.page_order != 0 {
        return Err(StorageError::Corrupted("Invalid commit page".into()));
    }
    let page = mem.get_page(number, PageHint::None)?;
    let bytes = page.memory();
    let end = bytes.len() - 16;
    let len = usize::from(u16::from_le_bytes(bytes[8..10].try_into().unwrap()));
    if (xxh3_checksum(&bytes[..end]) ^ tie).to_le_bytes() != bytes[end..] || 10 + 8 * len > end {
        return Err(StorageError::Corrupted("Invalid commit page chain".into()));
    }
    Ok(page)
}

/// Fills the chain from `head`, whose links are written, with `pages` in rising order
pub(super) fn write(
    mem: &TransactionalMemory,
    mut head: Option<PageNumber>,
    mut pages: Vec<PageNumber>,
    tie: u128,
) -> Result {
    pages.sort_unstable_by_key(|page| key(*page));
    let mut pages = pages.into_iter();
    let capacity = capacity(mem.get_page_size());
    while let Some(number) = head {
        let mut page = mem.get_page_mut(number)?;
        let bytes = page.memory_mut();
        head = next(bytes);
        let end = bytes.len() - 16;
        bytes[8..].fill(0);
        let mut len = 0u16;
        for number in pages.by_ref().take(capacity) {
            let at = 10 + 8 * usize::from(len);
            bytes[at..at + 8].copy_from_slice(&number.to_le_bytes());
            len += 1;
        }
        bytes[8..10].copy_from_slice(&len.to_le_bytes());
        let checksum = xxh3_checksum(&bytes[..end]) ^ tie;
        bytes[end..].copy_from_slice(&checksum.to_le_bytes());
    }
    assert!(pages.next().is_none(), "Commit page list too short");
    Ok(())
}

impl TransactionalMemory {
    pub(crate) fn next_commit_page(
        &self,
        number: PageNumber,
        tie: u128,
    ) -> Result<Option<PageNumber>> {
        Ok(next(read(self, number, tie)?.memory()))
    }

    pub(crate) fn visit_commit_chain(
        &self,
        (mut head, tie): (Option<PageNumber>, u128),
        mut visitor: impl FnMut(PageNumber, &[u8]) -> Result,
    ) -> Result {
        // A chain longer than the longest list's is a loop
        let mut links = 0..=LONGEST / capacity(self.get_page_size());
        while let Some(number) = head {
            if links.next().is_none() {
                return Err(StorageError::Corrupted("Cyclic commit page chain".into()));
            }
            let page = read(self, number, tie)?;
            head = next(page.memory());
            visitor(number, page.memory())?;
        }
        Ok(())
    }

    /// The pages the newest commit took, for a check of that commit alone
    pub(crate) fn listed_commit_pages(&self) -> Result<Listed> {
        let (head, tie) = self.commit_pages_head();
        let Some(head) = head else {
            // A commit with no list took no page, or synced its pages before its header: only
            // its roots are new to a check
            let roots = [self.get_data_root(), self.get_system_root()].into_iter();
            let mut roots: Vec<_> = roots.flatten().map(|root| key(root.root)).collect();
            roots.sort_unstable();
            return Ok(Listed(RefCell::new(roots)));
        };
        let mut listed: Vec<u64> = Vec::new();
        self.visit_commit_chain((Some(head), tie), |_, bytes| {
            listed.reserve_exact(usize::from(u16::from_le_bytes(
                bytes[8..10].try_into().unwrap(),
            )));
            for number in entries(bytes) {
                self.validate_page(number)?;
                // The list is written in rising order: a page not past the one before is damage
                let end = |last: u64| ((last >> 6) + (1 << (last >> 1 & 31))) << 6;
                if listed.last().is_some_and(|&last| key(number) < end(last)) {
                    return Err(StorageError::Corrupted("Repeated commit page".into()));
                }
                listed.push(key(number));
            }
            Ok(())
        })?;
        Ok(Listed(RefCell::new(listed)))
    }

    /// The pages of the list the commit being made supersedes, and of one a repair superseded
    pub(crate) fn superseded_commit_pages(&self) -> Result<Vec<PageNumber>> {
        let mut chain = self.repair_superseded.lock().or_poisoned()?.clone();
        self.visit_commit_chain(self.commit_pages_head(), |page, _| {
            chain.push(page);
            Ok(())
        })?;
        Ok(chain)
    }
}

/// Files a superseded list under `id`, apart from its freed pages: the next release frees it with
/// that commit's system pages
pub(crate) fn retire_commit_pages(
    tree: &mut SystemFreedTree,
    id: TransactionId,
    chain: &[PageNumber],
) -> Result {
    if chain.is_empty() {
        return Ok(());
    }
    let key = TransactionIdWithPagination {
        transaction_id: id.raw_id(),
        pagination_id: CHAIN_PAGINATION,
    };
    let mut list = tree.insert_reserve(&key, PageList::required_bytes(chain.len()))?;
    list.as_mut().clear();
    for page in chain {
        list.as_mut().push_back(*page);
    }
    Ok(())
}

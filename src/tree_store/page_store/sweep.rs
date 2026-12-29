//! Finds the free pages after a kill, in bounded steps. The open counts every page taken; the
//! sweep marks each page the commit it opened on reaches: its trees, the pages its freed tables
//! hold back, and its list. Then it frees every other page the file held when it began.
use super::layout::DatabaseLayout;
use super::{PageHint, PageNumber, PageResolver, TransactionalMemory};
use crate::error::LockResultExt;
use crate::transactions::TransactionIdWithPagination;
use crate::transactions::{DATA_FREED_TABLE, PageList, SYSTEM_FREED_TABLE};
use crate::tree_store::{BtreeHeader, LeafAccessor, PagePath, visit_tables_from};
use crate::types::Value;
use crate::{Result, StorageError, TableHandle};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

pub(crate) struct Sweep {
    layout: DatabaseLayout,
    roots: [Option<BtreeHeader>; 2],
    // The next page of the commit's list to mark
    list: (Option<PageNumber>, u128),
    // Where the walk of the trees goes on: the namespace, the table it is in and the position
    walk: Option<(usize, Option<String>, Vec<u32>)>,
    // A bit for each page of the layout
    live: Vec<u64>,
    // The next page the free phase looks at
    at: (u32, u32),
    failed: bool,
}

fn damage() -> StorageError {
    StorageError::Corrupted("Free space not found: recovery damage".into())
}

impl Sweep {
    pub(super) fn new(
        layout: DatabaseLayout,
        roots: [Option<BtreeHeader>; 2],
        list: (Option<PageNumber>, u128),
    ) -> Self {
        let pages =
            u64::from(layout.num_regions()) * u64::from(layout.full_region_layout().num_pages());
        Self {
            layout,
            roots,
            list,
            walk: Some((0, None, Vec::new())),
            live: vec![0; usize::try_from(pages.div_ceil(64)).unwrap()],
            at: (0, 0),
            failed: false,
        }
    }

    // Whether `page` was not marked before
    fn mark(&mut self, mem: &TransactionalMemory, page: PageNumber) -> Result<bool> {
        TransactionalMemory::check_page_in(self.layout, page)?;
        let region = u64::from(self.layout.full_region_layout().num_pages());
        let start =
            u64::from(page.region) * region + (u64::from(page.page_index) << page.page_order);
        let bit = |page: u64| (usize::try_from(page / 64).unwrap(), page % 64);
        if self.live[bit(start).0] >> bit(start).1 & 1 == 1 {
            return Ok(false);
        }
        for page in start..start + (1 << page.page_order) {
            self.live[bit(page).0] |= 1 << bit(page).1;
        }
        #[cfg(debug_assertions)]
        mem.mark_debug_allocated_page(page);
        #[cfg(not(debug_assertions))]
        let _ = mem;
        Ok(true)
    }

    fn remaining(&self) -> u64 {
        let regions = self.at.0..self.layout.num_regions();
        let pages: u64 = regions
            .map(|region| u64::from(self.layout.region_layout(region).num_pages()))
            .sum();
        pages - u64::from(self.at.1) + u64::from(self.list.0.is_some() || self.walk.is_some())
    }

    fn step(&mut self, mem: &Arc<TransactionalMemory>, mut allowance: usize) -> Result<u64> {
        while allowance > 0
            && let Some(page) = self.list.0
        {
            allowance -= 1;
            self.list.0 = if self.mark(mem, page)? {
                mem.next_commit_page(page, self.list.1)?
            } else {
                None
            };
        }
        // Each page the trees reach, and the pages their freed tables hold back, are marked. A
        // step goes on down the path to its place, which costs nothing as those are marked
        while allowance > 0
            && let Some((namespace, name, position)) = self.walk.take()
        {
            let root = self.roots[namespace];
            let width = (
                TransactionIdWithPagination::fixed_width(),
                PageList::fixed_width(),
            );
            let freed = [DATA_FREED_TABLE.name(), SYSTEM_FREED_TABLE.name()];
            let freed =
                |table: Option<&str>| namespace == 1 && table.is_some_and(|t| freed.contains(&t));
            let mut visit =
                |table: Option<&str>, path: &PagePath, read: &mut bool, page: Option<&[u8]>| {
                    let Some(page) = page else {
                        if allowance == 0 {
                            return Ok(false);
                        }
                        allowance -= usize::from(self.mark(mem, path.page_number())?);
                        *read |= freed(table);
                        return Ok(true);
                    };
                    if freed(table) {
                        let leaf = LeafAccessor::new(page, width.0, width.1);
                        for entry in (0..leaf.num_pairs()).map(|i| leaf.entry(i).unwrap()) {
                            for waiting in PageList::from_bytes(entry.value()).pages()? {
                                self.mark(mem, waiting)?;
                            }
                        }
                    }
                    Ok(true)
                };
            let walk = (
                PageResolver::new(mem.clone()),
                PageHint::Clean,
                &BTreeMap::new(),
            );
            let from = (name.as_deref(), position.as_slice());
            let stopped = visit_tables_from(root, walk, from, &mut BTreeMap::new(), &mut visit)?;
            self.walk = match stopped {
                Some((name, at)) => Some((namespace, name, at)),
                None => (namespace == 0).then(|| (1, None, Vec::new())),
            };
        }
        while allowance > 0 && self.walk.is_none() && self.at.0 < self.layout.num_regions() {
            let (region, page) = self.at;
            if page == self.layout.region_layout(region).num_pages() {
                self.at = (region + 1, 0);
                continue;
            }
            let index = u64::from(region) * u64::from(self.layout.full_region_layout().num_pages())
                + u64::from(page);
            if self.live[usize::try_from(index / 64).unwrap()] >> (index % 64) & 1 == 0 {
                mem.free_swept(region, page)?;
            }
            self.at.1 += 1;
            allowance -= 1;
        }
        Ok(self.remaining())
    }
}

impl TransactionalMemory {
    /// Pages left to sweep, `None` once none are; the file's length; the length it may grow to
    pub(crate) fn recovery_state(&self) -> Result<(Option<u64>, u64, u64)> {
        let remaining = match self.sweep.lock().or_poisoned()?.as_ref() {
            Some(sweep) if sweep.failed => return Err(damage()),
            sweep => sweep.map(Sweep::remaining),
        };
        Ok((
            remaining,
            self.get_layout().len(),
            *self.file_size_limit.lock().unwrap(),
        ))
    }

    /// Whether pages the sweep has not found free still count as taken: it is pending or failed
    pub(crate) fn sweeping(&self) -> bool {
        !self.sweep.lock().is_ok_and(|sweep| sweep.is_none())
    }

    /// Sweeps up to `allowance` pages, with no write transaction live; returns the pages left
    pub(crate) fn recovery_step(self: &Arc<Self>, allowance: usize) -> Result<u64> {
        let mut slot = self.sweep.lock().or_poisoned()?;
        let Some(sweep) = slot.as_mut() else {
            return Ok(0);
        };
        if sweep.failed || self.allocator_state_invalidated() {
            return Err(damage());
        }
        let remaining = sweep.step(self, allowance);
        sweep.failed = remaining.is_err();
        if remaining.as_ref().is_ok_and(|left| *left == 0) {
            *slot = None;
            self.end_recovery()?;
        }
        remaining
    }
}

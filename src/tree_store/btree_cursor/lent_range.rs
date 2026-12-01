use super::{Cursor, Direction, Position, child_to_visit, descend_to_position, lower_bound_entry};
use super::{Leaf, LeafAccessor, move_to_adjacent_leaf};
use crate::db::TransactionGuard;
use crate::tree_store::btree_base::{
    BRANCH, BranchAccessor, Checksum, LEAF, MAX_BTREE_DEPTH, whole_key,
};
use crate::tree_store::page_store::{Page, PageHint, PageImpl, ScopedBorrow};
use crate::tree_store::{BtreeHeader, PageNumber, PageResolver};
use crate::types::{Key, Value};
use crate::{Result, StorageError};
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Bound::{self, Excluded, Included, Unbounded};

/// A walk forward over a range of a table's keys that lends each pair it passes
///
/// Returned by [`crate::ReadOnlyTable::lent_range`]. Both ends of the range are found when it is
/// made, so a step compares no key. It keeps the transaction alive
/// until it is dropped.
pub struct LentRange<'a, K: Key + 'static, V: Value + 'static> {
    // Before the next pair; `None` once the walk is over
    cursor: Option<Cursor<K, V>>,
    // The leaf the range ends in, and the gap in it after the range's last pair
    end: Option<(PageNumber, usize)>,
    // A key rebuilt from what its leaf keeps once and the rest
    key: Vec<u8>,
    _transaction_guard: Arc<TransactionGuard>,
    // A walk over a table open for writing borrows the table, so the table cannot change under it
    _table: ScopedBorrow<'a>,
}

impl<K: Key + 'static, V: Value + 'static> LentRange<'_, K, V> {
    pub(crate) fn new(
        root: Option<(BtreeHeader, &PageImpl)>,
        (lower, upper): (Bound<&[u8]>, Bound<&[u8]>),
        manager: PageResolver,
        hint: PageHint,
        guard: Arc<TransactionGuard>,
    ) -> Result<Self> {
        let mut range = Self {
            cursor: None,
            end: None,
            key: Vec::new(),
            _transaction_guard: guard,
            _table: ScopedBorrow::default(),
        };
        let empty = match (lower, upper) {
            (Unbounded, _) | (_, Unbounded) => false,
            (Included(start), Included(end)) => K::compare(start, end).is_gt(),
            (Included(start) | Excluded(start), Included(end) | Excluded(end)) => {
                K::compare(start, end).is_ge()
            }
        };
        let Some((header, root)) = root.filter(|_| !empty) else {
            return Ok(range);
        };
        let mut get_page = |page, checksum| {
            manager.get_checked_page(page, checksum, K::fixed_width(), V::fixed_width(), hint)
        };
        let (start, stop) = (
            Position::from_lower_bound(lower),
            Position::from_upper_bound(upper),
        );
        let mut leaf = place::<K, V, _>(root.clone(), start, &mut get_page)?;
        let gap = (upper != Unbounded).then(|| {
            let accessor =
                LeafAccessor::new(leaf.page.memory(), K::fixed_width(), V::fixed_width());
            lower_bound_entry::<K>(&accessor, stop)
        });
        // A range in a tree of one leaf, or that ends in the leaf it starts in, is walked with one
        // descent and no path
        let mut path = Vec::new();
        if root.memory()[0] & 0x7f == LEAF || gap.is_some_and(|gap| gap < leaf.len) {
            range.end = gap.map(|gap| (leaf.page.get_page_number(), gap));
        } else {
            if gap.is_some() {
                let end = place::<K, V, _>(root.clone(), stop, &mut get_page)?;
                range.end = Some((end.page.get_page_number(), end.position));
            }
            leaf = descend_to_position::<K, V, _>(root.clone(), start, &mut path, &mut get_page)?;
        }
        let mut cursor = Cursor::new_checked(header, manager.clone(), hint);
        cursor.path = path;
        cursor.leaf = Some(leaf);
        range.cursor = Some(cursor);
        Ok(range)
    }

    /// Returns the next pair, lent until the walk is next used
    pub fn next_lent(&mut self) -> Result<Option<(K::SelfType<'_>, V::SelfType<'_>)>> {
        if !self.step()? {
            return Ok(None);
        }
        let leaf = self.cursor.as_mut().and_then(|cursor| cursor.leaf.as_mut());
        let leaf = leaf.expect("a lent range is positioned");
        let n = leaf.position;
        leaf.position += 1;
        let page = leaf.page.memory();
        let accessor = LeafAccessor::new(page, K::fixed_width(), V::fixed_width());
        let (key, value) = accessor
            .entry_ranges(n)
            .expect("a lent range's pair exists");
        let key = whole_key(&mut self.key, &page[accessor.prefix_of(n)], &page[key]);
        Ok(Some((K::from_bytes(key), V::from_bytes(&page[value]))))
    }

    // Whether a pair is left, moving to the next leaf when this one is done
    fn step(&mut self) -> Result<bool> {
        let Some(cursor) = &mut self.cursor else {
            return Ok(false);
        };
        cursor.check_not_errored()?;
        loop {
            let leaf = cursor.leaf.as_ref().expect("a lent range is positioned");
            let last = self
                .end
                .filter(|(page, _)| *page == leaf.page.get_page_number());
            if leaf.position < last.map_or(leaf.len, |(_, gap)| gap) {
                return Ok(true);
            }
            if last.is_some() {
                self.cursor = None;
                return Ok(false);
            }
            let Cursor {
                manager,
                hint,
                path,
                ..
            } = cursor;
            let mut get_page = |page, checksum| {
                manager.get_checked_page(page, checksum, K::fixed_width(), V::fixed_width(), *hint)
            };
            let next = move_to_adjacent_leaf::<K, V, _>(path, Direction::Next, &mut get_page);
            let Some(next) = cursor.latch_errors(next)? else {
                self.cursor = None;
                return Ok(false);
            };
            cursor.leaf = Some(next);
        }
    }
}

// The leaf `position` lies in, found from `page` down without keeping the way
fn place<K: Key + 'static, V: Value + 'static, F>(
    mut page: PageImpl,
    position: Position<'_>,
    get_page: &mut F,
) -> Result<Leaf>
where
    F: FnMut(PageNumber, Checksum) -> Result<PageImpl>,
{
    for _ in 0..=MAX_BTREE_DEPTH {
        let (child, checksum) = match page.memory()[0] {
            t if t & 0x7f == LEAF => {
                let accessor = LeafAccessor::new(page.memory(), K::fixed_width(), V::fixed_width());
                let (position, len) = (
                    lower_bound_entry::<K>(&accessor, position),
                    accessor.num_pairs(),
                );
                return Ok(Leaf {
                    page,
                    position,
                    len,
                });
            }
            BRANCH => {
                let accessor = BranchAccessor::new(&page, K::fixed_width());
                let child = child_to_visit::<K>(&accessor, position);
                (
                    accessor.child_page(child).unwrap(),
                    accessor.child_checksum(child).unwrap(),
                )
            }
            _ => unreachable!(),
        };
        page = get_page(child, checksum)?;
    }
    Err(StorageError::Corrupted(
        "Btree exceeded maximum depth".to_string(),
    ))
}

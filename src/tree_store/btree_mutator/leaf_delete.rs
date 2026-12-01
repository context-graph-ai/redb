// What becomes of a leaf once pairs are removed from it
use super::{LeafDeleteDisposition, LeafDeletePlan, MutateHelper};
use crate::Result;
use crate::tree_store::PageNumber;
use crate::tree_store::btree_base::{
    Checksum, LeafAccessor, common, leaf_below_merge_threshold, leaf_split_required,
    retained_after_removals,
};
use crate::tree_store::page_store::Page;
use crate::types::{Key, Value};

enum LeafAfterDelete {
    // No pair is left
    Empty,
    // A third of a page or more is left
    Enough,
    // Under a third of a page is left, and no sibling was read: the tree's only leaf, or a
    // delete made through a cursor
    ThinUnpaired,
    // Under a third of a page is left, and it fits one page with its sibling
    ThinFitsSibling,
    // Under a third of a page is left, and its sibling has no room for it
    ThinSiblingFull,
}

impl LeafAfterDelete {
    fn action(self) -> LeafDeleteDisposition {
        match self {
            Self::Empty => LeafDeleteDisposition::Delete,
            // Its parent joins it to its sibling
            Self::ThinFitsSibling | Self::ThinUnpaired => LeafDeleteDisposition::Merge,
            // It stays, changed in place when the page is this transaction's own, and its sibling
            // is left as it is
            Self::Enough | Self::ThinSiblingFull => LeafDeleteDisposition::Rebuild,
        }
    }
}

impl<K: Key + 'static, V: Value + 'static> MutateHelper<'_, '_, K, V> {
    // What the tree does with `leaf` once its pairs `removed`, in rising order, go
    pub(super) fn plan_leaf_delete(
        &self,
        leaf: &LeafAccessor<'_>,
        removed: &[usize],
    ) -> Result<LeafDeletePlan> {
        let (pairs, bytes) = retained_after_removals(leaf, removed);
        let (key, value) = (K::fixed_width(), V::fixed_width());
        let page_size = self.page_allocator.get_page_size();
        let after = if pairs == 0 {
            LeafAfterDelete::Empty
        } else if !leaf_below_merge_threshold(pairs, bytes, key, value, page_size) {
            LeafAfterDelete::Enough
        } else if let Some(sibling) = self.sibling {
            if self.joins(leaf, removed, pairs, bytes, sibling)? {
                LeafAfterDelete::ThinFitsSibling
            } else {
                LeafAfterDelete::ThinSiblingFull
            }
        } else {
            LeafAfterDelete::ThinUnpaired
        };
        Ok(LeafDeletePlan {
            retained_pairs: pairs,
            disposition: after.action(),
        })
    }

    // Whether the `pairs` of `bytes` left in `leaf` and its sibling fit one page joined, as the
    // page is built: what the joined first and last keys share is kept once
    fn joins(
        &self,
        leaf: &LeafAccessor<'_>,
        removed: &[usize],
        pairs: usize,
        bytes: usize,
        (number, checksum, right): (PageNumber, Checksum, bool),
    ) -> Result<bool> {
        let (key, value) = (K::fixed_width(), V::fixed_width());
        let page = self
            .page_allocator
            .get_checked_page(number, checksum, key, value)?;
        let other = LeafAccessor::new(page.memory(), key, value);
        let others = other.num_pairs();
        // The pairs left nearest the sibling: the first when it lies to the right, else the last
        let mut left = (0..leaf.num_pairs()).filter(|i| removed.binary_search(i).is_err());
        let (first, last) = if right {
            (leaf.entry(left.next().unwrap()), other.entry(others - 1))
        } else {
            (other.entry(0), leaf.entry(left.next_back().unwrap()))
        };
        let shares = K::compares_as_bytes() && value != Some(0);
        let shared = common(&first.unwrap().key_parts(), &last.unwrap().key_parts());
        let shared = shared.min(255 * usize::from(shares));
        // Each side's bytes with its keys whole, then what the joined keys share kept once
        let whole =
            |l: &LeafAccessor, pairs: usize, bytes: usize| bytes + l.prefix().len() * (pairs - 1);
        let joined = pairs + others;
        let bytes =
            whole(leaf, pairs, bytes) + whole(&other, others, other.length_of_pairs(0, others));
        let bytes = bytes - shared * (joined - 1);
        let page_size = self.page_allocator.get_page_size();
        Ok(!leaf_split_required(joined, bytes, key, value, page_size))
    }
}

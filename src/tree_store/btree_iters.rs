use crate::tree_store::btree_base::BranchAccessor;
use crate::tree_store::btree_base::PageType;
use crate::tree_store::page_store::{Page, PageHint, PageImpl};
use crate::tree_store::{PageNumber, PageResolver};
use crate::types::{Key, Value};
use crate::{AccessGuard, Result};
use Bound::{Excluded, Included, Unbounded};
use alloc::vec;
use alloc::vec::Vec;
use core::borrow::Borrow;
use core::cell::OnceCell;
use core::cmp::Ordering;
use core::marker::PhantomData;
use core::ops::Bound;
use core::ops::{Range, RangeBounds};

pub(crate) struct EntryGuard<K: Key, V: Value> {
    page: PageImpl,
    // What the page keeps once of the key, and the whole key, built only when it is asked for
    prefix: Range<usize>,
    key: OnceCell<Vec<u8>>,
    key_range: Range<usize>,
    value_range: Range<usize>,
    _key_type: PhantomData<K>,
    _value_type: PhantomData<V>,
}

impl<K: Key, V: Value> EntryGuard<K, V> {
    pub(super) fn new(
        page: PageImpl,
        prefix: Range<usize>,
        key_range: Range<usize>,
        value_range: Range<usize>,
    ) -> Self {
        Self {
            page,
            prefix,
            key: OnceCell::new(),
            key_range,
            value_range,
            _key_type: PhantomData,
            _value_type: PhantomData,
        }
    }

    pub(super) fn key_bytes(&self) -> &[u8] {
        let [shared, rest] = self.key_parts();
        if shared.is_empty() {
            return rest;
        }
        self.key.get_or_init(|| [shared, rest].concat())
    }

    // The key against `bound`, without building it: a page keeps part of a key once only when
    // keys compare as their bytes
    pub(super) fn compare_key(&self, bound: &[u8]) -> Ordering {
        let [shared, rest] = self.key_parts();
        if shared.is_empty() {
            return K::compare(rest, bound);
        }
        let (head, tail) = bound.split_at(shared.len().min(bound.len()));
        shared.cmp(head).then_with(|| rest.cmp(tail))
    }

    fn key_parts(&self) -> [&[u8]; 2] {
        let page = self.page.memory();
        [&page[self.prefix.clone()], &page[self.key_range.clone()]]
    }

    // The page, and where in it are what it keeps once of the key, the rest of the key, and the value
    pub(crate) fn into_lent(self) -> (PageImpl, [Range<usize>; 3]) {
        (self.page, [self.prefix, self.key_range, self.value_range])
    }

    pub(crate) fn key_data(&self) -> Vec<u8> {
        self.key_bytes().to_vec()
    }

    pub(crate) fn key(&self) -> K::SelfType<'_> {
        K::from_bytes(self.key_bytes())
    }

    pub(crate) fn value(&self) -> V::SelfType<'_> {
        V::from_bytes(&self.page.memory()[self.value_range.clone()])
    }

    // A guard over the key, the page, and the value's range in it
    pub(crate) fn into_raw<'g>(self) -> (AccessGuard<'g, K>, PageImpl, Range<usize>) {
        let key = if self.prefix.is_empty() {
            AccessGuard::with_page(self.page.clone(), self.key_range)
        } else {
            AccessGuard::with_owned_value(self.key_parts().concat())
        };
        (key, self.page, self.value_range)
    }
}

pub(crate) struct AllPageNumbersBtreeIter {
    pending: Vec<PageNumber>,
    fixed_key_size: Option<usize>,
    manager: PageResolver,
    hint: PageHint,
}

impl AllPageNumbersBtreeIter {
    pub(crate) fn new(
        root: PageNumber,
        fixed_key_size: Option<usize>,
        manager: PageResolver,
        hint: PageHint,
    ) -> Self {
        Self {
            pending: vec![root],
            fixed_key_size,
            manager,
            hint,
        }
    }
}

impl Iterator for AllPageNumbersBtreeIter {
    type Item = Result<PageNumber>;

    fn next(&mut self) -> Option<Self::Item> {
        let page_number = self.pending.pop()?;
        let page = match self.manager.get_page(page_number, self.hint) {
            Ok(page) => page,
            Err(err) => return Some(Err(err)),
        };
        match PageType::from_page(&page) {
            Ok(PageType::Leaf) => {}
            Ok(PageType::Branch) => {
                let accessor = BranchAccessor::new(&page, self.fixed_key_size);
                // Push in reverse so children are popped left-to-right.
                for child in (0..accessor.count_children()).rev() {
                    self.pending.push(accessor.child_page(child).unwrap());
                }
            }
            Err(err) => return Some(Err(err)),
        }
        Some(Ok(page_number))
    }
}

// Encodes a range's bounds with Key::as_bytes
pub(crate) fn encode_bounds<'a, K, KR, R>(range: &R) -> (Bound<Vec<u8>>, Bound<Vec<u8>>)
where
    K: Key + 'a,
    KR: Borrow<K::SelfType<'a>>,
    R: RangeBounds<KR>,
{
    let encode = |key: &KR| K::as_bytes(key.borrow()).as_ref().to_vec();
    (
        range.start_bound().map(encode),
        range.end_bound().map(encode),
    )
}

// Whether the encoded bounds select no keys, i.e. the range is reversed or empty
pub(crate) fn bounds_are_empty<K: Key + 'static>(
    lower: &Bound<Vec<u8>>,
    upper: &Bound<Vec<u8>>,
) -> bool {
    match (lower, upper) {
        (Unbounded, _) | (_, Unbounded) => false,
        (Included(start), Excluded(end)) | (Excluded(start), Included(end) | Excluded(end)) => {
            K::compare(start, end).is_ge()
        }
        (Included(start), Included(end)) => K::compare(start, end).is_gt(),
    }
}

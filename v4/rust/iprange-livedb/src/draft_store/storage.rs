//! Mapped page storage and allocator integration.

use crate::contract::{u32_le, u64_le};
use crate::error::{Error, Result};
use crate::fixed_tree::{RetiredPages, RetiringStore, Store};
use crate::free_bitmap::{self, BitmapStore};
use crate::mapping::{ByteSource, PageMut, PageView};
use crate::page_checksum;
use crate::page_header;

use super::DraftStore;

const DIRTY_END: u32 = 1;
const PRIVATE_MAGIC: u32 = 0x5046_5245;
const PRIVATE_MAGIC_OFFSET: usize = 0;
const PRIVATE_NEXT_OFFSET: usize = 4;
const PRIVATE_TXN_OFFSET: usize = 8;
const PRIVATE_HEADER_SIZE: usize = 32;

impl Store for DraftStore<'_> {
    type ReadPage<'a>
        = PageView<'a>
    where
        Self: 'a;
    type WritePage<'a>
        = PageMut<'a>
    where
        Self: 'a;

    fn target_txn(&self) -> u64 {
        self.draft.meta.txn_id
    }

    fn page_limit(&self) -> u64 {
        self.draft.meta.page_count
    }

    fn inspect_page<'a, T, F>(&'a self, page_number: u32, inspect: F) -> Result<T>
    where
        F: FnOnce(Self::ReadPage<'a>) -> Result<T>,
    {
        require_page(page_number, self.draft.meta.page_count)?;
        let page = self.mapping.page(page_number, self.draft.meta.page_count)?;
        if matches!(
            page_header::page_type(page),
            Some(crate::retirement::LEAF_TYPE | crate::retirement::BRANCH_TYPE)
        ) && page_header::has_magic(page)
        {
            // Validate each committed retirement path before using its pages as scratch.
            let mut path = self.draft.checked_retirement.get();
            let slot = path
                .get_mut(page_header::level(page) as usize)
                .ok_or(Error::Corrupt("invalid retirement level"))?;
            if *slot != page_number {
                if page_header::born_txn(page) == self.target_txn() {
                    if !self.dirty_chain_contains(page_number)? {
                        return Err(Error::Corrupt("unowned retirement page"));
                    }
                } else if !page_checksum::valid(page) {
                    return Err(Error::Corrupt("invalid retirement checksum"));
                }
                *slot = page_number;
                self.draft.checked_retirement.set(path);
            }
        }
        inspect(page)
    }

    fn allocate(&mut self) -> Result<u32> {
        if self.draft.private_head != 0 {
            return self.pop_private();
        }
        let mut root = self.draft.meta.free_bitmap_root;
        let mut retired = RetiredPages::new();
        // Bitmap COW during recycling can cross a tree-height boundary.
        if self.trimming_limit.is_none()
            && self.draft.meta.page_count != self.committed_page_count
            && root != 0
        {
            free_bitmap::ensure_level(self, &mut root, self.draft.meta.page_count)?;
        }
        let limit = self.bitmap_limit();
        let mut cursor = self.draft.free_cursor;
        if let Some(page) =
            free_bitmap::take_free(self, &mut root, limit, &mut retired, &mut cursor)?
        {
            self.draft.free_cursor = cursor;
            self.draft.meta.free_bitmap_root = root;
            self.draft.allocator_retired.extend(retired.as_slice())?;
            self.claim_allocated(page)?;
            return Ok(page);
        }
        self.draft.meta.free_bitmap_root = root;
        if let Some(slot) = self
            .draft
            .meta
            .allocator_reserve
            .iter_mut()
            .filter(|p| **p != 0)
            .min()
        {
            let page = std::mem::take(slot);
            self.claim_allocated(page)?;
            return Ok(page);
        }
        self.allocate_tail()
    }

    fn update_page<'a, T, F>(&'a mut self, page_number: u32, update: F) -> Result<T>
    where
        F: FnOnce(&mut Self::WritePage<'a>) -> Result<T>,
    {
        require_page(page_number, self.draft.meta.page_count)?;
        let mut page = self
            .mapping
            .page_mut(page_number, self.draft.meta.page_count)?;
        let tag = private_tag(page.view(), self.draft.meta.txn_id)?;
        let result = update(&mut page)?;
        page.put_u32(page_checksum::OFFSET, tag)?;
        Ok(result)
    }

    fn copy_page<'a, T, F>(&'a mut self, source: u32, destination: u32, copy: F) -> Result<T>
    where
        F: FnOnce(Self::ReadPage<'a>, &mut Self::WritePage<'a>) -> Result<T>,
    {
        require_page(source, self.draft.meta.page_count)?;
        require_page(destination, self.draft.meta.page_count)?;
        let (source, mut destination) =
            self.mapping
                .page_pair(source, destination, self.draft.meta.page_count)?;
        let tag = private_tag(destination.view(), self.draft.meta.txn_id)?;
        let result = copy(source, &mut destination)?;
        destination.put_u32(page_checksum::OFFSET, tag)?;
        crate::work::page_copied(1);
        Ok(result)
    }

    fn discard_private(&mut self, page_number: u32) -> Result<()> {
        if page_number == self.draft.private_head {
            return Err(Error::Corrupt("discarded private page is invalid"));
        }
        let txn = self.draft.meta.txn_id;
        require_page(page_number, self.draft.meta.page_count)?;
        let next = self.draft.private_head;
        let mut page = self
            .mapping
            .page_mut(page_number, self.draft.meta.page_count)?;
        let view = page.view();
        if page_header::born_txn(view) != txn {
            return Err(Error::Corrupt(
                "committed page cannot enter the private stack",
            ));
        }
        if u32_le(view, page_checksum::OFFSET) == 0 {
            return Err(Error::Corrupt(
                "private page is absent from the dirty chain",
            ));
        }
        page.put_u32(PRIVATE_MAGIC_OFFSET, PRIVATE_MAGIC)?;
        page.put_u32(PRIVATE_NEXT_OFFSET, next)?;
        page.put_u64(PRIVATE_TXN_OFFSET, txn)?;
        private_tag(page.view(), txn)?;
        self.draft.private_head = page_number;
        Ok(())
    }
}

impl DraftStore<'_> {
    #[cfg(test)]
    pub(crate) fn seal_private_pages<F>(&mut self, checkpoint: &mut F) -> Result<()>
    where
        F: FnMut() -> Result<()>,
    {
        self.visit_dirty_data(checkpoint, |map, number, limit| {
            let mut page = map.page_mut(number, limit)?;
            page_checksum::seal_mapped(&mut page)
        })
    }

    pub(super) fn visit_dirty_data(
        &mut self,
        checkpoint: &mut impl FnMut() -> Result<()>,
        mut visit: impl FnMut(&mut crate::mapping::Mapping, u32, u64) -> Result<()>,
    ) -> Result<()> {
        let mut page_number = self.draft.dirty_head;
        let mut remaining = self.draft.private_pages;
        while page_number != 0 {
            checkpoint()?;
            if remaining == 0 {
                return Err(Error::Corrupt("draft dirty-page chain is cyclic"));
            }
            remaining -= 1;

            let txn = self.draft.meta.txn_id;
            let limit = self.draft.meta.page_count;
            // Earlier dirty links now contain checksums, so this pass must
            // follow its own cursor instead of searching from the head.
            require_page(page_number, limit)?;
            let page = self.mapping.page(page_number, limit)?;
            let next = dirty_next(u32_le(page, page_checksum::OFFSET), page_number, limit)?;
            let data_page = page_header::has_magic(page);
            if data_page && page_header::born_txn(page) != txn {
                return Err(Error::Corrupt("dirty page has the wrong transaction"));
            }
            if data_page {
                visit(self.mapping, page_number, limit)?;
            }
            page_number = next;
        }
        self.draft.dirty_head = 0;
        Ok(())
    }

    fn existing_dirty_tag(&self, page_number: u32) -> Result<Option<u32>> {
        require_page(page_number, self.draft.meta.page_count)?;
        let page = self.mapping.page(page_number, self.draft.meta.page_count)?;
        let owned_data = page_header::owned_by(page, self.draft.meta.txn_id);
        let private_stack = is_private_page(page, self.draft.meta.txn_id);
        let tag = u32_le(page, page_checksum::OFFSET);
        if !(owned_data || private_stack) || tag == 0 {
            return Ok(None);
        }
        Ok(self.dirty_chain_contains(page_number)?.then_some(tag))
    }

    fn dirty_chain_contains(&self, expected: u32) -> Result<bool> {
        let txn = self.draft.meta.txn_id;
        let limit = self.draft.meta.page_count;
        let mut page_number = self.draft.dirty_head;
        let mut remaining = self.draft.private_pages;
        while page_number != 0 {
            if remaining == 0 {
                return Err(Error::Corrupt("draft dirty-page chain is cyclic"));
            }
            remaining -= 1;
            if page_number == expected {
                return Ok(true);
            }
            require_page(page_number, limit)?;
            let page = self.mapping.page(page_number, limit)?;
            if !page_header::owned_by(page, txn) && !is_private_page(page, txn) {
                return Err(Error::Corrupt("dirty page has the wrong transaction"));
            }
            page_number = dirty_next(u32_le(page, page_checksum::OFFSET), page_number, limit)?;
        }
        Ok(false)
    }

    pub(super) fn claim_allocated(&mut self, page_number: u32) -> Result<()> {
        require_page(page_number, self.draft.meta.page_count)?;
        let existing = self.existing_dirty_tag(page_number)?;
        self.claim_page(page_number, existing)
    }

    pub(super) fn claim_new_tail(&mut self, page_number: u32) -> Result<()> {
        require_page(page_number, self.draft.meta.page_count)?;
        self.claim_page(page_number, None)
    }

    fn claim_page(&mut self, page_number: u32, existing: Option<u32>) -> Result<()> {
        let tag = existing.unwrap_or(if self.draft.dirty_head == 0 {
            DIRTY_END
        } else {
            self.draft.dirty_head
        });
        if existing.is_none() {
            self.charge_private()?;
        }
        let txn = self.draft.meta.txn_id;
        let mut page = self
            .mapping
            .page_mut(page_number, self.draft.meta.page_count)?;
        page.zero(0, PRIVATE_HEADER_SIZE)?;
        page.put_u32(PRIVATE_MAGIC_OFFSET, PRIVATE_MAGIC)?;
        page.put_u64(PRIVATE_TXN_OFFSET, txn)?;
        page.put_u32(page_checksum::OFFSET, tag)?;
        if existing.is_none() {
            self.draft.dirty_head = page_number;
            crate::work::page_created(1);
        }
        Ok(())
    }
}

fn private_tag(page: PageView<'_>, target_txn: u64) -> Result<u32> {
    let tag = u32_le(page, page_checksum::OFFSET);
    if (page_header::owned_by(page, target_txn) || is_private_page(page, target_txn)) && tag != 0 {
        Ok(tag)
    } else {
        Err(Error::Corrupt("draft update page is not private"))
    }
}

pub(super) fn private_stack_next<S: ByteSource>(page: S, target_txn: u64) -> Result<u32> {
    if !is_private_page(page, target_txn) {
        return Err(Error::Corrupt("private page stack link is invalid"));
    }
    Ok(u32_le(page, PRIVATE_NEXT_OFFSET))
}

fn is_private_page<S: ByteSource>(page: S, target_txn: u64) -> bool {
    u32_le(page, PRIVATE_MAGIC_OFFSET) == PRIVATE_MAGIC
        && u64_le(page, PRIVATE_TXN_OFFSET) == target_txn
}

fn require_page(page_number: u32, page_limit: u64) -> Result<()> {
    if page_number < 2 || u64::from(page_number) >= page_limit {
        Err(Error::Corrupt("page number is outside draft bounds"))
    } else {
        Ok(())
    }
}

fn dirty_next(tag: u32, page_number: u32, page_limit: u64) -> Result<u32> {
    if tag == DIRTY_END {
        return Ok(0);
    }
    if tag < 2 || tag == page_number || u64::from(tag) >= page_limit {
        return Err(Error::Corrupt("draft dirty-page link is invalid"));
    }
    Ok(tag)
}

impl BitmapStore for DraftStore<'_> {
    fn require_private_bitmap(&self, number: u32, level: u16) -> Result<()> {
        let mut path = self.draft.private_bitmap.get();
        let slot = &mut path[level as usize];
        if *slot != number {
            if !self.dirty_chain_contains(number)? {
                return Err(Error::Corrupt("unowned bitmap page"));
            }
            *slot = number;
            self.draft.private_bitmap.set(path);
        }
        Ok(())
    }

    fn allocate_bitmap_page(&mut self) -> Result<u32> {
        if self.draft.private_head != 0 {
            return self.pop_private();
        }
        if let Some(slot) = self
            .draft
            .meta
            .allocator_reserve
            .iter_mut()
            .find(|page| **page != 0)
        {
            let page = *slot;
            *slot = 0;
            self.claim_allocated(page)?;
            return Ok(page);
        }
        self.allocate_tail()
    }

    fn allocation_forbidden(&self, page_number: u32) -> bool {
        page_number < 2
            || self.draft.meta.allocator_reserve.contains(&page_number)
            || self.draft.meta.roots().contains(&page_number)
            || self.draft.base.roots().contains(&page_number)
    }
}

impl RetiringStore for DraftStore<'_> {
    fn reverse_cache(&self) -> Option<&crate::MembershipCache> {
        self.draft.cache.as_ref()
    }
    fn reverse_cache_mut(&mut self) -> Option<&mut crate::MembershipCache> {
        self.draft.cache.as_mut()
    }
    fn reserve_reverse(&mut self, n: u64) -> Result<bool> {
        let Some(cache) = self.draft.cache.as_mut() else {
            return Ok(false);
        };
        let cancel = self.draft.cache_cancel.as_ref();
        cache.reserve(n, || cancel.map_or(Ok(()), |c| c.check()))
    }
    fn release_scan(&self) {
        self.mapping.release_range(0, self.mapping.len())
    }
    fn check_scan(&self) -> Result<()> {
        self.draft
            .cache_cancel
            .as_ref()
            .map_or(Ok(()), |c| c.check())
    }
    fn retire_pages(&mut self, pages: &[u32]) -> Result<()> {
        for &page in pages {
            self.retire_one(page)?;
        }
        self.drain_allocator_retired()
    }
}

//! Copy-on-write free-page bitmap mutation.

use crate::bitmap_page::{self, MAX_LEVEL};
use crate::error::{Error, Result};
use crate::fixed_tree::RetiredPages;
use crate::page_io::{PageEdit, PageSink};

use super::{
    branch_child, first_leaf_word, parse, require_bit, required_level, set_branch_child,
    BitmapStore, Header,
};

#[derive(Clone, Copy)]
struct Frame {
    page_number: u32,
    child_index: usize,
    level: u16,
}

const EMPTY_FRAME: Frame = Frame {
    page_number: 0,
    child_index: 0,
    level: 0,
};

struct Cursor {
    page_number: u32,
    header: Header,
}

pub(crate) fn set_free<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
    bit: u32,
    retired: &mut RetiredPages,
) -> Result<()> {
    require_bit(limit, bit)?;
    let required = required_level(limit)?;
    if *root == 0 {
        *root = new_subtree(store, required, bit)?;
        return Ok(());
    }
    grow_root(store, root, required)?;
    let cursor = touch_cursor(store, *root, required, retired)?;
    *root = cursor.page_number;
    insert_free(store, cursor, bit, retired)
}

fn insert_free<S: BitmapStore>(
    store: &mut S,
    mut cursor: Cursor,
    bit: u32,
    retired: &mut RetiredPages,
) -> Result<()> {
    while cursor.header.level > 0 {
        let Some(next) = descend_for_insert(store, cursor, bit, retired)? else {
            return Ok(());
        };
        cursor = next;
    }
    mark_leaf_free(store, cursor, bit)
}

fn descend_for_insert<S: BitmapStore>(
    store: &mut S,
    cursor: Cursor,
    bit: u32,
    retired: &mut RetiredPages,
) -> Result<Option<Cursor>> {
    let index = bitmap_page::child_index(bit, cursor.header.level)?;
    let limit = store.page_limit();
    let child = store.inspect_page(cursor.page_number, |page| {
        branch_child(page, &cursor.header, index, limit)
    })?;
    if child == 0 {
        let child = new_subtree(store, cursor.header.level - 1, bit)?;
        replace_child(store, cursor.page_number, &cursor.header, index, child)?;
        return Ok(None);
    }
    let next = touch_cursor(store, child, cursor.header.level - 1, retired)?;
    if next.page_number != child {
        replace_child(
            store,
            cursor.page_number,
            &cursor.header,
            index,
            next.page_number,
        )?;
    }
    Ok(Some(next))
}

fn replace_child<S: BitmapStore>(
    store: &mut S,
    page_number: u32,
    header: &Header,
    index: usize,
    child: u32,
) -> Result<()> {
    store
        .update_page(page_number, |page| {
            set_branch_child(page, header, index, child)
        })
        .map(drop)
}

fn mark_leaf_free<S: BitmapStore>(store: &mut S, cursor: Cursor, bit: u32) -> Result<()> {
    let word_index = bitmap_page::leaf_word_index(bit);
    let mask = 1u64 << (u64::from(bit) % 64);
    store.update_page(cursor.page_number, |page| {
        let word = bitmap_page::leaf_word(page.view(), word_index)?;
        if word & mask != 0 {
            return Err(Error::Corrupt("page is already free"));
        }
        bitmap_page::set_leaf_word(page, word_index, word | mask)?;
        page.put_u16(
            crate::page_header::ITEM_COUNT,
            (cursor.header.item_count + usize::from(word == 0)) as u16,
        )
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FreeCursor {
    pub(crate) next: u32,
    pub(crate) isolated: bool,
    pub(crate) pending: [u32; 32],
}

impl FreeCursor {
    pub(crate) fn reset_search(&mut self) {
        self.next = 0;
        self.isolated = false;
    }

    pub(crate) fn stage<S: BitmapStore>(
        &mut self,
        store: &S,
        root: u32,
        limit: u64,
        bit: u32,
    ) -> Result<bool> {
        if self.pending.contains(&bit) {
            return Err(Error::Corrupt("duplicate reclaimed page"));
        }
        match lookup(store, root, limit, bit, true)? {
            None => return Ok(false),
            Some(true) => return Err(Error::Corrupt("retired page is already free")),
            Some(false) => {}
        }
        let slot = self
            .pending
            .iter_mut()
            .find(|p| **p == 0)
            .ok_or(Error::Corrupt("reclamation exceeds selection"))?;
        *slot = bit;
        self.reset_search();
        Ok(true)
    }
}

pub(crate) fn take_free<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
    retired: &mut RetiredPages,
    cursor: &mut FreeCursor,
) -> Result<Option<u32>> {
    if *root == 0 {
        return Ok(None);
    }
    let level = required_level(limit)?;
    let candidate = choose_page(store, *root, level, limit, cursor, false)?
        .ok_or(Error::Corrupt("empty free tree"))?;
    if let Some(slot) = cursor.pending.iter_mut().find(|p| **p == candidate) {
        *slot = 0;
        cursor.next = candidate.wrapping_add(1);
        return Ok(Some(candidate));
    }
    // A mapped removal could prune the leaf. Fold its staged bits first.
    for slot in &mut cursor.pending {
        if *slot != 0
            && u64::from(*slot) / bitmap_page::LEAF_BITS
                == u64::from(candidate) / bitmap_page::LEAF_BITS
        {
            set_free(store, root, limit, std::mem::take(slot), retired)?;
        }
    }
    let page = take_selected(store, root, limit, retired, candidate)?;
    cursor.next = page.wrapping_add(1);
    Ok(Some(page))
}

// Inspect before copying so isolated holes in earlier regions stay untouched.
fn choose_page<S: BitmapStore>(
    store: &S,
    root: u32,
    level: u16,
    limit: u64,
    cursor: &mut FreeCursor,
    reserve: bool,
) -> Result<Option<u32>> {
    let mut search = Search {
        pending: &cursor.pending,
        limit,
        next: if cursor.isolated { 0 } else { cursor.next },
        reserve,
        isolated: cursor.isolated,
        first: None,
        path: [EMPTY_FRAME; (MAX_LEVEL + 1) as usize],
    };
    if let Some(page) = search.visit(store, root, level, 0, 0)? {
        return Ok(Some(page));
    }
    cursor.isolated = true;
    if search.next == 0 || reserve {
        return Ok(search.first);
    }
    // Earlier isolated holes were skipped while continuing a run.
    search.next = 0;
    search.isolated = true;
    search.visit(store, root, level, 0, 0)
}

struct Search<'a> {
    pending: &'a [u32],
    limit: u64,
    next: u32,
    reserve: bool,
    isolated: bool,
    first: Option<u32>,
    path: [Frame; (MAX_LEVEL + 1) as usize],
}

impl Search<'_> {
    fn visit<S: BitmapStore>(
        &mut self,
        store: &S,
        number: u32,
        level: u16,
        base: u64,
        depth: usize,
    ) -> Result<Option<u32>> {
        store.inspect_page(number, |page| {
            let txn = store.target_txn();
            let private = crate::page_header::born_txn(page) == txn;
            if self.reserve && !private {
                return Ok(None);
            }
            let header = parse(page, txn, Some(level), !private)?;
            if private {
                store.require_private_bitmap(number, level)?;
            }
            if level == 0 {
                let (idx, word) =
                    first_leaf_word(page).ok_or(Error::Corrupt("free leaf is empty"))?;
                if self.reserve && header.item_count == 1 && word.is_power_of_two() {
                    return Ok(None);
                }
                let mapped_low = idx * 64 + word.trailing_zeros() as usize;
                let mut low = mapped_low;
                let mut pair = None;
                let hint = u64::from(self.next).wrapping_sub(base);
                for &bit in self.pending {
                    let at = u64::from(bit).wrapping_sub(base);
                    if bit == 0 || at >= bitmap_page::LEAF_BITS {
                        continue;
                    }
                    let at = at as usize;
                    low = low.min(at);
                    let present = |i: usize| -> Result<bool> {
                        Ok(bitmap_page::leaf_word(page, i / 64)? & (1 << (i % 64)) != 0
                            || (base + (i as u64) < self.limit
                                && self.pending.contains(&((base + i as u64) as u32))))
                    };
                    let start = if at as u64 == hint {
                        at
                    } else if at > 0 && present(at - 1)? {
                        at - 1
                    } else if at + 1 < bitmap_page::LEAF_WORDS * 64 && present(at + 1)? {
                        at
                    } else {
                        continue;
                    };
                    pair = Some(pair.map_or(start, |i: usize| i.min(start)));
                }
                if low != mapped_low {
                    validate_selected(
                        store,
                        number,
                        &self.path[..depth],
                        base + mapped_low as u64,
                        self.limit,
                    )?;
                }
                let first = validate_selected(
                    store,
                    number,
                    &self.path[..depth],
                    base + low as u64,
                    self.limit,
                )?;
                if self.isolated {
                    return Ok(Some(first));
                }
                self.first.get_or_insert(first);
                let mapped = preferred_offset(
                    page,
                    low,
                    u64::from(self.next).wrapping_sub(base),
                    self.reserve,
                )?;
                let Some(at) = mapped.into_iter().chain(pair).min() else {
                    return Ok(None);
                };
                return validate_selected(
                    store,
                    number,
                    &self.path[..depth],
                    base + at as u64,
                    self.limit,
                )
                .map(Some);
            }
            // Removing pages cannot introduce an earlier pair. A free resets next.
            let start = if !self.reserve && u64::from(self.next) > base {
                bitmap_page::child_index(self.next, level)?
            } else {
                0
            };
            let Some(mut index) = bitmap_page::first_summary(page, start) else {
                if start != 0 {
                    return Ok(None);
                }
                return Err(Error::Corrupt("free summary is empty"));
            };
            loop {
                let child = branch_child(page, &header, index, store.page_limit())?;
                if child == 0 {
                    return Err(Error::Corrupt("free summary names an absent child"));
                }
                self.path[depth] = Frame {
                    page_number: number,
                    child_index: index,
                    level,
                };
                let offset = add_child_base(base, level, index)?;
                if let Some(selected) = self.visit(store, child, level - 1, offset, depth + 1)? {
                    return Ok(Some(selected));
                }
                let Some(i) = bitmap_page::first_summary(page, index + 1) else {
                    return Ok(None);
                };
                index = i;
            }
        })
    }
}

fn take_selected<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
    retired: &mut RetiredPages,
    next: u32,
) -> Result<u32> {
    let required = required_level(limit)?;
    let cursor = touch_checked(store, *root, required, retired)?;
    *root = cursor.page_number;
    let mut path = [EMPTY_FRAME; (MAX_LEVEL + 1) as usize];
    let (leaf, depth, base) = descend_selected(store, cursor, retired, &mut path, next)?;
    let (selected, word_index, word, bit_in_word) =
        select_leaf(store, &leaf, &path[..depth], base, limit, next, retired)?;
    if clear_leaf_bit(store, &leaf, word_index, word, bit_in_word)? {
        return Ok(selected);
    }
    prune_empty_path(store, root, &path, depth)?;
    Ok(selected)
}

fn descend_selected<S: BitmapStore>(
    store: &mut S,
    mut cursor: Cursor,
    retired: &mut RetiredPages,
    path: &mut [Frame],
    selected: u32,
) -> Result<(Cursor, usize, u64)> {
    let mut depth = 0;
    let mut base = 0;
    while cursor.header.level > 0 {
        let index = bitmap_page::child_index(selected, cursor.header.level)?;
        path[depth] = Frame {
            page_number: cursor.page_number,
            child_index: index,
            level: cursor.header.level,
        };
        base = add_child_base(base, cursor.header.level, index)?;
        let limit = store.page_limit();
        let child = store.inspect_page(cursor.page_number, |page| {
            branch_child(page, &cursor.header, index, limit)
        })?;
        if child == 0 {
            return Err(Error::Corrupt("free summary names an absent child"));
        }
        let next = touch_checked(store, child, cursor.header.level - 1, retired)?;
        if next.page_number != child {
            replace_child(
                store,
                cursor.page_number,
                &cursor.header,
                index,
                next.page_number,
            )?;
        }
        cursor = next;
        depth += 1;
    }
    Ok((cursor, depth, base))
}

fn add_child_base(base: u64, level: u16, index: usize) -> Result<u64> {
    let offset = bitmap_page::coverage(level - 1)?
        .checked_mul(index as u64)
        .ok_or(Error::Corrupt("free bitmap coverage overflow"))?;
    base.checked_add(offset)
        .ok_or(Error::Corrupt("free bitmap coverage overflow"))
}

fn select_leaf<S: BitmapStore>(
    store: &S,
    leaf: &Cursor,
    path: &[Frame],
    base: u64,
    limit: u64,
    next: u32,
    retired: &RetiredPages,
) -> Result<(u32, usize, u64, u64)> {
    store.inspect_page(leaf.page_number, |page| {
        let (first, word) = first_leaf_word(page).ok_or(Error::Corrupt("free leaf is empty"))?;
        let lowest = first * 64 + word.trailing_zeros() as usize;
        let check = |offset: usize| {
            let number = base
                .checked_add(offset as u64)
                .ok_or(Error::Corrupt("free page number overflow"))?;
            let selected = validate_selected(store, leaf.page_number, path, number, limit)?;
            if retired.as_slice().contains(&selected) {
                return Err(Error::Corrupt("free bit names the original bitmap path"));
            }
            Ok(selected)
        };
        let low = check(lowest)?;
        let offset = bitmap_page::leaf_word_index(next) * 64 + (next % 64) as usize;
        if base + offset as u64 != u64::from(next)
            || bitmap_page::leaf_word(page, offset / 64)? & (1 << (offset % 64)) == 0
        {
            return Err(Error::Corrupt("selected free bit disappeared"));
        }
        let selected = if offset == lowest {
            low
        } else {
            check(offset)?
        };
        let index = offset / 64;
        Ok((
            selected,
            index,
            bitmap_page::leaf_word(page, index)?,
            (offset % 64) as u64,
        ))
    })
}

// A hint never reserves space. Recheck it against the current private leaf.
fn preferred_offset<S: crate::mapping::ByteSource>(
    page: S,
    lowest: usize,
    hint: u64,
    reserve: bool,
) -> Result<Option<usize>> {
    if hint < bitmap_page::LEAF_BITS && hint >= lowest as u64 {
        let at = hint as usize;
        if bitmap_page::leaf_word(page, at / 64)? & (1 << (at % 64)) != 0 {
            return Ok(Some(at));
        }
    }
    let start = if !reserve && hint < bitmap_page::LEAF_BITS {
        lowest.max(hint as usize)
    } else {
        lowest
    };
    let mut previous_high = false;
    for index in start / 64..bitmap_page::LEAF_WORDS {
        let word = bitmap_page::leaf_word(page, index)?;
        if previous_high && word & 1 != 0 {
            return Ok(Some(index * 64 - 1));
        }
        let pairs = word & (word >> 1);
        if pairs != 0 {
            return Ok(Some(index * 64 + pairs.trailing_zeros() as usize));
        }
        previous_high = word >> 63 != 0;
    }
    Ok(None)
}

fn validate_selected<S: BitmapStore>(
    store: &S,
    leaf_page: u32,
    path: &[Frame],
    selected: u64,
    limit: u64,
) -> Result<u32> {
    if selected < 2 || selected >= limit || selected >= (1u64 << 32) {
        return Err(Error::Corrupt("free bit is outside allocatable bounds"));
    }
    let selected = selected as u32;
    if selected == leaf_page
        || path.iter().any(|frame| frame.page_number == selected)
        || store.allocation_forbidden(selected)
    {
        return Err(Error::Corrupt("free bit names protected allocator state"));
    }
    Ok(selected)
}

fn clear_leaf_bit<S: BitmapStore>(
    store: &mut S,
    leaf: &Cursor,
    word_index: usize,
    word: u64,
    bit_in_word: u64,
) -> Result<bool> {
    let nonempty = store.update_page(leaf.page_number, |page| {
        let next = word & !(1u64 << bit_in_word);
        bitmap_page::set_leaf_word(page, word_index, next)?;
        let count = leaf
            .header
            .item_count
            .checked_sub(usize::from(next == 0))
            .ok_or(Error::Corrupt("free bitmap leaf count underflows"))?;
        page.put_u16(crate::page_header::ITEM_COUNT, count as u16)?;
        Ok(count != 0)
    })?;
    if !nonempty {
        store.discard_private(leaf.page_number)?;
    }
    Ok(nonempty)
}

fn prune_empty_path<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    path: &[Frame],
    mut depth: usize,
) -> Result<()> {
    while depth > 0 {
        depth -= 1;
        if prune_parent(store, path[depth])? {
            return Ok(());
        }
    }
    *root = 0;
    Ok(())
}

fn prune_parent<S: BitmapStore>(store: &mut S, frame: Frame) -> Result<bool> {
    let target_txn = store.target_txn();
    let nonempty = store.update_page(frame.page_number, |page| {
        let header = parse(page.view(), target_txn, Some(frame.level), false)?;
        Ok(set_branch_child(page, &header, frame.child_index, 0)? != 0)
    })?;
    if !nonempty {
        store.discard_private(frame.page_number)?;
    }
    Ok(nonempty)
}

pub(crate) fn ensure_level<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
) -> Result<()> {
    if *root == 0 {
        return Ok(());
    }
    loop {
        let required = required_level(limit.max(store.page_limit()))?;
        let before = store.page_limit();
        grow_root(store, root, required)?;
        if store.page_limit() == before {
            return Ok(());
        }
    }
}

fn touch_cursor<S: BitmapStore>(
    store: &mut S,
    page_number: u32,
    expected_level: u16,
    retired: &mut RetiredPages,
) -> Result<Cursor> {
    touch_impl(store, page_number, expected_level, retired, true)
}

// Selection verified the full path immediately before this descent.
fn touch_checked<S: BitmapStore>(
    store: &mut S,
    page_number: u32,
    expected_level: u16,
    retired: &mut RetiredPages,
) -> Result<Cursor> {
    touch_impl(store, page_number, expected_level, retired, false)
}

fn touch_impl<S: BitmapStore>(
    store: &mut S,
    page_number: u32,
    expected_level: u16,
    retired: &mut RetiredPages,
    verify: bool,
) -> Result<Cursor> {
    let target_txn = store.target_txn();
    let (header, private) = store.inspect_page(page_number, |page| {
        let born_txn = crate::page_header::born_txn(page);
        let header = parse(
            page,
            target_txn,
            Some(expected_level),
            verify && born_txn != target_txn,
        )?;
        Ok((header, born_txn == target_txn))
    })?;
    if private {
        store.require_private_bitmap(page_number, expected_level)?;
        return Ok(Cursor {
            page_number,
            header,
        });
    }

    let private_page = store.allocate_bitmap_page()?;
    store.copy_for_cow(page_number, private_page)?;
    retired.push(page_number)?;
    Ok(Cursor {
        page_number: private_page,
        header,
    })
}

fn grow_root<S: BitmapStore>(store: &mut S, root: &mut u32, required: u16) -> Result<()> {
    let target_txn = store.target_txn();
    let mut level =
        store.inspect_page(
            *root,
            |page| Ok(parse(page, target_txn, None, false)?.level),
        )?;
    if level > required {
        return Err(Error::Corrupt("free bitmap root level is too high"));
    }
    while level < required {
        let parent = store.allocate_bitmap_page()?;
        let child = *root;
        let next_level = level + 1;
        store.update_page(parent, |page| {
            bitmap_page::initialize(page, target_txn, next_level, bitmap_page::Kind::Free);
            set_branch_child(
                page,
                &Header {
                    level: next_level,
                    item_count: 0,
                },
                0,
                child,
            )
            .map(drop)
        })?;
        *root = parent;
        level = next_level;
    }
    Ok(())
}

fn new_subtree<S: BitmapStore>(store: &mut S, level: u16, bit: u32) -> Result<u32> {
    if level == 0 {
        let page_number = store.allocate_bitmap_page()?;
        let txn = store.target_txn();
        let word = bitmap_page::leaf_word_index(bit);
        store.update_page(page_number, |page| {
            bitmap_page::initialize(page, txn, 0, bitmap_page::Kind::Free);
            bitmap_page::set_leaf_word(page, word, 1u64 << (u64::from(bit) % 64))?;
            page.put_u16(crate::page_header::ITEM_COUNT, 1)
        })?;
        return Ok(page_number);
    }

    let child = new_subtree(store, level - 1, bit)?;
    let page_number = store.allocate_bitmap_page()?;
    let txn = store.target_txn();
    let index = bitmap_page::child_index(bit, level)?;
    store.update_page(page_number, |page| {
        bitmap_page::initialize(page, txn, level, bitmap_page::Kind::Free);
        set_branch_child(
            page,
            &Header {
                level,
                item_count: 0,
            },
            index,
            child,
        )
        .map(drop)
    })?;
    Ok(page_number)
}

#[cfg(test)]
#[path = "mutation_guard_tests.rs"]
mod guard_tests;

// Inspect first. A used tail must not cause a bitmap copy on every commit.
pub(crate) fn tail_free<S: BitmapStore>(store: &S, page_number: u32, limit: u64) -> Result<bool> {
    is_free(store, page_number, limit, (limit - 1) as u32)
}

pub(crate) fn is_free<S: BitmapStore>(
    store: &S,
    page_number: u32,
    limit: u64,
    bit: u32,
) -> Result<bool> {
    Ok(lookup(store, page_number, limit, bit, false)?.unwrap_or(false))
}

fn lookup<S: BitmapStore>(
    store: &S,
    mut page_number: u32,
    limit: u64,
    bit: u32,
    staging: bool,
) -> Result<Option<bool>> {
    require_bit(limit, bit)?;
    let mut level = required_level(limit)?;
    while page_number != 0 {
        if staging && page_number == bit {
            return Err(Error::Corrupt("retired page names bitmap path"));
        }
        let target = store.target_txn();
        let (next, free) = store.inspect_page(page_number, |page| {
            let header = parse(
                page,
                target,
                Some(level),
                crate::page_header::born_txn(page) != target,
            )?;
            if crate::page_header::born_txn(page) == target {
                store.require_private_bitmap(page_number, level)?;
            }
            if level == 0 {
                let word = bitmap_page::leaf_word(page, bitmap_page::leaf_word_index(bit))?;
                return Ok((0, word & (1 << (bit % 64)) != 0));
            }
            Ok((
                branch_child(page, &header, bitmap_page::child_index(bit, level)?, limit)?,
                false,
            ))
        })?;
        if level == 0 {
            return Ok(Some(free));
        }
        page_number = next;
        level -= 1;
    }
    Ok(None)
}

pub(crate) fn take_tail<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
    retired: &mut RetiredPages,
) -> Result<()> {
    let bit = (limit - 1) as u32;
    let mut cursor = touch_cursor(store, *root, required_level(limit)?, retired)?;
    *root = cursor.page_number;
    let mut path = [EMPTY_FRAME; (MAX_LEVEL + 1) as usize];
    let mut depth = 0;
    while cursor.header.level > 0 {
        path[depth] = Frame {
            page_number: cursor.page_number,
            child_index: bitmap_page::child_index(bit, cursor.header.level)?,
            level: cursor.header.level,
        };
        depth += 1;
        cursor = descend_for_insert(store, cursor, bit, retired)?
            .ok_or(Error::Corrupt("missing free tail path"))?;
    }
    validate_selected(
        store,
        cursor.page_number,
        &path[..depth],
        u64::from(bit),
        limit,
    )?;
    if retired.as_slice().contains(&bit) {
        return Err(Error::Corrupt("free bit names the original bitmap path"));
    }
    let index = bitmap_page::leaf_word_index(bit);
    let word = store.inspect_page(cursor.page_number, |page| {
        bitmap_page::leaf_word(page, index)
    })?;
    if !clear_leaf_bit(store, &cursor, index, word, u64::from(bit % 64))? {
        prune_empty_path(store, root, &path, depth)?;
    }
    Ok(())
}

pub(crate) fn lower_root<S: BitmapStore>(
    store: &mut S,
    root: &mut u32,
    limit: u64,
    retired: &mut RetiredPages,
) -> Result<()> {
    if *root == 0 || required_level(limit)? == required_level(limit - 1)? {
        return Ok(());
    }
    let target = store.target_txn();
    let (child, private) = store.inspect_page(*root, |page| {
        let private = crate::page_header::born_txn(page) == target;
        let header = parse(page, target, Some(required_level(limit)?), !private)?;
        let child = branch_child(page, &header, 0, limit)?;
        if header.item_count != 1 || child == 0 {
            return Err(Error::Corrupt("invalid shrinking bitmap root"));
        }
        Ok((child, private))
    })?;
    if private {
        store.require_private_bitmap(*root, required_level(limit)?)?;
        store.discard_private(*root)?;
    } else {
        retired.push(*root)?;
    }
    *root = child;
    Ok(())
}

// Reserve maintenance must never copy a path or discard its last leaf.
pub(crate) fn take_reserve<S: BitmapStore>(
    store: &mut S,
    root: u32,
    limit: u64,
    next: u32,
) -> Result<Option<u32>> {
    if root == 0 {
        return Ok(None);
    }
    let Some(candidate) = choose_page(
        store,
        root,
        required_level(limit)?,
        limit,
        &mut FreeCursor {
            next,
            ..Default::default()
        },
        true,
    )?
    else {
        return Ok(None);
    };
    let mut unchanged = root;
    let mut retired = RetiredPages::new();
    let page = take_selected(store, &mut unchanged, limit, &mut retired, candidate)?;
    if unchanged != root || !retired.as_slice().is_empty() {
        return Err(Error::Corrupt("reserve changed bitmap path"));
    }
    Ok(Some(page))
}

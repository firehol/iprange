//! Free bitmap tests across leaf and branch boundaries.

use super::*;
use crate::contract::{u64_le, PAGE_MAGIC, PAGE_SIZE};
use crate::fixed_tree::{RetiredPages, Store};

struct MemoryStore {
    txn: u64,
    pages: Vec<[u8; PAGE_SIZE]>,
    discarded: Vec<u32>,
    forbidden: u32,
}

impl MemoryStore {
    fn new(txn: u64) -> Self {
        Self {
            txn,
            pages: vec![[0; PAGE_SIZE]; 2],
            discarded: Vec::new(),
            forbidden: 0,
        }
    }

    fn seal_current(&mut self) {
        for page in &mut self.pages[2..] {
            if page[..4] == PAGE_MAGIC && u64_le(&*page, 8) == self.txn {
                crate::page_checksum::seal(page).unwrap();
            }
        }
    }
}

impl Store for MemoryStore {
    type ReadPage<'a> = &'a [u8; PAGE_SIZE];
    type WritePage<'a> = [u8; PAGE_SIZE];

    fn target_txn(&self) -> u64 {
        self.txn
    }

    fn page_limit(&self) -> u64 {
        self.pages.len() as u64
    }

    fn inspect_page<'a, T, F>(&'a self, page_number: u32, inspect: F) -> Result<T>
    where
        F: FnOnce(Self::ReadPage<'a>) -> Result<T>,
    {
        inspect(
            self.pages
                .get(page_number as usize)
                .ok_or(Error::Corrupt("test page is out of bounds"))?,
        )
    }

    fn allocate(&mut self) -> Result<u32> {
        self.allocate_bitmap_page()
    }

    fn update_page<'a, T, F>(&'a mut self, page_number: u32, update: F) -> Result<T>
    where
        F: FnOnce(&mut Self::WritePage<'a>) -> Result<T>,
    {
        update(
            self.pages
                .get_mut(page_number as usize)
                .ok_or(Error::Corrupt("test page is out of bounds"))?,
        )
    }

    fn copy_page<'a, T, F>(&'a mut self, source: u32, destination: u32, copy: F) -> Result<T>
    where
        F: FnOnce(Self::ReadPage<'a>, &mut Self::WritePage<'a>) -> Result<T>,
    {
        crate::test_support_tests::copy_pages(&mut self.pages, source, destination, copy)
    }

    fn discard_private(&mut self, page_number: u32) -> Result<()> {
        self.discarded.push(page_number);
        Ok(())
    }
}

impl BitmapStore for MemoryStore {
    fn require_private_bitmap(&self, _: u32, _: u16) -> Result<()> {
        Ok(())
    }
    fn allocate_bitmap_page(&mut self) -> Result<u32> {
        let page_number = self.pages.len() as u32;
        self.pages.push([0; PAGE_SIZE]);
        Ok(page_number)
    }

    fn allocation_forbidden(&self, page_number: u32) -> bool {
        page_number == self.forbidden
    }
}

#[test]
fn pairs_precede_isolated_holes_across_sparse_subtrees() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    let limit = 9_000_000;
    for bit in [8_500_000, 64, 32_001, 3, 32_000] {
        set_free(&mut store, &mut root, limit, bit, &mut RetiredPages::new()).unwrap();
    }

    let mut selected = Vec::new();
    while let Some(page) = take_free(
        &mut store,
        &mut root,
        limit,
        &mut RetiredPages::new(),
        &mut FreeCursor::default(),
    )
    .unwrap()
    {
        selected.push(page);
    }
    assert_eq!(selected, vec![32_000, 3, 64, 32_001, 8_500_000]);
    assert_eq!(root, 0);
    assert!(!store.discarded.is_empty());
}

#[test]
fn committed_path_is_copied_once_and_checksum_checked() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    set_free(
        &mut store,
        &mut root,
        100_000,
        40_000,
        &mut RetiredPages::new(),
    )
    .unwrap();
    store.seal_current();
    let committed = store.pages.clone();
    store.txn = 3;

    let mut retired = RetiredPages::new();
    set_free(&mut store, &mut root, 100_000, 40_001, &mut retired).unwrap();
    assert_eq!(retired.as_slice().len(), 2);
    assert_eq!(&store.pages[..committed.len()], committed.as_slice());

    let mut second = RetiredPages::new();
    let (result, work) =
        crate::work::measure(|| set_free(&mut store, &mut root, 100_000, 40_002, &mut second));
    result.unwrap();
    assert!(second.as_slice().is_empty());
    assert_eq!(work.bitmap_probes, 2);

    let mut corrupt = MemoryStore::new(2);
    let mut corrupt_root = 0;
    set_free(
        &mut corrupt,
        &mut corrupt_root,
        100,
        50,
        &mut RetiredPages::new(),
    )
    .unwrap();
    corrupt.seal_current();
    corrupt.pages[corrupt_root as usize][100] ^= 1;
    corrupt.txn = 3;
    assert!(take_free(
        &mut corrupt,
        &mut corrupt_root,
        100,
        &mut RetiredPages::new(),
        &mut FreeCursor::default()
    )
    .is_err());
}

#[test]
fn protected_page_is_rejected_before_overwrite() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    set_free(&mut store, &mut root, 100, 50, &mut RetiredPages::new()).unwrap();
    store.forbidden = 50;
    assert!(take_free(
        &mut store,
        &mut root,
        100,
        &mut RetiredPages::new(),
        &mut FreeCursor::default()
    )
    .is_err());
}

#[test]
fn free_run_crosses_words_and_rechecks_continuation() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    for bit in [12, 63, 64, 65, 81, 82, 32001, 32002] {
        set_free(&mut store, &mut root, 64000, bit, &mut RetiredPages::new()).unwrap();
    }
    let mut hint = 0;
    for expected in [63, 64, 65, 81, 82, 32001, 32002, 12] {
        let got = take_free(
            &mut store,
            &mut root,
            64000,
            &mut RetiredPages::new(),
            &mut FreeCursor {
                next: hint,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(got, Some(expected));
        hint = expected + 1;
    }
    assert_eq!(root, 0);
}

#[test]
fn run_preference_checks_skipped_and_selected_pages() {
    for (protected, hint) in [(12, 0), (63, 0), (64, 64)] {
        let mut store = MemoryStore::new(2);
        let mut root = 0;
        for bit in [12, 63, 64] {
            set_free(&mut store, &mut root, 100, bit, &mut RetiredPages::new()).unwrap();
        }
        store.forbidden = protected;
        assert!(take_free(
            &mut store,
            &mut root,
            100,
            &mut RetiredPages::new(),
            &mut FreeCursor {
                next: hint,
                ..Default::default()
            }
        )
        .is_err());
    }
}

#[test]
fn reserve_uses_only_private_paths_and_never_empties_a_leaf() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    for bit in [100, 101, 32001] {
        set_free(&mut store, &mut root, 64000, bit, &mut RetiredPages::new()).unwrap();
    }
    let before = store.pages.len();
    store.forbidden = 100;
    assert!(take_reserve(&mut store, root, 64000, 101).is_err());
    store.forbidden = 0;
    assert_eq!(take_reserve(&mut store, root, 64000, 0).unwrap(), Some(100));
    assert_eq!(take_reserve(&mut store, root, 64000, 0).unwrap(), None);
    assert_eq!(store.pages.len(), before);
    assert!(store.discarded.is_empty());
    store.seal_current();
    store.txn += 1;
    set_free(
        &mut store,
        &mut root,
        64000,
        32002,
        &mut RetiredPages::new(),
    )
    .unwrap();
    let before = store.pages.len();
    assert_eq!(
        take_reserve(&mut store, root, 64000, 0).unwrap(),
        Some(32001)
    );
    assert_eq!(store.pages.len(), before);
}

#[test]
fn cross_subtree_search_skips_copies_and_checks_protected_holes() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    for bit in [100, 8_500_000, 8_500_001, 8_600_000] {
        set_free(
            &mut store,
            &mut root,
            9_000_000,
            bit,
            &mut RetiredPages::new(),
        )
        .unwrap();
    }
    store.seal_current();
    store.txn += 1;
    let before = store.pages.len();
    let mut retired = RetiredPages::new();
    for bit in [100, 8_500_000] {
        store.forbidden = bit;
        assert!(take_free(
            &mut store,
            &mut root,
            9_000_000,
            &mut retired,
            &mut FreeCursor::default()
        )
        .is_err());
        assert_eq!(store.pages.len(), before);
    }
    store.forbidden = 0;
    let mut cursor = FreeCursor::default();
    for expected in [8_500_000, 8_500_001, 100, 8_600_000] {
        assert_eq!(
            take_free(&mut store, &mut root, 9_000_000, &mut retired, &mut cursor).unwrap(),
            Some(expected)
        );
        if expected == 8_500_000 {
            assert_eq!(retired.as_slice().len(), 3);
        }
        if expected == 100 {
            assert!(cursor.isolated);
        }
    }
    assert_eq!(root, 0);
}

#[test]
fn pending_holes_join_mapped_runs_without_copying_cancelled_bits() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    for bit in [12, 64, 100, 101] {
        set_free(&mut store, &mut root, 64000, bit, &mut RetiredPages::new()).unwrap();
    }
    store.seal_current();
    store.txn += 1;
    let original = root;
    let mut cursor = FreeCursor::default();
    assert!(!cursor.stage(&store, root, 64000, 32001).unwrap());
    assert!(cursor.stage(&store, root, 64000, 64).is_err());
    for bit in [63, 65, 21, 22] {
        assert!(cursor.stage(&store, root, 64000, bit).unwrap());
        assert!(cursor.stage(&store, root, 64000, bit).is_err());
    }
    let mut retired = RetiredPages::new();
    for bit in [21, 22, 63] {
        assert_eq!(
            take_free(&mut store, &mut root, 64000, &mut retired, &mut cursor).unwrap(),
            Some(bit)
        );
        assert_eq!(root, original);
        assert!(retired.as_slice().is_empty());
    }
    for bit in [64, 65, 100, 101, 12] {
        assert_eq!(
            take_free(&mut store, &mut root, 64000, &mut retired, &mut cursor).unwrap(),
            Some(bit)
        );
    }
    assert_eq!(root, 0);
    assert_eq!(cursor.pending, [0; 32]);
}

#[test]
fn pending_pair_cannot_hide_a_protected_mapped_bit() {
    let mut store = MemoryStore::new(2);
    let mut root = 0;
    let mut retired = RetiredPages::new();
    set_free(&mut store, &mut root, 100, 50, &mut retired).unwrap();
    let mut cursor = FreeCursor::default();
    for bit in [12, 13] {
        assert!(cursor.stage(&store, root, 100, bit).unwrap());
    }
    store.forbidden = 50;
    assert!(take_free(&mut store, &mut root, 100, &mut retired, &mut cursor).is_err());
}

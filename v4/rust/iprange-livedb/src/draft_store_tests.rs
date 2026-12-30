//! File-backed draft integration tests.

use super::*;
use crate::bootstrap::tests::empty_direct_meta;
use crate::contract::u32_le;
use crate::database::ImmutableReader;
use crate::mapping::{ByteSource, Mapping};
use std::fs::{self, OpenOptions};
use std::path::PathBuf;

struct TestFile {
    path: PathBuf,
    mapping: Mapping,
}

impl TestFile {
    fn new() -> Self {
        let unique = u128::from_le_bytes(crate::random::nonzero_128().unwrap());
        let path = std::env::temp_dir().join(format!(
            "iprange-v4-draft-{}-{unique:032x}",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len((2 * PAGE_SIZE) as u64).unwrap();
        Self {
            path,
            mapping: Mapping::read_write(file, (2 * PAGE_SIZE) as u64).unwrap(),
        }
    }
}

impl Drop for TestFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn publish(mapping: &mut Mapping, meta: MetaV4, meta_page: u8) {
    let committed_bytes = meta.page_count * PAGE_SIZE as u64;
    if committed_bytes <= mapping.len() {
        mapping.shrink_or_retain(committed_bytes).unwrap();
    } else {
        mapping.resize(committed_bytes).unwrap();
    }
    meta.encode_mapped(
        mapping
            .page_mut(u32::from(meta_page), meta.page_count)
            .unwrap(),
    )
    .unwrap();
    mapping
        .flush_page(u32::from(meta_page), meta.page_count)
        .unwrap();
    mapping.sync_file().unwrap();
}

#[test]
fn direct_drafts_publish_readable_cow_generations() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    publish(&mut test.mapping, creation, 0);
    publish(&mut test.mapping, creation, 1);

    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 20_000,
        max_growth_pages: 20_000,
    };
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    {
        let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut draft);
        for key in (0..2_000_u32).rev() {
            store
                .assign_v4(Ipv4Key(key * 2), Ipv4Key(key * 2), key)
                .unwrap();
        }
        store.assign_v4(Ipv4Key(20), Ipv4Key(40), 99).unwrap();
        store.prepare().unwrap();
    }
    assert!(draft.changed());
    assert_eq!(draft.meta.txn_id, 2);
    assert!(draft.meta.range_record_count < 2_000);
    assert!(!draft
        .meta
        .allocator_reserve
        .contains(&((draft.meta.page_count - 1) as u32)));
    publish(&mut test.mapping, draft.meta, 0);

    let reader = ImmutableReader::open(&test.path).unwrap();
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(10)).unwrap(), Some(5));
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(30)).unwrap(), Some(99));
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(41)).unwrap(), None);
    drop(reader);

    let committed = draft.meta;
    let old_reader = ImmutableReader::open(&test.path).unwrap();
    let mut next = Draft::new(committed, [4; 16]).unwrap();
    {
        let mut store = DraftStore::new(&mut test.mapping, committed.page_count, budget, &mut next);
        store.clear_v4(Ipv4Key(0), Ipv4Key(1_000)).unwrap();
        store.assign_v4(Ipv4Key(9_000), Ipv4Key(9_100), 7).unwrap();
        store.prepare().unwrap();
    }
    assert!(next.meta.retired_extent_count > 0);
    assert_ne!(next.meta.retirement_root, 0);
    assert_eq!(old_reader.lookup_direct_v4(Ipv4Key(10)).unwrap(), Some(5));
    assert_eq!(old_reader.lookup_direct_v4(Ipv4Key(9_050)).unwrap(), None);
    drop(old_reader);
    publish(&mut test.mapping, next.meta, 1);

    let reader = ImmutableReader::open(&test.path).unwrap();
    assert_eq!(reader.info().transaction_id, 3);
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(10)).unwrap(), None);
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(9_050)).unwrap(), Some(7));
}

#[test]
fn ipv6_assignment_and_clear_use_the_same_file_store() {
    let mut test = TestFile::new();
    let mut creation = empty_direct_meta(1);
    creation.address_family = crate::contract::AddressFamily::Ipv6;
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut draft);
    store
        .assign_v6(Ipv6Key::from_u128(0), Ipv6Key::from_u128(u128::MAX), 8)
        .unwrap();
    store
        .clear_v6(Ipv6Key::from_u128(1), Ipv6Key::from_u128(u128::MAX - 1))
        .unwrap();
    store.prepare().unwrap();
    assert_eq!(draft.meta.range_record_count, 2);
}

#[test]
fn page_budget_failure_happens_before_the_first_allocation() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    let mut store = DraftStore::new(
        &mut test.mapping,
        creation.page_count,
        PageBudget {
            max_heap_bytes: 0,
            max_private_pages: 0,
            max_growth_pages: 0,
        },
        &mut draft,
    );
    assert!(matches!(
        store.assign_v4(Ipv4Key(1), Ipv4Key(2), 3),
        Err(Error::BudgetExceeded(_))
    ));
    assert_eq!(draft.meta.range_root, 0);
    assert_eq!(draft.meta.page_count, 2);
    assert!(!draft.changed());
}

#[test]
fn mapped_page_cannot_bypass_the_current_page_limit() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    let mut store = DraftStore::new(
        &mut test.mapping,
        creation.page_count,
        PageBudget {
            max_heap_bytes: 2 * PAGE_SIZE as u64,
            max_private_pages: 1,
            max_growth_pages: 1,
        },
        &mut draft,
    );
    let page_number = store.allocate().unwrap();
    store.inspect_page(page_number, |_| Ok(())).unwrap();

    store.draft.meta.page_count = u64::from(page_number);
    assert!(matches!(
        store.inspect_page(page_number, |_| Ok(())),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn retained_aborted_tail_is_linked_into_the_retry_dirty_chain() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 8,
        max_growth_pages: 8,
    };

    let mut aborted = Draft::new(creation, [3; 16]).unwrap();
    {
        let mut store =
            DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut aborted);
        store.assign_v4(Ipv4Key(10), Ipv4Key(20), 7).unwrap();
    }
    assert_eq!(aborted.meta.txn_id, 2);
    assert_eq!(aborted.meta.range_root, 2);

    let mut retry = Draft::new(creation, [4; 16]).unwrap();
    {
        let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut retry);
        store.assign_v4(Ipv4Key(30), Ipv4Key(40), 9).unwrap();
        store.prepare().unwrap();
    }
    assert_eq!(retry.meta.txn_id, 2);
    assert_eq!(retry.meta.range_root, 2);
    assert!(crate::page_checksum::valid(
        test.mapping
            .page(retry.meta.range_root, retry.meta.page_count)
            .unwrap()
    ));
}

#[test]
fn retained_aborted_free_page_is_relinked_before_or_after_sealing() {
    for sealed in [false, true] {
        let mut test = TestFile::new();
        test.mapping.resize((10 * PAGE_SIZE) as u64).unwrap();
        let mut creation = empty_direct_meta(1);
        creation.page_count = 10;
        let budget = PageBudget {
            max_heap_bytes: 0,
            max_private_pages: 8,
            max_growth_pages: 8,
        };

        let mut aborted = Draft::new(creation, [3; 16]).unwrap();
        {
            let mut store =
                DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut aborted);
            store.claim_allocated(5).unwrap();
            initialize_test_range_page(&mut store, 5, 2);
            if sealed {
                store.seal_private_pages(&mut || Ok(())).unwrap();
            }
        }
        assert_eq!(aborted.meta.txn_id, 2);
        assert_eq!(aborted.dirty_head, if sealed { 0 } else { 5 });
        assert_eq!(aborted.private_pages, 1);

        let mut retry = Draft::new(creation, [4; 16]).unwrap();
        {
            let mut store =
                DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut retry);
            store.claim_allocated(5).unwrap();
            initialize_test_range_page(&mut store, 5, 2);
            store.seal_private_pages(&mut || Ok(())).unwrap();
        }
        assert_eq!(retry.dirty_head, 0);
        assert_eq!(retry.private_pages, 1);
        assert!(crate::page_checksum::valid(
            test.mapping.page(5, retry.meta.page_count).unwrap()
        ));
    }
}

fn initialize_test_range_page(store: &mut DraftStore<'_>, page_number: u32, txn: u64) {
    store
        .update_page(page_number, |page| {
            crate::page_header::initialize(
                page,
                crate::page_header::Fields {
                    page_type: crate::range_tree::RANGE_LEAF,
                    born_txn: txn,
                    item_count: 0,
                    level: 0,
                    lower: crate::page_header::SIZE as u16,
                    upper: PAGE_SIZE as u16,
                    aux: crate::contract::AddressFamily::Ipv4 as u32,
                },
            )
        })
        .unwrap();
}

#[test]
fn mutation_defers_each_data_page_checksum_until_prepare() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    publish(&mut test.mapping, creation, 0);
    publish(&mut test.mapping, creation, 1);
    let budget = PageBudget {
        max_heap_bytes: 4 * 1024 * 1024,
        max_private_pages: 20_000,
        max_growth_pages: 20_000,
    };
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    crate::work::reset();
    {
        let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut draft);
        for key in 0..2_000_u32 {
            store
                .assign_v4(Ipv4Key(key * 2), Ipv4Key(key * 2), key)
                .unwrap();
        }
        assert_eq!(crate::work::snapshot().pages_sealed, 0);
        store.prepare().unwrap();
    }

    let mut current_pages = 0;
    for page_number in 2..draft.meta.page_count {
        let page = test
            .mapping
            .page(page_number as u32, draft.meta.page_count)
            .unwrap();
        if page.equals(0, &crate::contract::PAGE_MAGIC)
            && crate::contract::u64_le(page, 8) == draft.meta.txn_id
        {
            current_pages += 1;
            assert_eq!(
                u32_le(page, 28),
                crate::crc32c::crc32c_source_with_zeroed(page, 28, 4).unwrap()
            );
        }
    }
    assert_eq!(crate::work::snapshot().pages_sealed, current_pages);
}

#[test]
fn reusing_a_current_transaction_page_keeps_one_dirty_chain_entry() {
    let mut test = TestFile::new();
    test.mapping.resize((10 * PAGE_SIZE) as u64).unwrap();
    let mut creation = empty_direct_meta(1);
    creation.page_count = 10;
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut draft = Draft::new(creation, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut draft);

    store.claim_allocated(5).unwrap();
    store
        .update_page(5, |page| page.set_byte(100, 0xa5))
        .unwrap();
    crate::work::reset();
    store.discard_private(5).unwrap();
    let discard_work = crate::work::snapshot();
    assert_eq!(discard_work.bytes_zeroed, 0);
    assert_eq!(
        store.inspect_page(5, |page| Ok(page.byte(100))).unwrap(),
        Some(0xa5)
    );
    assert_eq!(store.pop_private().unwrap(), 5);
    store.free_one(5).unwrap();
    assert_eq!(Store::allocate(&mut store).unwrap(), 5);

    store.seal_private_pages(&mut || Ok(())).unwrap();
}

#[test]
fn direct_page_update_rejects_a_committed_page_before_mutation() {
    let mut test = TestFile::new();
    let creation = empty_direct_meta(1);
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut first = Draft::new(creation, [3; 16]).unwrap();
    {
        let mut store = DraftStore::new(&mut test.mapping, creation.page_count, budget, &mut first);
        store.assign_v4(Ipv4Key(10), Ipv4Key(20), 7).unwrap();
        store.prepare().unwrap();
    }
    let committed = first.meta;
    let root = committed.range_root;
    let before = test
        .mapping
        .page(root, committed.page_count)
        .unwrap()
        .byte(100);

    let mut next = Draft::new(committed, [4; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, committed.page_count, budget, &mut next);
    assert!(matches!(
        store.update_page(root, |page| page.set_byte(100, 0xa5)),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(
        store.inspect_page(root, |page| Ok(page.byte(100))).unwrap(),
        before
    );
}

#[test]
fn recycling_crosses_bitmap_height_boundary() {
    let mut test = TestFile::new();
    let mut base = empty_direct_meta(1);
    base.page_count = crate::bitmap_page::coverage(0).unwrap();
    test.mapping
        .resize(base.page_count * PAGE_SIZE as u64)
        .unwrap();
    let mut draft = Draft::new(base, [3; 16]).unwrap();
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 32,
        max_growth_pages: 32,
    };
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut draft);
    store.free_one(18).unwrap();
    store.finish_bitmap_shape(&mut || Ok(())).unwrap();
    store.reserve_holes(store.draft.meta.page_count).unwrap();
    store.free_one(12).unwrap();
    assert_eq!(store.allocate().unwrap(), 12);
    assert_eq!(store.allocate().unwrap(), 18);
}

#[test]
fn bitmap_birth_alone_cannot_authorize_in_place_changes() {
    let mut test = TestFile::new();
    test.mapping.resize((10 * PAGE_SIZE) as u64).unwrap();
    let mut base = empty_direct_meta(1);
    base.page_count = 10;
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut first = Draft::new(base, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut first);
    store.free_one(9).unwrap();
    store.seal_private_pages(&mut || Ok(())).unwrap();
    let root = first.meta.free_bitmap_root;
    let count = first.meta.page_count;
    let mut next = Draft::new(first.meta, [4; 16]).unwrap();
    test.mapping
        .page_mut(root, count)
        .unwrap()
        .put_u64(crate::page_header::BORN_TXN, next.meta.txn_id)
        .unwrap();
    let mut store = DraftStore::new(&mut test.mapping, count, budget, &mut next);
    assert!(matches!(
        free_bitmap::tail_free(&store, root, 10),
        Err(Error::Corrupt(_))
    ));
    assert!(matches!(store.allocate(), Err(Error::Corrupt(_))));
    assert_eq!(
        crate::bitmap_page::leaf_word(test.mapping.page(root, count).unwrap(), 0).unwrap(),
        1 << 9
    );
}

#[test]
fn recycling_rejects_damaged_retirement_before_using_scratch() {
    let mut test = TestFile::new();
    test.mapping.resize((10 * PAGE_SIZE) as u64).unwrap();
    let mut base = empty_direct_meta(1);
    base.page_count = 10;
    base.range_root = 5;
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut first = Draft::new(base, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut first);
    store.retire_one(9).unwrap();
    store.seal_private_pages(&mut || Ok(())).unwrap();
    let root = first.meta.retirement_root;
    let count = first.meta.page_count;
    let offset = PAGE_SIZE - crate::retirement::CELL_SIZE + 8;
    assert_eq!(u32_le(test.mapping.page(root, count).unwrap(), offset), 9);
    test.mapping
        .page_mut(root, count)
        .unwrap()
        .put_u32(offset, 5)
        .unwrap();
    for reseal in [false, true] {
        if reseal {
            crate::page_checksum::seal_mapped(&mut test.mapping.page_mut(root, count).unwrap())
                .unwrap();
        }
        let mut next = Draft::new(first.meta, [4; 16]).unwrap();
        let mut store = DraftStore::new(&mut test.mapping, count, budget, &mut next);
        assert!(matches!(
            store.recycle(3, &mut || Ok(())),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(next.private_pages, 0);
    }
}

#[test]
fn trimming_across_bitmap_height_keeps_low_holes() {
    let mut test = TestFile::new();
    let boundary = crate::bitmap_page::coverage(0).unwrap();
    let mut base = empty_direct_meta(1);
    base.page_count = boundary + 1;
    test.mapping
        .resize(base.page_count * PAGE_SIZE as u64)
        .unwrap();
    base.allocator_reserve = [3, 4, 5, 6];
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 100,
        max_growth_pages: 100,
    };
    let mut first = Draft::new(base, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut first);
    store.free_one(8).unwrap();
    store.free_one(boundary as u32).unwrap();
    store.draft.changed = true;
    store.prepare().unwrap();
    assert_eq!(first.meta.page_count, boundary);
    let mut next = Draft::new(first.meta, [4; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, boundary, budget, &mut next);
    assert_eq!(store.allocate().unwrap(), 8);
}

#[test]
fn replacement_keeps_base_root_and_copied_bitmap_leaf_protected() {
    for protected in [8, 3, 4] {
        let mut test = TestFile::new();
        let mut base = empty_direct_meta(1);
        base.page_count = crate::bitmap_page::coverage(0).unwrap() + 1;
        test.mapping
            .resize(base.page_count * PAGE_SIZE as u64)
            .unwrap();
        base.allocator_reserve = [3, 4, 5, 6];
        base.range_root = 8;
        let budget = PageBudget {
            max_heap_bytes: 0,
            max_private_pages: 100,
            max_growth_pages: 100,
        };
        let mut first = Draft::new(base, [3; 16]).unwrap();
        let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut first);
        store.free_one(protected).unwrap();
        store.seal_private_pages(&mut || Ok(())).unwrap();
        let mut next = Draft::new(first.meta, [4; 16]).unwrap();
        next.begin_range_workflow().unwrap();
        let mut store =
            DraftStore::new(&mut test.mapping, first.meta.page_count, budget, &mut next);
        assert!(
            matches!(store.allocate(), Err(Error::Corrupt(_))),
            "protected page {protected}"
        );
    }
}

#[path = "draft_store/close_proof_tests.rs"]
mod close_proof;

#[test]
fn reserve_reuses_holes_without_growing_or_claiming_them() {
    let mut test = TestFile::new();
    let mut base = empty_direct_meta(1);
    base.page_count = 15;
    test.mapping
        .resize(base.page_count * PAGE_SIZE as u64)
        .unwrap();
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 1,
        max_growth_pages: 1,
    };
    let mut draft = Draft::new(base, [3; 16]).unwrap();
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut draft);
    for hole in 5..=9 {
        store.free_one(hole).unwrap();
    }
    store.draft.changed = true;
    store.prepare().unwrap();
    assert_eq!(draft.meta.page_count, 16);
    assert_eq!(draft.private_pages, 1);
    assert_eq!(draft.meta.allocator_reserve, [5, 6, 7, 8]);
    let mut next = Draft::new(draft.meta, [4; 16]).unwrap();
    let mut store = DraftStore::new(
        &mut test.mapping,
        16,
        PageBudget {
            max_private_pages: 2,
            max_growth_pages: 0,
            ..budget
        },
        &mut next,
    );
    assert_eq!(store.allocate().unwrap(), 9);
    assert_eq!(next.meta.page_count, 16);
}

#[test]
fn freeing_an_earlier_pair_resets_search() {
    let mut test = TestFile::new();
    let mut base = empty_direct_meta(1);
    base.page_count = 64000;
    test.mapping
        .resize(base.page_count * PAGE_SIZE as u64)
        .unwrap();
    let mut draft = Draft::new(base, [3; 16]).unwrap();
    let budget = PageBudget {
        max_heap_bytes: 0,
        max_private_pages: 32,
        max_growth_pages: 32,
    };
    let mut store = DraftStore::new(&mut test.mapping, base.page_count, budget, &mut draft);
    for hole in [12, 32010, 32011, 32012] {
        store.free_one(hole).unwrap();
    }
    assert_eq!(store.allocate().unwrap(), 32010);
    store.free_one(13).unwrap();
    assert_eq!(store.allocate().unwrap(), 12);
    assert_eq!(store.allocate().unwrap(), 13);
    // Emptying the lower leaf returns its private bitmap page first.
    assert_eq!(store.allocate().unwrap(), 64000);
    assert_eq!(store.allocate().unwrap(), 32011);
}

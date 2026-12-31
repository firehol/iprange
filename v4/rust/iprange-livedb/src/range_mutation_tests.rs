//! Ordered range-assignment tests against a scalar reference map.

use std::cell::Cell;

use super::*;
use crate::contract::{ValueKind, PAGE_SIZE};
use crate::key::{Ipv4Key, Ipv6Key};
use crate::Cardinality129;

struct MemoryStore {
    target_txn: u64,
    pages: Vec<[u8; PAGE_SIZE]>,
    retired: Vec<u32>,
    discarded: Vec<u32>,
    reads: Cell<u64>,
    writes: u64,
}

impl MemoryStore {
    fn new() -> Self {
        Self {
            target_txn: 1,
            pages: vec![[0; PAGE_SIZE]; 2],
            retired: Vec::new(),
            discarded: Vec::new(),
            reads: Cell::new(0),
            writes: 0,
        }
    }
}

impl Store for MemoryStore {
    type ReadPage<'a> = &'a [u8; PAGE_SIZE];
    type WritePage<'a> = [u8; PAGE_SIZE];

    fn target_txn(&self) -> u64 {
        self.target_txn
    }

    fn page_limit(&self) -> u64 {
        self.pages.len() as u64
    }

    fn inspect_page<'a, T, F>(&'a self, page_number: u32, inspect: F) -> Result<T>
    where
        F: FnOnce(Self::ReadPage<'a>) -> Result<T>,
    {
        self.reads.set(self.reads.get() + 1);
        inspect(
            self.pages
                .get(page_number as usize)
                .ok_or(Error::Corrupt("test page is out of bounds"))?,
        )
    }

    fn allocate(&mut self) -> Result<u32> {
        let page_number = u32::try_from(self.pages.len())
            .map_err(|_| Error::InvalidArgument("test page space exhausted"))?;
        self.pages.push([0; PAGE_SIZE]);
        Ok(page_number)
    }

    fn update_page<'a, T, F>(&'a mut self, page_number: u32, update: F) -> Result<T>
    where
        F: FnOnce(&mut Self::WritePage<'a>) -> Result<T>,
    {
        self.writes += 1;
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
        self.reads.set(self.reads.get() + 1);
        self.writes += 1;
        crate::test_support_tests::copy_pages(&mut self.pages, source, destination, copy)
    }

    fn discard_private(&mut self, page_number: u32) -> Result<()> {
        self.discarded.push(page_number);
        Ok(())
    }
}

impl crate::fixed_tree::RetiringStore for MemoryStore {
    fn retire_pages(&mut self, pages: &[u32]) -> Result<()> {
        self.retired.extend_from_slice(pages);
        Ok(())
    }
}

impl RangeStore for MemoryStore {
    fn range_record_added(&mut self, _value: u32) -> Result<()> {
        Ok(())
    }

    fn range_record_removed(&mut self, _value: u32) -> Result<()> {
        Ok(())
    }
}

fn ranges_v4(store: &MemoryStore, root: u32) -> Vec<(u32, u32, u32)> {
    let mut result = Vec::new();
    let mut key = Ipv4Key::MIN;
    while let Some(range) = read_at_or_after::<Ipv4Key, _>(store, root, key).unwrap() {
        result.push((range.from.0, range.to.0, range.value));
        let Some(next) = range.from.checked_next() else {
            break;
        };
        key = next;
    }
    result
}

fn ranges_v6(store: &MemoryStore, root: u32) -> Vec<(u128, u128, u32)> {
    let mut result = Vec::new();
    let mut key = Ipv6Key::MIN;
    while let Some(range) = read_at_or_after::<Ipv6Key, _>(store, root, key).unwrap() {
        result.push((range.from.to_u128(), range.to.to_u128(), range.value));
        let Some(next) = range.from.checked_next() else {
            break;
        };
        key = next;
    }
    result
}

#[test]
fn private_coverage_union_matches_a_scalar_reference() {
    const SPACE: usize = 512;
    let mut expected = [false; SPACE];
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut state = UnionState::default();
    let mut random = 0x243f_6a88_u32;

    for operation in 0..2_000 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let first = random as usize % SPACE;
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let second = random as usize % SPACE;
        let from = first.min(second);
        let to = first.max(second);
        union_private(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(from as u32),
            Ipv4Key(to as u32),
            1,
            &mut state,
        )
        .unwrap();
        expected[from..=to].fill(true);

        let actual = ranges_v4(&store, root);
        assert_eq!(count as usize, actual.len());
        for (address, wanted) in expected.iter().enumerate() {
            let found = actual
                .iter()
                .any(|range| range.0 <= address as u32 && address as u32 <= range.1);
            assert_eq!(found, *wanted, "operation {operation}, address {address}");
        }
        assert!(actual.iter().all(|range| range.2 == 1));
        assert!(actual.windows(2).all(|pair| pair[0].1 + 1 < pair[1].0));
    }
}

#[test]
fn buffered_coverage_union_matches_a_scalar_reference() {
    const SPACE: usize = 512;
    let mut expected = [false; SPACE];
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    let mut random = 0x243f_6a88_u32;

    for _ in 0..2_000 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let first = random as usize % SPACE;
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let second = random as usize % SPACE;
        let from = first.min(second);
        let to = first.max(second);
        push_private_untracked(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(from as u32),
            Ipv4Key(to as u32),
            1,
            &mut input,
        )
        .unwrap();
        expected[from..=to].fill(true);
    }
    finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();

    let actual = ranges_v4(&store, root);
    assert_eq!(count as usize, actual.len());
    for (address, wanted) in expected.iter().enumerate() {
        let found = actual
            .iter()
            .any(|range| range.0 <= address as u32 && address as u32 <= range.1);
        assert_eq!(found, *wanted, "address {address}");
    }
    assert!(actual.iter().all(|range| range.2 == 1));
    assert!(actual.windows(2).all(|pair| pair[0].1 + 1 < pair[1].0));
}

#[test]
fn buffered_coverage_rechecks_a_gap_when_a_later_range_bridges_it() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    for (from, to) in [(35, 45), (15, 32), (30, 38)] {
        push_private_untracked(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(from),
            Ipv4Key(to),
            1,
            &mut input,
        )
        .unwrap();
    }
    finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();

    assert_eq!(ranges_v4(&store, root), vec![(15, 45, 1)]);
    assert_eq!(count, 1);
}

#[test]
fn buffered_ordered_coverage_persists_only_normalized_intervals() {
    const INPUTS: u32 = 2_000;
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    let (_, work) = crate::work::measure(|| {
        for key in 0..INPUTS {
            push_private_untracked(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key),
                42,
                &mut input,
            )
            .unwrap();
        }
        finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();
    });

    assert_eq!(ranges_v4(&store, root), vec![(0, INPUTS - 1, 42)]);
    assert_eq!(count, 1);
    assert_eq!(work.ranges_emitted, 1);
    assert_eq!(work.ranges_coalesced, u64::from(INPUTS - 1));
    assert_eq!(work.tree_lookups, 0);
}

#[test]
fn buffered_ascending_coverage_builds_packed_pages_without_tree_searches() {
    const INPUTS: u32 = 2_000;
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..INPUTS {
            let key = ordinal * 4;
            push_private_untracked(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key + 1),
                42,
                &mut input,
            )
            .unwrap();
        }
        finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();
    });

    assert_eq!(count, u64::from(INPUTS));
    assert_eq!(ranges_v4(&store, root).len(), INPUTS as usize);
    assert_eq!(work.tree_lookups, 0, "packed construction descended a tree");
    assert_eq!(work.pages_split, 0, "packed construction split a page");
    assert_eq!(work.output_passes, 0, "inline construction added a pass");
    assert_eq!(
        input.ordered_addresses(),
        Some(Cardinality129::from_u64(u64::from(INPUTS) * 2))
    );
}

#[test]
fn buffered_ordered_prefix_falls_back_for_late_overlap_in_both_families() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    for (from, to) in [(0, 1), (4, 5), (8, 9), (2, 10), (20, 21)] {
        push_private_untracked(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(from),
            Ipv4Key(to),
            7,
            &mut input,
        )
        .unwrap();
    }
    finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();
    assert!(input.is_general());
    assert_eq!(input.ordered_addresses(), None);
    assert_eq!(ranges_v4(&store, root), vec![(0, 10, 7), (20, 21, 7)]);

    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    for (from, to) in [(0, 1), (4, 5), (8, 9), (2, 10), (20, 21)] {
        push_private_untracked(
            &mut store,
            &mut root,
            &mut count,
            Ipv6Key::from_u128(from),
            Ipv6Key::from_u128(to),
            7,
            &mut input,
        )
        .unwrap();
    }
    finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();
    assert!(input.is_general());
    assert_eq!(input.ordered_addresses(), None);
    assert_eq!(ranges_v6(&store, root), vec![(0, 10, 7), (20, 21, 7)]);
}

#[test]
fn private_coverage_union_reuses_monotonic_edges() {
    const INPUTS: u32 = 2_000;
    for descending in [false, true] {
        let mut store = MemoryStore::new();
        let mut root = 0;
        let mut count = 0;
        let mut state = UnionState::default();
        let (_, work) = crate::work::measure(|| {
            for ordinal in 0..INPUTS {
                let key = if descending {
                    INPUTS - 1 - ordinal
                } else {
                    ordinal
                } * 4;
                union_private(
                    &mut store,
                    &mut root,
                    &mut count,
                    Ipv4Key(key),
                    Ipv4Key(key + 1),
                    1,
                    &mut state,
                )
                .unwrap();
            }
            finish_private(&mut store, &mut root, &mut state).unwrap();
        });
        assert_eq!(count, u64::from(INPUTS));
        assert!(work.pages_split > 0);
        assert_eq!(
            work.tree_lookups, work.pages_split,
            "only split refreshes may descend a monotonic tree"
        );
        assert!(
            work.first_fence_updates > 0,
            "the fence-work counter did not observe structural writes: {work:?}"
        );
        let structural_bound =
            (work.pages_split + 1).saturating_mul(u64::from(crate::contract::MAX_TREE_LEVEL) + 1);
        assert!(
            work.first_fence_updates <= structural_bound,
            "monotonic input rewrote first-key fences independently of structural splits: {work:?}"
        );
        assert!(
            work.first_fence_updates < u64::from(INPUTS / 10),
            "monotonic input performed range-proportional fence writes: {work:?}"
        );
        assert_eq!(
            work.edge_path_checks, 1,
            "a proven monotonic edge was revalidated: {work:?}"
        );
    }
}

#[test]
fn private_coverage_union_random_order_bounds_lookups_by_inputs_and_splits() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut state = UnionState::default();
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..2_000_u32 {
            let key = (ordinal * 1_597 % 2_000) * 4;
            union_private(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key + 1),
                1,
                &mut state,
            )
            .unwrap();
        }
    });
    assert_eq!(count, 2_000);
    assert!(
        work.tree_lookups <= 2_000 + work.pages_split,
        "random union repeated tree searches: {work:?}"
    );
}

#[test]
fn buffered_random_disjoint_coverage_reuses_private_leaf_hints() {
    const INPUTS: u32 = 20_000;
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionInput::new(ValueKind::Direct, 256 * 1024);
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..INPUTS {
            let key = (ordinal * 15_997 % INPUTS) * 4;
            push_private_untracked(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key + 1),
                1,
                &mut input,
            )
            .unwrap();
        }
        finish_input_untracked(&mut store, &mut root, &mut count, &mut input).unwrap();
    });

    assert_eq!(count, u64::from(INPUTS));
    assert_eq!(ranges_v4(&store, root).len(), INPUTS as usize);
    assert!(
        work.leaf_locator_hits > u64::from(INPUTS / 4),
        "coverage locator hit too few private leaves: {work:?}"
    );
    assert!(
        work.tree_lookups <= work.leaf_locator_fallbacks * 2 + work.pages_split,
        "coverage fallback repeated tree descent: {work:?}"
    );
}

#[test]
fn private_assignment_locator_avoids_ipv4_descent_without_adding_ipv6_work() {
    const INPUTS: u32 = 100_000;
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = AssignmentInput::new(256 * 1024);
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..INPUTS {
            let key = (ordinal * 1_597 % INPUTS) * 4;
            assign_private_input(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key + 1),
                ordinal,
                &mut input,
            )
            .unwrap();
        }
    });
    assert_eq!(count, u64::from(INPUTS));
    assert_eq!(ranges_v4(&store, root).len(), INPUTS as usize);
    assert!(
        work.leaf_locator_hits > u64::from(INPUTS / 3),
        "IPv4 locator hit too few private leaves: {work:?}"
    );
    assert_eq!(
        work.leaf_locator_hits + work.leaf_locator_fallbacks,
        u64::from(INPUTS - 1)
    );
    assert!(
        work.tree_lookups <= work.leaf_locator_fallbacks * 2,
        "IPv4 fallback repeated tree descent: {work:?}"
    );

    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = AssignmentInput::new(256 * 1024);
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..INPUTS {
            let key = u128::from((ordinal * 1_597 % INPUTS) * 4);
            assign_private_input(
                &mut store,
                &mut root,
                &mut count,
                Ipv6Key::from_u128(key),
                Ipv6Key::from_u128(key + 1),
                ordinal,
                &mut input,
            )
            .unwrap();
        }
    });
    assert_eq!(count, u64::from(INPUTS));
    assert_eq!(ranges_v6(&store, root).len(), INPUTS as usize);
    assert_eq!(work.leaf_locator_hits, 0);
    assert_eq!(work.leaf_locator_misses, 0);
    assert_eq!(work.leaf_locator_fallbacks, 0);
    assert!(
        work.tree_lookups > 0,
        "IPv6 skipped canonical descent: {work:?}"
    );
}

#[test]
fn private_assignment_locator_is_optional_and_clears_before_general_rewrites() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = AssignmentInput::new(0);
    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..1_000_u32 {
            let key = (ordinal * 317 % 1_000) * 4;
            assign_private_input(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key),
                Ipv4Key(key + 1),
                ordinal,
                &mut input,
            )
            .unwrap();
        }
    });
    assert_eq!(work.leaf_locator_hits, 0);
    assert_eq!(work.leaf_locator_misses, 0);
    assert_eq!(work.leaf_locator_fallbacks, 0);
    assert_eq!(ranges_v4(&store, root).len(), 1_000);

    let mut input = AssignmentInput::new(256 * 1024);
    assert!(assign_private_input(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(0),
        Ipv4Key(4_000),
        9_999,
        &mut input,
    )
    .unwrap());
    assert_eq!(ranges_v4(&store, root), vec![(0, 4_000, 9_999)]);
    assert_eq!(count, 1);
}

#[test]
fn private_assignment_locator_matches_disabled_path_across_splits() {
    const INPUTS: u32 = 10_000;
    let mut located = MemoryStore::new();
    let mut located_root = 0;
    let mut located_count = 0;
    let mut located_input = AssignmentInput::new(256 * 1024);
    let mut canonical = MemoryStore::new();
    let mut canonical_root = 0;
    let mut canonical_count = 0;
    let mut canonical_input = AssignmentInput::new(0);

    for ordinal in 0..INPUTS {
        let key = (ordinal * 1_597 % INPUTS) * 4;
        let value = ordinal % 251 + 1;
        assign_private_input(
            &mut located,
            &mut located_root,
            &mut located_count,
            Ipv4Key(key),
            Ipv4Key(key + 1),
            value,
            &mut located_input,
        )
        .unwrap();
        assign_private_input(
            &mut canonical,
            &mut canonical_root,
            &mut canonical_count,
            Ipv4Key(key),
            Ipv4Key(key + 1),
            value,
            &mut canonical_input,
        )
        .unwrap();
    }
    for (from, to, value) in [(100, 400, 9001), (150, 350, 9002), (0, 40_000, 9003)] {
        assign_private_input(
            &mut located,
            &mut located_root,
            &mut located_count,
            Ipv4Key(from),
            Ipv4Key(to),
            value,
            &mut located_input,
        )
        .unwrap();
        assign_private_input(
            &mut canonical,
            &mut canonical_root,
            &mut canonical_count,
            Ipv4Key(from),
            Ipv4Key(to),
            value,
            &mut canonical_input,
        )
        .unwrap();
    }

    assert_eq!(located_count, canonical_count);
    assert_eq!(
        ranges_v4(&located, located_root),
        ranges_v4(&canonical, canonical_root)
    );
}

#[test]
fn adaptive_private_locator_suspends_probes_during_overwrite_runs() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut input = UnionAssignmentInput::lazy(256 * 1024);
    input.enable();
    for (from, to, value) in [(0, 1, 1), (4, 5, 2)] {
        let range = Range {
            from: Ipv4Key(from),
            to: Ipv4Key(to),
            value,
        };
        match insert_private_input_gap(&mut store, &mut root, &mut count, range, &mut input)
            .unwrap()
        {
            PrivateInputInsert::Inserted => {}
            PrivateInputInsert::General(rejected) => {
                assign::assign_with_hint(&mut store, &mut root, &mut count, range, rejected)
                    .unwrap();
            }
        }
    }

    let (_, work) = crate::work::measure(|| {
        for ordinal in 0..10 {
            let from = ordinal.min(2);
            let to = 5 - ordinal.min(2);
            let range = Range {
                from: Ipv4Key(from),
                to: Ipv4Key(to),
                value: ordinal + 3,
            };
            match insert_private_input_gap(&mut store, &mut root, &mut count, range, &mut input)
                .unwrap()
            {
                PrivateInputInsert::Inserted => {}
                PrivateInputInsert::General(rejected) => {
                    assign::assign_with_hint(&mut store, &mut root, &mut count, range, rejected)
                        .unwrap();
                }
            }
        }
    });
    assert_eq!(work.leaf_locator_fallbacks, 1);
    assert!(input.disabled());
}

#[test]
fn private_constant_union_splices_a_large_run_without_per_record_searches() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut state = UnionState::default();
    for ordinal in 0..2_000_u32 {
        let key = ordinal * 4;
        union_private(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(key),
            Ipv4Key(key + 1),
            42,
            &mut state,
        )
        .unwrap();
    }

    let (changed, work) = crate::work::measure(|| {
        union_private(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(0),
            Ipv4Key(8_000),
            42,
            &mut state,
        )
    });
    assert!(changed.unwrap());
    assert_eq!(count, 1);
    assert_eq!(ranges_v4(&store, root), vec![(0, 8_000, 42)]);
    assert_eq!(work.ranges_coalesced, 2_000);
    assert_eq!(work.tree_lookups, 8, "one lookup per affected leaf");
    assert!(work.cell_probes < 2_200, "records were rescanned");
}

#[test]
fn big_endian_portable_range_record_matches_literal_bytes() {
    let range = Range {
        from: Ipv4Key(0x0102_0304),
        to: Ipv4Key(0x0506_0708),
        value: 0x090a_0b0c,
    };
    let encoded = EncodedRange::new(range).unwrap();
    assert_eq!(
        encoded.as_slice(),
        &[4, 3, 2, 1, 8, 7, 6, 5, 0x0c, 0x0b, 0x0a, 9]
    );

    let decoded = decode_cell::<Ipv4Key>(encoded.as_slice()).unwrap();
    assert_eq!(decoded.from, range.from);
    assert_eq!(decoded.to, range.to);
    assert_eq!(decoded.value, range.value);
}

#[test]
fn overlapping_ranges_apply_in_arrival_order() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;

    assert!(assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(0),
        Ipv4Key(100),
        1,
    )
    .unwrap());
    assert!(assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(20),
        Ipv4Key(30),
        2,
    )
    .unwrap());
    assert_eq!(
        ranges_v4(&store, root),
        vec![(0, 19, 1), (20, 30, 2), (31, 100, 1)]
    );

    assert!(assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(25),
        Ipv4Key(120),
        3,
    )
    .unwrap());
    assert!(assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(121),
        Ipv4Key(130),
        3,
    )
    .unwrap());
    assert_eq!(
        ranges_v4(&store, root),
        vec![(0, 19, 1), (20, 24, 2), (25, 130, 3)]
    );
    assert_eq!(count, 3);

    assert!(!assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(40),
        Ipv4Key(50),
        3,
    )
    .unwrap());
    assert_eq!(count, 3);
}

#[test]
fn clear_splits_and_coalesces_without_touching_absent_space() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(0),
        Ipv4Key(100),
        7,
    )
    .unwrap();

    let (cleared, work) =
        crate::work::measure(|| clear(&mut store, &mut root, &mut count, Ipv4Key(40), Ipv4Key(60)));
    assert!(cleared.unwrap());
    assert_eq!(work.ranges_split, 1);
    assert_eq!(work.ranges_coalesced, 0);
    assert_eq!(work.ranges_emitted, 2);
    assert_eq!(ranges_v4(&store, root), vec![(0, 39, 7), (61, 100, 7)]);
    assert_eq!(count, 2);

    assert!(!clear(&mut store, &mut root, &mut count, Ipv4Key(40), Ipv4Key(60),).unwrap());
    assert_eq!(ranges_v4(&store, root), vec![(0, 39, 7), (61, 100, 7)]);
    assert_eq!(count, 2);

    let (assigned, work) = crate::work::measure(|| {
        assign(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(40),
            Ipv4Key(60),
            7,
        )
    });
    assert!(assigned.unwrap());
    assert_eq!(work.ranges_split, 0);
    assert_eq!(work.ranges_coalesced, 2);
    assert_eq!(work.ranges_emitted, 1);
    assert_eq!(ranges_v4(&store, root), vec![(0, 100, 7)]);
    assert_eq!(count, 1);
}

#[test]
fn endpoint_arithmetic_handles_both_full_address_spaces() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key::MIN,
        Ipv4Key::MAX,
        11,
    )
    .unwrap();
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(1),
        Ipv4Key(u32::MAX - 1),
        12,
    )
    .unwrap();
    assert_eq!(
        ranges_v4(&store, root),
        vec![(0, 0, 11), (1, u32::MAX - 1, 12), (u32::MAX, u32::MAX, 11),]
    );

    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv6Key::MIN,
        Ipv6Key::MAX,
        21,
    )
    .unwrap();
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv6Key::from_u128(1),
        Ipv6Key::from_u128(u128::MAX - 1),
        22,
    )
    .unwrap();
    assert_eq!(
        ranges_v6(&store, root),
        vec![
            (0, 0, 21),
            (1, u128::MAX - 1, 22),
            (u128::MAX, u128::MAX, 21),
        ]
    );
}

#[test]
fn transforms_match_scalar_state_after_each_non_idempotent_operation() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut expected = [None; 256];
    let mut random = 0x9e37_79b9u32;

    for step in 0..200 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let first = (random & 255) as usize;
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let second = (random & 255) as usize;
        let from = first.min(second);
        let to = first.max(second);
        let mode = step % 4;
        transform(
            &mut store,
            &mut root,
            &mut count,
            Ipv4Key(from as u32),
            Ipv4Key(to as u32),
            |_, old| Ok(mapped(old, mode)),
        )
        .unwrap();
        for value in &mut expected[from..=to] {
            *value = mapped(*value, mode);
        }
        for (address, wanted) in expected.iter().enumerate() {
            let actual = read_predecessor::<Ipv4Key, _>(&store, root, Ipv4Key(address as u32))
                .unwrap()
                .filter(|range| range.to.0 >= address as u32)
                .map(|range| range.value);
            assert_eq!(actual, *wanted, "step {step}, address {address}");
        }
    }
}

fn mapped(value: Option<u32>, mode: usize) -> Option<u32> {
    match mode {
        0 => value.map(|value| value ^ 3).filter(|value| *value != 0),
        1 => Some(value.unwrap_or(0) | 4),
        2 => value.filter(|value| *value != 7),
        _ => value.map_or(Some(9), |_| None),
    }
}

#[test]
fn randomized_sequence_matches_a_scalar_reference_map() {
    const SPACE: usize = 256;
    let mut expected = [None; SPACE];
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let mut random = 0x6d2b_79f5_u32;

    for operation in 0..1_000 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let a = (random as usize) % SPACE;
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let b = (random as usize) % SPACE;
        let from = a.min(b);
        let to = a.max(b);
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);

        if operation % 4 == 0 {
            clear(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(from as u32),
                Ipv4Key(to as u32),
            )
            .unwrap();
            expected[from..=to].fill(None);
        } else {
            let value = random % 7;
            assign(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(from as u32),
                Ipv4Key(to as u32),
                value,
            )
            .unwrap();
            expected[from..=to].fill(Some(value));
        }

        let actual = ranges_v4(&store, root);
        assert_eq!(count as usize, actual.len());
        for (address, wanted) in expected.iter().enumerate() {
            let found = actual
                .iter()
                .find(|range| range.0 <= address as u32 && address as u32 <= range.1)
                .map(|range| range.2);
            assert_eq!(found, *wanted, "operation {operation}, address {address}");
        }
        for pair in actual.windows(2) {
            assert!(pair[0].1 < pair[1].0);
            assert!(pair[0].1.checked_add(1) != Some(pair[1].0) || pair[0].2 != pair[1].2);
        }
    }
}

#[test]
fn many_disjoint_ranges_split_leaves_and_cow_only_once_per_path() {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut count = 0;
    let (_, work) = crate::work::measure(|| {
        for key in (0..2_000_u32).rev() {
            assign(
                &mut store,
                &mut root,
                &mut count,
                Ipv4Key(key * 2),
                Ipv4Key(key * 2),
                key,
            )
            .unwrap();
        }
    });
    assert!(work.pages_split > 0);
    assert_eq!(count, 2_000);
    let committed = store.pages.clone();
    store.target_txn = 2;

    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(8_000),
        Ipv4Key(8_000),
        9,
    )
    .unwrap();
    assert!(!store.retired.is_empty());
    assert_eq!(&store.pages[..committed.len()], committed.as_slice());

    let retired_after_first_write = store.retired.len();
    assign(
        &mut store,
        &mut root,
        &mut count,
        Ipv4Key(8_002),
        Ipv4Key(8_002),
        10,
    )
    .unwrap();
    assert_eq!(store.retired.len(), retired_after_first_write);
    assert_eq!(count, 2_002);
}

#[test]
fn nested_assignment_page_work_is_not_quadratic() {
    let (small, _) = nested_assignment_work(512);
    let (large, work) = nested_assignment_work(1_024);
    assert!(
        large <= small * 3,
        "doubling input grew deterministic page work from {small} to {large}"
    );
    assert_eq!(work.tree_lookups, 1_023);
}

fn nested_assignment_work(count: u32) -> (u64, crate::work::Snapshot) {
    let mut store = MemoryStore::new();
    let mut root = 0;
    let mut records = 0;
    let end = count * 4 + 1;
    let (_, work) = crate::work::measure(|| {
        for index in 0..count {
            assign_private(
                &mut store,
                &mut root,
                &mut records,
                Ipv4Key(index),
                Ipv4Key(end - index),
                index % 2 + 1,
            )
            .unwrap();
        }
    });
    (store.reads.get() + store.writes, work)
}

#[test]
fn normalize_ranges_in_place() {
    use crate::{normalize_ranges_v4, normalize_ranges_v6, AddressRange, Ipv4Key, Ipv6Key};
    let range = |a, b| AddressRange {
        from: Ipv4Key(a),
        to: Ipv4Key(b),
    };
    let mut v = vec![
        range(9, u32::MAX),
        range(1, 4),
        range(3, 8),
        range(1, 4),
        range(4, 4),
    ];
    let allocation = (v.as_ptr(), v.capacity());
    normalize_ranges_v4(&mut v).unwrap();
    assert_eq!(v, [range(1, u32::MAX)]);
    assert_eq!(allocation, (v.as_ptr(), v.capacity()));
    v.extend([range(0, 0), range(2, 1)]);
    let copy = v.clone();
    assert!(normalize_ranges_v4(&mut v).is_err());
    assert_eq!(v, copy);
    v.clear();
    normalize_ranges_v4(&mut v).unwrap();
    let a = Ipv6Key {
        hi: 0,
        lo: u64::MAX,
    };
    let b = Ipv6Key { hi: 1, lo: 0 };
    let max = Ipv6Key {
        hi: u64::MAX,
        lo: u64::MAX,
    };
    let mut v = vec![
        AddressRange { from: b, to: max },
        AddressRange { from: a, to: a },
    ];
    normalize_ranges_v6(&mut v).unwrap();
    assert_eq!(v, [AddressRange { from: a, to: max }]);
}

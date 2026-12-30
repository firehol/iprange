use std::fs;
use std::path::PathBuf;

use crate::test_alloc::count_thread_allocations;
use crate::{
    create_live, AddressFamily, AddressRange, CancellationToken, CommitDurability, FeedName,
    FinishedWorkflow, Ipv4Key, LiveWriter, TransactionBudget, ValueKind, ValueTag,
};

struct TestPair {
    main: PathBuf,
}

impl TestPair {
    fn new() -> Self {
        Self {
            main: crate::test_support_tests::unique_path("iprange-v4-feed-allocation"),
        }
    }

    fn sidecar(&self) -> PathBuf {
        let mut name = self.main.file_name().unwrap().to_os_string();
        name.push(".readers");
        self.main.with_file_name(name)
    }
}

impl Drop for TestPair {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.main);
        let _ = fs::remove_file(self.sidecar());
    }
}

fn budget() -> TransactionBudget {
    TransactionBudget {
        max_heap_bytes: 1,
        max_private_pages: 20_000,
        max_file_growth_pages: 20_000,
        max_open_files: 2,
    }
}

#[test]
fn slice_ingestion_and_feed_comparison_allocate_nothing_per_record() {
    let files = TestPair::new();
    create_live(
        &files.main,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &crate::CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut writer =
        LiveWriter::open(&files.main, budget(), &crate::CancellationToken::new()).unwrap();
    let cancellation = CancellationToken::new();
    let ranges: Vec<_> = (0..1_000)
        .map(|index| AddressRange {
            from: Ipv4Key(index * 2),
            to: Ipv4Key(index * 2),
        })
        .collect();
    let (workflow, work) = crate::work::measure(|| {
        writer.begin_create_feed(FeedName::new("feed").unwrap(), &cancellation)
    });
    let mut workflow = workflow.unwrap();
    assert_eq!(work.catalog_lookups, 1);
    assert_eq!(work.catalog_interns, 1);
    assert_eq!(work.membership_interns, 1);

    let ((result, work), allocations) =
        count_thread_allocations(|| crate::work::measure(|| workflow.add_ranges_v4_slice(&ranges)));
    result.unwrap();
    assert_eq!(allocations, 0);
    assert_eq!(work.source_passes, 1);
    assert_eq!(work.ranges_consumed, ranges.len() as u64);
    assert_eq!(work.ranges_emitted, ranges.len() as u64 - 1);
    assert_eq!(work.membership_lookups, 0);
    assert_eq!(work.membership_interns, 0);
    assert_eq!(work.output_passes, 0);

    let ((finished, work), allocations) =
        count_thread_allocations(|| crate::work::measure(|| workflow.finish_input()));
    let finished = finished.unwrap();
    assert_eq!(allocations, 0);
    assert_eq!(work.tree_lookups, 1);
    assert_eq!(
        work.source_passes, 0,
        "buffered finish should not scan a tree"
    );
    assert_eq!(work.output_passes, 0);
    assert_eq!(
        work.ranges_consumed, 0,
        "ordered empty-map creation decoded the completed ranges again"
    );
    assert_eq!(work.ranges_emitted, 1);
    assert_eq!(work.membership_lookups, 1);
    assert_eq!(work.membership_interns, 0);
    assert_eq!(work.membership_refcount_batches, 1);
    assert_eq!(work.membership_delta_spills, 0);
    assert!(matches!(&finished, FinishedWorkflow::Changed(_)));
    finished.abort().unwrap();
    writer.close().unwrap();
}

#[test]
fn second_feed_aggregates_alternating_membership_deltas() {
    let files = TestPair::new();
    create_live(
        &files.main,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let ranges: Vec<_> = (0..1_000)
        .map(|index| AddressRange {
            from: Ipv4Key(index * 2),
            to: Ipv4Key(index * 2),
        })
        .collect();
    let cancellation = CancellationToken::new();
    let mut writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();

    let mut first = writer
        .begin_create_feed(FeedName::new("first").unwrap(), &cancellation)
        .unwrap();
    first.add_ranges_v4_slice(&ranges).unwrap();
    match first.finish_input().unwrap() {
        FinishedWorkflow::Changed(prepared) => {
            assert_eq!(
                prepared.commit().unwrap().durability,
                CommitDurability::Committed
            );
        }
        FinishedWorkflow::NoChange(_) => panic!("feed creation cannot be a no-op"),
    }
    writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();

    let mut second = writer
        .begin_create_feed(FeedName::new("second").unwrap(), &cancellation)
        .unwrap();
    second.add_ranges_v4_slice(&ranges).unwrap();
    let (finished, work) = crate::work::measure(|| second.finish_input());
    assert_eq!(work.output_passes, 1);
    assert_eq!(
        work.membership_refcount_batches, 3,
        "a uniform merge submitted range-proportional refcount changes: {work:?}"
    );
    assert_eq!(
        work.membership_delta_spills, 3,
        "a two-ID merge performed range-proportional delta-tree work: {work:?}"
    );
    finished.unwrap().abort().unwrap();
    writer.close().unwrap();
}

#[test]
fn exact_feed_workflows_lookup_each_name_once() {
    let files = TestPair::new();
    create_live(
        &files.main,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let cancellation = CancellationToken::new();
    let name = FeedName::new("feed").unwrap();
    let renamed = FeedName::new("renamed").unwrap();
    let mut writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();

    let create = writer.begin_create_feed(name, &cancellation).unwrap();
    match create.finish_input().unwrap() {
        FinishedWorkflow::Changed(prepared) => {
            let committed = prepared.commit().unwrap();
            assert_eq!(committed.durability, CommitDurability::Committed);
        }
        FinishedWorkflow::NoChange(_) => panic!("feed creation cannot be a no-op"),
    }
    writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();

    let (replace, work) = crate::work::measure(|| writer.begin_replace_feed(name, &cancellation));
    assert_eq!(work.catalog_lookups, 1);
    drop(replace.unwrap());
    writer.abort().unwrap();

    let (rename, work) = crate::work::measure(|| writer.rename_feed(name, renamed, &cancellation));
    assert_eq!(work.catalog_lookups, 2);
    rename.unwrap().abort().unwrap();

    let (delete, work) = crate::work::measure(|| writer.delete_feed(name, &cancellation));
    assert_eq!(work.catalog_lookups, 1);
    delete.unwrap().abort().unwrap();

    writer.close().unwrap();
}

#[test]
fn unchanged_fragmented_feed_skips_combinations_and_reference_spills() {
    let files = TestPair::new();
    let cancellation = CancellationToken::new();
    create_live(
        &files.main,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &cancellation,
        true,
    )
    .unwrap();
    let mut writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();
    let range = |a, b| AddressRange {
        from: Ipv4Key(a),
        to: Ipv4Key(b),
    };
    // Eight independent bits generate more distinct values than the cache has
    // slots per coverage state. Repetition must preserve every colliding ID.
    for bit in 0..8 {
        let name = FeedName::new(&format!("bit{bit}")).unwrap();
        let mut tx = writer.begin_create_feed(name, &cancellation).unwrap();
        let ranges = (1..512)
            .filter(|i| i & (1 << bit) != 0)
            .map(|i| range(i, i))
            .collect::<Vec<_>>();
        tx.add_ranges_v4_slice(&ranges).unwrap();
        let FinishedWorkflow::Changed(prepared) = tx.finish_input().unwrap() else {
            panic!()
        };
        assert_eq!(
            prepared.commit().unwrap().durability,
            CommitDurability::Committed
        );
        writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();
    }
    let name = FeedName::new("bit0").unwrap();
    let ranges = (1..512).step_by(2).map(|i| range(i, i)).collect::<Vec<_>>();
    let mut tx = writer.begin_replace_feed(name, &cancellation).unwrap();
    tx.add_ranges_v4_slice(&ranges).unwrap();
    let (result, work) = crate::work::measure(|| tx.finish_input());
    assert!(matches!(result.unwrap(), FinishedWorkflow::NoChange(_)));
    assert_eq!(work.membership_combinations, 0);
    assert_eq!(work.membership_delta_spills, 0);
    writer.close().unwrap();
}

#[test]
fn feed_prefix_and_split_preserve_canonical_run_references() {
    let files = TestPair::new();
    let cancellation = CancellationToken::new();
    create_live(
        &files.main,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &cancellation,
        true,
    )
    .unwrap();
    let name = FeedName::new("one").unwrap();
    let range = |a, b| AddressRange {
        from: Ipv4Key(a),
        to: Ipv4Key(b),
    };
    let mut writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();
    let mut first = writer.begin_create_feed(name, &cancellation).unwrap();
    first.add_ranges_v4_slice(&[range(5, 15)]).unwrap();
    let FinishedWorkflow::Changed(prepared) = first.finish_input().unwrap() else {
        panic!()
    };
    prepared.commit().unwrap();
    writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();
    for ranges in [
        vec![range(0, 15)],
        vec![range(0, 3), range(8, 15)],
        vec![range(0, 15)],
        vec![],
    ] {
        let mut tx = writer.begin_replace_feed(name, &cancellation).unwrap();
        tx.add_ranges_v4_slice(&ranges).unwrap();
        let FinishedWorkflow::Changed(prepared) = tx.finish_input().unwrap() else {
            panic!()
        };
        assert_eq!(
            prepared.commit().unwrap().durability,
            CommitDurability::Committed
        );
        writer = LiveWriter::open(&files.main, budget(), &cancellation).unwrap();
        let mut reader = crate::LiveReader::open(&files.main, &cancellation).unwrap();
        {
            use crate::RangeSource;
            let mut source = reader.named_feed_source_v4("one").unwrap();
            let mut actual = vec![];
            while let Some(batch) = source.next_batch().unwrap() {
                actual.extend_from_slice(batch)
            }
            assert_eq!(actual, ranges);
        }
        reader.close().unwrap();
        validate_live_pair(&files);
    }
    writer.close().unwrap();
}

fn validate_live_pair(files: &TestPair) {
    let cancellation = CancellationToken::new();
    use crate::validation::{validate, ValidationBudget, ValidationFinding, ValidationMode};
    let result = validate(
        &files.main,
        ValidationMode::LiveCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 4),
        &cancellation,
        &mut |finding: &ValidationFinding| panic!("{finding:?}"),
    )
    .unwrap();
    assert!(result.valid);
}

#[test]
fn populated_ipv6_feed_splits_and_rejoins_across_the_full_space() {
    use crate::{Ipv6Key, RangeSource};
    let files = TestPair::new();
    let cancel = CancellationToken::new();
    create_live(
        &files.main,
        AddressFamily::Ipv6,
        ValueKind::Membership,
        crate::contract::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        1,
        &cancel,
        true,
    )
    .unwrap();
    let name = FeedName::new("v6").unwrap();
    let mut writer = LiveWriter::open(&files.main, budget(), &cancel).unwrap();
    let full = [AddressRange {
        from: Ipv6Key::MIN,
        to: Ipv6Key::MAX,
    }];
    let ends = [Ipv6Key::MIN, Ipv6Key::MAX].map(|ip| AddressRange { from: ip, to: ip });
    let mut create = writer.begin_create_feed(name, &cancel).unwrap();
    create.add_ranges_v6_slice(&full).unwrap();
    let FinishedWorkflow::Changed(prepared) = create.finish_input().unwrap() else {
        panic!()
    };
    prepared.commit().unwrap();
    writer = LiveWriter::open(&files.main, budget(), &cancel).unwrap();
    for ranges in [ends.as_slice(), full.as_slice()] {
        let mut tx = writer.begin_replace_feed(name, &cancel).unwrap();
        tx.add_ranges_v6_slice(ranges).unwrap();
        let FinishedWorkflow::Changed(prepared) = tx.finish_input().unwrap() else {
            panic!()
        };
        assert_eq!(
            prepared.commit().unwrap().durability,
            CommitDurability::Committed
        );
        writer = LiveWriter::open(&files.main, budget(), &cancel).unwrap();
        validate_live_pair(&files);
        let mut reader = crate::LiveReader::open(&files.main, &cancel).unwrap();
        {
            let mut source = reader.named_feed_source_v6("v6").unwrap();
            let mut actual = vec![];
            while let Some(batch) = source.next_batch().unwrap() {
                actual.extend_from_slice(batch)
            }
            assert_eq!(actual, ranges);
        }
        reader.close().unwrap();
    }
    writer.close().unwrap();
}

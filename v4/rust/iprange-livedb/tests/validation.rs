#![cfg(any(target_os = "linux", target_vendor = "apple", target_os = "windows"))]

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use iprange_livedb::{
    create_live,
    validation::{
        validate, ValidationBudget, ValidationMode, ValidationReason, ValidationSinkControl,
    },
    AddressFamily, CancellationToken, CreationState, FeedName, Ipv4Key, LiveReader, LiveWriter,
    MembershipOperation, TransactionBudget, ValueKind, ValueTag,
};

struct Paths {
    live: PathBuf,
    snapshot: PathBuf,
}

impl Paths {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("iprange-v4-validation-{label}-{unique}"));
        Self {
            live: base.with_extension("live"),
            snapshot: base.with_extension("v4"),
        }
    }
}

impl Drop for Paths {
    fn drop(&mut self) {
        remove_pair(&self.live);
        remove_pair(&self.snapshot);
    }
}

#[test]
fn empty_immutable_database_validates_explicitly() {
    let paths = Paths::new("empty");
    let created = create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        2,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    assert_eq!(created.state, CreationState::Created);
    fs::copy(&paths.live, &paths.snapshot).unwrap();

    let mut findings = Vec::new();
    let result = validate(
        &paths.snapshot,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024, 1),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();

    assert!(result.valid);
    assert!(findings.is_empty());
    assert_eq!(result.progress.checked_unique_pages, 0);
    assert_eq!(result.generation.unwrap().page_count, 2);
}

#[test]
fn populated_direct_database_validates_explicitly() {
    let paths = Paths::new("direct");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        2,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut writer =
        LiveWriter::open(&paths.live, transaction_budget(), &CancellationToken::new()).unwrap();
    let cancellation = iprange_livedb::CancellationToken::new();
    let mut transaction = writer.begin_direct_transaction(&cancellation).unwrap();
    transaction.assign_v4(Ipv4Key(10), Ipv4Key(30), 7).unwrap();
    transaction
        .set_metadata_json(br#"{"source":"test"}"#)
        .unwrap();
    transaction.commit().unwrap();
    writer.close().unwrap();
    fs::copy(&paths.live, &paths.snapshot).unwrap();

    let result = validate_clean(&paths.snapshot);
    assert!(result.valid);
    assert!(result.progress.checked_unique_pages > 0);
}

#[test]
fn populated_membership_database_validates_all_indexes() {
    let paths = Paths::new("membership");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        iprange_livedb::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        2,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut writer =
        LiveWriter::open(&paths.live, transaction_budget(), &CancellationToken::new()).unwrap();
    let mut transaction = writer
        .begin_membership_transaction(&iprange_livedb::CancellationToken::new())
        .unwrap();
    let alpha = transaction
        .ensure_feed(FeedName::new("alpha").unwrap())
        .unwrap();
    let beta = transaction
        .ensure_feed(FeedName::new("beta").unwrap())
        .unwrap();
    let empty = transaction.empty_membership().unwrap();
    let alpha_only = transaction.add_feed(empty, alpha).unwrap();
    let both = transaction.add_feed(alpha_only, beta).unwrap();
    transaction
        .apply_v4(
            Ipv4Key(10),
            Ipv4Key(19),
            alpha_only,
            MembershipOperation::Union,
        )
        .unwrap();
    transaction
        .apply_v4(Ipv4Key(15), Ipv4Key(24), both, MembershipOperation::Union)
        .unwrap();
    transaction
        .set_metadata_json(b"membership metadata")
        .unwrap();
    transaction.commit().unwrap();
    writer.close().unwrap();
    fs::copy(&paths.live, &paths.snapshot).unwrap();

    let result = validate_clean(&paths.snapshot);
    assert!(result.valid, "{:?}", result.progress);
    assert!(result.progress.checked_unique_pages >= 7);
}

#[test]
fn page_crc_damage_is_a_factual_invalid_report() {
    let paths = Paths::new("crc");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        2,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut writer =
        LiveWriter::open(&paths.live, transaction_budget(), &CancellationToken::new()).unwrap();
    let token = CancellationToken::new();
    let mut transaction = writer.begin_direct_transaction(&token).unwrap();
    transaction.assign_v4(Ipv4Key(10), Ipv4Key(20), 3).unwrap();
    transaction.commit().unwrap();
    writer.close().unwrap();
    fs::copy(&paths.live, &paths.snapshot).unwrap();

    let root = selected_range_root(&paths.snapshot);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths.snapshot)
        .unwrap();
    file.seek(SeekFrom::Start(u64::from(root) * 4096 + 100))
        .unwrap();
    file.write_all(&[0x5a]).unwrap();
    file.sync_all().unwrap();

    let mut findings = Vec::new();
    let result = validate(
        &paths.snapshot,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 1),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(!result.valid);
    assert_eq!(
        result
            .progress
            .findings_for(ValidationReason::PageCrcMismatch),
        1
    );
    assert_eq!(findings[0].reason, ValidationReason::PageCrcMismatch);
}

#[test]
fn live_current_validation_pins_and_releases_its_reader_slot() {
    let paths = Paths::new("live");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        1,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut writer =
        LiveWriter::open(&paths.live, transaction_budget(), &CancellationToken::new()).unwrap();
    let token = CancellationToken::new();
    let mut transaction = writer.begin_direct_transaction(&token).unwrap();
    transaction
        .assign_v4(Ipv4Key(100), Ipv4Key(200), 9)
        .unwrap();
    transaction.commit().unwrap();

    let mut findings = Vec::new();
    let result = validate(
        &paths.live,
        ValidationMode::LiveCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 2),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(result.valid);
    assert!(findings.is_empty());

    let mut reader = LiveReader::open(&paths.live, &CancellationToken::new()).unwrap();
    assert_eq!(reader.lookup_direct_v4(Ipv4Key(150)).unwrap(), Some(9));
    reader.close().unwrap();
    writer.close().unwrap();
}

#[test]
fn live_validation_checks_cancellation_across_reader_capacity() {
    let paths = Paths::new("live-capacity-cancellation");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        64,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polls);
    let cancellation = CancellationToken::from_poll(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        false
    }));

    let result = validate(
        &paths.live,
        ValidationMode::LiveCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 2),
        &cancellation,
        &mut |_: &iprange_livedb::validation::ValidationFinding| {
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();

    assert!(result.valid);
    assert!(polls.load(Ordering::SeqCst) >= 64);
}

#[test]
fn unselectable_bootstrap_is_a_completed_invalid_report() {
    let paths = Paths::new("bootstrap");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&paths.snapshot)
        .unwrap();
    file.set_len(8192).unwrap();
    file.sync_all().unwrap();

    let mut findings = Vec::new();
    let result = validate(
        &paths.snapshot,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024, 1),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(!result.valid);
    assert!(result.generation.is_none());
    assert!(result.progress.has_unbounded_unknown);
    assert_eq!(
        result
            .progress
            .findings_for(ValidationReason::MetaUnavailable),
        2
    );
    assert_eq!(findings.len(), 2);
}

#[test]
fn stopped_sink_returns_truthful_partial_progress() {
    let paths = Paths::new("stopped");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&paths.snapshot)
        .unwrap();
    file.set_len(8192).unwrap();

    let failure = validate(
        &paths.snapshot,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024, 1),
        &CancellationToken::new(),
        &mut |_: &iprange_livedb::validation::ValidationFinding| Ok(ValidationSinkControl::Stop),
    )
    .unwrap_err();
    assert!(matches!(
        failure.cause,
        iprange_livedb::Error::StoppedBySink
    ));
    assert_eq!(failure.progress.finding_count, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_sink_result_wins_over_a_later_sidecar_sigbus() {
    for sink_error in [false, true] {
        let paths = Paths::new("terminal-sidecar-fault");
        create_live(
            &paths.live,
            AddressFamily::Ipv4,
            ValueKind::Direct,
            iprange_livedb::StructureKind::None,
            ValueTag::FIRST_SEEN,
            1,
            &CancellationToken::new(),
            true,
        )
        .unwrap();
        let mut writer =
            LiveWriter::open(&paths.live, transaction_budget(), &CancellationToken::new()).unwrap();
        let mut transaction = writer
            .begin_direct_transaction(&CancellationToken::new())
            .unwrap();
        transaction.assign_v4(Ipv4Key(10), Ipv4Key(20), 7).unwrap();
        transaction.commit().unwrap();
        writer.close().unwrap();

        let root = selected_range_root(&paths.live);
        let mut main = OpenOptions::new().write(true).open(&paths.live).unwrap();
        let original = fs::read(&paths.live).unwrap()[root as usize * 4096 + 100];
        main.seek(SeekFrom::Start(u64::from(root) * 4096 + 100))
            .unwrap();
        main.write_all(&[0x5a]).unwrap();
        main.sync_all().unwrap();

        let mut sidecar_name = paths.live.as_os_str().to_os_string();
        sidecar_name.push(".readers");
        let sidecar = PathBuf::from(sidecar_name);
        let sidecar_len = fs::metadata(&sidecar).unwrap().len();
        let failure = validate(
            &paths.live,
            ValidationMode::LiveCurrent,
            &ValidationBudget::heap_only(1024 * 1024, 2),
            &CancellationToken::new(),
            &mut |finding: &iprange_livedb::validation::ValidationFinding| {
                assert_eq!(finding.reason, ValidationReason::PageCrcMismatch);
                OpenOptions::new()
                    .write(true)
                    .open(&sidecar)
                    .unwrap()
                    .set_len(4096)
                    .unwrap();
                if sink_error {
                    Err(iprange_livedb::Error::InvalidArgument(
                        "injected sink failure",
                    ))
                } else {
                    Ok(ValidationSinkControl::Stop)
                }
            },
        )
        .unwrap_err();
        if sink_error {
            assert!(matches!(
                failure.cause,
                iprange_livedb::Error::SinkFailed(cause)
                    if matches!(*cause, iprange_livedb::Error::InvalidArgument("injected sink failure"))
            ));
        } else {
            assert!(matches!(
                failure.cause,
                iprange_livedb::Error::StoppedBySink
            ));
        }
        assert_eq!(failure.progress.finding_count, 1);
        assert_eq!(
            failure
                .progress
                .findings_for(ValidationReason::PageCrcMismatch),
            1
        );

        OpenOptions::new()
            .write(true)
            .open(&sidecar)
            .unwrap()
            .set_len(sidecar_len)
            .unwrap();
        // Clearing the trailer forces cold verification before a new claim.
        assert!(LiveReader::open(&paths.live, &CancellationToken::new()).is_err());
        main.seek(SeekFrom::Start(u64::from(root) * 4096 + 100))
            .unwrap();
        main.write_all(&[original]).unwrap();
        main.sync_all().unwrap();
        let mut reader = LiveReader::open(&paths.live, &CancellationToken::new()).unwrap();
        reader.close().unwrap();
    }
}

#[test]
fn bound_live_database_can_report_an_unselectable_bootstrap() {
    let paths = Paths::new("live-bootstrap");
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        iprange_livedb::StructureKind::None,
        ValueTag::FIRST_SEEN,
        1,
        &CancellationToken::new(),
        true,
    )
    .unwrap();
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths.live)
        .unwrap();
    file.seek(SeekFrom::Start(4096 + 200)).unwrap();
    file.write_all(&[1]).unwrap();
    file.sync_all().unwrap();

    let mut findings = Vec::new();
    let result = validate(
        &paths.live,
        ValidationMode::LiveCurrent,
        &ValidationBudget::heap_only(1024, 2),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(!result.valid);
    assert!(result.generation.is_none());
    assert!(result.progress.has_unbounded_unknown);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].reason, ValidationReason::MetaInvalid);
}

fn validate_clean(path: &Path) -> iprange_livedb::validation::ValidationResult {
    let mut findings = Vec::new();
    let result = validate(
        path,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 1),
        &CancellationToken::new(),
        &mut |finding: &iprange_livedb::validation::ValidationFinding| {
            findings.push(*finding);
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(findings.is_empty(), "{findings:?}");
    result
}

fn transaction_budget() -> TransactionBudget {
    TransactionBudget {
        max_heap_bytes: 2 * 1024 * 1024,
        max_private_pages: 20_000,
        max_file_growth_pages: 20_000,
        max_open_files: 2,
    }
}

fn selected_range_root(path: &Path) -> u32 {
    let mut file = OpenOptions::new().read(true).open(path).unwrap();
    let mut metas = [[0u8; 4096]; 2];
    file.read_exact(&mut metas[0]).unwrap();
    file.read_exact(&mut metas[1]).unwrap();
    let transaction = |page: &[u8; 4096]| u64::from_le_bytes(page[48..56].try_into().unwrap());
    let selected = usize::from(transaction(&metas[1]) > transaction(&metas[0]));
    u32::from_le_bytes(metas[selected][144..148].try_into().unwrap())
}

fn remove_pair(path: &Path) {
    let _ = fs::remove_file(path);
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(".readers");
    let _ = fs::remove_file(sidecar);
}

#[test]
fn live_owner_counts_survive_reopen_and_return_to_base() {
    let paths = Paths::new("owner-counts");
    let cancel = CancellationToken::new();
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        iprange_livedb::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        4,
        &cancel,
        true,
    )
    .unwrap();
    let mut original = None;
    for (i, (key, expected)) in [(10, 0u64), (20, 2), (30, 3), (30, 2), (20, 0), (10, 0)]
        .into_iter()
        .enumerate()
    {
        let mut writer = LiveWriter::open(&paths.live, transaction_budget(), &cancel).unwrap();
        let mut tx = writer.begin_membership_transaction(&cancel).unwrap();
        let feed = tx.ensure_feed(FeedName::new("alpha").unwrap()).unwrap();
        let op = if i < 3 {
            MembershipOperation::Union
        } else {
            MembershipOperation::Difference
        };
        assert!(tx
            .apply_feed_v4(Ipv4Key(key), Ipv4Key(key), feed, op)
            .unwrap());
        tx.commit().unwrap();
        writer.close().unwrap();
        let mut file = fs::File::open(&paths.live).unwrap();
        let mut field = |at| {
            file.seek(SeekFrom::Start(at)).unwrap();
            let mut b = [0; 8];
            file.read_exact(&mut b).unwrap();
            u64::from_le_bytes(b)
        };
        let slot = if field(48) > field(4096 + 48) {
            0
        } else {
            4096
        };
        let root = field(slot + 160);
        if i < 5 {
            assert_eq!(*original.get_or_insert(root), root);
        }
        assert_eq!(field(slot + 304) as u32, u32::from(expected != 0));
        assert_eq!(field(slot + 312), expected);
        let result = validate(
            &paths.live,
            ValidationMode::LiveCurrent,
            &ValidationBudget::heap_only(1024 * 1024, 2),
            &cancel,
            &mut |finding: &iprange_livedb::validation::ValidationFinding| panic!("{finding:?}"),
        )
        .unwrap();
        assert!(result.valid);
        if i == 2 {
            fs::copy(&paths.live, &paths.snapshot).unwrap();
            assert!(validate_clean(&paths.snapshot).valid);
        }
    }
}

#[test]
fn cached_membership_survives_reopen_then_falls_back_on_growth() {
    let paths = Paths::new("cached");
    let cancel = CancellationToken::new();
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        iprange_livedb::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        4,
        &cancel,
        true,
    )
    .unwrap();
    let mut cache = Some(iprange_livedb::MembershipCache::new(24).unwrap());
    for (i, name) in ["a", "b", "a", "c", "d"].into_iter().enumerate() {
        let mut writer = LiveWriter::open(&paths.live, transaction_budget(), &cancel).unwrap();
        assert_eq!(writer.uses_membership_cache(), (1..=3).contains(&i));
        if let Some(c) = cache.take() {
            writer.attach_membership_cache(c).unwrap();
        }
        let mut tx = writer.begin_membership_transaction(&cancel).unwrap();
        if i == 0 {
            tx.enable_membership_cache().unwrap();
        }
        let feed = tx.ensure_feed(FeedName::new(name).unwrap()).unwrap();
        let k = Ipv4Key(10 * i as u32);
        assert!(tx
            .apply_feed_v4(k, k, feed, MembershipOperation::Union)
            .unwrap());
        assert!(tx.commit().unwrap().cause.is_none());
        cache = writer.take_membership_cache();
        assert_eq!(cache.is_some(), i < 3);
        writer.close().unwrap();
        assert!(
            validate(
                &paths.live,
                ValidationMode::LiveCurrent,
                &ValidationBudget::heap_only(1 << 20, 2),
                &cancel,
                &mut |f: &iprange_livedb::validation::ValidationFinding| panic!("{f:?}")
            )
            .unwrap()
            .valid
        );
    }
}

#[test]
fn dynamic_cache_grows_shrinks_and_reuses_after_empty_commit() {
    let paths = Paths::new("cached-resize");
    let cancel = CancellationToken::new();
    create_live(
        &paths.live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        iprange_livedb::StructureKind::None,
        ValueTag::new(b"membership").unwrap(),
        4,
        &cancel,
        true,
    )
    .unwrap();
    let mut cache = iprange_livedb::MembershipCache::default();
    for step in 0..3 {
        let mut writer = LiveWriter::open(&paths.live, transaction_budget(), &cancel).unwrap();
        assert_eq!(writer.uses_membership_cache(), step != 0);
        writer.attach_membership_cache(cache).unwrap();
        let mut tx = writer.begin_membership_transaction(&cancel).unwrap();
        if step == 0 {
            tx.enable_membership_cache().unwrap();
        }
        for i in 0..32 {
            let feed = tx
                .ensure_feed(FeedName::new(&format!("feed{i}")).unwrap())
                .unwrap();
            let k = Ipv4Key(2 * i);
            let op = if step == 1 {
                MembershipOperation::Difference
            } else {
                MembershipOperation::Union
            };
            assert!(tx.apply_feed_v4(k, k, feed, op).unwrap());
        }
        assert!(tx.commit().unwrap().cause.is_none());
        cache = writer.take_membership_cache().unwrap();
        writer.close().unwrap();
        assert!(
            validate(
                &paths.live,
                ValidationMode::LiveCurrent,
                &ValidationBudget::heap_only(1 << 20, 2),
                &cancel,
                &mut |f: &iprange_livedb::validation::ValidationFinding| panic!("{f:?}")
            )
            .unwrap()
            .valid
        );
    }
}

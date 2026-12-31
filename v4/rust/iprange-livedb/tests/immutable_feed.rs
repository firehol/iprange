#![cfg(any(unix, windows))]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use iprange_livedb::{
    create_immutable_feed_v4, create_immutable_feed_v6, AddressRange, CancellationToken,
    Cardinality129, Error, ErrorCode, FeedName, ImmutableFeedBudget, ImmutableReader, Ipv4Key,
    Ipv6Key, PublicationPolicy, PublicationStatus, RangeDirection, RangeSource, SliceSource,
    ValueKind, ValueTag,
};

struct Files(Vec<PathBuf>);

impl Files {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn path(&mut self, label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "iprange-v4-immutable-feed-{label}-{}-{unique}",
            std::process::id()
        ));
        self.0.push(path.clone());
        path
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn budget() -> ImmutableFeedBudget {
    ImmutableFeedBudget::new(2 * 1024 * 1024, 10_000, 10_000, 3)
}

fn feed() -> FeedName {
    FeedName::new("source").unwrap()
}

#[test]
fn unordered_ipv4_input_is_normalized_in_one_published_file() {
    let mut files = Files::new();
    let path = files.path("v4");
    let ranges = [
        AddressRange {
            from: Ipv4Key(30),
            to: Ipv4Key(30),
        },
        AddressRange {
            from: Ipv4Key(10),
            to: Ipv4Key(20),
        },
        AddressRange {
            from: Ipv4Key(1),
            to: Ipv4Key(3),
        },
        AddressRange {
            from: Ipv4Key(2),
            to: Ipv4Key(12),
        },
    ];
    let metadata = br#"{"source":"test"}"#;
    let result = create_immutable_feed_v4(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        Some(metadata),
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(result.publication.publication, PublicationStatus::Published);
    assert_eq!(result.report.input_record_count, 4);
    assert_eq!(result.report.normalized_interval_count, 2);
    assert_eq!(result.report.addresses, Cardinality129::from_u64(21));

    let reader = ImmutableReader::open(&path).unwrap();
    let mut normalized = ranges.to_vec();
    iprange_livedb::normalize_ranges_v4(&mut normalized).unwrap();
    let mut disk = reader
        .feed_range_cursor_v4("source", RangeDirection::Forward)
        .unwrap();
    for interval in normalized {
        assert_eq!(disk.next_range().unwrap(), Some(interval));
    }
    assert_eq!(disk.next_range().unwrap(), None);
    let mut all = reader
        .membership_cursor_v4(RangeDirection::Backward)
        .unwrap();
    let last = all.next_range().unwrap().unwrap();
    assert_eq!((last.from, last.to), (Ipv4Key(30), Ipv4Key(30)));
    all.seek(Ipv4Key(24)).unwrap();
    let previous = all.next_range().unwrap().unwrap();
    assert_eq!((previous.from, previous.to), (Ipv4Key(1), Ipv4Key(20)));
    assert!(all.next_range().unwrap().is_none());
    assert_eq!(last.membership.word(0).unwrap(), Some(1));
    assert!(matches!(
        reader.membership_cursor_v6(RangeDirection::Forward),
        Err(Error::WrongAddressFamily(_))
    ));
    let info = reader.info();
    assert_eq!(info.value_kind, ValueKind::Membership);
    assert_eq!(info.transaction_id, 1);
    assert_ne!(info.database_id, [0; 16]);
    assert_ne!(info.commit_nonce, [0; 16]);
    assert_eq!(info.active_feed_count, 1);
    assert_eq!(reader.lookup_feed("source").unwrap().unwrap().index, 0);
    assert_eq!(reader.metadata_json().unwrap().unwrap(), metadata);
    let mut cursor = reader
        .feed_range_cursor_v4("source", RangeDirection::Forward)
        .unwrap();
    assert_eq!(
        cursor.next_range().unwrap(),
        Some(AddressRange {
            from: Ipv4Key(1),
            to: Ipv4Key(20),
        })
    );
    assert_eq!(
        cursor.next_range().unwrap(),
        Some(AddressRange {
            from: Ipv4Key(30),
            to: Ipv4Key(30),
        })
    );
    assert_eq!(cursor.next_range().unwrap(), None);
    assert!(!sidecar(&path).exists());
}

#[test]
fn empty_feed_and_full_ipv6_space_are_exact() {
    let mut files = Files::new();
    let empty_path = files.path("empty");
    let full_path = files.path("full");
    let empty: [AddressRange<Ipv4Key>; 0] = [];
    let result = create_immutable_feed_v4(
        &empty_path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&empty),
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(result.report.normalized_interval_count, 0);
    assert_eq!(result.report.addresses, Cardinality129::ZERO);
    let reader = ImmutableReader::open(&empty_path).unwrap();
    assert!(reader.lookup_feed("source").unwrap().is_some());
    assert_eq!(reader.info().range_record_count, 0);

    assert!(reader
        .membership_cursor_v4(RangeDirection::Forward)
        .unwrap()
        .next_range()
        .unwrap()
        .is_none());
    let full = [AddressRange {
        from: Ipv6Key::MIN,
        to: Ipv6Key::MAX,
    }];
    let result = create_immutable_feed_v6(
        &full_path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&full),
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(result.report.addresses, Cardinality129::FULL_IPV6_SPACE);
    let reader = ImmutableReader::open(&full_path).unwrap();
    let mut all = reader
        .membership_cursor_v6(RangeDirection::Forward)
        .unwrap();
    all.seek(Ipv6Key::MAX).unwrap();
    let item = all.next_range().unwrap().unwrap();
    assert_eq!((item.from, item.to), (Ipv6Key::MIN, Ipv6Key::MAX));
    assert!(item.membership.contains_index(0).unwrap());
    assert!(all.next_range().unwrap().is_none());
    let mut cursor = reader
        .feed_range_cursor_v6("source", RangeDirection::Forward)
        .unwrap();
    assert_eq!(cursor.next_range().unwrap(), Some(full[0]));
    assert_eq!(cursor.next_range().unwrap(), None);
}

#[test]
fn source_and_workspace_failures_publish_nothing_and_clean_the_attempt() {
    let mut files = Files::new();
    let source_failure = files.path("source-failure");
    let workspace_failure = files.path("workspace-failure");
    let mut failing = FailingSource::new();
    let failure = create_immutable_feed_v4(
        &source_failure,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut failing,
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap_err();
    assert_eq!(failure.cause.code, ErrorCode::InvalidArgument);
    assert_eq!(
        failure.cleanup_state(),
        iprange_livedb::publication::CleanupState::Clean
    );
    assert!(!source_failure.exists());

    let ranges = [AddressRange {
        from: Ipv4Key(1),
        to: Ipv4Key(1),
    }];
    let tiny = ImmutableFeedBudget::new(0, 20, 0, 3);
    let failure = create_immutable_feed_v4(
        &workspace_failure,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &tiny,
        &CancellationToken::new(),
    )
    .unwrap_err();
    assert_eq!(failure.cause.code, ErrorCode::InsufficientResourceBudget);
    assert_eq!(
        failure.cleanup_state(),
        iprange_livedb::publication::CleanupState::Clean
    );
    assert!(!workspace_failure.exists());
}

#[test]
fn existing_destination_is_rejected_before_the_source_is_drained() {
    let mut files = Files::new();
    let path = files.path("exists");
    let empty: [AddressRange<Ipv4Key>; 0] = [];
    create_immutable_feed_v4(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&empty),
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut source = CountingSource { calls: 0 };
    let failure = create_immutable_feed_v4(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut source,
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap_err();
    assert_eq!(failure.cause.code, ErrorCode::NameExists);
    assert_eq!(source.calls, 0);
    ImmutableReader::open(&path).unwrap();
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(".readers");
    path.with_file_name(name)
}

struct FailingSource {
    batch: [AddressRange<Ipv4Key>; 1],
    state: u8,
}

impl FailingSource {
    fn new() -> Self {
        Self {
            batch: [AddressRange {
                from: Ipv4Key(1),
                to: Ipv4Key(1),
            }],
            state: 0,
        }
    }
}

impl RangeSource<AddressRange<Ipv4Key>> for FailingSource {
    fn next_batch(&mut self) -> Result<Option<&[AddressRange<Ipv4Key>]>, Error> {
        self.state += 1;
        match self.state {
            1 => Ok(Some(&self.batch)),
            _ => Err(Error::InvalidArgument("injected source failure")),
        }
    }
}

struct CountingSource {
    calls: u64,
}

impl RangeSource<AddressRange<Ipv4Key>> for CountingSource {
    fn next_batch(&mut self) -> Result<Option<&[AddressRange<Ipv4Key>]>, Error> {
        self.calls += 1;
        Ok(None)
    }
}

/// Serializes this binary's tests around the process switch: an
/// unserialized flip could race another test's create through a
/// product path (the crate's own switch tests use the same rule).
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
unsafe fn feed_test_umask(mask: u32) -> u32 {
    extern "C" {
        fn umask(mask: u32) -> u32;
    }
    unsafe { umask(mask) }
}

// The feed publish has no source database, so the process switch is
// its only input (spec 15.6): with the switch on and umask 0 the
// published output is exactly 0600, and with the switch off it keeps
// the process default. Go twin: TestImmutableFeedPublishFollowsTheProcessSwitch.
// The mode assertions are POSIX-only; on Windows the publish still runs
// and must publish, with protection carried by the DACL path.
#[test]
fn feed_publish_follows_the_process_switch() {
    let _lock = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut files = Files::new();
    let on_path = files.path("switched-on.v4");
    let off_path = files.path("switched-off.v4");
    let ranges = [AddressRange {
        from: Ipv4Key(1),
        to: Ipv4Key(3),
    }];
    let tag = ValueTag::new(b"feeds").unwrap();
    let name = FeedName::new("switch").unwrap();
    let cancellation = CancellationToken::new();

    let previous = std::env::var_os("IPRANGE_CREATOR_ONLY");
    std::env::set_var("IPRANGE_CREATOR_ONLY", "1");
    #[cfg(unix)]
    let mask = unsafe { feed_test_umask(0) };
    let result = create_immutable_feed_v4(
        &on_path,
        tag,
        name,
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &cancellation,
    )
    .unwrap();
    assert_eq!(result.publication.publication, PublicationStatus::Published);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&on_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "switch-on feed mode {mode:o}, want 0600 under umask 0"
        );
    }

    std::env::set_var("IPRANGE_CREATOR_ONLY", "0");
    let result = create_immutable_feed_v4(
        &off_path,
        tag,
        name,
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &cancellation,
    )
    .unwrap();
    assert_eq!(result.publication.publication, PublicationStatus::Published);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&off_path).unwrap().permissions().mode() & 0o777;
        assert_ne!(mode, 0o600, "switch-off feed forced mode 0600");
    }

    #[cfg(unix)]
    unsafe {
        feed_test_umask(mask)
    };
    match previous {
        Some(value) => std::env::set_var("IPRANGE_CREATOR_ONLY", value),
        None => std::env::remove_var("IPRANGE_CREATOR_ONLY"),
    }
}

#[test]
fn filtered_ipv4_observes_normalized_ranges_and_exact_retained_counts() {
    use iprange_livedb::create_immutable_feed_v4_filtered;
    let mut files = Files::new();
    let path = files.path("filtered");
    let ranges = [(9, 10), (0, 0), (5, 8), (5, 6)].map(|(a, b)| AddressRange {
        from: Ipv4Key(a),
        to: Ipv4Key(b),
    });
    let mut seen = Vec::new();
    let result = create_immutable_feed_v4_filtered(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &CancellationToken::new(),
        &mut |r| {
            seen.push((r.from.0, r.to.0));
            Ok(r.from.0 != 0)
        },
    )
    .unwrap();
    assert_eq!(seen, [(0, 0), (5, 10)]);
    assert_eq!(result.report.input_record_count, 4);
    assert_eq!(result.report.normalized_interval_count, 1);
    assert_eq!(result.report.addresses, Cardinality129::from_u64(6));
    assert_valid_filtered(&path);
    let reader = ImmutableReader::open(&path).unwrap();
    let mut cursor = reader
        .feed_range_cursor_v4("source", RangeDirection::Forward)
        .unwrap();
    assert_eq!(
        cursor.next_range().unwrap(),
        Some(AddressRange {
            from: Ipv4Key(5),
            to: Ipv4Key(10)
        })
    );
    assert_eq!(cursor.next_range().unwrap(), None);
}

#[test]
fn filtered_union_can_drop_full_space_without_dropping_zero_in_a_subnet() {
    use iprange_livedb::create_immutable_feed_v4_filtered;
    for (label, ranges, expected) in [
        ("full", vec![(0, 0x7fffffff), (0x80000000, u32::MAX)], 0),
        ("zero", vec![(0, 0)], 0),
        ("subnet", vec![(0, 255)], 256),
    ] {
        let mut files = Files::new();
        let path = files.path(label);
        let ranges = ranges
            .into_iter()
            .map(|(a, b)| AddressRange {
                from: Ipv4Key(a),
                to: Ipv4Key(b),
            })
            .collect::<Vec<_>>();
        let mut seen = 0;
        let result = create_immutable_feed_v4_filtered(
            &path,
            ValueTag::new(b"feeds").unwrap(),
            feed(),
            None,
            PublicationPolicy::FailIfExists,
            &mut SliceSource::new(&ranges),
            &budget(),
            &CancellationToken::new(),
            &mut |r| {
                seen += 1;
                Ok(!(r.from.0 == 0 && (r.to.0 == 0 || r.to.0 == u32::MAX)))
            },
        )
        .unwrap();
        assert_eq!(seen, 1);
        assert_eq!(result.report.addresses, Cardinality129::from_u64(expected));
        assert_valid_filtered(&path);
        let reader = ImmutableReader::open(&path).unwrap();
        assert_eq!(reader.info().range_record_count, u64::from(expected != 0));
        assert!(reader.lookup_feed("source").unwrap().is_some());
    }
}

#[test]
fn filtered_callback_error_and_cancellation_preserve_destination() {
    use iprange_livedb::create_immutable_feed_v4_filtered;
    let mut files = Files::new();
    let path = files.path("filter-error");
    let ranges = [AddressRange {
        from: Ipv4Key(1),
        to: Ipv4Key(2),
    }];
    create_immutable_feed_v4(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &CancellationToken::new(),
    )
    .unwrap();
    let original = fs::read(&path).unwrap();
    for cancel in [false, true] {
        let token = CancellationToken::new();
        let result = create_immutable_feed_v4_filtered(
            &path,
            ValueTag::new(b"feeds").unwrap(),
            feed(),
            None,
            PublicationPolicy::ReplaceExisting,
            &mut SliceSource::new(&ranges),
            &budget(),
            &token,
            &mut |_| {
                if cancel {
                    token.cancel();
                    Ok(false)
                } else {
                    Err(Error::InvalidArgument("test filter error"))
                }
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!sidecar(&path).exists());
    }
}

#[test]
fn filtered_ipv6_and_empty_input_keep_the_generic_contract() {
    use iprange_livedb::create_immutable_feed_v6_filtered;
    let mut files = Files::new();
    for keep in [false, true] {
        let path = files.path("filtered-v6");
        let mut calls = 0;
        let ranges = [AddressRange {
            from: Ipv6Key::MIN,
            to: Ipv6Key::MAX,
        }];
        let result = create_immutable_feed_v6_filtered(
            &path,
            ValueTag::new(b"feeds").unwrap(),
            feed(),
            None,
            PublicationPolicy::FailIfExists,
            &mut SliceSource::new(&ranges),
            &budget(),
            &CancellationToken::new(),
            &mut |_| {
                calls += 1;
                Ok(keep)
            },
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            result.report.addresses,
            if keep {
                Cardinality129::FULL_IPV6_SPACE
            } else {
                Cardinality129::ZERO
            }
        );
        assert_eq!(result.report.normalized_interval_count, u64::from(keep));
        assert_valid_filtered(&path);
        let reader = ImmutableReader::open(&path).unwrap();
        assert_eq!(reader.info().range_record_count, u64::from(keep));
    }
    let empty: [AddressRange<Ipv6Key>; 0] = [];
    let path = files.path("empty-filter");
    let result = create_immutable_feed_v6_filtered(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&empty),
        &budget(),
        &CancellationToken::new(),
        &mut |_| panic!("empty input must not call filter"),
    )
    .unwrap();
    assert_eq!(result.report.addresses, Cardinality129::ZERO);
}

fn assert_valid_filtered(path: &Path) {
    use iprange_livedb::validation::{
        validate, ValidationBudget, ValidationMode, ValidationSinkControl,
    };
    let result = validate(
        path,
        ValidationMode::ImmutableCurrent,
        &ValidationBudget::heap_only(1024 * 1024, 4),
        &CancellationToken::new(),
        &mut |_: &iprange_livedb::validation::ValidationFinding| {
            Ok(ValidationSinkControl::Continue)
        },
    )
    .unwrap();
    assert!(result.valid);
}

#[test]
fn all_filtered_scan_observes_cancellation_without_retained_output() {
    use iprange_livedb::create_immutable_feed_v4_filtered;
    let mut files = Files::new();
    let path = files.path("cancel-filtered");
    let ranges = (0..5000)
        .map(|i| AddressRange {
            from: Ipv4Key(i * 2),
            to: Ipv4Key(i * 2),
        })
        .collect::<Vec<_>>();
    let token = CancellationToken::new();
    let mut seen = 0;
    let result = create_immutable_feed_v4_filtered(
        &path,
        ValueTag::new(b"feeds").unwrap(),
        feed(),
        None,
        PublicationPolicy::FailIfExists,
        &mut SliceSource::new(&ranges),
        &budget(),
        &token,
        &mut |_| {
            seen += 1;
            token.cancel();
            Ok(false)
        },
    );
    assert!(result.is_err());
    assert!(
        seen > 0 && seen <= 4096,
        "visited {seen} ranges after cancellation"
    );
    assert!(!path.exists());
    assert!(!sidecar(&path).exists());
}

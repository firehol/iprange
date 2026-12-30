//! Development-only deterministic v4 fixture generator.
//!
//! Usage: v4-fixture direct-v4|membership-v4|structured-v4 OUTPUT
//!
//! The semantic ranges, values, feed names, metadata, and SDK workflow order
//! are fixed. SDK identity fields remain randomly generated as required by the
//! v4 format; fixture assertions therefore use public semantics, not file IDs.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use iprange_livedb::{
    create_immutable_feed_v4, create_live, snapshot_to, AddressFamily, AddressRange,
    CancellationToken, DirectTransaction, FeedName, FinishedWorkflow, ImmutableFeedBudget,
    ImmutableReader, Ipv4Key, LiveWriter, MembershipImportSource, MembershipOperation,
    NetworkEnrichmentV1, NetworkEnrichmentV1Location, PublicationPolicy, SliceSource,
    SnapshotBudget, SnapshotPublicationPolicy, SnapshotSourceMode, StructureKind,
    TransactionBudget, ValueKind, ValueTag,
};

fn main() {
    // `args_os`: a fixture path is a POSIX name and may hold bytes that
    // are not valid UTF-8, which `std::env::args()` would panic on. Only
    // the kind token is compared as text; paths keep their bytes.
    let mut args = std::env::args_os().skip(1);
    let Some(kind) = args.next() else {
        fail("usage: v4-fixture KIND OUTPUT");
    };
    let Some(output) = args.next() else {
        fail("usage: v4-fixture KIND OUTPUT [CSV]");
    };
    let source_csv = args.next().map(std::path::PathBuf::from);
    if args.next().is_some() {
        fail("usage: v4-fixture KIND OUTPUT [CSV]");
    }
    let needs_csv = kind == "direct-csv" || kind == "membership-csv";
    if needs_csv != source_csv.is_some() {
        fail("direct-csv and membership-csv require exactly one CSV input path");
    }
    let output = PathBuf::from(output);
    // The scratch names are derived from the requested output name byte
    // for byte. Formatting them into a String would collapse every name
    // that is not valid UTF-8 onto one pair of files (`.live`,
    // `.source`), so two fixtures would overwrite each other's scratch
    // state. `sidecar()` below uses the same OsString idiom.
    let output_name = output.file_name().unwrap_or_default().to_os_string();
    let mut live_name = OsString::from(".");
    live_name.push(&output_name);
    live_name.push(".live");
    let live = output.with_file_name(live_name);
    let mut source_name = OsString::from(".");
    source_name.push(&output_name);
    source_name.push(".source");
    let immutable_source = live.with_file_name(source_name);
    remove_temporaries(&live);
    if let Err(error) = run(&kind, &output, &live, &immutable_source, &source_csv) {
        let _ = std::fs::remove_file(&live);
        let _ = std::fs::remove_file(sidecar(&live));
        let _ = std::fs::remove_file(&immutable_source);
        eprintln!("v4-fixture: {} failed: {error}", kind.to_string_lossy());
        std::process::exit(1);
    }
}

fn run(
    kind: &OsStr,
    output: &Path,
    live: &Path,
    immutable_source: &Path,
    source_csv: &Option<std::path::PathBuf>,
) -> Result<(), String> {
    if kind == "direct-v4" {
        return direct_v4(live, output);
    }
    if kind == "direct-csv" {
        return direct_csv(
            live,
            source_csv.as_ref().expect("direct-csv requires CSV"),
            output,
        );
    }
    if kind == "membership-csv" {
        return membership_csv(
            live,
            source_csv.as_ref().expect("membership-csv requires CSV"),
            output,
        );
    }
    if kind == "membership-v4" {
        return membership_v4(live, immutable_source, output);
    }
    if kind == "structured-v4" {
        return structured_v4(live, output);
    }
    Err(format!(
        "unknown kind {}; expected direct-v4, direct-csv, membership-v4, or structured-v4",
        kind.to_string_lossy()
    ))
}

fn direct_v4(live: &Path, output: &Path) -> Result<(), String> {
    create(
        live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        StructureKind::None,
        b"direct",
        "direct-v4",
    )?;
    let cancellation = CancellationToken::new();
    let mut writer = open_writer(live)?;
    let mut transaction = writer
        .begin_direct_transaction(&cancellation)
        .map_err(show)?;
    assign_direct(&mut transaction, 0xc000_020a, 0xc000_0214, 10)?;
    assign_direct(&mut transaction, 0xc000_020f, 0xc000_0219, 15)?;
    assign_direct(&mut transaction, 0xc633_641e, 0xc633_6427, 30)?;
    transaction
        .set_metadata_json(br#"{"fixture":"direct-v4"}"#)
        .map_err(show)?;
    transaction.commit().map_err(show)?;
    snapshot(live, output)
}

/// Parse a text CSV fixture into IPv4 range rows. A line is either
/// `from,to` (membership) or `from,to,value` (direct); empty lines and
/// a `from,to` header are skipped.
fn parse_csv(csv: &std::path::Path) -> Result<Vec<(u32, u32, Option<u32>)>, String> {
    let text = std::fs::read_to_string(csv)
        .map_err(|error| format!("csv fixture: read {}: {error}", csv.display()))?;
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("from,") {
            continue;
        }
        let mut fields = line.split(',');
        let from = fields
            .next()
            .ok_or_else(|| format!("csv fixture:{}: missing from", index + 1))?;
        let to = fields
            .next()
            .ok_or_else(|| format!("csv fixture:{}: missing to", index + 1))?;
        let value = match fields.next() {
            Some(value) => Some(
                value
                    .trim()
                    .parse::<u32>()
                    .map_err(|error| format!("csv fixture:{}: bad value: {error}", index + 1))?,
            ),
            None => None,
        };
        if fields.next().is_some() {
            return Err(format!("csv fixture:{}: too many fields", index + 1));
        }
        let from = from
            .trim()
            .parse::<std::net::Ipv4Addr>()
            .map_err(|error| format!("csv fixture:{}: bad from: {error}", index + 1))?;
        let to = to
            .trim()
            .parse::<std::net::Ipv4Addr>()
            .map_err(|error| format!("csv fixture:{}: bad to: {error}", index + 1))?;
        rows.push((u32::from(from), u32::from(to), value));
    }
    if rows.is_empty() {
        return Err("csv fixture: no rows".into());
    }
    Ok(rows)
}

/// Build a direct database from a text CSV fixture: one
/// `from,to,value` line per assignment. The runner feeds the same text
/// to the scalar interval oracle, so algebra cases get independent
/// expectations.
fn direct_csv(live: &Path, csv: &std::path::Path, output: &Path) -> Result<(), String> {
    let rows = parse_csv(csv)?;
    let mut values = Vec::new();
    for (from, to, value) in &rows {
        let value = value.ok_or_else(|| "direct-csv: every row needs a value".to_owned())?;
        values.push((*from, *to, value));
    }
    create(
        live,
        AddressFamily::Ipv4,
        ValueKind::Direct,
        StructureKind::None,
        b"direct",
        "direct-csv",
    )?;
    let cancellation = CancellationToken::new();
    let mut writer = open_writer(live)?;
    let mut transaction = writer
        .begin_direct_transaction(&cancellation)
        .map_err(show)?;
    for (from, to, value) in values {
        assign_direct(&mut transaction, from, to, value)?;
    }
    transaction
        .set_metadata_json(br#"{"fixture":"direct-csv"}"#)
        .map_err(show)?;
    transaction.commit().map_err(show)?;
    snapshot(live, output)
}

/// Build a single-feed membership database from a text CSV fixture
/// (`from,to` per line, optional header). The runner registers the same
/// text as scalar intervals for the algebra oracle.
fn membership_csv(live: &Path, csv: &std::path::Path, output: &Path) -> Result<(), String> {
    let rows = parse_csv(csv)?;
    create(
        live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        StructureKind::None,
        b"membership",
        "membership-csv",
    )?;
    let cancellation = CancellationToken::new();
    let mut writer = open_writer(live)?;
    let mut transaction = writer
        .begin_membership_transaction(&cancellation)
        .map_err(show)?;
    let alpha = transaction
        .ensure_feed(FeedName::new("alpha").expect("valid fixed feed"))
        .map_err(show)?;
    let empty = transaction.empty_membership().map_err(show)?;
    let mut membership = transaction.add_feed(empty, alpha).map_err(show)?;
    for (from, to, _) in rows {
        membership = transaction
            .apply_v4(
                Ipv4Key(from),
                Ipv4Key(to),
                membership,
                MembershipOperation::Replace,
            )
            .map(|_| membership)
            .map_err(show)?;
    }
    transaction
        .set_metadata_json(br#"{"fixture":"membership-csv"}"#)
        .map_err(show)?;
    transaction.commit().map_err(show)?;
    writer.close().map(|_| ()).map_err(show)?;
    snapshot(live, output)
}

fn assign_direct(
    transaction: &mut DirectTransaction<'_>,
    from: u32,
    to: u32,
    value: u32,
) -> Result<(), String> {
    transaction
        .assign_v4(Ipv4Key(from), Ipv4Key(to), value)
        .map(|_| ())
        .map_err(show)
}

fn membership_v4(live: &Path, immutable_source: &Path, output: &Path) -> Result<(), String> {
    // Build one source feed through the public immutable-feed publisher, then
    // import it into the final two-feed fixture through the public SDK import.
    let ranges = [
        AddressRange {
            from: Ipv4Key(0xc000_0200),
            to: Ipv4Key(0xc000_0214),
        },
        AddressRange {
            from: Ipv4Key(0xc633_641e),
            to: Ipv4Key(0xc633_6427),
        },
    ];
    let mut source = SliceSource::new(&ranges);
    create_immutable_feed_v4(
        immutable_source,
        ValueTag::new(b"membership").expect("valid fixed tag"),
        FeedName::new("alpha").expect("valid fixed feed"),
        None,
        PublicationPolicy::FailIfExists,
        &mut source,
        &feed_budget(),
        &CancellationToken::new(),
    )
    .map_err(|failure| format!("{failure:?}"))?;
    let imported = ImmutableReader::open(immutable_source).map_err(show)?;

    create(
        live,
        AddressFamily::Ipv4,
        ValueKind::Membership,
        StructureKind::None,
        b"membership",
        "membership-v4",
    )?;
    let cancellation = CancellationToken::new();
    let mut writer = open_writer(live)?;
    let import = writer
        .begin_membership_import(MembershipImportSource::Immutable(&imported), &cancellation)
        .map_err(show)?;
    match import.finish_input().map_err(show)? {
        FinishedWorkflow::Changed(prepared) => prepared.commit().map(|_| ()).map_err(show)?,
        FinishedWorkflow::NoChange(_) => {
            return Err("membership import unexpectedly made no change".into())
        }
    }
    drop(imported);
    let _ = std::fs::remove_file(immutable_source);

    let mut transaction = writer
        .begin_membership_transaction(&cancellation)
        .map_err(show)?;
    let alpha = transaction
        .lookup_feed(FeedName::new("alpha").expect("valid fixed feed"))
        .map_err(show)?
        .ok_or("imported alpha feed is absent")?;
    let beta = transaction
        .ensure_feed(FeedName::new("beta").expect("valid fixed feed"))
        .map_err(show)?;
    let empty = transaction.empty_membership().map_err(show)?;
    let beta_only = transaction.add_feed(empty, beta).map_err(show)?;
    let alpha_beta = transaction.add_feed(beta_only, alpha).map_err(show)?;
    transaction
        .apply_v4(
            Ipv4Key(0xc000_020a),
            Ipv4Key(0xc000_0214),
            alpha_beta,
            MembershipOperation::Replace,
        )
        .map(|_| ())
        .map_err(show)?;
    transaction
        .apply_v4(
            Ipv4Key(0xc633_640a),
            Ipv4Key(0xc633_6413),
            beta_only,
            MembershipOperation::Replace,
        )
        .map(|_| ())
        .map_err(show)?;
    transaction
        .set_metadata_json(br#"{"fixture":"membership-v4"}"#)
        .map_err(show)?;
    transaction.commit().map_err(show)?;
    writer.close().map(|_| ()).map_err(show)?;
    snapshot(live, output)
}

fn structured_v4(live: &Path, output: &Path) -> Result<(), String> {
    create(
        live,
        AddressFamily::Ipv4,
        ValueKind::Structured,
        StructureKind::NetworkEnrichmentV1,
        b"enrichment",
        "structured-v4",
    )?;
    let cancellation = CancellationToken::new();
    let mut writer = open_writer(live)?;
    let mut transaction = writer
        .begin_structured_transaction(&cancellation)
        .map_err(show)?;
    let threat = transaction
        .ensure_feed(FeedName::new("threat-a").expect("valid fixed feed"))
        .map_err(show)?;
    let empty = transaction.empty_membership().map_err(show)?;
    let membership = transaction.add_feed(empty, threat).map_err(show)?;
    let broad = transaction
        .intern_network_enrichment_v1(
            NetworkEnrichmentV1 {
                asn: 64512,
                country_id: 1,
                state_id: 2,
                city_id: 3,
                location: Some(NetworkEnrichmentV1Location {
                    latitude_microdegrees: 37_983_810,
                    longitude_microdegrees: 23_727_539,
                }),
            },
            Some(membership),
        )
        .map_err(show)?;
    let narrow = transaction
        .intern_network_enrichment_v1(
            NetworkEnrichmentV1 {
                asn: 64513,
                country_id: 4,
                state_id: 5,
                city_id: 6,
                location: None,
            },
            None,
        )
        .map_err(show)?;
    transaction
        .assign_v4(Ipv4Key(0xc000_0200), Ipv4Key(0xc000_0264), broad)
        .map(|_| ())
        .map_err(show)?;
    transaction
        .assign_v4(Ipv4Key(0xc000_0214), Ipv4Key(0xc000_021e), narrow)
        .map(|_| ())
        .map_err(show)?;
    transaction
        .clear_v4(Ipv4Key(0xc000_0228), Ipv4Key(0xc000_0232))
        .map(|_| ())
        .map_err(show)?;
    transaction
        .set_metadata_json(br#"{"fixture":"structured-v4"}"#)
        .map_err(show)?;
    transaction.commit().map_err(show)?;
    writer.close().map(|_| ()).map_err(show)?;
    snapshot(live, output)
}

fn create(
    path: &Path,
    family: AddressFamily,
    kind: ValueKind,
    structure: StructureKind,
    tag: &[u8],
    label: &str,
) -> Result<(), String> {
    create_live(
        path,
        family,
        kind,
        structure,
        ValueTag::new(tag).ok_or("fixed fixture tag is invalid")?,
        8,
        &CancellationToken::new(),
        true,
    )
    .map(|_| ())
    .map_err(|error| format!("create {label}: {error}"))
}

fn open_writer(path: &Path) -> Result<LiveWriter, String> {
    LiveWriter::open(path, transaction_budget(), &CancellationToken::new()).map_err(show)
}

fn transaction_budget() -> TransactionBudget {
    TransactionBudget {
        max_heap_bytes: 16 * 1024 * 1024,
        max_private_pages: 20_000,
        max_file_growth_pages: 20_000,
        max_open_files: 2,
    }
}

fn feed_budget() -> ImmutableFeedBudget {
    ImmutableFeedBudget::new(16 * 1024 * 1024, 20_000, 20_000, 3)
}

fn snapshot(live: &Path, output: &Path) -> Result<(), String> {
    let result = snapshot_to(
        live,
        SnapshotSourceMode::Live,
        output,
        SnapshotPublicationPolicy::FailIfExists,
        &SnapshotBudget::new(32 * 1024 * 1024, 20_000, 3),
        &CancellationToken::new(),
    )
    .map_err(|failure| format!("{failure:?}"))?;
    let _ = result;
    remove_temporaries(live);
    Ok(())
}

fn remove_temporaries(live: &Path) {
    let _ = std::fs::remove_file(live);
    let _ = std::fs::remove_file(sidecar(live));
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".readers");
    path.with_file_name(name)
}

fn show(error: iprange_livedb::Error) -> String {
    error.to_string()
}

fn fail(message: &str) -> ! {
    eprintln!("v4-fixture: {message}");
    std::process::exit(2);
}

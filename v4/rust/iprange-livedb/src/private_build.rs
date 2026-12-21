//! Exclusive construction inside an unpublished directory owned by the caller.
//!
//! Each finished file is synchronized once. The caller must prevent all external
//! access, sync directories and publish the whole tree atomically. On any error
//! abandon the tree, including partial files. Never use for online updates.
use crate::immutable_output::{construction, unordered, valued, Finished, OutputSpec};
use crate::live_lock::Mode;
use crate::live_sidecar::{Sidecar, MAIN_LIFETIME_LOCK};
use crate::publication::{ArtifactKind, DirectoryRole};
use crate::{
    AddressFamily, AddressRange, CancellationToken, DirectRange, FeedName, ImmutableFeedBudget,
    Ipv4Key, RangeSource, Result, StructureKind, ValueKind, ValueTag,
};
use std::{fs::File, path::Path};

pub(crate) fn create(
    path: &Path,
    capacity: Option<u32>,
    cancel: &CancellationToken,
    build: impl FnOnce(File) -> Result<Finished>,
) -> Result<()> {
    cancel.check()?;
    if let Some(slots) = capacity {
        crate::live_lock::require_live_supported()?;
        crate::live_lifecycle::creation::validate_destination(path, slots)?;
    } else {
        crate::database_file::require_sidecar_absent(&crate::path::canonical_sidecar(path)?)?;
    }
    let protected = crate::creator_only_requested();
    let main = crate::live_namespace::create_private(
        path,
        protected,
        crate::live_cleanup::Authority {
            attempt_id: crate::random::nonzero_128()?,
            ordinal: 0,
            kind: ArtifactKind::OwnedMain,
            directory_role: DirectoryRole::MainFile,
        },
    )
    .map_err(crate::live_namespace::PrivateCreationFailure::into_error)?;
    if capacity.is_some() {
        crate::live_lock::lock_file_cancellable(
            &main.file,
            MAIN_LIFETIME_LOCK,
            Mode::Exclusive,
            cancel,
        )?;
    }
    let finished = build(main.file)?;
    // The mapping retains the locked main file. Release the publication
    // duplicate before reserving the second output handle for the sidecar.
    drop(finished.file);
    cancel.check()?;
    crate::live_namespace::verify_path(path, main.identity)?;
    if let Some(slots) = capacity {
        let sidecar = Sidecar::reserve(
            path,
            finished.meta.database_id,
            crate::random::nonzero_128()?,
            slots,
            protected,
        )
        .map_err(crate::live_namespace::PrivateCreationFailure::into_error)?;
        sidecar.lock_gate_cancellable(Mode::Exclusive, cancel)?;
        sidecar.initialize_private_ready()?;
        sidecar.verify_path()?;
        crate::live_namespace::verify_path(path, main.identity)?;
    }
    cancel.check()
}

/// Build an immutable single feed from ordered disjoint IPv4 ranges.
pub fn feed_v4(
    path: &Path,
    tag: ValueTag,
    name: FeedName,
    metadata: &[u8],
    source: &mut impl RangeSource<AddressRange<Ipv4Key>>,
    budget: &ImmutableFeedBudget,
    cancel: &CancellationToken,
) -> Result<()> {
    ordered(
        path,
        tag,
        Target::Feed(&name),
        metadata,
        source,
        |r| DirectRange {
            from: r.from,
            to: r.to,
            value: 1,
        },
        budget,
        cancel,
    )
}

/// Build a live direct map from ordered disjoint IPv4 ranges.
pub fn direct_v4(
    path: &Path,
    tag: ValueTag,
    slots: u32,
    metadata: &[u8],
    source: &mut impl RangeSource<DirectRange<Ipv4Key>>,
    budget: &ImmutableFeedBudget,
    cancel: &CancellationToken,
) -> Result<()> {
    ordered(
        path,
        tag,
        Target::Direct(slots),
        metadata,
        source,
        |r| r,
        budget,
        cancel,
    )
}

enum Target<'a> {
    Feed(&'a FeedName),
    Direct(u32),
}

#[allow(clippy::too_many_arguments)]
fn ordered<R: Copy>(
    path: &Path,
    tag: ValueTag,
    target: Target<'_>,
    metadata: &[u8],
    source: &mut impl RangeSource<R>,
    convert: impl Fn(R) -> DirectRange<Ipv4Key>,
    budget: &ImmutableFeedBudget,
    cancel: &CancellationToken,
) -> Result<()> {
    let (kind, capacity, feed) = match target {
        Target::Feed(name) => (ValueKind::Membership, None, Some(name)),
        Target::Direct(slots) => (ValueKind::Direct, Some(slots), None),
    };
    let budget = unordered::prepare_budget(unordered::BudgetInput {
        max_heap_bytes: budget.max_heap_bytes,
        max_output_pages: budget.max_output_pages,
        max_workspace_pages: 0,
        max_open_files: budget.max_open_files,
    })?;
    let spec = OutputSpec::fresh(
        AddressFamily::Ipv4,
        kind,
        StructureKind::None,
        tag,
        u64::from(feed.is_some()),
    )?;
    create(path, capacity, cancel, |file| {
        construction::build(file, spec, budget, false, |builder, _, heap| {
            if let Some(name) = feed {
                builder.push_feed(*name, 0)?;
            }
            let mut stats = valued::Stats::default();
            let mut pending = None;
            let mut membership = None;
            let mut count = 0;
            crate::source::drain(source, cancel, &mut count, |row| {
                let mut range = convert(row);
                if feed.is_some() {
                    if membership.is_none() {
                        membership = Some(builder.intern_membership_value(&unordered::OneFeed)?);
                    }
                    if let Some(id) = membership {
                        range.value = id;
                    }
                }
                valued::ordered_push(&mut pending, range, |r| {
                    stats.emit(builder, r, feed.is_some())
                })
            })?;
            if let Some(r) = pending {
                stats.emit(builder, r, feed.is_some())?;
            }
            stats.input = count;
            cancel.check()?;
            builder.write_metadata_with_budget(metadata, heap)?;
            Ok(stats.report())
        })
        .map(|built| built.finished)
        .map_err(|failure| failure.cause)
    })
}

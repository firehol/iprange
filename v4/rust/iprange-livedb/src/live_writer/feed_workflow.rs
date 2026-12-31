//! Complete named-feed creation and replacement workflows.

use crate::cancellation::CancellationToken;
use crate::contract::{AddressFamily, ValueKind};
use crate::error::{Error, Result};
use crate::feed::{FeedEntry, FeedName};
use crate::key::{IpKey, Ipv4Key, Ipv6Key};
use crate::source::{RangeSource, SliceSource};
use crate::workflow::{
    AddressRange, Comparison, LogicalChange, ReplacementReportInput, WorkflowKind, WorkflowReport,
};
use crate::writer_core::{FeedMerge, MembershipHandle};

use super::workflow::FinishedState;
use super::workflow::{
    classify, complete_workflow, drain_source, require_input_active, require_input_family,
    require_ordered,
};
use super::{FinishedWorkflow, LiveWriter};

/// Complete creation of one exact named feed.
#[derive(Debug)]
pub struct CreateFeed<'a> {
    writer: &'a mut LiveWriter,
    state: ExactFeedState,
}

/// Complete replacement of one exact named feed.
#[derive(Debug)]
pub struct ReplaceFeed<'a> {
    writer: &'a mut LiveWriter,
    state: ExactFeedState,
}

/// Borrow-free exact-feed workflow state shared with language bindings.
#[derive(Debug)]
pub(crate) struct ExactFeedState {
    cancellation: CancellationToken,
    workflow: WorkflowKind,
    existing_index: Option<u32>,
    empty_map_create: bool,
    member: MembershipHandle,
    input_records: u64,
    coverage: FeedCoverageState,
}

#[derive(Debug)]
// Feed ingestion owns one bounded inline page-builder state; boxing it would
// add heap work to every workflow.
#[allow(clippy::large_enum_variant)]
enum FeedCoverageState {
    V4(crate::range_mutation::UnionInput<Ipv4Key>),
    V6(crate::range_mutation::UnionInput<Ipv6Key>),
}

impl LiveWriter {
    /// Begin creation of one absent named feed on a clean membership writer.
    pub fn begin_create_feed(
        &mut self,
        name: FeedName,
        cancellation: &CancellationToken,
    ) -> Result<CreateFeed<'_>> {
        let state = self.begin_exact_feed_state(name, true, cancellation)?;
        Ok(CreateFeed {
            writer: self,
            state,
        })
    }

    /// Begin complete replacement of one existing named feed.
    pub fn begin_replace_feed(
        &mut self,
        name: FeedName,
        cancellation: &CancellationToken,
    ) -> Result<ReplaceFeed<'_>> {
        let state = self.begin_exact_feed_state(name, false, cancellation)?;
        Ok(ReplaceFeed {
            writer: self,
            state,
        })
    }

    pub(crate) fn begin_exact_feed_state(
        &mut self,
        name: FeedName,
        create: bool,
        cancellation: &CancellationToken,
    ) -> Result<ExactFeedState> {
        let max_heap_bytes = self.core.max_heap_bytes();
        let existing = self.check_feed_precondition(name, create, cancellation)?;
        let empty_map_create = create && self.core.base_info().range_record_count == 0;
        self.start_feed_workflow_draft(cancellation)?;
        let member = self.mutate(|store| {
            let member = setup_feed(store, name, existing, create, cancellation)?;
            if empty_map_create {
                store.begin_empty_map_feed()?;
            }
            Ok(member)
        })?;
        Ok(ExactFeedState {
            cancellation: cancellation.clone(),
            workflow: if create {
                WorkflowKind::CreateFeed
            } else {
                WorkflowKind::ReplaceFeed
            },
            existing_index: existing.map(|feed| feed.index),
            empty_map_create,
            member,
            input_records: 0,
            coverage: match self.core.base_info().address_family {
                AddressFamily::Ipv4 => FeedCoverageState::V4(
                    crate::range_mutation::UnionInput::new(ValueKind::Membership, max_heap_bytes),
                ),
                AddressFamily::Ipv6 => FeedCoverageState::V6(
                    crate::range_mutation::UnionInput::new(ValueKind::Membership, max_heap_bytes),
                ),
            },
        })
    }

    fn check_feed_precondition(
        &self,
        name: FeedName,
        create: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<FeedEntry>> {
        self.require_feed_workflow_ready()?;
        let existing = self.core.lookup_base_feed(&name)?;
        require_feed_precondition(existing, create)?;
        cancellation.check()?;
        Ok(existing)
    }

    pub(super) fn start_feed_workflow_draft(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.core.begin_membership_workflow()?;
        self.core.set_cache_cancel(cancellation);
        self.recycle(cancellation)
    }

    pub(super) fn require_feed_workflow_ready(&self) -> Result<()> {
        self.require_healthy()?;
        if self.core.base_info().value_kind != ValueKind::Membership {
            return Err(Error::WrongValueKind(
                "named-feed workflow requires a membership database",
            ));
        }
        if self.core.has_draft() {
            return Err(Error::WrongState("a writer transaction is already pending"));
        }
        Ok(())
    }
}

impl<'a> CreateFeed<'a> {
    pub fn add_ranges_v4<S>(&mut self, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv4Key>>,
    {
        self.state.add_ranges_v4(self.writer, source)
    }

    pub fn add_ranges_v6<S>(&mut self, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv6Key>>,
    {
        self.state.add_ranges_v6(self.writer, source)
    }

    pub fn add_ranges_v4_slice(&mut self, ranges: &[AddressRange<Ipv4Key>]) -> Result<()> {
        self.add_ranges_v4(&mut SliceSource::new(ranges))
    }

    pub fn add_ranges_v6_slice(&mut self, ranges: &[AddressRange<Ipv6Key>]) -> Result<()> {
        self.add_ranges_v6(&mut SliceSource::new(ranges))
    }

    pub fn finish_input(self) -> Result<FinishedWorkflow<'a>> {
        self.state.finish(self.writer)
    }
}

impl<'a> ReplaceFeed<'a> {
    pub fn add_ranges_v4<S>(&mut self, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv4Key>>,
    {
        self.state.add_ranges_v4(self.writer, source)
    }

    pub fn add_ranges_v6<S>(&mut self, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv6Key>>,
    {
        self.state.add_ranges_v6(self.writer, source)
    }

    pub fn add_ranges_v4_slice(&mut self, ranges: &[AddressRange<Ipv4Key>]) -> Result<()> {
        self.add_ranges_v4(&mut SliceSource::new(ranges))
    }

    pub fn add_ranges_v6_slice(&mut self, ranges: &[AddressRange<Ipv6Key>]) -> Result<()> {
        self.add_ranges_v6(&mut SliceSource::new(ranges))
    }

    pub fn finish_input(self) -> Result<FinishedWorkflow<'a>> {
        self.state.finish(self.writer)
    }
}

impl ExactFeedState {
    pub(crate) fn add_ranges_v4<S>(&mut self, writer: &mut LiveWriter, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv4Key>>,
    {
        require_input_family(writer, AddressFamily::Ipv4)?;
        let FeedCoverageState::V4(state) = &mut self.coverage else {
            return Err(
                writer.abort_after(Error::Corrupt("feed coverage state address family changed"))
            );
        };
        if self.empty_map_create {
            return add_empty_map_feed_ranges(
                writer,
                source,
                &self.cancellation,
                &mut self.input_records,
                self.member,
                state,
            );
        }
        add_ranges(
            writer,
            source,
            &self.cancellation,
            &mut self.input_records,
            state,
        )
    }

    pub(crate) fn add_ranges_v6<S>(&mut self, writer: &mut LiveWriter, source: &mut S) -> Result<()>
    where
        S: RangeSource<AddressRange<Ipv6Key>>,
    {
        require_input_family(writer, AddressFamily::Ipv6)?;
        let FeedCoverageState::V6(state) = &mut self.coverage else {
            return Err(
                writer.abort_after(Error::Corrupt("feed coverage state address family changed"))
            );
        };
        if self.empty_map_create {
            return add_empty_map_feed_ranges(
                writer,
                source,
                &self.cancellation,
                &mut self.input_records,
                self.member,
                state,
            );
        }
        add_ranges(
            writer,
            source,
            &self.cancellation,
            &mut self.input_records,
            state,
        )
    }

    pub(crate) fn finish<'a>(self, writer: &'a mut LiveWriter) -> Result<FinishedWorkflow<'a>> {
        let finished = self.finish_state(writer)?;
        Ok(finished.bind(writer))
    }

    pub(crate) fn finish_state(mut self, writer: &mut LiveWriter) -> Result<FinishedState> {
        self.require_active(writer)?;
        if self.empty_map_create {
            return self.finish_empty_map_create(writer);
        }
        let cancellation = self.cancellation.clone();
        writer.mutate(|store| match &mut self.coverage {
            FeedCoverageState::V4(state) => store.finish_feed_coverage(state),
            FeedCoverageState::V6(state) => store.finish_feed_coverage(state),
        })?;
        let merged = writer
            .mutate(|store| store.merge_feed(self.member, self.existing_index, &cancellation))?;
        writer.mutate(|store| store.finalize_membership_workflow(&cancellation))?;
        let report = self.prepare_report(merged)?;
        complete_workflow(writer, report, cancellation, |edit, cancellation| {
            edit.finish_membership_workflow(cancellation)
        })
    }

    fn finish_empty_map_create(mut self, writer: &mut LiveWriter) -> Result<FinishedState> {
        let cancellation = self.cancellation.clone();
        let ordered_addresses = writer.mutate(|store| match &mut self.coverage {
            FeedCoverageState::V4(state) => store.finish_empty_map_feed_ranges(self.member, state),
            FeedCoverageState::V6(state) => store.finish_empty_map_feed_ranges(self.member, state),
        })?;
        writer.mutate(|store| store.finalize_membership_workflow(&cancellation))?;
        let before = writer.core.base_info();
        let after = writer.core.current_info();
        let comparison = match ordered_addresses {
            Some(addresses) => Comparison {
                after: addresses,
                added: addresses,
                ..Comparison::default()
            },
            None => writer
                .core
                .compare_maps(&cancellation)
                .map_err(|error| writer.abort_after(error))?,
        };
        let report = WorkflowReport::replacement(
            ReplacementReportInput {
                workflow: self.workflow,
                logical_change: LogicalChange::Changed,
                input_record_count: self.input_records,
                input_normalized_interval_count: after.range_record_count,
                before_range_record_count: before.range_record_count,
                after_range_record_count: after.range_record_count,
                input_addresses: comparison.after,
            },
            comparison,
        );
        complete_workflow(writer, report, cancellation, |edit, cancellation| {
            edit.finish_membership_workflow(cancellation)
        })
    }

    fn prepare_report(&self, merged: FeedMerge) -> Result<WorkflowReport> {
        let logical_change = if self.workflow == WorkflowKind::CreateFeed {
            LogicalChange::Changed
        } else {
            classify(&merged.comparison.comparison)
        };
        Ok(WorkflowReport::replacement(
            ReplacementReportInput {
                workflow: self.workflow,
                logical_change,
                input_record_count: self.input_records,
                input_normalized_interval_count: merged.input_intervals,
                before_range_record_count: merged.comparison.before_intervals,
                after_range_record_count: merged.comparison.after_intervals,
                input_addresses: merged.input_addresses,
            },
            merged.comparison.comparison,
        ))
    }

    pub(crate) fn require_active(&self, writer: &LiveWriter) -> Result<()> {
        require_input_active(writer)
    }
}

fn add_ranges<K, S>(
    writer: &mut LiveWriter,
    source: &mut S,
    cancellation: &CancellationToken,
    input_records: &mut u64,
    state: &mut crate::range_mutation::UnionInput<K>,
) -> Result<()>
where
    K: IpKey,
    S: RangeSource<AddressRange<K>>,
{
    writer.mutate(|store| {
        drain_source(source, cancellation, input_records, |range| {
            require_ordered(range.from, range.to)?;
            store.add_feed_coverage(range.from, range.to, state)?;
            Ok(())
        })
    })
}

fn add_empty_map_feed_ranges<K, S>(
    writer: &mut LiveWriter,
    source: &mut S,
    cancellation: &CancellationToken,
    input_records: &mut u64,
    member: MembershipHandle,
    state: &mut crate::range_mutation::UnionInput<K>,
) -> Result<()>
where
    K: IpKey,
    S: RangeSource<AddressRange<K>>,
{
    writer.mutate(|store| {
        drain_source(source, cancellation, input_records, |range| {
            require_ordered(range.from, range.to)?;
            store.add_empty_map_feed_range(range.from, range.to, member, state)
        })
    })
}

fn setup_feed(
    store: &mut crate::writer_core::WriterEdit<'_>,
    name: FeedName,
    existing: Option<FeedEntry>,
    create: bool,
    cancellation: &CancellationToken,
) -> Result<MembershipHandle> {
    cancellation.check()?;
    let feed = select_feed(store, name, existing, create)?;
    let member = store.add_feed_to_membership(MembershipHandle::empty(), feed)?;
    cancellation.check()?;
    Ok(member)
}

fn select_feed(
    store: &mut crate::writer_core::WriterEdit<'_>,
    name: FeedName,
    existing: Option<FeedEntry>,
    create: bool,
) -> Result<FeedEntry> {
    if !create {
        return existing.ok_or(Error::Corrupt("replacement feed disappeared"));
    }
    store.insert_feed(name)
}

fn require_feed_precondition(existing: Option<FeedEntry>, create: bool) -> Result<()> {
    match (existing, create) {
        (Some(_), true) => Err(Error::NameExists),
        (None, false) => Err(Error::NameNotFound),
        _ => Ok(()),
    }
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple", windows)))]
#[path = "../feed_workflow_tests.rs"]
mod tests;

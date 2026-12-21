//! Exact named-feed policy over the authoritative ordered range merge.

use crate::bootstrap::Bootstrap;
use crate::cancellation::CancellationToken;
use crate::cardinality::Cardinality129;
use crate::contract::{AddressFamily, MembershipOperation};
use crate::error::{Error, Result};
use crate::key::{IpKey, Ipv4Key, Ipv6Key};
use crate::range_mutation;
use crate::workflow::{compare::ScannedComparison, Comparison};

use super::range_merge::{self, Policy};
use super::{DraftStore, MembershipHandle};

pub(crate) struct FeedMerge {
    pub(crate) input_intervals: u64,
    pub(crate) input_addresses: Cardinality129,
    pub(crate) comparison: ScannedComparison,
}

impl DraftStore<'_> {
    pub(crate) fn begin_empty_map_feed(&mut self) -> Result<()> {
        if self.draft.base.range_root != 0
            || self.draft.base.range_record_count != 0
            || self.draft.meta.range_root != 0
            || self.draft.meta.range_record_count != 0
        {
            return Err(Error::Corrupt("empty-map feed range tree is not empty"));
        }
        self.draft.range_tree_private = true;
        Ok(())
    }

    pub(crate) fn add_empty_map_feed_range<K: IpKey>(
        &mut self,
        from: K,
        to: K,
        member: MembershipHandle,
        state: &mut range_mutation::UnionInput<K>,
    ) -> Result<()> {
        self.add_private_constant_range(from, to, member.stored().0, state)
    }

    pub(crate) fn finish_empty_map_feed_ranges<K: IpKey>(
        &mut self,
        member: MembershipHandle,
        state: &mut range_mutation::UnionInput<K>,
    ) -> Result<Option<Cardinality129>> {
        self.finish_private_constant_ranges(state)?;
        let ordered_addresses = state.ordered_addresses();
        let (value, _) = member.stored();
        let count = i64::try_from(self.draft.meta.range_record_count)
            .map_err(|_| Error::arithmetic_overflow("membership range refcount"))?;
        if count != 0 {
            self.track_membership_refcount(value, count)?;
        }
        Ok(ordered_addresses)
    }

    pub(crate) fn add_feed_coverage<K: IpKey>(
        &mut self,
        from: K,
        to: K,
        state: &mut range_mutation::UnionInput<K>,
    ) -> Result<()> {
        let mut root = self.draft.workflow_range_root;
        let mut count = self.draft.workflow_range_count;
        range_mutation::push_private_untracked(self, &mut root, &mut count, from, to, 1, state)?;
        self.draft.workflow_range_root = root;
        self.draft.workflow_range_count = count;
        Ok(())
    }

    pub(crate) fn finish_feed_coverage<K: IpKey>(
        &mut self,
        state: &mut range_mutation::UnionInput<K>,
    ) -> Result<()> {
        let mut root = self.draft.workflow_range_root;
        let mut count = self.draft.workflow_range_count;
        range_mutation::finish_input_untracked(self, &mut root, &mut count, state)?;
        self.draft.workflow_range_root = root;
        self.draft.workflow_range_count = count;
        Ok(())
    }

    pub(crate) fn merge_feed(
        &mut self,
        base: &Bootstrap,
        member: MembershipHandle,
        existing: Option<u32>,
        cancellation: &CancellationToken,
    ) -> Result<FeedMerge> {
        if existing.is_none() && self.draft.workflow_range_root == 0 {
            return Ok(empty_result());
        }
        match base.meta.address_family {
            AddressFamily::Ipv4 => {
                self.merge_feed_family::<Ipv4Key>(base, member, existing, cancellation)
            }
            AddressFamily::Ipv6 => {
                self.merge_feed_family::<Ipv6Key>(base, member, existing, cancellation)
            }
        }
    }

    fn merge_feed_family<K: IpKey>(
        &mut self,
        base: &Bootstrap,
        member: MembershipHandle,
        existing: Option<u32>,
        cancellation: &CancellationToken,
    ) -> Result<FeedMerge> {
        let mut coverage_meta = self.draft.meta;
        coverage_meta.range_root = self.draft.workflow_range_root;
        coverage_meta.range_record_count = self.draft.workflow_range_count;
        let policy = FeedPolicy::new(member, existing, cancellation);
        let (input_intervals, finished) = range_merge::merge_coverage::<K, _>(
            self,
            &coverage_meta,
            base,
            policy,
            cancellation,
            "feed input intervals",
        )?;
        self.draft.workflow_range_root = 0;
        self.draft.workflow_range_count = 0;
        let input_addresses = finished.output.comparison.after;
        Ok(FeedMerge {
            input_intervals,
            input_addresses,
            comparison: finished.output,
        })
    }
}

fn empty_result() -> FeedMerge {
    FeedMerge {
        input_intervals: 0,
        input_addresses: Cardinality129::ZERO,
        comparison: ScannedComparison {
            comparison: Comparison::default(),
            before_intervals: 0,
            after_intervals: 0,
        },
    }
}

const CACHE_SLOTS: usize = 128;

struct FeedPolicy<'a, K> {
    existing: Option<u32>,
    cancellation: &'a CancellationToken,
    member: MembershipHandle,
    cached: [Option<CachedMembership>; CACHE_SLOTS],
    projection: Projection<K>,
}

#[derive(Clone, Copy)]
struct CachedMembership {
    old: u32,
    covered: bool,
    new: Option<u32>,
}

impl<'a, K> FeedPolicy<'a, K> {
    fn new(
        member: MembershipHandle,
        existing: Option<u32>,
        cancellation: &'a CancellationToken,
    ) -> Self {
        Self {
            member,
            existing,
            cancellation,
            cached: [None; CACHE_SLOTS],
            projection: Projection::default(),
        }
    }
}

impl<K: IpKey> Policy<K, ()> for FeedPolicy<'_, K> {
    type Output = ScannedComparison;

    fn transform(
        &mut self,
        store: &mut DraftStore<'_>,
        old: Option<u32>,
        incoming: Option<()>,
    ) -> Result<Option<u32>> {
        let covered = incoming.is_some();
        let (member_id, member_words) = self.member.stored();
        let Some(old) = old else {
            return Ok(covered.then_some(member_id));
        };
        // A newly allocated feed cannot occur anywhere in the committed map.
        if self.existing.is_none() && !covered {
            return Ok(Some(old));
        }
        // IDs remain stable until the draft finalizes its reference counts.
        let slot = &mut self.cached[(old as usize % (CACHE_SLOTS / 2)) * 2 + usize::from(covered)];
        if let Some(hit) = slot.filter(|entry| entry.old == old && entry.covered == covered) {
            return Ok(hit.new);
        }
        let mut present = [0u8];
        if let Some(index) = self.existing {
            store.selected_membership_bits(old, &[index], &mut present, self.cancellation)?;
        }
        let new = if covered == (present[0] != 0) {
            Some(old)
        } else {
            let operation = if covered {
                MembershipOperation::Union
            } else {
                MembershipOperation::Difference
            };
            store.combine_memberships(old, member_id, member_words, operation)?
        };
        *slot = Some(CachedMembership { old, covered, new });
        Ok(new)
    }

    fn observe(
        &mut self,
        from: K,
        to: K,
        old: Option<u32>,
        incoming: Option<()>,
        new: Option<u32>,
    ) -> Result<()> {
        let after = incoming.is_some();
        let before = if after { new == old } else { new != old };
        self.projection.observe(from, to, before, after)
    }

    fn finish(self) -> Result<Self::Output> {
        self.projection.finish()
    }
}

struct Projection<K> {
    result: Comparison,
    before_intervals: u64,
    after_intervals: u64,
    last_to: Option<K>,
    last_before: bool,
    last_after: bool,
}

impl<K> Default for Projection<K> {
    fn default() -> Self {
        Self {
            result: Comparison::default(),
            before_intervals: 0,
            after_intervals: 0,
            last_to: None,
            last_before: false,
            last_after: false,
        }
    }
}

impl<K: IpKey> Projection<K> {
    fn observe(&mut self, from: K, to: K, before: bool, after: bool) -> Result<()> {
        let adjacent = self.last_to.and_then(IpKey::checked_next) == Some(from);
        let count = from.inclusive_cardinality(to)?;
        if before {
            self.result.before = range_merge::add(self.result.before, count)?;
            if !adjacent || !self.last_before {
                self.before_intervals = increment(self.before_intervals, "before feed intervals")?;
            }
        }
        if after {
            self.result.after = range_merge::add(self.result.after, count)?;
            if !adjacent || !self.last_after {
                self.after_intervals = increment(self.after_intervals, "after feed intervals")?;
            }
        }
        match (before, after) {
            (true, true) => {
                self.result.unchanged = range_merge::add(self.result.unchanged, count)?;
            }
            (true, false) => {
                self.result.removed = range_merge::add(self.result.removed, count)?;
            }
            (false, true) => self.result.added = range_merge::add(self.result.added, count)?,
            (false, false) => {}
        }
        self.last_to = Some(to);
        self.last_before = before;
        self.last_after = after;
        Ok(())
    }

    fn finish(self) -> Result<ScannedComparison> {
        let before = range_merge::add(self.result.unchanged, self.result.removed)?;
        let after = range_merge::add(self.result.unchanged, self.result.added)?;
        if before != self.result.before
            || after != self.result.after
            || self.result.changed != Cardinality129::ZERO
            || (self.after_intervals == 0) != (self.result.after == Cardinality129::ZERO)
        {
            return Err(Error::Corrupt("feed merge counters do not balance"));
        }
        Ok(ScannedComparison {
            comparison: self.result,
            before_intervals: self.before_intervals,
            after_intervals: self.after_intervals,
        })
    }
}

fn increment(value: u64, context: &'static str) -> Result<u64> {
    value
        .checked_add(1)
        .ok_or_else(|| Error::arithmetic_overflow(context))
}

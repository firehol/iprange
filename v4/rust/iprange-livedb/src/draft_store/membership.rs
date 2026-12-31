//! Draft-owned membership interning and refcount finalization.

use crate::cancellation::CancellationToken;
use crate::contract::{MembershipOperation, ValueKind};
use crate::error::{Error, Result};
use crate::feed::FeedEntry;
use crate::key::{IpKey, Ipv4Key, Ipv6Key};
use crate::membership_delta;
use crate::membership_dictionary::{self, Interned, Operand, State};
use crate::range_mutation;

use super::DraftStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MembershipHandle {
    id: u32,
    word_count: u32,
}

impl MembershipHandle {
    pub(crate) const fn empty() -> Self {
        Self {
            id: 0,
            word_count: 0,
        }
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.id == 0
    }

    pub(super) const fn stored(self) -> (u32, u32) {
        (self.id, self.word_count)
    }
}

impl From<Interned> for MembershipHandle {
    fn from(value: Interned) -> Self {
        Self {
            id: value.id,
            word_count: value.word_count,
        }
    }
}

impl DraftStore<'_> {
    pub(crate) fn add_feed_to_membership(
        &mut self,
        base: MembershipHandle,
        feed: FeedEntry,
    ) -> Result<MembershipHandle> {
        let (base_id, base_words) = base.stored();
        let mut state = self.membership_state();
        let interned = membership_dictionary::intern_added_bit(
            self, &mut state, base_id, base_words, feed.index,
        )?;
        self.track_new_membership(&interned)?;
        self.store_membership_state(state);
        Ok(interned.into())
    }

    pub(crate) fn intern_membership<W>(&mut self, words: &W) -> Result<Interned>
    where
        W: membership_dictionary::Words<Self>,
    {
        let mut state = self.membership_state();
        let interned = membership_dictionary::intern(self, &mut state, words)?;
        self.track_new_membership(&interned)?;
        self.store_membership_state(state);
        Ok(interned)
    }

    pub(crate) fn apply_membership_v4(
        &mut self,
        from: Ipv4Key,
        to: Ipv4Key,
        membership: MembershipHandle,
        operation: MembershipOperation,
    ) -> Result<bool> {
        self.apply_membership_handle(from, to, membership, operation)
    }

    pub(crate) fn apply_membership_v6(
        &mut self,
        from: Ipv6Key,
        to: Ipv6Key,
        membership: MembershipHandle,
        operation: MembershipOperation,
    ) -> Result<bool> {
        self.apply_membership_handle(from, to, membership, operation)
    }

    fn apply_membership_handle<K: IpKey>(
        &mut self,
        from: K,
        to: K,
        membership: MembershipHandle,
        operation: MembershipOperation,
    ) -> Result<bool> {
        let (membership_id, word_count) = membership.stored();
        self.apply_membership(
            from,
            to,
            Operand::Stored(membership_id, word_count),
            operation,
            &mut || Ok(()),
        )
    }

    pub(crate) fn delete_current_feed_membership(&mut self, feed: FeedEntry) -> Result<()> {
        self.delete_current_feed_membership_cancellable(feed, &mut || Ok(()))
    }

    pub(crate) fn delete_current_feed_membership_cancellable<F>(
        &mut self,
        feed: FeedEntry,
        checkpoint: &mut F,
    ) -> Result<()>
    where
        F: FnMut() -> Result<()>,
    {
        checkpoint()?;
        let member = self.add_feed_to_membership(MembershipHandle::empty(), feed)?;
        let (member_id, member_words) = member.stored();
        match self.draft.meta.address_family {
            crate::contract::AddressFamily::Ipv4 => {
                self.apply_membership(
                    Ipv4Key::MIN,
                    Ipv4Key::MAX,
                    Operand::Stored(member_id, member_words),
                    MembershipOperation::Difference,
                    checkpoint,
                )?;
            }
            crate::contract::AddressFamily::Ipv6 => {
                self.apply_membership(
                    Ipv6Key::MIN,
                    Ipv6Key::MAX,
                    Operand::Stored(member_id, member_words),
                    MembershipOperation::Difference,
                    checkpoint,
                )?;
            }
        }
        checkpoint()?;
        self.remove_current_feed(feed)
    }

    pub(crate) fn selected_membership_bits(
        &self,
        id: u32,
        indexes: &[u32],
        output: &mut [u8],
        cancellation: &CancellationToken,
    ) -> Result<()> {
        membership_dictionary::contains_indexes(
            self,
            self.draft.meta.membership_id_root,
            id,
            indexes,
            output,
            cancellation,
        )
    }

    #[inline(always)]
    pub(super) fn track_membership_refcount(&mut self, id: u32, change: i64) -> Result<()> {
        if self.draft.meta.value_kind == ValueKind::Membership {
            self.track_membership_owner_refcount(id, change)
        } else {
            Ok(())
        }
    }

    #[inline(always)]
    pub(super) fn track_membership_owner_refcount(&mut self, id: u32, change: i64) -> Result<()> {
        crate::work::membership_refcount_batch(u64::from(id != 0));
        let mut root = self.draft.membership_delta_root;
        let mut pending = self.draft.membership_delta_pending;
        let result = membership_delta::track_buffered(self, &mut root, &mut pending, id, change);
        self.draft.membership_delta_root = root;
        self.draft.membership_delta_pending = pending;
        result
    }

    fn apply_owner_change(
        &mut self,
        state: &mut State,
        delta: membership_delta::Delta,
        small: bool,
    ) -> Result<()> {
        let id = delta.id;
        let current = self.draft.proof.counts.get(id);
        if small && delta.change != 0 && u64::from(id) < self.draft.base.membership_id_limit {
            let base = membership_dictionary::stored_count(self, state.id_root, id)?;
            if base != 0 {
                let next =
                    membership_dictionary::changed_refcount(current.unwrap_or(base), delta.change)?;
                if next != 0
                    && self
                        .draft
                        .proof
                        .counts
                        .set(id, if next == base { 0 } else { next })
                {
                    return Ok(());
                }
            }
        }
        if current.is_some() && delta.change != 0 {
            self.draft.proof.counts.set(id, 0);
        }
        membership_dictionary::apply_effective_delta(self, state, delta, current)
    }

    pub(super) fn finish_membership_deltas_with_checkpoint<F>(
        &mut self,
        checkpoint: &mut F,
    ) -> Result<()>
    where
        F: FnMut() -> Result<()>,
    {
        if !matches!(
            self.draft.meta.value_kind,
            ValueKind::Membership | ValueKind::Structured
        ) {
            return require_empty_delta(
                self.draft.membership_delta_root,
                self.draft.membership_delta_pending,
            );
        }
        let mut root = self.draft.membership_delta_root;
        let mut pending = self.draft.membership_delta_pending;
        let mut state = self.membership_state();
        if state.hash_root == 1
            && self.draft.changed
            && !self
                .draft
                .cache
                .as_ref()
                .is_some_and(|c| c.supports(state.entry_count))
        {
            membership_dictionary::ensure_reverse(self, &mut state, false)?;
            self.store_membership_state(state);
        }
        if root == 0 {
            if pending.is_empty() {
                return Ok(());
            }
            // Preserve tree drain order without allocating a scratch page.
            for delta in pending.ordered() {
                checkpoint()?;
                self.apply_owner_change(&mut state, delta, true)?;
            }
        } else {
            let flushed = membership_delta::flush(self, &mut root, &mut pending);
            self.draft.membership_delta_root = root;
            self.draft.membership_delta_pending = pending;
            flushed?;
            let mut deltas = membership_delta::Drain::new(self, root)?;
            while let Some(delta) = deltas.next(self)? {
                checkpoint()?;
                self.apply_owner_change(&mut state, delta, false)?;
            }
        }
        self.draft.membership_delta_root = 0;
        self.draft.membership_delta_pending = membership_delta::Pending::new();
        self.store_membership_state(state);
        if state.hash_root == 1 {
            if let Some(cache) = self.draft.cache.as_mut() {
                cache.trim(checkpoint)?;
            }
        }
        let owner_count = match self.draft.meta.value_kind {
            ValueKind::Membership => self.draft.meta.range_record_count,
            ValueKind::Structured => self.draft.meta.structure_entry_count,
            ValueKind::Direct => 0,
        };
        if self.draft.meta.membership_entry_count > owner_count {
            return Err(Error::Corrupt(
                "membership dictionary exceeds its owner count",
            ));
        }
        require_empty_delta(
            self.draft.membership_delta_root,
            self.draft.membership_delta_pending,
        )
    }

    fn membership_state(&self) -> State {
        State {
            id_root: self.draft.meta.membership_id_root,
            hash_root: self.draft.meta.membership_hash_root,
            used_root: self.draft.meta.membership_used_root,
            entry_count: self.draft.meta.membership_entry_count,
            id_limit: self.draft.meta.membership_id_limit,
        }
    }

    fn store_membership_state(&mut self, state: State) {
        self.draft.meta.membership_id_root = state.id_root;
        self.draft.meta.membership_hash_root = state.hash_root;
        self.draft.meta.membership_used_root = state.used_root;
        self.draft.meta.membership_entry_count = state.entry_count;
        self.draft.meta.membership_id_limit = state.id_limit;
    }

    fn track_new_membership(&mut self, interned: &Interned) -> Result<()> {
        if !interned.created {
            return Ok(());
        }
        self.track_membership_owner_refcount(interned.id, 0)
    }

    pub(crate) fn apply_feed<K: IpKey>(
        &mut self,
        from: K,
        to: K,
        bit: u32,
        operation: MembershipOperation,
    ) -> Result<bool> {
        self.apply_membership(from, to, Operand::Feed(bit), operation, &mut || Ok(()))
    }

    fn apply_membership<K: IpKey, F>(
        &mut self,
        from: K,
        to: K,
        operand: Operand,
        operation: MembershipOperation,
        checkpoint: &mut F,
    ) -> Result<bool>
    where
        F: FnMut() -> Result<()>,
    {
        let mut root = self.draft.meta.range_root;
        let mut count = self.draft.meta.range_record_count;
        let changed =
            range_mutation::transform(self, &mut root, &mut count, from, to, |store, current| {
                checkpoint()?;
                store.combine_operand(current.unwrap_or(0), operand, operation)
            })?;
        self.draft.meta.range_root = root;
        self.draft.meta.range_record_count = count;
        self.draft.changed |= changed;
        Ok(changed)
    }

    pub(super) fn combine_memberships(
        &mut self,
        current: u32,
        supplied: u32,
        supplied_words: u32,
        operation: MembershipOperation,
    ) -> Result<Option<u32>> {
        self.combine_operand(
            current,
            Operand::Stored(supplied, supplied_words),
            operation,
        )
    }

    fn combine_operand(
        &mut self,
        current: u32,
        operand: Operand,
        operation: MembershipOperation,
    ) -> Result<Option<u32>> {
        let mut state = self.membership_state();
        let interned =
            membership_dictionary::combine_operand(self, &mut state, current, operand, operation)?;
        self.track_new_membership(&interned)?;
        self.store_membership_state(state);
        Ok((interned.id != 0).then_some(interned.id))
    }
}

impl range_mutation::RangeStore for DraftStore<'_> {
    fn range_record_added(&mut self, value: u32) -> Result<()> {
        match self.draft.meta.value_kind {
            ValueKind::Membership => self.track_membership_refcount(value, 1),
            ValueKind::Structured => self.track_structure_refcount(value, 1),
            ValueKind::Direct => Ok(()),
        }
    }

    fn range_record_removed(&mut self, value: u32) -> Result<()> {
        match self.draft.meta.value_kind {
            ValueKind::Membership => self.track_membership_refcount(value, -1),
            ValueKind::Structured => self.track_structure_refcount(value, -1),
            ValueKind::Direct => Ok(()),
        }
    }
}

fn require_empty_delta(root: u32, pending: membership_delta::Pending) -> Result<()> {
    if root == 0 && pending.is_empty() {
        Ok(())
    } else {
        Err(Error::Corrupt(
            "transaction contains unexpected membership refcount state",
        ))
    }
}

impl DraftStore<'_> {
    pub(crate) fn enable_ram_membership(&mut self, cancel: &CancellationToken) -> Result<()> {
        if self.draft.changed {
            return Err(Error::WrongState("select indexing before editing"));
        }
        let meta = self.draft.meta;
        if !crate::fixed_tree::RetiringStore::reserve_reverse(self, meta.membership_entry_count)? {
            return Err(Error::BudgetExceeded(
                "membership cache too small for conversion",
            ));
        }
        if meta.ram_membership() {
            return Ok(());
        }
        if meta.membership_hash_root != 0 {
            membership_dictionary::retire_reverse(self, meta.membership_hash_root, cancel)?;
        }
        self.draft.meta.membership_hash_root = 1;
        self.draft.changed = true;
        Ok(())
    }
}

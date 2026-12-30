//! Borrowed logical access to one selected mapped generation.

use crate::contract::{AddressFamily, MetaV4, ValueKind};
use crate::error::{Error, Result};
use crate::feed::{FeedEntry, FeedName};
use crate::feed_catalog::{self, FeedCursor};
use crate::feed_range_cursor::{FeedRangeCursorV4, FeedRangeCursorV6};
use crate::immutable_output::OutputSpec;
use crate::key::{IpKey, Ipv4Key, Ipv6Key};
use crate::mapping::Mapping;
use crate::membership_view::{self, MembershipView};
use crate::metadata;
use crate::process_identity::ProcessIdentity;
use crate::range_cursor::{
    DirectCursorV4, DirectCursorV6, MembershipCursorV4, MembershipCursorV6, RangeDirection,
};
use crate::range_tree;
use crate::structured_value::{
    self, NetworkEnrichmentV1CursorV4, NetworkEnrichmentV1CursorV6, NetworkEnrichmentV1View,
};

use super::{MembershipRangeCursor, MembershipToken, ReaderCursor, ReaderCursorItem};

/// Logical read capability over a selected generation owned elsewhere.
#[derive(Clone, Copy)]
pub(crate) struct GenerationReader<'a> {
    mapping: &'a Mapping,
    meta: MetaV4,
    owner_identity: Option<ProcessIdentity>,
}

impl<'a> GenerationReader<'a> {
    pub(crate) const fn new(
        mapping: &'a Mapping,
        meta: MetaV4,
        owner_identity: Option<ProcessIdentity>,
    ) -> Self {
        Self {
            mapping,
            meta,
            owner_identity,
        }
    }

    pub(crate) fn release_resident_pages(self) {
        self.mapping.release_range(0, self.mapping.len());
    }

    pub(crate) fn output_spec(self) -> OutputSpec {
        OutputSpec {
            address_family: self.meta.address_family,
            value_kind: self.meta.value_kind,
            structure_kind: self
                .meta
                .structure_kind()
                .expect("bootstrap rejects unsupported structures"),
            value_tag: self.meta.value_tag,
            database_id: self.meta.database_id,
            transaction_id: self.meta.txn_id,
            commit_nonce: self.meta.commit_nonce,
            feed_index_limit: self.meta.feed_index_limit,
        }
    }

    pub(crate) fn lookup_direct_v4(self, address: Ipv4Key) -> Result<Option<u32>> {
        self.require_direct(AddressFamily::Ipv4)?;
        range_tree::lookup(self.mapping, &self.meta, address)
    }

    pub(crate) fn lookup_direct_v6(self, address: Ipv6Key) -> Result<Option<u32>> {
        self.require_direct(AddressFamily::Ipv6)?;
        range_tree::lookup(self.mapping, &self.meta, address)
    }

    pub(crate) fn direct_cursor_v4(self, direction: RangeDirection) -> Result<DirectCursorV4<'a>> {
        self.require_direct(AddressFamily::Ipv4)?;
        DirectCursorV4::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn direct_cursor_v6(self, direction: RangeDirection) -> Result<DirectCursorV6<'a>> {
        self.require_direct(AddressFamily::Ipv6)?;
        DirectCursorV6::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn membership_cursor_v4(
        self,
        direction: RangeDirection,
    ) -> Result<MembershipCursorV4<'a>> {
        membership_view::require_kind(&self.meta, AddressFamily::Ipv4)?;
        MembershipCursorV4::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn membership_cursor_v6(
        self,
        direction: RangeDirection,
    ) -> Result<MembershipCursorV6<'a>> {
        membership_view::require_kind(&self.meta, AddressFamily::Ipv6)?;
        MembershipCursorV6::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn lookup_feed(self, name: &str) -> Result<Option<FeedEntry>> {
        let name = FeedName::new(name)?;
        self.lookup_feed_name(&name)
    }

    pub(crate) fn lookup_feed_name(self, name: &FeedName) -> Result<Option<FeedEntry>> {
        feed_catalog::require_membership(&self.meta)?;
        feed_catalog::lookup(self.mapping, &self.meta, name)
    }

    pub(crate) fn lookup_feed_index(self, index: u32) -> Result<Option<FeedEntry>> {
        feed_catalog::require_membership(&self.meta)?;
        feed_catalog::lookup_index(self.mapping, &self.meta, index)
    }

    pub(crate) fn feed_cursor(self) -> Result<FeedCursor<'a>> {
        feed_catalog::require_membership(&self.meta)?;
        FeedCursor::new(self.mapping, &self.meta, self.owner_identity)
    }

    pub(crate) fn feed_range_cursor_v4(
        self,
        name: &str,
        direction: RangeDirection,
    ) -> Result<FeedRangeCursorV4<'a>> {
        self.require_membership_family(AddressFamily::Ipv4)?;
        let feed = self.require_feed(name)?;
        FeedRangeCursorV4::new(
            self.mapping,
            &self.meta,
            feed.index,
            direction,
            self.owner_identity,
        )
    }

    pub(crate) fn feed_range_cursor_v6(
        self,
        name: &str,
        direction: RangeDirection,
    ) -> Result<FeedRangeCursorV6<'a>> {
        self.require_membership_family(AddressFamily::Ipv6)?;
        let feed = self.require_feed(name)?;
        FeedRangeCursorV6::new(
            self.mapping,
            &self.meta,
            feed.index,
            direction,
            self.owner_identity,
        )
    }

    pub(crate) fn lookup_membership_v4(
        self,
        address: Ipv4Key,
    ) -> Result<Option<MembershipView<'a>>> {
        membership_view::lookup_v4(self.mapping, &self.meta, address, self.owner_identity)
    }

    pub(crate) fn lookup_membership_v6(
        self,
        address: Ipv6Key,
    ) -> Result<Option<MembershipView<'a>>> {
        membership_view::lookup_v6(self.mapping, &self.meta, address, self.owner_identity)
    }

    pub(crate) fn lookup_network_enrichment_v1_v4(
        self,
        address: Ipv4Key,
    ) -> Result<Option<NetworkEnrichmentV1View<'a>>> {
        structured_value::lookup_v4(self.mapping, &self.meta, address, self.owner_identity)
    }

    pub(crate) fn lookup_network_enrichment_v1_v6(
        self,
        address: Ipv6Key,
    ) -> Result<Option<NetworkEnrichmentV1View<'a>>> {
        structured_value::lookup_v6(self.mapping, &self.meta, address, self.owner_identity)
    }

    pub(crate) fn network_enrichment_v1_cursor_v4(
        self,
        direction: RangeDirection,
    ) -> Result<NetworkEnrichmentV1CursorV4<'a>> {
        NetworkEnrichmentV1CursorV4::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn network_enrichment_v1_cursor_v6(
        self,
        direction: RangeDirection,
    ) -> Result<NetworkEnrichmentV1CursorV6<'a>> {
        NetworkEnrichmentV1CursorV6::new(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn membership_ranges<K: IpKey>(self) -> Result<MembershipRangeCursor<'a, K>> {
        self.require_membership_family(K::FAMILY)?;
        MembershipRangeCursor::new(self.mapping, &self.meta, self.owner_identity)
    }

    pub(crate) fn membership(self, token: MembershipToken) -> Result<MembershipView<'a>> {
        membership_view::by_id(self.mapping, &self.meta, token.id(), self.owner_identity)
    }

    pub(crate) fn metadata_json_len(self) -> Option<u64> {
        (self.meta.metadata_root != 0).then_some(self.meta.metadata_uncompressed_len)
    }

    pub(crate) fn membership_entry_count(self) -> u64 {
        self.meta.membership_entry_count
    }

    pub(crate) fn read_metadata_json(self, output: &mut [u8]) -> Result<Option<usize>> {
        metadata::read(self.mapping, &self.meta, output)
    }

    pub(crate) fn metadata_json(self) -> Result<Option<Vec<u8>>> {
        metadata::read_vec(self.mapping, &self.meta)
    }

    pub(crate) fn open_direct_state(self, direction: RangeDirection) -> Result<ReaderCursor> {
        ReaderCursor::direct(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn open_membership_state(self, direction: RangeDirection) -> Result<ReaderCursor> {
        ReaderCursor::membership(self.mapping, &self.meta, direction, self.owner_identity)
    }

    pub(crate) fn open_network_enrichment_v1_state(
        self,
        direction: RangeDirection,
    ) -> Result<ReaderCursor> {
        ReaderCursor::network_enrichment_v1(
            self.mapping,
            &self.meta,
            direction,
            self.owner_identity,
        )
    }

    pub(crate) fn open_feed_state(
        self,
        name: &str,
        direction: RangeDirection,
    ) -> Result<ReaderCursor> {
        let feed = self.require_feed(name)?;
        ReaderCursor::feed(
            self.mapping,
            &self.meta,
            feed.index,
            direction,
            self.owner_identity,
        )
    }

    pub(crate) fn cursor_next(self, cursor: &mut ReaderCursor) -> Result<Option<ReaderCursorItem>> {
        cursor.next(self.mapping)
    }

    pub(crate) fn cursor_seek_v4(self, cursor: &mut ReaderCursor, target: Ipv4Key) -> Result<()> {
        cursor.seek_v4(self.mapping, target)
    }

    pub(crate) fn cursor_seek_v6(self, cursor: &mut ReaderCursor, target: Ipv6Key) -> Result<()> {
        cursor.seek_v6(self.mapping, target)
    }

    pub(crate) fn membership_token_v4(self, address: Ipv4Key) -> Result<Option<MembershipToken>> {
        Ok(self
            .lookup_membership_v4(address)?
            .map(|view| MembershipToken::new(view.id())))
    }

    pub(crate) fn membership_token_v6(self, address: Ipv6Key) -> Result<Option<MembershipToken>> {
        Ok(self
            .lookup_membership_v6(address)?
            .map(|view| MembershipToken::new(view.id())))
    }

    fn require_direct(self, family: AddressFamily) -> Result<()> {
        if self.meta.value_kind != ValueKind::Direct {
            return Err(Error::WrongValueKind(
                "direct lookup requires a direct-value database",
            ));
        }
        if self.meta.address_family != family {
            return Err(Error::WrongAddressFamily(
                "lookup address family does not match the database",
            ));
        }
        Ok(())
    }

    fn require_membership_family(self, family: AddressFamily) -> Result<()> {
        feed_catalog::require_membership(&self.meta)?;
        if self.meta.address_family != family {
            return Err(Error::WrongAddressFamily(
                "feed cursor address family does not match the database",
            ));
        }
        Ok(())
    }

    fn require_feed(self, name: &str) -> Result<FeedEntry> {
        let name = FeedName::new(name)?;
        self.lookup_feed_name(&name)?.ok_or(Error::NameNotFound)
    }
}

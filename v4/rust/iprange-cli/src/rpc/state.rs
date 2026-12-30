//! Connection-owned reader and cursor state for the read-only methods.

use std::collections::{HashMap, VecDeque};
use std::io;

use iprange_livedb::error::{Error, Result};
use iprange_livedb::{
    CloseOutcome, DatabaseInfo, DirectCursorV4, DirectCursorV6, FeedCursor, FeedRangeCursorV4,
    FeedRangeCursorV6, ImmutableReader, Ipv4Key, Ipv6Key, LiveReader, MembershipQuery,
    NetworkEnrichmentV1CursorV4, NetworkEnrichmentV1CursorV6, NetworkEnrichmentV1View,
    RangeDirection, ReaderCloseResult,
};

/// Reader modes that can be attached to one connection-local handle.
///
/// Both variants expose the same semantic reader operations. Delegation here
/// keeps handlers mode-neutral while retaining the SDK's distinct immutable
/// and registered-live ownership and close behavior.
pub enum ReaderValue {
    Immutable(ImmutableReader),
    Live(LiveReader),
}

impl ReaderValue {
    pub fn info(&self) -> Result<DatabaseInfo> {
        match self {
            Self::Immutable(reader) => Ok(reader.info()),
            Self::Live(reader) => reader.info(),
        }
    }

    pub fn lookup_direct_v4(&self, address: Ipv4Key) -> Result<Option<u32>> {
        match self {
            Self::Immutable(reader) => reader.lookup_direct_v4(address),
            Self::Live(reader) => reader.lookup_direct_v4(address),
        }
    }

    pub fn lookup_direct_v6(&self, address: Ipv6Key) -> Result<Option<u32>> {
        match self {
            Self::Immutable(reader) => reader.lookup_direct_v6(address),
            Self::Live(reader) => reader.lookup_direct_v6(address),
        }
    }

    pub fn direct_cursor_v4(&self, direction: RangeDirection) -> Result<DirectCursorV4<'_>> {
        match self {
            Self::Immutable(reader) => reader.direct_cursor_v4(direction),
            Self::Live(reader) => reader.direct_cursor_v4(direction),
        }
    }

    pub fn direct_cursor_v6(&self, direction: RangeDirection) -> Result<DirectCursorV6<'_>> {
        match self {
            Self::Immutable(reader) => reader.direct_cursor_v6(direction),
            Self::Live(reader) => reader.direct_cursor_v6(direction),
        }
    }

    pub fn feed_cursor(&self) -> Result<FeedCursor<'_>> {
        match self {
            Self::Immutable(reader) => reader.feed_cursor(),
            Self::Live(reader) => reader.feed_cursor(),
        }
    }

    pub fn feed_range_cursor_v4(
        &self,
        name: &str,
        direction: RangeDirection,
    ) -> Result<FeedRangeCursorV4<'_>> {
        match self {
            Self::Immutable(reader) => reader.feed_range_cursor_v4(name, direction),
            Self::Live(reader) => reader.feed_range_cursor_v4(name, direction),
        }
    }

    pub fn feed_range_cursor_v6(
        &self,
        name: &str,
        direction: RangeDirection,
    ) -> Result<FeedRangeCursorV6<'_>> {
        match self {
            Self::Immutable(reader) => reader.feed_range_cursor_v6(name, direction),
            Self::Live(reader) => reader.feed_range_cursor_v6(name, direction),
        }
    }

    pub fn lookup_network_enrichment_v1_v4(
        &self,
        address: Ipv4Key,
    ) -> Result<Option<NetworkEnrichmentV1View<'_>>> {
        match self {
            Self::Immutable(reader) => reader.lookup_network_enrichment_v1_v4(address),
            Self::Live(reader) => reader.lookup_network_enrichment_v1_v4(address),
        }
    }

    pub fn lookup_network_enrichment_v1_v6(
        &self,
        address: Ipv6Key,
    ) -> Result<Option<NetworkEnrichmentV1View<'_>>> {
        match self {
            Self::Immutable(reader) => reader.lookup_network_enrichment_v1_v6(address),
            Self::Live(reader) => reader.lookup_network_enrichment_v1_v6(address),
        }
    }

    pub fn network_enrichment_v1_cursor_v4(
        &self,
        direction: RangeDirection,
    ) -> Result<NetworkEnrichmentV1CursorV4<'_>> {
        match self {
            Self::Immutable(reader) => reader.network_enrichment_v1_cursor_v4(direction),
            Self::Live(reader) => reader.network_enrichment_v1_cursor_v4(direction),
        }
    }

    pub fn network_enrichment_v1_cursor_v6(
        &self,
        direction: RangeDirection,
    ) -> Result<NetworkEnrichmentV1CursorV6<'_>> {
        match self {
            Self::Immutable(reader) => reader.network_enrichment_v1_cursor_v6(direction),
            Self::Live(reader) => reader.network_enrichment_v1_cursor_v6(direction),
        }
    }

    pub fn membership_query(&self) -> Result<MembershipQuery<'_>> {
        match self {
            Self::Immutable(reader) => reader.membership_query(),
            Self::Live(reader) => reader.membership_query(),
        }
    }

    pub fn metadata_json(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Immutable(reader) => reader.metadata_json(),
            Self::Live(reader) => reader.metadata_json(),
        }
    }

    /// Close only a registered live reader. Immutable readers have no
    /// registration lease and are dropped by the connection map.
    pub fn close_live(&mut self) -> Result<Option<ReaderCloseResult>> {
        match self {
            Self::Immutable(_) => Ok(None),
            Self::Live(reader) => reader.close().map(Some),
        }
    }
}

/// One canonical address checkpoint used to re-open and seek a cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorPoint {
    V4(u32),
    V6(u128),
}

/// The method family that owns a cursor. Handles from one family are not
/// accepted by the other family's next/close methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Feeds,
    Ranges,
}

/// Logical view represented by a cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorView {
    Direct,
    Structured,
    Feed { name: String },
}

/// Cursor progression state. Public Rust cursors borrow their reader, so
/// the connection retains the semantic checkpoint and each `next` operation
/// opens a fresh cursor and seeks to it. This keeps every response bounded.
#[derive(Clone, Debug)]
pub struct CursorValue {
    pub kind: CursorKind,
    pub reader: String,
    pub view: CursorView,
    pub reverse: bool,
    pub point: Option<CursorPoint>,
    pub last_feed_index: Option<u32>,
    pub batch_size: usize,
    pub exhausted: bool,
}

/// Maximum closed-handle tombstones retained per handle family.
///
/// Closed handles are kept so a later operation can distinguish a
/// closed handle from a totally unknown one (`handle_closed` /
/// `cursor_closed`). The maps stay bounded with FIFO eviction: when
/// the cap is exceeded the oldest tombstone is dropped, so a closed
/// handle evicted from the bound answers as unknown (`handle_not_found`
/// / `cursor_not_found`) - the spec permits this, and handles are
/// random 128-bit values never reused, so an evicted tombstone cannot
/// collide with a live handle. The bound is small under `cfg(test)` so
/// the eviction path is exercised cheaply; production keeps 1024 per
/// family.
#[cfg(not(test))]
const CLOSED_TOMBSTONE_CAP: usize = 1024;
#[cfg(test)]
const CLOSED_TOMBSTONE_CAP: usize = 8;

/// One shutdown close target. Probes exist only in test builds so
/// close_all's sort can be observed without a live database.
enum ShutdownClose {
    Reader(ReaderValue),
    #[cfg(test)]
    Probe(std::sync::Arc<std::sync::Mutex<Vec<String>>>),
}

/// Mutable per-connection resources. Closed handles are retained as
/// tombstones so subsequent use can distinguish a closed handle from an
/// unknown one; tombstones do not count against active limits and are
/// FIFO-evicted above `CLOSED_TOMBSTONE_CAP` per family.
#[derive(Default)]
pub struct ConnectionState {
    pub readers: HashMap<String, ReaderValue>,
    /// The `reader.open` source pathname of every live reader handle.
    ///
    /// Kept so a file-delivery output (metadata, exports over a handle)
    /// can refuse a destination that resolves to the file backing an
    /// open reader: the v1 contract never modifies input files. The map
    /// is bounded by `reader.open`'s `READER_LIMIT` and every close
    /// removes its entry. Each entry carries the main and sidecar file
    /// identities captured at open (path plus device/inode), so a
    /// reader whose source pathname or sidecar was renamed is still
    /// refused (same-file guard).
    pub reader_paths: HashMap<String, crate::rpc::handlers::output::SourceIdentities>,
    pub closed_readers: HashMap<String, ()>,
    pub cursors: HashMap<String, CursorValue>,
    pub closed_cursors: HashMap<String, ()>,
    /// FIFO order of closed-reader tombstones for bounded eviction.
    closed_reader_order: VecDeque<String>,
    /// FIFO order of closed-cursor tombstones for bounded eviction.
    closed_cursor_order: VecDeque<String>,
    /// Shutdown-order probes. Production builds omit the field. Tests
    /// insert handles here so close_all's one sort is observable
    /// without opening a live database.
    #[cfg(test)]
    close_probes: Vec<(String, std::sync::Arc<std::sync::Mutex<Vec<String>>>)>,
}

impl ConnectionState {
    /// Record one closed reader handle as a bounded FIFO tombstone.
    pub fn record_closed_reader(&mut self, handle: String) {
        record_closed(
            &mut self.closed_readers,
            &mut self.closed_reader_order,
            handle,
        );
    }

    /// Record one closed cursor handle as a bounded FIFO tombstone.
    pub fn record_closed_cursor(&mut self, handle: String) {
        record_closed(
            &mut self.closed_cursors,
            &mut self.closed_cursor_order,
            handle,
        );
    }

    /// Transport-shutdown cleanup: drop every cursor checkpoint and
    /// close each registered live reader in deterministic handle
    /// order (immutable readers have no registration lease and need no
    /// close). Returns one entry per live reader whose close failed
    /// outright or finished incomplete, so the caller can report an
    /// incomplete transport shutdown; closed tombstones are cleared
    /// with the connection state.
    pub fn close_all(&mut self) -> Vec<(String, Error)> {
        self.cursors.clear();
        self.closed_cursors.clear();
        self.closed_cursor_order.clear();
        self.reader_paths.clear();
        let mut readers: Vec<(String, ShutdownClose)> = self
            .readers
            .drain()
            .map(|(handle, reader)| (handle, ShutdownClose::Reader(reader)))
            .collect();
        // HashMap iteration order is not deterministic; close in
        // sorted handle order so shutdown never depends on hashing.
        // Test probes join this same list before the one sort.
        #[cfg(test)]
        readers.extend(
            self.close_probes
                .drain(..)
                .map(|(handle, order)| (handle, ShutdownClose::Probe(order))),
        );
        readers.sort_by(|left, right| left.0.cmp(&right.0));
        let mut failures = Vec::new();
        for (handle, item) in readers {
            match item {
                ShutdownClose::Reader(mut reader) => match reader.close_live() {
                    Ok(Some(result))
                        if result.outcome != CloseOutcome::Closed || result.cause.is_some() =>
                    {
                        let cause = result.cause.unwrap_or_else(|| {
                            Error::Io(io::Error::new(
                                io::ErrorKind::Other,
                                "live reader close is incomplete",
                            ))
                        });
                        failures.push((handle, cause));
                    }
                    Ok(_) => {}
                    Err(error) => failures.push((handle, error)),
                },
                #[cfg(test)]
                ShutdownClose::Probe(order) => {
                    order.lock().expect("close probe").push(handle);
                }
            }
        }
        self.closed_readers.clear();
        self.closed_reader_order.clear();
        failures
    }
}

/// Insert one tombstone and FIFO-evict the oldest entry of the family
/// when the bound is exceeded.
fn record_closed(map: &mut HashMap<String, ()>, order: &mut VecDeque<String>, handle: String) {
    map.insert(handle.clone(), ());
    order.push_back(handle);
    while order.len() > CLOSED_TOMBSTONE_CAP {
        if let Some(oldest) = order.pop_front() {
            map.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(value: u64) -> String {
        format!("{value:032x}")
    }

    #[test]
    fn closed_handle_tombstones_stay_within_the_bound() {
        let mut state = ConnectionState::default();
        for index in 0..CLOSED_TOMBSTONE_CAP + 1 {
            state.record_closed_reader(handle(index as u64));
            state.record_closed_cursor(handle(index as u64));
        }
        assert!(state.closed_readers.len() <= CLOSED_TOMBSTONE_CAP);
        assert!(state.closed_cursors.len() <= CLOSED_TOMBSTONE_CAP);
        // The oldest tombstone of each family was FIFO-evicted; every
        // handle inside the bound survives.
        assert!(!state.closed_readers.contains_key(&handle(0)));
        assert!(!state.closed_cursors.contains_key(&handle(0)));
        assert!(state
            .closed_readers
            .contains_key(&handle(CLOSED_TOMBSTONE_CAP as u64)));
        assert!(state
            .closed_cursors
            .contains_key(&handle(CLOSED_TOMBSTONE_CAP as u64)));
        // Re-registering handles never grows the maps past the bound.
        for index in 0..CLOSED_TOMBSTONE_CAP + 1 {
            state.record_closed_cursor(handle(index as u64));
        }
        assert!(state.closed_cursors.len() <= CLOSED_TOMBSTONE_CAP);
        // Shutdown clears tombstones and the eviction order.
        assert!(state.close_all().is_empty());
        assert!(state.closed_readers.is_empty());
        assert!(state.closed_cursors.is_empty());
    }

    #[test]
    fn close_all_closes_live_readers_in_sorted_handle_order() {
        // Inserted reverse-lexically. Without the shared sort, close
        // order is this insertion order and the assertion fails.
        let mut state = ConnectionState::default();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for handle in ["m", "a", "z"] {
            state
                .close_probes
                .push((handle.to_string(), std::sync::Arc::clone(&order)));
        }
        assert!(state.close_all().is_empty());
        assert_eq!(
            order.lock().expect("close order").as_slice(),
            ["a", "m", "z"]
        );
    }
}

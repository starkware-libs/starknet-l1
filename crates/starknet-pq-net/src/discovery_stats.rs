//! What the service's peer discovery did and holds (design §1.1, §1.5): the dials it made and
//! how they ended, the addresses it exchanged with peers, and the sizes of its address book and
//! of its connections by kind.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::message_stats::count_u64;

/// What a dial is for, which decides the slot its connection holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialKind {
    /// To a peer the node was given: its operator named it, or a caller added it.
    Given,
    /// To an address the book chose, into an outbound slot that carries everything.
    FullRelay,
    /// To an address the book chose, or to an anchor, into an outbound slot for blocks
    /// alone.
    BlocksOnly,
    /// A feeler connection, which tests an address of the book and holds no slot.
    Feeler,
}

impl DialKind {
    /// Every kind, in the order of the arrays of [`DiscoveryCounts`].
    pub const ALL: [Self; 4] = [Self::Given, Self::FullRelay, Self::BlocksOnly, Self::Feeler];

    /// The kind's name in reports.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Given => "given",
            Self::FullRelay => "full_relay",
            Self::BlocksOnly => "blocks_only",
            Self::Feeler => "feeler",
        }
    }

    /// The kind's place in [`Self::ALL`].
    const fn index(self) -> usize {
        match self {
            Self::Given => 0,
            Self::FullRelay => 1,
            Self::BlocksOnly => 2,
            Self::Feeler => 3,
        }
    }
}

/// The number of kinds of dial.
pub const NUM_DIAL_KINDS: usize = DialKind::ALL.len();

/// What the service holds at one moment, as it last reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoverySizes {
    /// Addresses in the new table of the address book.
    pub num_new_addresses: usize,
    /// Addresses in the tried table of the address book.
    pub num_tried_addresses: usize,
    /// Addresses that wait for the occupant of a tried slot to be tested.
    pub num_waiting_addresses: usize,
    /// Connections the node accepted, those whose preamble is not read yet included.
    pub num_inbound: usize,
    /// Connections the node dialed that carry everything, to given peers and to addresses of
    /// the book.
    pub num_full_relay_outbound: usize,
    /// Connections the node dialed for blocks alone.
    pub num_blocks_only_outbound: usize,
}

/// The figures of discovery: the sizes now, and counts since the service started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryCounts {
    pub sizes: DiscoverySizes,
    /// Dials started, at each kind's place in [`DialKind::ALL`].
    pub dials_started: [u64; NUM_DIAL_KINDS],
    /// Dials whose peer answered with a handshake the node took, by kind.
    pub dials_answered: [u64; NUM_DIAL_KINDS],
    /// Dials that failed, or whose peer left before a handshake the node took, by kind.
    pub dials_failed: [u64; NUM_DIAL_KINDS],
    /// Connections refused when they were accepted: from a banned address, or past a cap.
    pub num_inbound_refused: u64,
    /// Addresses in the `Addr` messages of peers whose handshake is done.
    pub num_addresses_received: u64,
    /// Those of them within the peer's allowance, which the node reported to its book.
    pub num_addresses_taken: u64,
    /// Those of them that the book did not hold and took.
    pub num_addresses_added: u64,
    /// Addresses the node told peers: in answers to `GetAddr`, forwarded, and its own.
    pub num_addresses_sent: u64,
    /// Announcements of the node's own address queued to a peer.
    pub num_self_announcements: u64,
}

/// The counters behind [`DiscoveryCounts`]: written by the service, read by whoever reports
/// them.
#[derive(Default)]
pub struct DiscoveryStats {
    num_new_addresses: AtomicU64,
    num_tried_addresses: AtomicU64,
    num_waiting_addresses: AtomicU64,
    num_inbound: AtomicU64,
    num_full_relay_outbound: AtomicU64,
    num_blocks_only_outbound: AtomicU64,
    dials_started: [AtomicU64; NUM_DIAL_KINDS],
    dials_answered: [AtomicU64; NUM_DIAL_KINDS],
    dials_failed: [AtomicU64; NUM_DIAL_KINDS],
    num_inbound_refused: AtomicU64,
    num_addresses_received: AtomicU64,
    num_addresses_taken: AtomicU64,
    num_addresses_added: AtomicU64,
    num_addresses_sent: AtomicU64,
    num_self_announcements: AtomicU64,
}

impl DiscoveryStats {
    /// What the service holds now.
    pub fn set_sizes(&self, sizes: DiscoverySizes) {
        let DiscoverySizes {
            num_new_addresses,
            num_tried_addresses,
            num_waiting_addresses,
            num_inbound,
            num_full_relay_outbound,
            num_blocks_only_outbound,
        } = sizes;
        for (gauge, size) in [
            (&self.num_new_addresses, num_new_addresses),
            (&self.num_tried_addresses, num_tried_addresses),
            (&self.num_waiting_addresses, num_waiting_addresses),
            (&self.num_inbound, num_inbound),
            (&self.num_full_relay_outbound, num_full_relay_outbound),
            (&self.num_blocks_only_outbound, num_blocks_only_outbound),
        ] {
            gauge.store(count_u64(size), Ordering::Relaxed);
        }
    }

    /// A dial of `kind` was started.
    pub fn record_dial_started(&self, kind: DialKind) {
        self.dials_started[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// The peer of a dial of `kind` answered with a handshake the node took.
    pub fn record_dial_answered(&self, kind: DialKind) {
        self.dials_answered[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// A dial of `kind` failed, or its peer left before a handshake the node took.
    pub fn record_dial_failed(&self, kind: DialKind) {
        self.dials_failed[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// A connection was refused when it was accepted.
    pub fn record_inbound_refused(&self) {
        self.num_inbound_refused.fetch_add(1, Ordering::Relaxed);
    }

    /// A peer's `Addr` held `num_received` addresses, of which the node reported the first
    /// `num_taken` to its book, which took `num_added` it did not hold.
    pub fn record_addresses_received(
        &self,
        num_received: usize,
        num_taken: usize,
        num_added: usize,
    ) {
        for (counter, num_addresses) in [
            (&self.num_addresses_received, num_received),
            (&self.num_addresses_taken, num_taken),
            (&self.num_addresses_added, num_added),
        ] {
            counter.fetch_add(count_u64(num_addresses), Ordering::Relaxed);
        }
    }

    /// The node queued an `Addr` of `num_addresses` to a peer.
    pub fn record_addresses_sent(&self, num_addresses: usize) {
        self.num_addresses_sent
            .fetch_add(count_u64(num_addresses), Ordering::Relaxed);
    }

    /// The node queued its own address to a peer.
    pub fn record_self_announcement(&self) {
        self.num_self_announcements.fetch_add(1, Ordering::Relaxed);
    }

    /// The figures now.
    pub fn snapshot(&self) -> DiscoveryCounts {
        let size = |gauge: &AtomicU64| {
            // A metric: a size past the platform's range, which no store gives, reads as its
            // largest value.
            usize::try_from(gauge.load(Ordering::Relaxed)).unwrap_or(usize::MAX)
        };
        let by_kind = |counters: &[AtomicU64; NUM_DIAL_KINDS]| {
            core::array::from_fn(|kind| counters[kind].load(Ordering::Relaxed))
        };
        DiscoveryCounts {
            sizes: DiscoverySizes {
                num_new_addresses: size(&self.num_new_addresses),
                num_tried_addresses: size(&self.num_tried_addresses),
                num_waiting_addresses: size(&self.num_waiting_addresses),
                num_inbound: size(&self.num_inbound),
                num_full_relay_outbound: size(&self.num_full_relay_outbound),
                num_blocks_only_outbound: size(&self.num_blocks_only_outbound),
            },
            dials_started: by_kind(&self.dials_started),
            dials_answered: by_kind(&self.dials_answered),
            dials_failed: by_kind(&self.dials_failed),
            num_inbound_refused: self.num_inbound_refused.load(Ordering::Relaxed),
            num_addresses_received: self.num_addresses_received.load(Ordering::Relaxed),
            num_addresses_taken: self.num_addresses_taken.load(Ordering::Relaxed),
            num_addresses_added: self.num_addresses_added.load(Ordering::Relaxed),
            num_addresses_sent: self.num_addresses_sent.load(Ordering::Relaxed),
            num_self_announcements: self.num_self_announcements.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
#[path = "discovery_stats_test.rs"]
mod discovery_stats_test;

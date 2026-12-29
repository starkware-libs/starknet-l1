//! Which addresses a network's nodes store and tell each other, and how they group them.

use crate::net_group::NetGroup;
use crate::peer_address::PeerAddress;

/// A network's rule for addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressPolicy {
    /// A network on the internet: only addresses the internet routes, grouped by range.
    Internet,
    /// A network whose nodes reach each other on loopback or private addresses, such as a
    /// development network on one machine or in one cluster. Every address that can be dialed
    /// is taken, and each is a group of its own: by range they would all be one group, and a
    /// node keeps one outbound peer per group.
    PrivateNetwork,
}

impl AddressPolicy {
    /// Whether a node stores `address` and tells its peers of it. No network takes an address
    /// that cannot be dialed.
    pub fn accepts(self, address: PeerAddress) -> bool {
        address.is_dialable()
            && match self {
                Self::Internet => address.is_routable(),
                Self::PrivateNetwork => true,
            }
    }

    /// The most of its address book, in percent, that a node tells a peer that asks for
    /// addresses. On the internet it is Bitcoin Core's 23, so that no one request reads the
    /// book. A private network has too few addresses for a share of them to be any, and no
    /// book worth hiding from its own nodes.
    pub const fn max_shared_percent(self) -> usize {
        match self {
            Self::Internet => 23,
            Self::PrivateNetwork => 100,
        }
    }

    /// Whether a node keeps the answer it gives a peer that asks for addresses, and gives
    /// the peers that ask later the same one, for about a day (Bitcoin Core's cache of its
    /// `addr` responses). On the internet it does: a peer that asked again and again, over
    /// as many connections as it liked, would otherwise read the whole book, and tell from
    /// the last-seen times that change which addresses the node is connected to. A private
    /// network has no book worth hiding from its own nodes, and too few addresses for its
    /// nodes to do without the ones a peer heard of since it was first asked.
    pub const fn keeps_address_answer(self) -> bool {
        match self {
            Self::Internet => true,
            Self::PrivateNetwork => false,
        }
    }

    /// Whether a connection to `connected_address`, in either direction, stands for one to
    /// `address`, so that a node does not dial `address` while it has that connection. On the
    /// internet it does if the two are of one host, as in Bitcoin Core: a peer that dialed
    /// the node is connected from another port than the one it listens at, and a second
    /// connection to its host is most likely a second one to the same node. On a private
    /// network several nodes may share a host, as on one machine, so only the same address
    /// does.
    pub fn is_same_peer(self, address: PeerAddress, connected_address: PeerAddress) -> bool {
        match self {
            Self::Internet => address.is_same_host(connected_address),
            Self::PrivateNetwork => address == connected_address,
        }
    }

    /// The group of `address`.
    pub fn group(self, address: PeerAddress) -> NetGroup {
        match self {
            Self::Internet => address.range_group(),
            Self::PrivateNetwork => NetGroup::Single(address),
        }
    }
}

#[cfg(test)]
#[path = "address_policy_test.rs"]
mod address_policy_test;

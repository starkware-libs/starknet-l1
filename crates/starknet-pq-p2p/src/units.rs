//! Protocol units for networks, versions, peers, block heights and gas.
//! Work and targets belong to `starknet-pq-pow`.

use core::fmt;

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader};

pub use starknet_pq_ledger_core::Height;

/// An amount of gas and a price per unit of gas: the ledger crate's, which a header's `gas_used`, a
/// network's gas limits and the pool's prices are held in.
pub use starknet_pq_ledger_core::{GasAmount, GasPrice};

/// The chain ID used for transaction signing and peer connections.
pub use starknet_pq_ledger_core::ChainId;

/// A version of the peer protocol, which tells the upgrades a node knows (design item 38).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProtocolVersion(pub u16);

impl ProtocolVersion {
    /// The peer protocol this build speaks.
    pub const V1: Self = Self(1);
}

impl Encode for ProtocolVersion {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for ProtocolVersion {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u16().map(Self)
    }
}

/// A random number a node puts in the `Handshake` it sends on one connection. A node that
/// receives a number it sent on a connection it opened has connected to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionNonce(pub u64);

impl Encode for ConnectionNonce {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for ConnectionNonce {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

/// A random number a node puts in a `Ping`, which the peer's `Pong` gives back: a reply made
/// before the `Ping` arrived cannot hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PingNonce(pub u64);

impl Encode for PingNonce {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for PingNonce {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

/// A connected peer, as the transport layer numbers it. Never reused within one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(pub u64);

impl fmt::Display for PeerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "peer#{}", self.0)
    }
}

#[cfg(test)]
#[path = "units_test.rs"]
mod units_test;

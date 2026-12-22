//! Protocol units for networks, versions, peers, block heights and gas.
//! Work and targets belong to `starknet-pq-pow`.

use core::fmt;

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader};

pub use starknet_pq_ledger_core::Height;

/// An amount of gas and a price per unit of gas: the ledger crate's, which a header's `gas_used`, a
/// network's gas limits and the pool's prices are held in.
pub use starknet_pq_ledger_core::{GasAmount, GasPrice};

/// Which Starknet L1 network a node belongs to (the same value as in its discovery record). It
/// is the ledger crate's, the one a transaction names, so that a node compares the two as one
/// type.
pub use starknet_pq_ledger_core::NetworkId;

/// A version of the peer protocol. Two peers speak the highest version both support.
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

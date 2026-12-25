//! Block headers and blocks as relayed (design §6.1, §2.0).

use crate::hash::{Address, BlockHash, Digest};
use crate::tx_list_entry::TxListEntry;
use crate::upgrades::UpgradeId;
use starknet_pq_ledger_core::domain_tags::BLOCK_HASH_TAG;
use starknet_pq_ledger_core::hash_encoded;
use starknet_pq_ledger_core::{
    Decode, DecodeError, Encode, GasAmount, Height, Reader, decode_list, encode_list,
};
use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::compact_target::CompactTarget;

/// Largest transaction list on the wire. A network may set a lower block limit.
pub const MAX_TXS_PER_BLOCK_WIRE: usize = 8_192;

/// A block header (design §6.1). Its proof of work is an [`AuxPow`] that commits to its hash and
/// travels beside it. The header has no state root. Its `release_commitment` covers only
/// the final outcomes for delayed transfers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockHeader {
    /// The upgrade in force at the header's height ([`crate::upgrades::Upgrades::at`]).
    pub upgrade_id: UpgradeId,
    pub parent_hash: BlockHash,
    /// The number of blocks between this one and genesis, which is at height 0: the parent's
    /// height plus one (design §6.1). The block hash covers it, so a header states its own
    /// place in the chain.
    pub height: Height,
    /// Merkle root of the block's ordered transaction list, each transaction hash paired
    /// with its signer-list digest ([`crate::merkle::tx_list_root`]).
    pub tx_list_commitment: Digest,
    /// Merkle root of final releases in order ([`crate::release_outcome::release_commitment`]).
    /// Each node derives them from state and rejects any mismatch with the header.
    pub release_commitment: Digest,
    /// Gas of the block's transactions. Every one of them executes, so it is also the paid gas.
    pub gas_used: GasAmount,
    /// Receives the block subsidy and all transaction fees (design §6.4).
    /// At genesis this field holds the configuration digest.
    pub reward_address: Address,
    /// Seconds since the Unix epoch.
    pub timestamp: u64,
    pub difficulty_target: CompactTarget,
}

impl BlockHeader {
    /// Encoded size, in bytes.
    pub const ENCODED_BYTES: usize = UpgradeId::BYTES + 32 + 8 + 32 + 32 + 8 + 32 + 8 + 4;

    /// The block hash: `H(BLOCK_HASH_TAG, encoding)`. It does not cover the AuxPoW, so a block is
    /// the same block under any AuxPoW.
    pub fn hash(&self) -> BlockHash {
        BlockHash(hash_encoded(BLOCK_HASH_TAG, self))
    }
}

impl Encode for BlockHeader {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self {
            upgrade_id,
            parent_hash,
            height,
            tx_list_commitment,
            release_commitment,
            gas_used,
            reward_address,
            timestamp,
            difficulty_target,
        } = self;
        upgrade_id.encode_to(out);
        parent_hash.encode_to(out);
        height.encode_to(out);
        tx_list_commitment.encode_to(out);
        release_commitment.encode_to(out);
        gas_used.encode_to(out);
        reward_address.encode_to(out);
        timestamp.encode_to(out);
        difficulty_target.encode_to(out);
    }
}

impl Decode for BlockHeader {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            upgrade_id: UpgradeId::decode_from(reader)?,
            parent_hash: BlockHash::decode_from(reader)?,
            height: Height::decode_from(reader)?,
            tx_list_commitment: Digest::decode_from(reader)?,
            release_commitment: Digest::decode_from(reader)?,
            gas_used: GasAmount::decode_from(reader)?,
            reward_address: Address::decode_from(reader)?,
            timestamp: reader.read_u64()?,
            difficulty_target: CompactTarget::decode_from(reader)?,
        })
    }
}

/// A header with its proof of work, as header sync carries it (design §3.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HeaderWithAuxPow {
    pub header: BlockHeader,
    pub aux_pow: AuxPow,
}

impl HeaderWithAuxPow {
    /// Largest encoded size, in bytes.
    pub const MAX_ENCODED_BYTES: usize = BlockHeader::ENCODED_BYTES + AuxPow::MAX_ENCODED_BYTES;

    pub fn hash(&self) -> BlockHash {
        self.header.hash()
    }
}

impl Encode for HeaderWithAuxPow {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.header.encode_to(out);
        self.aux_pow.encode_to(out);
    }
}

impl Decode for HeaderWithAuxPow {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            header: BlockHeader::decode_from(reader)?,
            aux_pow: AuxPow::decode_from(reader)?,
        })
    }
}

/// A block as relayed: its header, its AuxPoW and its ordered transaction list, each
/// transaction's hash with the public keys of the copy the block holds, whose payloads
/// travel separately (design §2.0).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RelayedBlock {
    pub header: BlockHeader,
    /// Boxed: an AuxPoW is larger than the rest of the block's fixed part.
    pub aux_pow: Box<AuxPow>,
    pub tx_list: Vec<TxListEntry>,
}

impl RelayedBlock {
    pub fn hash(&self) -> BlockHash {
        self.header.hash()
    }
}

impl Encode for RelayedBlock {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.header.encode_to(out);
        self.aux_pow.encode_to(out);
        encode_list(&self.tx_list, out);
    }
}

impl Decode for RelayedBlock {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            header: BlockHeader::decode_from(reader)?,
            aux_pow: Box::new(AuxPow::decode_from(reader)?),
            tx_list: decode_list(reader, "RelayedBlock.tx_list", MAX_TXS_PER_BLOCK_WIRE)?,
        })
    }
}

#[cfg(test)]
#[path = "block_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "block_test.rs"]
mod block_test;

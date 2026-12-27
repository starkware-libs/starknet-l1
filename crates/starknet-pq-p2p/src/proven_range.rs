//! A range of the proven chain as a node keeps it (design §8.4).

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader};

use crate::hash::BlockHash;
use crate::units::Height;
use starknet_pq_authorization_proof::ProofOutput;

/// A range: a run of consecutive blocks whose entries one proof of the prover covers, and that
/// the chain proof was folded over as one. Ranges chain from genesis, each starting where the
/// one before ended, so a node's ranges cover a prefix of its chain with no gap and no
/// overlap. A node never holds a range's own proof: it holds a chain proof that covers the
/// range, and the range's digest, which it computes from the entries it derives (design §8.3).
///
/// Encoded as its fields in declaration order: the two hashes, the height, the number of
/// transactions and the number of entries as `u64`s, then the digest's 32 bytes; 120 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProvenRange {
    /// The block before the range: genesis, or the last block of the range before.
    pub after: BlockHash,
    /// The range's last block.
    pub last: BlockHash,
    /// The height of `last`.
    pub last_height: Height,
    /// Transactions of the range's blocks, covered or not.
    pub num_txs: u64,
    /// Entries of the range's blocks, one per signature the proof covers: at least one, since
    /// a prover closes no range without a signature.
    pub num_entries: u64,
    /// The output of the range's proof: the root output of the tree over its entries, in
    /// block order (design §8.1). A node keeps it as long as the range: with the digests of
    /// the ranges between them it verifies a chain proof that ends past a proof it holds, its
    /// own or a peer's, however far apart the two end (design §8.5).
    pub digest: ProofOutput,
}

impl Encode for ProvenRange {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.after.encode_to(out);
        self.last.encode_to(out);
        self.last_height.encode_to(out);
        self.num_txs.encode_to(out);
        self.num_entries.encode_to(out);
        self.digest.encode_to(out);
    }
}

impl Decode for ProvenRange {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            after: BlockHash::decode_from(reader)?,
            last: BlockHash::decode_from(reader)?,
            last_height: Height::decode_from(reader)?,
            num_txs: reader.read_u64()?,
            num_entries: reader.read_u64()?,
            digest: ProofOutput::decode_from(reader)?,
        })
    }
}

#[cfg(test)]
#[path = "proven_range_test.rs"]
mod proven_range_test;

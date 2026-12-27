//! The chain proof as a node keeps it (design §8.4): one proof for every range from genesis to
//! a range end. A node keeps one, and a later one takes its place.

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader};

use crate::hash::BlockHash;
use crate::units::Height;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};

/// A chain proof a node verified: the proof of every range from genesis to the one that ends
/// at `last`, with the output it was verified for. A node that holds it checks the next one
/// from `output` and the digests of the ranges in between, and never goes back to genesis.
///
/// Encoded as its fields in declaration order: the format's byte, the hash, the height as a
/// `u64`, the output, then the proof bytes with their length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainProof {
    /// The proof's format tag (design §8.1).
    pub format: u8,
    /// The last block of the last range it covers.
    pub last: BlockHash,
    /// The height of `last`.
    pub last_height: Height,
    /// The proof's public output, which the node computed and the verifier accepted the proof
    /// for.
    pub output: ProofOutput,
    /// The proof.
    pub proof: ProofBytes,
}

impl Encode for ChainProof {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.push(self.format);
        self.last.encode_to(out);
        self.last_height.encode_to(out);
        self.output.encode_to(out);
        self.proof.encode_to(out);
    }
}

impl Decode for ChainProof {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let format = reader.read_u8()?;
        let last = BlockHash::decode_from(reader)?;
        let last_height = Height::decode_from(reader)?;
        let output = ProofOutput::decode_from(reader)?;
        let proof = ProofBytes::decode_named(reader, "ChainProof.proof")?;
        Ok(Self {
            format,
            last,
            last_height,
            output,
            proof,
        })
    }
}

#[cfg(test)]
#[path = "chain_proof_test.rs"]
mod chain_proof_test;

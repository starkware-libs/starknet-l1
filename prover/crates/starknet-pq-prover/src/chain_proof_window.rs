//! The chain proofs a prover keeps to resume from after a reorg (design §8.6): of the one it
//! last read from its node and those it made since, the one at each range end of the last
//! `depth` blocks, and the last one at or before them.

use std::collections::VecDeque;

use starknet_pq_authorization_proof::ProofBytes;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::units::Height;

/// A chain proof the prover holds: the one that ends at the range end `last`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldChainProof {
    /// The last block of the last range the proof covers.
    pub last: BlockHash,
    /// The height of `last`.
    pub last_height: Height,
    /// The proof, as the node stores it and a worker folds onto it.
    pub proof_bytes: ProofBytes,
    /// The proof's public output: what the next range's digest is folded with.
    pub output: [u8; 32],
}

/// The chain proofs a prover holds, by rising height. A reorg reverts the ranges after some
/// range end; if the proof at that end is here, the prover folds the next range onto it and
/// proves only the reverted ranges again.
#[derive(Debug, Default)]
pub struct ChainProofWindow {
    proofs: VecDeque<HeldChainProof>,
}

impl ChainProofWindow {
    /// The heights of the range ends a proof is held at, rising.
    pub fn heights(&self) -> impl Iterator<Item = Height> + '_ {
        self.proofs.iter().map(|proof| proof.last_height)
    }

    /// The proof at the highest range end held.
    pub fn latest(&self) -> Option<&HeldChainProof> {
        self.proofs.back()
    }

    /// Drops the proofs that end above the block `end` at `end_height`, or at that height on
    /// another block: the proofs of ranges that are no longer on the proven chain. Returns
    /// whether the proof that ends at `end` is then the latest held.
    pub fn go_back_to(&mut self, end: BlockHash, end_height: Height) -> bool {
        while self.proofs.back().is_some_and(|proof| {
            proof.last_height > end_height || (proof.last_height == end_height && proof.last != end)
        }) {
            self.proofs.pop_back();
        }
        self.latest().is_some_and(|proof| proof.last == end)
    }

    /// Adds the proof at a range end above every one held.
    ///
    /// # Panics
    ///
    /// If `proof` does not end above the latest proof held: the caller folds forward only.
    pub fn push(&mut self, proof: HeldChainProof) {
        assert!(
            self.latest()
                .is_none_or(|latest| latest.last_height < proof.last_height),
            "a chain proof ends above the one it was folded onto"
        );
        self.proofs.push_back(proof);
    }

    /// Forgets the proofs a reorg within `depth` blocks of a head at `head_height` cannot need:
    /// every one but those at range ends of the last `depth` blocks and the last one at or
    /// before them, which is the range end before a fork anywhere in those blocks.
    pub fn forget_below(&mut self, head_height: Height, depth: u64) {
        let Some(deepest_fork) = head_height.minus(depth) else {
            return;
        };
        // The second proof ends at or before the deepest fork, so the first is not the last
        // one there.
        while self
            .proofs
            .get(1)
            .is_some_and(|second| second.last_height <= deepest_fork)
        {
            self.proofs.pop_front();
        }
    }
}

#[cfg(test)]
#[path = "chain_proof_window_test.rs"]
mod chain_proof_window_test;

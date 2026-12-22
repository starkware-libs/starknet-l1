//! A simulated Bitcoin mining job: the smallest Bitcoin-format block header and coinbase
//! transaction that commit to one Starknet L1 block, and the search for a header nonce whose
//! SHA-256d hash meets a target. It builds what [`AuxPow::check`] accepts, without a Bitcoin node:
//! the header's previous block, time and target are zero and its only transaction is the
//! coinbase.
//!
//! The job commits to its block alone, in an aux Merkle tree of one leaf. Such a tree has a
//! single slot, so the AuxPoW does not depend on the chain ID; only a miner that works on several
//! chains at once places each in its own slot.

use core::fmt;

use starknet_pq_primitives::{BlockHash, BoundedVec};

use crate::aux_pow::{
    AuxPow, BITCOIN_HEADER_BYTES, CoinbaseTx, MERGED_MINING_MAGIC, MERKLE_ROOT_OFFSET, Sha256dHash,
    find_magic,
};
use crate::compact_target::CompactTarget;

/// Offset of the nonce in a Bitcoin block header: its last four bytes.
const NONCE_OFFSET: usize = BITCOIN_HEADER_BYTES - 4;

/// The bytes a Bitcoin coinbase input script starts with: a push of the block height, here 0.
const HEIGHT_PUSH: [u8; 4] = [0x03, 0x00, 0x00, 0x00];

/// Why no job exists for a block and an extra nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitcoinJobError {
    /// The block hash itself contains the merged-mining magic, so the coinbase would carry it
    /// twice whatever the extra nonce. About one block hash in 2^27; the block cannot be
    /// mined with this job, and its producer's next template, with another timestamp, can.
    MagicInBlockHash,
    /// The extra nonce contains the merged-mining magic. Another extra nonce works.
    MagicInExtraNonce,
}

impl fmt::Display for BitcoinJobError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

impl std::error::Error for BitcoinJobError {}

/// What one call to [`BitcoinJob::grind`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrindResult {
    /// The AuxPoW with the first nonce tried whose hash meets the target, if any did.
    pub aux_pow: Option<AuxPow>,
    /// Hashes computed: up to and including the hit, or the whole range.
    pub num_hashes: u64,
}

/// A Bitcoin-format header and coinbase transaction that commit to one block
/// (see the module documentation). The header's nonce is the search variable; a job whose
/// 2^32 nonces are spent is followed by the job of the next extra nonce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitcoinJob {
    coinbase_tx: CoinbaseTx,
    /// The header with a zero nonce.
    bitcoin_header: [u8; BITCOIN_HEADER_BYTES],
}

impl BitcoinJob {
    /// The job that mines the block `block_hash`. `extra_nonce`
    /// goes into the coinbase, so each value gives another Merkle root and 2^32 more headers.
    ///
    /// # Errors
    ///
    /// A [`BitcoinJobError`] when the coinbase would carry the merged-mining magic twice.
    pub fn new(block_hash: &BlockHash, extra_nonce: u64) -> Result<Self, BitcoinJobError> {
        // One leaf: the aux root is the block hash itself, carried reversed like any aux root.
        let mut aux_root_reversed = *block_hash.as_bytes();
        aux_root_reversed.reverse();
        let extra_nonce_bytes = extra_nonce.to_le_bytes();
        if find_magic(&aux_root_reversed).is_some() {
            return Err(BitcoinJobError::MagicInBlockHash);
        }
        if find_magic(&extra_nonce_bytes).is_some() {
            return Err(BitcoinJobError::MagicInExtraNonce);
        }

        let mut input_script = Vec::with_capacity(56);
        input_script.extend_from_slice(&HEIGHT_PUSH);
        input_script.extend_from_slice(&MERGED_MINING_MAGIC);
        input_script.extend_from_slice(&aux_root_reversed);
        // The tree size, 1, and the slot nonce, 0. Neither they nor the height push hold a
        // byte of the magic, so it cannot straddle two of the script's parts.
        input_script.extend_from_slice(&1u32.to_le_bytes());
        input_script.extend_from_slice(&0u32.to_le_bytes());
        input_script.extend_from_slice(&extra_nonce_bytes);

        let mut coinbase_tx = Vec::with_capacity(128);
        coinbase_tx.extend_from_slice(&1u32.to_le_bytes());
        coinbase_tx.push(1);
        coinbase_tx.extend_from_slice(&[0u8; 32]);
        coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
        coinbase_tx.push(u8::try_from(input_script.len()).expect("the script is 56 bytes"));
        coinbase_tx.extend_from_slice(&input_script);
        coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
        // One output of no value to an unspendable script (OP_RETURN).
        coinbase_tx.push(1);
        coinbase_tx.extend_from_slice(&0u64.to_le_bytes());
        coinbase_tx.push(1);
        coinbase_tx.push(0x6a);
        coinbase_tx.extend_from_slice(&0u32.to_le_bytes());

        let mut bitcoin_header = [0u8; BITCOIN_HEADER_BYTES];
        bitcoin_header[..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        // The coinbase is the only transaction, so its ID is the Merkle root.
        bitcoin_header[MERKLE_ROOT_OFFSET..MERKLE_ROOT_OFFSET + 32]
            .copy_from_slice(&Sha256dHash::of(&coinbase_tx).0);

        Ok(Self {
            coinbase_tx: CoinbaseTx::new(coinbase_tx)
                .expect("the bytes are a coinbase transaction far below the cap"),
            bitcoin_header,
        })
    }

    /// The AuxPoW whose Bitcoin header has the nonce `nonce`. It commits to the job's block
    /// whatever the nonce; whether it carries enough work is [`AuxPow::check`]'s to say.
    pub fn aux_pow(&self, nonce: u32) -> AuxPow {
        AuxPow {
            coinbase_tx: self.coinbase_tx.clone(),
            coinbase_branch: BoundedVec::default(),
            aux_branch: BoundedVec::default(),
            // The only slot of a tree of one.
            chain_index: 0,
            bitcoin_header: self.header_with_nonce(nonce),
        }
    }

    /// Tries `max_nonces` nonces from `first_nonce` on (wrapping) and stops at the first whose
    /// header hash meets `target`.
    pub fn grind(&self, target: CompactTarget, first_nonce: u32, max_nonces: u32) -> GrindResult {
        let target = target.full();
        for offset in 0..max_nonces {
            let nonce = first_nonce.wrapping_add(offset);
            if target.is_met_by(&AuxPow::pow_digest_of(&self.header_with_nonce(nonce))) {
                return GrindResult {
                    aux_pow: Some(self.aux_pow(nonce)),
                    num_hashes: u64::from(offset) + 1,
                };
            }
        }
        GrindResult {
            aux_pow: None,
            num_hashes: u64::from(max_nonces),
        }
    }

    fn header_with_nonce(&self, nonce: u32) -> [u8; BITCOIN_HEADER_BYTES] {
        let mut bitcoin_header = self.bitcoin_header;
        bitcoin_header[NONCE_OFFSET..].copy_from_slice(&nonce.to_le_bytes());
        bitcoin_header
    }
}

#[cfg(test)]
#[path = "bitcoin_job_test.rs"]
mod bitcoin_job_test;

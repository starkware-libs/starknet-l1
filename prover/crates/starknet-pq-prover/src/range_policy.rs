//! Where a prover closes a range (design §8.9): at the first block at least `depth` deep where
//! the range holds `max_signatures` signatures or spans `max_blocks` blocks, never without a
//! signature, and never past the prover's own cap on a range's signatures.

use starknet_pq_devnet::testnet_preset::TESTNET_PARAMS;
use starknet_pq_p2p::interval_size::MAX_INTERVAL_TXS;

/// Most blocks a policy closes a range at. A range with no signature has no such limit: it
/// stays open until one comes (design §8.4).
pub const MAX_RANGE_BLOCKS: usize = 1_024;
/// Signature limit on a range sent to a worker. No range splits a block, so a block with
/// more cannot be proven ([`NextBlock::OverSignatureCap`]).
pub const MAX_RANGE_SIGNATURES: usize = 16_384;

/// A prover's settings for closing ranges (design §8.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangePolicy {
    /// A range closes once it holds this many signatures, 1 to [`MAX_RANGE_SIGNATURES`].
    pub max_signatures: usize,
    /// A range that holds a signature closes once it spans this many blocks, 1 to
    /// [`MAX_RANGE_BLOCKS`].
    pub max_blocks: usize,
    /// A block joins a range only once this many blocks are above it on the current chain, so
    /// that no reorg reverts a proven block once finality is shallower.
    pub depth: u64,
}

impl RangePolicy {
    /// The policy of a prover that does not say: ranges of about five SLH-BLAKE2s-128s leaves,
    /// eight SLH-DSA-SHA2-128s ones, fifteen SLH-BLAKE2s-128f ones or twenty-three
    /// SLH-DSA-SHA2-128f ones of the standard format (480 signatures, of any scheme alike), at
    /// most 360 blocks, and the finality depth of the testnet, the blocks of twice the time
    /// finality takes. The depth is in blocks: a network of another interval sets its own.
    /// Each range costs a fold onto the chain proof, and those folds run one after another, so
    /// the chain proof advances by at most a range per fold (design §8.11); each range also pads
    /// the last leaf of each scheme it holds signatures of. Ranges of several leaves keep both
    /// small, against a longer wait before a range closes.
    pub const DEFAULT: Self = Self {
        max_signatures: 480,
        max_blocks: 360,
        depth: TESTNET_PARAMS.finality_depth(),
    };

    /// What to do with a block of `block_signatures` signatures after an open range of
    /// `num_blocks` blocks holding `num_signatures` signatures. A range closes only with a
    /// signature in it: a proof needs one (design §8.4), so a range of blocks without any
    /// stays open, however many they are, and the first block that brings one closes it if
    /// the range is at `max_blocks` or past it by then.
    pub fn next_block(
        &self,
        num_blocks: usize,
        num_signatures: usize,
        block_signatures: usize,
    ) -> NextBlock {
        if block_signatures > MAX_RANGE_SIGNATURES {
            return NextBlock::OverSignatureCap;
        }
        let would_hold = num_signatures + block_signatures;
        // Only a range that already holds a signature can close without the block.
        if num_signatures > 0 && would_hold > MAX_RANGE_SIGNATURES {
            return NextBlock::CloseBefore;
        }
        NextBlock::Add {
            close: would_hold > 0
                && (would_hold >= self.max_signatures || num_blocks + 1 >= self.max_blocks),
        }
    }
}

/// What to do with the next deep block of the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextBlock {
    /// Add it to the open range, then close the range if `close` is set.
    Add { close: bool },
    /// Close the open range without it, which it would carry past a cap, and start the
    /// next range with it.
    CloseBefore,
    /// It holds more signatures than [`MAX_RANGE_SIGNATURES`], so no range can take it.
    OverSignatureCap,
}

/// Whether the transactions of a range leave room for the next block's. A range is listed whole,
/// and the blocks of a listing's ranges hold at most [`MAX_INTERVAL_TXS`] transactions
/// (design §8.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxsRoom {
    /// The block's transactions fit the range.
    Fits,
    /// They do not, and the range holds a signature: it closes without the block.
    CloseBefore,
    /// They do not, and the range holds no signature, so it cannot close without the block:
    /// no listing can hold the range with the block in it. The block's transactions count
    /// whole here, whether a proof covers them or not.
    CannotBeListed,
}

/// The room the next block of `block_txs` transactions has in an open range that holds
/// `num_txs` transactions and `num_signatures` signatures.
pub const fn txs_room(num_txs: u64, num_signatures: usize, block_txs: u64) -> TxsRoom {
    let num_txs_with_block = num_txs
        .checked_add(block_txs)
        .expect("a range's transactions are within its cap and a block's are held in memory");
    if num_txs_with_block <= MAX_INTERVAL_TXS {
        TxsRoom::Fits
    } else if num_signatures > 0 {
        TxsRoom::CloseBefore
    } else {
        TxsRoom::CannotBeListed
    }
}

#[cfg(test)]
#[path = "range_policy_test.rs"]
mod range_policy_test;

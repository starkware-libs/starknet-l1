//! What a node keeps of the blocks behind its head, and for how long.
//!
//! A node's choice, not a rule of the network: its blocks and state are the same whatever it
//! keeps, and only what it can serve differs. Three numbers of blocks, with rules that refuse
//! a combination that makes no sense.
//!
//! An undo record goes by its number alone. A signature and a body also wait for a proof: they go
//! once their block is past their number and in a range of the node's proven chain (design §8.4),
//! so on a network without a prover a node keeps them all. That is of the blocks of the current
//! chain: a block off it goes whole, but for its header, with the undo records of its height.
//!
//! What a node keeps is set in time and held in blocks ([`blocks_in`]): deleting by the clock
//! would empty a node whose chain stopped.
//!
//! The rules and the presets go by a finality depth: the number of blocks after which the node
//! takes a block as final for what it keeps, those of twice the time its finality windows take
//! ([`finality_depth`]).

use std::fmt;

use crate::finality::FinalityParams;
use crate::units::Height;

/// The blocks of `secs` seconds on a chain whose blocks come `block_interval_secs` apart,
/// rounded up.
///
/// # Panics
///
/// If `block_interval_secs` is 0.
pub const fn blocks_in(secs: u64, block_interval_secs: u64) -> u64 {
    secs.div_ceil(block_interval_secs)
}

/// The finality depth on a chain whose blocks come `block_interval_secs` apart: the blocks of
/// twice the time finality takes ([`FinalityParams::secs_to_final`]).
///
/// # Panics
///
/// If `block_interval_secs` is 0.
pub const fn finality_depth(finality: FinalityParams, block_interval_secs: u64) -> u64 {
    let secs = finality
        .secs_to_final()
        .checked_mul(2)
        .expect("the time finality takes is at most 3 * 2^32 seconds");
    blocks_in(secs, block_interval_secs)
}

/// For how long an archive node keeps undo records at least, in seconds: 30 days. That is far
/// past the finality depth, so that archive nodes can still follow a deep reorg if a fault of
/// finality ever forces one.
pub const ARCHIVE_UNDO_SECS: u64 = 30 * 24 * 60 * 60;

/// For how many of the newest blocks of the current chain a node keeps one kind of data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlocksKept {
    /// Never deleted.
    All,
    /// Kept for the head and the blocks under it, this many in all; deleted below them.
    Newest(u64),
}

impl BlocksKept {
    /// The lowest height still kept under a head at `head_height`: every block of the current
    /// chain below it, but genesis, may go. `None` when nothing may go yet.
    pub fn first_kept(self, head_height: Height) -> Option<Height> {
        match self {
            Self::All => None,
            Self::Newest(num_blocks) => head_height
                .minus(num_blocks)
                .map(|deepest_deleted| deepest_deleted.plus(1)),
        }
    }

    /// Whether this keeps at least as many blocks as `other`.
    const fn keeps_at_least(self, other: Self) -> bool {
        match (self, other) {
            (Self::All, _) => true,
            (Self::Newest(_), Self::All) => false,
            (Self::Newest(num_blocks), Self::Newest(other_num_blocks)) => {
                num_blocks >= other_num_blocks
            }
        }
    }
}

impl fmt::Display for BlocksKept {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => write!(formatter, "all"),
            Self::Newest(num_blocks) => write!(formatter, "{num_blocks}"),
        }
    }
}

/// What a node keeps: built by [`Retention::new`], which checks the rules, or by a preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    signatures: BlocksKept,
    undo: BlocksKept,
    bodies: BlocksKept,
}

impl Retention {
    /// Checks the rules against `finality_depth`, the number of blocks after which a block is
    /// final.
    ///
    /// - `signatures`: the newest blocks whose transactions keep their signatures, proven or
    ///   not.
    /// - `undo`: the newest blocks that keep their undo record. The blocks off the current
    ///   chain at their heights stay too, and those below go.
    /// - `bodies`: the newest blocks that keep their transactions' bodies and the indexes
    ///   that point to them, proven or not.
    pub const fn new(
        signatures: BlocksKept,
        undo: BlocksKept,
        bodies: BlocksKept,
        finality_depth: u64,
    ) -> Result<Self, RetentionError> {
        let finality = BlocksKept::Newest(finality_depth);
        if !undo.keeps_at_least(finality) {
            return Err(RetentionError::UndoBelowFinality);
        }
        if !bodies.keeps_at_least(undo) {
            return Err(RetentionError::BodiesBelowUndo);
        }
        if !signatures.keeps_at_least(finality) {
            return Err(RetentionError::SignaturesBelowFinality);
        }
        if !bodies.keeps_at_least(signatures) {
            return Err(RetentionError::SignaturesAboveBodies);
        }
        Ok(Self {
            signatures,
            undo,
            bodies,
        })
    }

    /// A pruned node: undo records go once their block is final, and signatures, bodies and
    /// indexes once it is final and proven.
    pub const fn pruned(finality_depth: u64) -> Self {
        let final_blocks = BlocksKept::Newest(finality_depth);
        Self {
            signatures: final_blocks,
            undo: final_blocks,
            bodies: final_blocks,
        }
    }

    /// An archive node: the bodies and indexes of the current chain stay, a signature goes once
    /// final and proven, and an undo record, with the blocks off the current chain at its height,
    /// once its block is past the newest of [`ARCHIVE_UNDO_SECS`], on a chain whose blocks come
    /// `block_interval_secs` apart, or once final where `finality_depth` is larger.
    ///
    /// # Panics
    ///
    /// If `block_interval_secs` is 0.
    pub const fn archive(finality_depth: u64, block_interval_secs: u64) -> Self {
        let archive_undo_blocks = blocks_in(ARCHIVE_UNDO_SECS, block_interval_secs);
        let num_undo_blocks = if finality_depth > archive_undo_blocks {
            finality_depth
        } else {
            archive_undo_blocks
        };
        Self {
            signatures: BlocksKept::Newest(finality_depth),
            undo: BlocksKept::Newest(num_undo_blocks),
            bodies: BlocksKept::All,
        }
    }

    /// A full archive node: nothing goes, a proven signature and a block off the current chain
    /// included.
    pub const fn full_archive() -> Self {
        Self {
            signatures: BlocksKept::All,
            undo: BlocksKept::All,
            bodies: BlocksKept::All,
        }
    }

    pub const fn signatures(&self) -> BlocksKept {
        self.signatures
    }

    pub const fn undo(&self) -> BlocksKept {
        self.undo
    }

    pub const fn bodies(&self) -> BlocksKept {
        self.bodies
    }

    /// Whether undo records, with the blocks off the current chain, or bodies go: the work of
    /// the pruning pass.
    pub const fn prunes_by_depth(&self) -> bool {
        !matches!((self.undo, self.bodies), (BlocksKept::All, BlocksKept::All))
    }
}

/// A combination of retention values a node refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetentionError {
    /// The undo record of a block that can still be reverted would go.
    UndoBelowFinality,
    /// A block that can still be reverted would lose its list of transactions, which
    /// reverting it reads.
    BodiesBelowUndo,
    /// A block that is not final would lose its signatures, which peers ask for and its
    /// transactions return to the pool with.
    SignaturesBelowFinality,
    /// A signature would be kept after its body is gone.
    SignaturesAboveBodies,
}

impl fmt::Display for RetentionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::UndoBelowFinality => "undo records must be kept for at least the finality depth",
            Self::BodiesBelowUndo => "bodies must be kept for at least as long as undo records",
            Self::SignaturesBelowFinality => {
                "signatures must be kept for at least the finality depth"
            }
            Self::SignaturesAboveBodies => "signatures cannot be kept for longer than bodies",
        };
        write!(formatter, "{reason}")
    }
}

impl std::error::Error for RetentionError {}

#[cfg(test)]
#[path = "retention_test.rs"]
mod retention_test;

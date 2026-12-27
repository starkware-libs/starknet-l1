//! What a node keeps of the blocks behind its head, and for how long.
//!
//! A node's choice, not a rule of the network: its blocks and state are the same whatever it
//! keeps, and only what it can serve differs. Three numbers of blocks and one yes or no, with
//! rules that refuse a combination that makes no sense.
//!
//! Finality is not in the protocol yet, so a fixed depth stands in for it
//! ([`FINALITY_DEPTH_BLOCKS`]).

use std::fmt;

use crate::units::Height;

/// How many blocks deep a block is taken as final, until the protocol has finality: an hour of
/// 20-second blocks.
pub const FINALITY_DEPTH_BLOCKS: u64 = 180;

/// For how many of the newest blocks an archive node keeps undo records at least: 30 days of
/// 20-second blocks. That is far past the finality depth, so that archive nodes can still
/// follow a deep reorg if a fault of finality ever forces one.
pub const ARCHIVE_UNDO_BLOCKS: u64 = 30 * 24 * 60 * 60 / 20;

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
    wait_for_proof: bool,
    undo: BlocksKept,
    bodies: BlocksKept,
}

impl Retention {
    /// Checks the rules against `finality_depth`, the number of blocks after which a block is
    /// final.
    ///
    /// - `signatures`: the newest blocks whose transactions keep their signatures.
    /// - `wait_for_proof`: when false, a signature goes once its block is past `signatures`
    ///   or a proof covers it, whichever is first; when true, only once both hold.
    /// - `undo`: the newest blocks that keep their undo record.
    /// - `bodies`: the newest blocks that keep their transactions' bodies and the indexes
    ///   that point to them.
    pub const fn new(
        signatures: BlocksKept,
        wait_for_proof: bool,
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
        if wait_for_proof && !matches!(bodies, BlocksKept::All) {
            return Err(RetentionError::WaitForProofWithoutAllBodies);
        }
        // Not a rule of the design: this build deletes an unproven signature with its body,
        // and cannot hold an unproven body alone.
        if !wait_for_proof && !signatures.keeps_at_least(bodies) {
            return Err(RetentionError::UnprovenBodyAlone);
        }
        Ok(Self {
            signatures,
            wait_for_proof,
            undo,
            bodies,
        })
    }

    /// What a node did before it could prune: nothing goes by its depth, and a proven
    /// signature goes at once where the node replaces them.
    pub const fn unpruned() -> Self {
        Self {
            signatures: BlocksKept::All,
            wait_for_proof: false,
            undo: BlocksKept::All,
            bodies: BlocksKept::All,
        }
    }

    /// A pruned node: signatures, bodies, indexes and undo records go once their block is
    /// final.
    pub const fn pruned(finality_depth: u64) -> Self {
        let final_blocks = BlocksKept::Newest(finality_depth);
        Self {
            signatures: final_blocks,
            wait_for_proof: false,
            undo: final_blocks,
            bodies: final_blocks,
        }
    }

    /// An archive node: bodies and indexes stay, a signature goes once final and proven, and
    /// an undo record once its block is past the newest [`ARCHIVE_UNDO_BLOCKS`], or once final
    /// where `finality_depth` is larger.
    pub const fn archive(finality_depth: u64) -> Self {
        let num_undo_blocks = if finality_depth > ARCHIVE_UNDO_BLOCKS {
            finality_depth
        } else {
            ARCHIVE_UNDO_BLOCKS
        };
        Self {
            signatures: BlocksKept::Newest(finality_depth),
            wait_for_proof: true,
            undo: BlocksKept::Newest(num_undo_blocks),
            bodies: BlocksKept::All,
        }
    }

    /// A full archive node: nothing goes, a proven signature included.
    pub const fn full_archive() -> Self {
        Self {
            signatures: BlocksKept::All,
            wait_for_proof: true,
            undo: BlocksKept::All,
            bodies: BlocksKept::All,
        }
    }

    pub const fn signatures(&self) -> BlocksKept {
        self.signatures
    }

    pub const fn wait_for_proof(&self) -> bool {
        self.wait_for_proof
    }

    pub const fn undo(&self) -> BlocksKept {
        self.undo
    }

    pub const fn bodies(&self) -> BlocksKept {
        self.bodies
    }

    /// The newest blocks whose proven signatures stay where the node replaces proven
    /// signatures: none when it does not wait for the proof.
    pub const fn proven_signatures(&self) -> BlocksKept {
        if self.wait_for_proof {
            self.signatures
        } else {
            BlocksKept::Newest(0)
        }
    }

    /// Whether anything goes by its depth alone: the work of the pruning pass.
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
    /// A signature can wait for its proof without limit, so its body has to stay too.
    WaitForProofWithoutAllBodies,
    /// A signature would go by its depth while its body stays, with no proof for the body:
    /// not built yet.
    UnprovenBodyAlone,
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
            Self::WaitForProofWithoutAllBodies => "waiting for the proof needs every body kept",
            Self::UnprovenBodyAlone => {
                "without waiting for the proof, signatures and bodies must be kept for the same \
                 number of blocks (an unproven body alone is not built yet)"
            }
        };
        write!(formatter, "{reason}")
    }
}

impl std::error::Error for RetentionError {}

#[cfg(test)]
#[path = "retention_test.rs"]
mod retention_test;

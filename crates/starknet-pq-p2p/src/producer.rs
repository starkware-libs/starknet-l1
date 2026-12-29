//! Block templates (design §6): the header a miner mines, and the transactions it commits to.

use starknet_pq_ledger_core::{Amount, GasAmount};

use crate::block::BlockHeader;
use crate::hash::{Address, BlockHash, Digest};
use crate::pool::TxPool;
use crate::storage::ChainHead;
use crate::tx_list_entry::TxListEntry;
use crate::units::Height;
use crate::upgrades::{UpgradeId, Upgrades};
use starknet_pq_pow::compact_target::CompactTarget;

/// The next block a producer wants mined: the header, and the transaction list the header's
/// commitment covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    pub height: Height,
    pub header: BlockHeader,
    /// Each transaction's hash with the public keys of the copy the block holds.
    pub tx_list: Vec<TxListEntry>,
}

/// The part of a template that takes work to find: the commitment to the outcomes of the
/// block's release phase, the block's gas and its fees, all found by running the
/// phase and then the ordered transactions from the parent's state at the block's timestamp,
/// and the root of the transaction list. A template for the same parent, the same transactions and the
/// same timestamp has the same content, whoever it pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockContent {
    pub gas_used: GasAmount,
    pub tx_list_commitment: Digest,
    pub release_commitment: Digest,
    /// What the block's transactions pay its reward address above the block reward (design
    /// §6.4): the sum over them of gas times price.
    pub fees: Amount,
}

/// What every block candidate of one template shares (design §6.1): the block up to whom it
/// pays. A candidate is this with a reward address ([`SharedTemplate::header`]), so a candidate
/// for another address costs one header hash: the transactions are neither chosen nor executed
/// again. The timestamp is shared too: which delayed transfers a block releases, and what its
/// transactions do, depend on the block's time, so a block stamped at another time would need
/// them executed again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedTemplate {
    /// The height of the block: one above its parent's.
    pub height: Height,
    /// The upgrade in force at `height`.
    pub upgrade_id: UpgradeId,
    /// The head the block extends.
    pub parent_hash: BlockHash,
    /// When the block is stamped, in seconds since the Unix epoch.
    pub timestamp: u64,
    /// The block's transactions, in the order `content` was found for, each with the key
    /// hashes of the block's copy.
    pub tx_list: Vec<TxListEntry>,
    /// The release commitment, the gas and the fees of the block's release phase and
    /// then `tx_list`, run in order on the parent's state at `timestamp`, and the root of the
    /// list.
    pub content: BlockContent,
    /// The target of the parent's child.
    pub difficulty_target: CompactTarget,
}

impl SharedTemplate {
    /// The shared part of the templates on `parent` stamped `timestamp`, in seconds since the
    /// Unix epoch, that hold `tx_list`, in this order, whose `content` is that of `parent`,
    /// `tx_list` and `timestamp`. `upgrades` are the network's.
    ///
    /// # Panics
    ///
    /// `parent` is at height `u64::MAX`, which no chain reaches.
    pub(crate) fn new(
        parent: ChainHead,
        upgrades: Upgrades,
        difficulty_target: CompactTarget,
        timestamp: u64,
        tx_list: Vec<TxListEntry>,
        content: BlockContent,
    ) -> Self {
        let height = parent.next_height();
        Self {
            height,
            upgrade_id: upgrades.at(height).id,
            parent_hash: parent.hash,
            timestamp,
            tx_list,
            content,
            difficulty_target,
        }
    }

    /// The header of the candidate that pays `reward_address`.
    pub fn header(&self, reward_address: Address) -> BlockHeader {
        BlockHeader {
            upgrade_id: self.upgrade_id,
            parent_hash: self.parent_hash,
            height: self.height,
            tx_list_commitment: self.content.tx_list_commitment,
            release_commitment: self.content.release_commitment,
            gas_used: self.content.gas_used,
            reward_address,
            timestamp: self.timestamp,
            difficulty_target: self.difficulty_target,
        }
    }

    /// The template of the candidate that pays `reward_address`.
    pub fn into_template(self, reward_address: Address) -> Template {
        Template {
            height: self.height,
            header: self.header(reward_address),
            tx_list: self.tx_list,
        }
    }

    /// A replacement or eviction can invalidate a template before its next rebuild.
    pub(crate) fn all_in_pool(&self, pool: &TxPool) -> bool {
        self.tx_list
            .iter()
            .all(|entry| pool.contains(entry.tx_hash))
    }
}

#[cfg(test)]
#[path = "producer_test.rs"]
mod producer_test;

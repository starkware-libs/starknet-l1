//! Block templates (design §6): the header a miner mines, and how its
//! transactions are chosen.

use core::cmp::Reverse;
use starknet_pq_ledger_core::{Amount, GasAmount, GasPrice};

use crate::block::BlockHeader;
use crate::hash::{Address, BlockHash, Digest, TxHash};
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
    /// §6.4): the sum over them of gas times price. A selection whose sum would pass
    /// `u128::MAX` is not a block: the transaction that would take it there is left out
    /// ([`crate::executor::Executor::block_fields`]).
    pub fees: Amount,
}

/// The last block a producer worked out, kept so that the same block is not executed again
/// (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.5): what the block holds and what its header
/// carries, and none of the state. Two blocks on the same parent, from the same selection,
/// at the same timestamp have the same contents. A difference of one second
/// can change release outcomes or which account policy is in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltBlock {
    /// The head the block extends.
    pub parent: BlockHash,
    /// The pool transactions the block was selected from, in the order of selection, without
    /// those that failed in it.
    pub selection: Vec<TxHash>,
    /// The exact timestamp used for execution.
    pub timestamp: u64,
    /// The transactions of `selection` the block holds, in order: all but those left out
    /// without failing, which are the first that did not fit its gas with every one after it,
    /// and any whose fee would overflow the block's sum of fees. Each is
    /// listed with the public keys of the copy the block was worked out with.
    pub tx_list: Vec<TxListEntry>,
    pub content: BlockContent,
}

impl BuiltBlock {
    /// The transaction list and the content of a block on `parent` selected from `selection`,
    /// in this order, and stamped at `timestamp`, if this is that block; `None` for any other.
    pub fn block_for(
        &self,
        parent: BlockHash,
        selection: &[TxHash],
        timestamp: u64,
    ) -> Option<(&[TxListEntry], BlockContent)> {
        (self.parent == parent && self.selection == selection && self.timestamp == timestamp)
            .then_some((self.tx_list.as_slice(), self.content))
    }
}

/// A mature pool transaction offered for block selection (§6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TemplateCandidate {
    pub(crate) tx_hash: TxHash,
    /// Its gas at the head's state, which bounds the selection. Its gas inside the block is
    /// found by executing the selection.
    pub(crate) gas: GasAmount,
    /// Signed price per gas paid to the block's reward address.
    pub(crate) price: GasPrice,
    /// Seconds since the Unix epoch.
    pub(crate) first_seen: u64,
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
    /// `tx_list` and `timestamp`: computed, or taken from the block last worked out for the
    /// same parent and selection at the same timestamp ([`BuiltBlock::block_for`]). `upgrades`
    /// are the network's.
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
        let child_height = parent.height.0.checked_add(1).map(Height);
        let height = child_height
            .expect("a head's height is at most its timestamp, which is under `u64::MAX`");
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

/// Orders unique pool entries by highest price, then earliest arrival (§6.2).
/// The lowest hash breaks remaining ties. Skips entries that would exceed
/// `block_gas_limit` and keeps looking for smaller ones. Returns up to `max_txs`
/// hashes in selection order and their total estimated gas at the head.
/// Execution determines the block's actual gas use.
pub(crate) fn select_transactions(
    mut candidates: Vec<TemplateCandidate>,
    block_gas_limit: GasAmount,
    max_txs: usize,
) -> (Vec<TxHash>, GasAmount) {
    candidates.sort_unstable_by_key(|candidate| {
        (
            Reverse(candidate.price),
            candidate.first_seen,
            candidate.tx_hash,
        )
    });
    let mut selected = Vec::new();
    let mut gas = GasAmount(0);
    for candidate in candidates {
        if selected.len() >= max_txs {
            break;
        }
        let Some(gas_with) = gas.checked_add(candidate.gas) else {
            continue;
        };
        if gas_with > block_gas_limit {
            continue;
        }
        gas = gas_with;
        selected.push(candidate.tx_hash);
    }
    (selected, gas)
}

#[cfg(test)]
#[path = "producer_test.rs"]
mod producer_test;

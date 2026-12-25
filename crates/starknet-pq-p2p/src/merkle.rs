//! The transaction-list commitment: a simple Merkle root over a block's ordered transaction
//! list, pairing each transaction hash with a digest of its two signer lists (design §6.1).
//!
//! The tree is RFC 6962-shaped: leaves and inner nodes hash under different tags, and an
//! unpaired node is carried up unchanged instead of being duplicated, so no two lists share a
//! root. An empty list has its own constant root.

use starknet_pq_ledger_core::domain_tags::{TX_LIST_EMPTY_TAG, TX_LIST_LEAF_TAG, TX_LIST_NODE_TAG};
use starknet_pq_ledger_core::{LedgerHash, LedgerHasher, hash_pair};

use crate::hash::{DIGEST_BYTES, Digest, DomainTag};
use crate::tx_list_entry::TxListEntry;

/// The three domain tags of one list's tree. Two lists under different tags never share a
/// root.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListTags {
    /// Of a leaf: `H(tag, leaf bytes)`.
    pub(crate) leaf: DomainTag,
    /// Of an inner node: `H(tag, left || right)`.
    pub(crate) node: DomainTag,
    /// Of the root of an empty list: `H(tag)`.
    pub(crate) empty: DomainTag,
}

/// The tags of the transaction list's tree.
const TX_LIST_TAGS: ListTags = ListTags {
    leaf: TX_LIST_LEAF_TAG,
    node: TX_LIST_NODE_TAG,
    empty: TX_LIST_EMPTY_TAG,
};

/// The root of the tree over the encoded leaves in list order.
pub(crate) fn list_root(leaves: impl Iterator<Item = Vec<u8>>, tags: ListTags) -> Digest {
    let mut level: Vec<Digest> = leaves
        .map(|leaf| LedgerHasher::hash(tags.leaf, &leaf))
        .collect();
    if level.is_empty() {
        return LedgerHasher::hash(tags.empty, &[]);
    }
    while level.len() > 1 {
        level = next_level(&level, tags.node);
    }
    level[0]
}

/// Each leaf is two fixed-width digests, transaction first and signer lists second.
pub fn tx_list_root(tx_list: &[TxListEntry]) -> Digest {
    let leaves = tx_list.iter().map(|entry| {
        let mut leaf = Vec::with_capacity(2 * DIGEST_BYTES);
        leaf.extend_from_slice(entry.tx_hash.as_bytes());
        leaf.extend_from_slice(entry.signer_keys_hash().as_bytes());
        leaf
    });
    list_root(leaves, TX_LIST_TAGS)
}

/// The level above `level`: each pair of nodes hashed under `node_tag`, and an unpaired last
/// node carried up unchanged.
fn next_level(level: &[Digest], node_tag: DomainTag) -> Vec<Digest> {
    level
        .chunks(2)
        .map(|pair| match pair {
            [left, right] => hash_pair(node_tag, left, right),
            [alone] => *alone,
            _ => unreachable!("chunks(2) yields one or two items"),
        })
        .collect()
}

#[cfg(test)]
#[path = "merkle_test.rs"]
mod merkle_test;

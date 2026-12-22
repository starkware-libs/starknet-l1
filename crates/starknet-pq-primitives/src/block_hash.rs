//! The hash that identifies a block. The block header it is the hash of is the peer protocol's
//! (`starknet-pq-p2p`); this crate holds the identifier alone, which wallets, miners and nodes
//! all name blocks by.

use crate::{Digest, impl_digest_newtype};

/// A block hash: `H` over the block header. As JSON, `0x` and its 64 lowercase hex digits, as
/// a [`Digest`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct BlockHash(pub Digest);

impl_digest_newtype!(BlockHash);

#[cfg(test)]
#[path = "block_hash_test.rs"]
mod block_hash_test;

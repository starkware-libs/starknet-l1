//! `starknet-pq-ledger-core` defines transaction hashes and re-exports the ledger hash,
//! addresses and block hashes from `starknet-pq-primitives` for the peer protocol.

use starknet_pq_ledger_core::impl_digest_newtype;
pub use starknet_pq_ledger_core::{
    Address, BlockHash, DIGEST_BYTES, Digest, DomainTag, MAX_DOMAIN_TAG_BYTES, TxHash,
};

/// `H` over a transaction's authorization bytes. With the transaction hash, it keys the
/// invalid-signature verdicts.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct AuthorizationDigest(pub Digest);

impl_digest_newtype!(AuthorizationDigest);

#[cfg(test)]
#[path = "hash_test.rs"]
mod hash_test;

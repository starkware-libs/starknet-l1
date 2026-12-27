//! The canonical transaction body and both ordered lists of authorizations.
//! A block commits the signing keys separately from the network-bound transaction hash.

pub use starknet_pq_ledger_core::transaction::{MAX_TX_BODY_BYTES, Transaction};
pub use starknet_pq_ledger_core::{
    Action, Amount, Nonce, SignatureScheme, TokenId, Transfer, Transfers, TxBody,
};

use crate::hash::AuthorizationDigest;
use starknet_pq_ledger_core::domain_tags::AUTHORIZATION_DIGEST_TAG;
use starknet_pq_ledger_core::hash_encoded;

/// Longest encoded transaction, in bytes.
pub const MAX_TRANSACTION_BYTES: usize = Transaction::MAX_ENCODED_BYTES;

/// `H` over the transaction's authorization bytes: with the transaction hash, the key of a
/// signature verdict (design §5.2). A different signed copy needs its own verification.
pub fn authorization_digest(transaction: &Transaction) -> AuthorizationDigest {
    AuthorizationDigest(hash_encoded(
        AUTHORIZATION_DIGEST_TAG,
        &transaction.authorization,
    ))
}

/// Encoded size, in bytes: what the pool's byte limit counts.
pub fn size_bytes(transaction: &Transaction) -> usize {
    transaction.encoded_len()
}

#[cfg(test)]
#[path = "transaction_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "transaction_test.rs"]
mod transaction_test;

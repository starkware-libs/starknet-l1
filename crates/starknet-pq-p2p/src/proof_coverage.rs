//! Which transactions of a block an authorization proof covers, and the entries they give it
//! (design §8.2, §8.3). Both follow from the block's transaction list, which its header commits
//! to, and from the schemes the proof's format proves. So a prover and every node find the same
//! entries on their own, and no peer says what a proof covers.
//!
//! Nothing here verifies anything. Whether the listed keys are enough is execution's check;
//! whether they did sign is the proof's, on the entries.

use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_ledger_core::{PublicKey, RoleLists};

use crate::transaction::SignatureScheme;
use crate::tx_list_entry::TxListEntry;

/// Whether a proof covers a transaction signed by `keys`, the keys its block lists for it:
/// `proves_scheme` holds for the scheme of each. One key of another scheme leaves the whole
/// transaction uncovered, and all its signatures are then verified directly.
///
/// With no key the answer is `true` and the transaction gives no entry. Execution refuses it,
/// since no action is authorized by nobody.
pub fn is_covered(
    keys: &RoleLists<PublicKey>,
    proves_scheme: impl Fn(SignatureScheme) -> bool,
) -> bool {
    listed_keys(keys).all(|key| proves_scheme(key.scheme()))
}

/// The entries a proof must have for the transaction `tx_list_entry` lists (design §8.3): none
/// if it is not covered ([`is_covered`]), and otherwise the transaction's hash with the hash of
/// each listed key, the sender's first and then the guardian's, each in list order and under
/// the key's scheme.
pub fn covered_entries(
    tx_list_entry: &TxListEntry,
    proves_scheme: impl Fn(SignatureScheme) -> bool,
) -> Vec<TaggedAuthorizationEntry> {
    let TxListEntry { tx_hash, keys } = tx_list_entry;
    if !is_covered(keys, proves_scheme) {
        return Vec::new();
    }
    listed_keys(keys)
        .map(|key| TaggedAuthorizationEntry {
            entry: AuthorizationEntry {
                tx_hash: *tx_hash,
                key_hash: key.key_hash(),
            },
            scheme: key.scheme(),
        })
        .collect()
}

/// Both roles' keys, the sender's first.
fn listed_keys(keys: &RoleLists<PublicKey>) -> impl Iterator<Item = &PublicKey> {
    keys.sender().iter().chain(keys.guardian())
}

#[cfg(test)]
#[path = "proof_coverage_test.rs"]
mod proof_coverage_test;

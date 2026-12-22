//! What a prover takes of one block (design §8.2, §8.3): the record of each transaction and
//! the signatures a proof covers. A transaction needs both a representable signer
//! layout and signatures entirely under [`PROVEN_SCHEME`]. Other transactions travel whole.

use itertools::zip_eq;
use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_p2p::authorization_record::{AuthorizationRecord, SignerKeys, record_of};
use starknet_pq_p2p::transaction::Transaction;
use starknet_pq_p2p::units::NetworkId;

use crate::chain_prover::PROVEN_SCHEME;

/// The records and the covered signatures of one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockAuthorizations {
    /// One per transaction, in block order.
    pub(crate) records: Vec<AuthorizationRecord>,
    /// The signatures of the covered transactions, in block order, and within a transaction
    /// sender keys, then guardian keys in list order (design §8.3).
    pub(crate) signatures: Vec<TxSignature>,
}

/// The records and covered signatures of a block whose transactions are `transactions` and
/// whose keys that signed each are `block_signer_keys`, as the node found them when it
/// executed the block, one per transaction: the caller checks that, and a mismatch panics here.
pub(crate) fn block_authorizations(
    network: NetworkId,
    transactions: &[Transaction],
    block_signer_keys: &[SignerKeys],
) -> BlockAuthorizations {
    assert_eq!(
        transactions.len(),
        block_signer_keys.len(),
        "the caller checks the signer keys are one per transaction"
    );
    let records: Vec<AuthorizationRecord> = zip_eq(transactions, block_signer_keys)
        .map(|(transaction, &signer_keys)| {
            record_of(transaction, signer_keys, |scheme| scheme == PROVEN_SCHEME)
        })
        .collect();
    let signatures = zip_eq(transactions, &records)
        .filter(|(_, record)| **record != AuthorizationRecord::NotCovered)
        .flat_map(|(transaction, _)| {
            let tx_hash = transaction.tx_hash(network);
            transaction
                .authorization
                .entries()
                .map(move |(_, signature)| TxSignature {
                    tx_hash,
                    authorization: signature.clone(),
                })
        })
        .collect();
    BlockAuthorizations {
        records,
        signatures,
    }
}

#[cfg(test)]
#[path = "block_authorizations_test.rs"]
mod block_authorizations_test;

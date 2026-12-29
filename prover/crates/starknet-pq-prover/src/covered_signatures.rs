//! The signatures of one block that a proof covers (design §8.2, §8.3).

use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_p2p::proof_coverage::is_covered;
use starknet_pq_p2p::transaction::{SignatureScheme, Transaction};
use starknet_pq_p2p::units::ChainId;

/// The signatures of the covered transactions among `transactions`, a block's, in block order,
/// and within a transaction the sender's keys, then the guardian's, in list order: a
/// transaction is covered when `proves_scheme` holds for every signature's scheme, as the
/// format's verifier says. The prover has no say in which are covered: every node finds the
/// same ones from the block's transaction list ([`starknet_pq_p2p::proof_coverage`]).
pub(crate) fn covered_signatures(
    chain_id: ChainId,
    transactions: &[Transaction],
    proves_scheme: impl Fn(SignatureScheme) -> bool,
) -> Vec<TxSignature> {
    transactions
        .iter()
        .filter(|transaction| is_covered(&transaction.authorization.signers(), &proves_scheme))
        .flat_map(|transaction| {
            let tx_hash = transaction.tx_hash(chain_id);
            transaction
                .authorization
                .entries()
                .map(move |(_, signature)| TxSignature {
                    tx_hash,
                    authorization: signature.clone(),
                })
        })
        .collect()
}

#[cfg(test)]
#[path = "covered_signatures_test.rs"]
mod covered_signatures_test;

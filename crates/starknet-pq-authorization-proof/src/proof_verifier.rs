//! What a node asks of a verifier of authorization proofs (design §8.8).
//!
//! The protocol crate does not know how a proof is made or checked, so the caller supplies the
//! verifier: `starknet-pq-proof-verifier` implements this for each proof format, and a test
//! supplies its own.

use starknet_pq_ledger_core::SignatureScheme;

use crate::authorization_proof::{ProofBytes, ProofOutput, TaggedAuthorizationEntry};

/// A verifier of the proofs of one format. A node derives the entries a proof must cover, asks
/// the verifier what the proof's output is then, and whether the bytes it was sent are a proof
/// with that output (design §8.4, §8.5 step 5).
pub trait ProofVerifier {
    /// The tag of the format whose proofs this verifies (design §8.1). A node accepts proofs
    /// of this format alone.
    fn format(&self) -> u8;

    /// Whether the format has a leaf circuit for signatures of `scheme`. It decides which
    /// transactions a proof covers (design §8.2), so every verifier and every prover of one
    /// format give the same answer.
    fn proves_scheme(&self, scheme: SignatureScheme) -> bool;

    /// The digest of a range whose entries are `entries`, in chain order and block order, each
    /// with the scheme of its key: the output of the range's proof. A format proves the
    /// signatures of a set of schemes, a leaf circuit each, and the tree over a list groups the
    /// entries by scheme, stably, in the format's leaf order, each group in a subtree of its
    /// own (design §8.4): the order of the entries across schemes does not change the digest,
    /// and their order within a scheme does. `None` when no proof of the format covers
    /// `entries`: there are none, or one is of a scheme [`Self::proves_scheme`] refuses.
    fn range_digest(&self, entries: &[TaggedAuthorizationEntry]) -> Option<ProofOutput>;

    /// The output of the chain proof that ends at a range, from `chain_output`, the output of
    /// the chain proof that ends at the range before, and `range_digest`, the range's digest.
    /// The chain proof that ends at the first range is that range's proof, and its output the
    /// range's digest.
    fn fold_output(&self, chain_output: &ProofOutput, range_digest: &ProofOutput) -> ProofOutput;

    /// Whether `proof` is a proof of this format with the public output `output`.
    fn verifies(&self, proof: &ProofBytes, output: &ProofOutput) -> bool;
}

//! The verifier a node is given for its network's proof format (design §8.8).

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput, TaggedAuthorizationEntry};
use starknet_pq_ledger_core::{Digest, SignatureScheme};

use crate::authorization_verifier::AuthorizationVerifier;
use crate::proof_format::ProofFormat;

/// The verifier of one format's proofs, as the peer protocol asks for one: an
/// [`AuthorizationVerifier`] of the format's pinned keys, with the format's tag.
#[derive(Clone, Debug)]
pub struct FormatVerifier {
    format: ProofFormat,
    verifier: AuthorizationVerifier,
}

impl FormatVerifier {
    /// The verifier of `format`'s proofs. It builds no circuit.
    pub fn new(format: ProofFormat) -> Self {
        Self {
            format,
            verifier: AuthorizationVerifier::of_format(format),
        }
    }
}

impl ProofVerifier for FormatVerifier {
    fn format(&self) -> u8 {
        self.format.tag()
    }

    fn proves_scheme(&self, scheme: SignatureScheme) -> bool {
        self.verifier.proves_scheme(scheme)
    }

    fn range_digest(&self, entries: &[TaggedAuthorizationEntry]) -> Option<ProofOutput> {
        self.verifier
            .list_output(entries)
            .map(|output| ProofOutput(output.0))
    }

    fn fold_output(&self, chain_output: &ProofOutput, range_digest: &ProofOutput) -> ProofOutput {
        let output = self
            .verifier
            .combined_output(&Digest(chain_output.0), &Digest(range_digest.0));
        ProofOutput(output.0)
    }

    fn verifies(&self, proof: &ProofBytes, output: &ProofOutput) -> bool {
        self.verifier
            .verify_output(proof.as_slice(), &Digest(output.0))
            .is_ok()
    }
}

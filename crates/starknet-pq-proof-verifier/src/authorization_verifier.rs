//! Verifying an authorization proof against the entries it claims to cover (design §8.8).
//!
//! A verifier needs no circuit: the config a proof is verified under follows from the format's
//! config, and of its circuits it needs their hashes and the fold's preprocessed root
//! ([`CircuitKeys`]), which a node holds as constants pinned per format
//! ([`ProofFormat::circuit_keys`]).

use core::fmt;

use circuit_serialize::deserialize::deserialize_proof_with_config;
use circuit_verifier::component_log_sizes::ComponentLogSizes;
use circuit_verifier::verify::{CircuitConfig, CircuitPublicData, verify_circuit};
use circuits::hash::HashValue;
pub use starknet_pq_authorization_proof::MAX_AUTHORIZATION_PROOF_BYTES;
use starknet_pq_authorization_proof::TaggedAuthorizationEntry;
use starknet_pq_ledger_core::{DIGEST_BYTES, Digest, SignatureScheme};
use stwo::core::vcs::blake2_hash::Blake2sHash;

use crate::authorization_tree::{LeafHashes, TreeHashes, combined_output, root_output};
use crate::proof_config::{AuthorizationProofConfig, InvalidLeavesError};
use crate::proof_format::ProofFormat;

/// What a verifier needs of the circuits of a format's tree: the hash of each, which a fold
/// computes of the child it verifies and the root's output depends on, and the root of the
/// fold circuit's preprocessed trace, which every root proof and combined proof is checked
/// against. Building the circuits gives them; a node holds them pinned
/// ([`ProofFormat::circuit_keys`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CircuitKeys {
    /// The keys of each scheme's leaf and leaf fold, in the order of the config's leaves.
    pub leaves: Vec<LeafKeys>,
    pub fold_circuit_hash: [u8; DIGEST_BYTES],
    pub fold_root: [u8; DIGEST_BYTES],
}

/// The hashes of the leaf and the leaf fold of one scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeafKeys {
    pub scheme: SignatureScheme,
    pub leaf_circuit_hash: [u8; DIGEST_BYTES],
    pub leaf_fold_circuit_hash: [u8; DIGEST_BYTES],
}

/// Why an authorization proof was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The list is empty: no authorization proof covers it.
    Empty,
    /// An entry of the list is of a scheme the config has no leaf of: no proof of the format
    /// covers it.
    UnprovenScheme(SignatureScheme),
    /// The bytes are longer than [`MAX_AUTHORIZATION_PROOF_BYTES`], or not exactly one proof in
    /// the layout of the config's folds.
    Malformed,
    /// The bytes are a proof in that layout, but not of this list under this config: the
    /// circuit verifier rejects it.
    Rejected,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "no proof covers an empty list"),
            Self::UnprovenScheme(scheme) => write!(
                formatter,
                "no proof of the format covers a signature of {}",
                scheme.name()
            ),
            Self::Malformed => write!(formatter, "malformed authorization proof"),
            Self::Rejected => write!(formatter, "the proof does not prove this list"),
        }
    }
}

impl std::error::Error for VerifyError {}

/// Verifies authorization proofs made under one config. Keeps a few hundred bytes: the config
/// of a proof (the folds'), the fold circuit's preprocessed root, and the circuits' hashes.
#[derive(Clone, Debug)]
pub struct AuthorizationVerifier {
    hashes: TreeHashes,
    /// The config of the fold circuit, which every proof given to the verifier is of: its FRI
    /// parameters and the components of the folds' target sizes.
    circuit_config: CircuitConfig,
    fold_root: Blake2sHash,
}

impl AuthorizationVerifier {
    /// The verifier of `format`'s proofs, from the format's config and its pinned circuit
    /// keys. It builds no circuit, so it costs nothing to make.
    pub fn of_format(format: ProofFormat) -> Self {
        Self::new(&format.config(), &format.circuit_keys())
            .expect("every format's leaves keep their invariant and its keys name them")
    }

    /// A verifier of the proofs of the tree of `config`, whose circuits have `keys`. The keys
    /// are the caller's word: with keys that are not those of `config`'s circuits it accepts
    /// no proof of them. A prover, which builds the circuits, gives the keys it computed; a
    /// node uses [`Self::of_format`].
    ///
    /// # Errors
    ///
    /// [`InvalidLeavesError`] if `config.leaves` breaks its invariant
    /// ([`AuthorizationProofConfig::check_leaves`]), or `keys.leaves` are not of the same
    /// schemes in the same order ([`InvalidLeavesError::KeysNotOfTheLeaves`]).
    pub fn new(
        config: &AuthorizationProofConfig,
        keys: &CircuitKeys,
    ) -> Result<Self, InvalidLeavesError> {
        config.check_leaves()?;
        let keys_of_the_leaves = config.leaves.len() == keys.leaves.len()
            && config
                .leaves
                .iter()
                .zip(&keys.leaves)
                .all(|(leaf, leaf_keys)| leaf.scheme == leaf_keys.scheme);
        if !keys_of_the_leaves {
            return Err(InvalidLeavesError::KeysNotOfTheLeaves);
        }
        let leaves = config
            .leaves
            .iter()
            .zip(&keys.leaves)
            .map(
                |(
                    leaf,
                    &LeafKeys {
                        scheme: _,
                        leaf_circuit_hash,
                        leaf_fold_circuit_hash,
                    },
                )| LeafHashes {
                    scheme: leaf.scheme,
                    signatures: leaf.signatures,
                    leaf_circuit_hash,
                    leaf_fold_circuit_hash,
                },
            )
            .collect();
        Ok(Self {
            hashes: TreeHashes {
                leaves,
                fold_circuit_hash: keys.fold_circuit_hash,
            },
            circuit_config: CircuitConfig {
                fri_params: config.fri_params,
                component_log_sizes: ComponentLogSizes::from_padded_sizes(
                    &config.fold_target_sizes,
                ),
            },
            fold_root: Blake2sHash(keys.fold_root),
        })
    }

    /// Accepts `proof_bytes` only if it proves of every one of `entries` that a key with its
    /// key hash signed its transaction: it must be a proof of the fold circuit whose public
    /// output is the root output of the tree over `entries`: grouped by scheme, stably, in the
    /// order of the config's leaves, each group proven in its own order in the subtree of its
    /// scheme's leaf, and the subtrees' roots folded in that order (see the
    /// `authorization_tree` module).
    ///
    /// # Errors
    ///
    /// [`VerifyError::Empty`] if `entries` is empty; [`VerifyError::UnprovenScheme`] for the
    /// first entry of a scheme the config has no leaf of; [`VerifyError::Malformed`] if
    /// `proof_bytes` is over [`MAX_AUTHORIZATION_PROOF_BYTES`], checked before any parsing, or
    /// not exactly one proof in the folds' layout; [`VerifyError::Rejected`] if
    /// the circuit verifier rejects it, which includes a proof of another list.
    pub fn verify(
        &self,
        proof_bytes: &[u8],
        entries: &[TaggedAuthorizationEntry],
    ) -> Result<(), VerifyError> {
        let output = self.list_output(entries).ok_or_else(|| {
            // No output: the list is empty, or an entry is of a scheme with no leaf.
            match entries
                .iter()
                .find(|covered| self.hashes.leaf_of(covered.scheme).is_none())
            {
                Some(unproven_entry) => VerifyError::UnprovenScheme(unproven_entry.scheme),
                None => VerifyError::Empty,
            }
        })?;
        self.verify_output(proof_bytes, &output)
    }

    /// Whether the config has a leaf for signatures of `scheme`.
    pub fn proves_scheme(&self, scheme: SignatureScheme) -> bool {
        self.hashes.leaf_of(scheme).is_some()
    }

    /// The public output of the proof of `entries`, grouped by scheme in the leaves' order and
    /// each group in its own order under its scheme's leaf, as [`Self::verify`] says: what it
    /// checks a proof against. `None` for an empty list, or one
    /// with an entry of a scheme the config has no leaf of: no proof covers either.
    pub fn list_output(&self, entries: &[TaggedAuthorizationEntry]) -> Option<Digest> {
        root_output(entries, &self.hashes)
    }

    /// The public output of the proof that combines two proofs, in this order, whose outputs
    /// are `left` and `right` (the prover's `combine`). Each is the output of
    /// a list ([`Self::list_output`]) or of an earlier combination.
    pub fn combined_output(&self, left: &Digest, right: &Digest) -> Digest {
        combined_output(left, right, &self.hashes)
    }

    /// The public output of the one proof that covers lists with outputs `list_outputs`, in
    /// this order, combined one after the other from the left: the first list's proof, then
    /// each next one combined onto what came before. `None` for no list.
    pub fn chain_output(&self, list_outputs: &[Digest]) -> Option<Digest> {
        let (first, rest) = list_outputs.split_first()?;
        Some(
            rest.iter()
                .fold(*first, |chain, next| self.combined_output(&chain, next)),
        )
    }

    /// Accepts `proof_bytes` only if it is a proof of the tree's fold circuit with public
    /// output `output`. With the output of a list this is [`Self::verify`]; with a combined
    /// output ([`Self::combined_output`], [`Self::chain_output`]) it attests every entry of
    /// every list the output was computed from.
    ///
    /// # Errors
    ///
    /// [`VerifyError::Malformed`] if `proof_bytes` is over [`MAX_AUTHORIZATION_PROOF_BYTES`],
    /// checked before any parsing, or not exactly one proof in the folds' layout;
    /// [`VerifyError::Rejected`] if the circuit verifier rejects it, which includes a proof
    /// with another output.
    pub fn verify_output(&self, proof_bytes: &[u8], output: &Digest) -> Result<(), VerifyError> {
        if proof_bytes.len() > MAX_AUTHORIZATION_PROOF_BYTES {
            return Err(VerifyError::Malformed);
        }
        let proof_config = self.circuit_config.proof_config();
        let mut remaining = proof_bytes;
        let proof = deserialize_proof_with_config(&mut remaining, &proof_config)
            .map_err(|_| VerifyError::Malformed)?;
        if !remaining.is_empty() {
            return Err(VerifyError::Malformed);
        }
        verify_circuit(
            self.circuit_config.clone(),
            HashValue::from(self.fold_root),
            proof,
            CircuitPublicData {
                output_digest: HashValue::from(Blake2sHash(*output.as_bytes())),
            },
        )
        .map(|_verified_circuit| ())
        .map_err(|_| VerifyError::Rejected)
    }
}

#[cfg(test)]
#[path = "authorization_verifier_test.rs"]
mod authorization_verifier_test;

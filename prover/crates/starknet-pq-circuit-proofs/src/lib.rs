//! Authorization proofs on the stwo circuit prover, and the circuit gadgets they are built from.
//!
//! An authorization proof covers an ordered list of entries, one per signature: a transaction
//! hash and a key hash (design §8.1), each with the scheme of its key. It attests of every one
//! that a key of that scheme with that hash signed that transaction. It does not say whose key it
//! is: a node compares the key hashes with the account definitions in its state. It proves no
//! execution and carries no state root.
//!
//! The proof is recursive: a leaf proof verifies a few signatures of one scheme, and folds
//! verify two proofs each, up to one root proof per scheme, then one root proof. The root proof
//! has the same size whatever the number of signatures. The prover proves one leaf or fold at a
//! time and folds each proof in as soon as its partner exists, so besides the signatures it holds
//! one circuit and at most one finished proof per level of each scheme's tree. A verifier
//! recomputes the root's output from the entries and checks the one root proof.
//!
//! Root proofs combine: the fold verifies two of them as it verifies any two nodes, so the
//! proofs of several lists become one proof of the same size, whose output a verifier
//! recomputes from the lists' outputs in the order they were combined.
//!
//! - `wires`: the wire types the circuits share and the gadgets that make and compare them: the
//!   byte, word, limb and bit aliases, the order of a word's bytes, an SLH node and public key as
//!   words, constant bytes, the bytes of a word, equality of words, and `half`, the inverse of two.
//! - `ledger_hash`: the protocol's hash in the circuit, the one place that follows it.
//! - `slh_blake2s` and `slh_sha2`: the BLAKE2s and SHA2 hash suites of SLH-DSA, each the
//!   verifier's `SlhHashes`, on the circuits crate's BLAKE2s and SHA-256 gates.
//! - `slh_circuit`: SLH-DSA signature constraints at the 128s and 128f parameter sets, generic
//!   over the hash suite (`SlhHashes`): the four schemes of the protocol.
//! - `tx_signature`: [`TxSignature`], a signature for a proof to cover, and its entry. The
//!   entries and the digest of a list of them are the peer protocol's
//!   (`starknet_pq_authorization_proof`).
//! - `authorization_circuit`: the leaf circuit of each scheme.
//! - `tree_circuits`: building and checking the leaf and leaf fold circuits of each scheme of a
//!   config and its fold, and committing to them once, for all the proofs a prover makes to
//!   borrow.
//! - `authorization_prover`: [`AuthorizationProver`], and [`ProofInProgress`] for signatures
//!   that arrive over time.
//! - The tree's shape, the config, the formats and the verifier are the stable workspace's
//!   (`starknet_pq_proof_verifier`), which every node has; the prover proves what that
//!   verifier checks, and [`build_circuit_keys`] gives the keys it pins.
//! - `stwo_backend`: the steps every circuit shares on the proving repo's prover: padding,
//!   proving, reading a proof and the fold's shape. `authorization_prover` builds each fold it
//!   proves on the multiverifier.

mod authorization_circuit;
mod authorization_prover;
mod ledger_hash;
mod slh_blake2s;
mod slh_circuit;
mod slh_sha2;
mod stwo_backend;
mod tree_circuits;
mod tx_signature;
pub mod wires;

pub use authorization_prover::{AuthorizationProver, CombinedSide, ProofInProgress, ProveError};
pub use starknet_pq_proof_verifier::{
    AuthorizationProofConfig, AuthorizationVerifier, CircuitKeys, LeafConfig,
    MAX_AUTHORIZATION_PROOF_BYTES, ProofFormat, VerifyError,
};
pub use tree_circuits::{SetupError, TreeCircuit, build_circuit_keys};
pub use tx_signature::TxSignature;

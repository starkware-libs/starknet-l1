//! The steps every circuit in this crate shares: padding a finalized circuit to its tree's target
//! sizes and building its prover, which commits to the circuit once (every proof of it opens the
//! commitment), proving it, folding two proofs in the multiverifier, and reading a serialized
//! proof.

use std::sync::Arc;

use circuit_common::finalize::{ComponentSizes, pad_to_targets};
use circuit_prover::prover::prepare_circuit_proof_for_circuit_verifier;
use circuit_serialize::deserialize::deserialize_proof_with_config;
use circuit_serialize::serialize::CircuitSerialize;
use circuit_verifier::multiverifier::{
    CircuitVerifierInput, SharedConfig, build_multiverifier_circuit,
    build_multiverifier_context_from_shared_config,
};
use circuit_verifier::verify::CircuitConfig;
use circuits::context::FinalizedContext;
use circuits::hash::HashValue;
use circuits::ivalue::{IValue, NoValue};
use circuits_stark_verifier::proof::Proof;
use starknet_pq_ledger_core::Digest;
use stwo::core::fields::qm31::QM31;
use stwo::core::fri::FriParams;
use stwo::core::vcs::blake2_hash::Blake2sHash;
use stwo::core::vcs_lifted::blake2_merkle::Blake2sMerkleChannel;
use stwo::prover::ProvingError;
use stwo::prover::backend::simd::SimdBackend;
use stwo::prover::caches::ProverCaches;

/// The proving repo's prover of one padded circuit, over the BLAKE2s Merkle channel the circuit
/// verifier reads: the circuit's preprocessed trace, its FRI parameters and the shared caches.
/// It commits to the trace the first time it is asked for its root, its circuit hash or a proof,
/// and keeps the commitment for every later one.
pub(crate) type CircuitProver = circuit_prover::prover::CircuitProver<Blake2sMerkleChannel>;

/// The twiddles and the column pool the circuits of a tree share, through their provers.
pub(crate) type Caches = Arc<ProverCaches<SimdBackend>>;

/// A proof of one node of a tree, in the form a fold verifies it: the proof, its circuit's
/// preprocessed root, and its public output.
#[derive(Clone)]
pub(crate) struct ProvenNode {
    pub proof: Proof<QM31>,
    pub preprocessed_root: Blake2sHash,
    pub output_digest: HashValue<QM31>,
}

/// The prover of `context` padded to `target_sizes`, with its preprocessed trace, under
/// `fri_params` and with `caches`.
pub(crate) fn pad_and_build_prover<Value: IValue>(
    mut context: FinalizedContext<Value>,
    target_sizes: &ComponentSizes,
    fri_params: FriParams,
    caches: &Caches,
) -> CircuitProver {
    pad_to_targets(&mut context, target_sizes);
    // The prover pads each component to a power of two, which the targets already are, so it
    // leaves the context as padded here: the same as `prove_padded` pads a witness.
    CircuitProver::with_caches(&mut context, fri_params, Arc::clone(caches))
}

/// Pads `context`, whose wires all hold values, to `target_sizes` and proves it against
/// `prover`, the prover of its circuit at those sizes. The column buffers the proof gives back
/// to the shared caches' pool are dropped once it ends, whether or not it succeeds.
pub(crate) fn prove_padded(
    mut context: FinalizedContext<QM31>,
    target_sizes: &ComponentSizes,
    prover: &CircuitProver,
) -> Result<ProvenNode, ProvingError> {
    pad_to_targets(&mut context, target_sizes);
    let proving_result = prover.prove_circuit(context.values());
    // The pool keeps every buffer a proof gives back, by its exact size, for as long as the
    // provers live, and every circuit of the tree shares it. Leaves and folds use mostly different
    // sizes, so a pool kept across proofs holds the scratch space of each circuit proven so far
    // while a proof uses one: under the standard format, a leaf proven after a fold carries the
    // fold's 9 GiB besides its own, and once a worker has proven both schemes it holds both
    // leaves' scratch space, which a 128 GB machine does not. Cleared, the pool keeps no buffer
    // between proofs: they go back to the allocator, which returns them to the system only if it is
    // set to.
    prover.caches().base_column_pool.clear();
    let circuit_proof = proving_result?;
    // The circuit's config says which components its proof has: the SHA-256 ones only when
    // the circuit uses them.
    let (proof, public_data) =
        prepare_circuit_proof_for_circuit_verifier(circuit_proof, prover.circuit_config());
    Ok(ProvenNode {
        proof,
        preprocessed_root: prover.preprocessed_root(),
        output_digest: public_data.output_digest,
    })
}

/// The fold circuit without values: a multiverifier that verifies two proofs of circuits with
/// `shared_config`'s layout.
pub(crate) fn fold_shape(shared_config: &SharedConfig) -> FinalizedContext<NoValue> {
    build_multiverifier_context_from_shared_config(shared_config)
}

/// The fold circuit that verifies `left` and then `right`, with every wire's value.
pub(crate) fn fold_with_witness(
    left: &ProvenNode,
    right: &ProvenNode,
    shared_config: &SharedConfig,
) -> FinalizedContext<QM31> {
    let input = |node: &ProvenNode| CircuitVerifierInput {
        proof: node.proof.clone(),
        preprocessed_root: HashValue::from(node.preprocessed_root),
        output_digest: node.output_digest.clone(),
    };
    build_multiverifier_circuit(vec![input(left), input(right)], shared_config)
}

/// `proof`'s bytes in the circuit verifier's format.
pub(crate) fn serialize_proof(proof: &Proof<QM31>) -> Vec<u8> {
    let mut proof_bytes = Vec::new();
    proof.serialize(&mut proof_bytes);
    proof_bytes
}

/// The bytes are not exactly one proof in the circuit's layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MalformedProof;

/// The config of a circuit padded to `target_sizes` and proven under `fri_params`: what a
/// proof of it is verified against, and what a fold over such proofs is built with.
pub(crate) fn circuit_config_of(
    target_sizes: &ComponentSizes,
    fri_params: FriParams,
) -> CircuitConfig {
    CircuitConfig::padded_to(fri_params, target_sizes)
}

/// `proof_bytes` as exactly one proof of a circuit with `circuit_config`. Nothing is verified.
pub(crate) fn deserialize_proof(
    proof_bytes: &[u8],
    circuit_config: &CircuitConfig,
) -> Result<Proof<QM31>, MalformedProof> {
    let proof_config = circuit_config.proof_config();
    let mut remaining = proof_bytes;
    let proof =
        deserialize_proof_with_config(&mut remaining, &proof_config).map_err(|_| MalformedProof)?;
    if !remaining.is_empty() {
        return Err(MalformedProof);
    }
    Ok(proof)
}

/// A node's public output as the fold reads it.
pub(crate) fn output_value(output_digest: &Digest) -> HashValue<QM31> {
    HashValue::from(Blake2sHash(*output_digest.as_bytes()))
}

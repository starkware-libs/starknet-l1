//! Proving a list of signatures: in a subtree per scheme, a leaf proof per `signatures` of the
//! scheme's, folded two by two by its leaf fold, then two by two by the fold; then the subtrees'
//! roots folded from the left into one root proof (see
//! `starknet_pq_proof_verifier::authorization_tree`), all at once or as the signatures arrive.

use core::fmt;

use circuit_verifier::multiverifier::{CircuitVerifierInput, build_multiverifier_circuit};
use circuits::hash::HashValue;
use starknet_pq_ledger_core::{Digest, SignatureScheme};
use starknet_pq_proof_verifier::authorization_tree::TreeBuilder;
use starknet_pq_proof_verifier::{
    AuthorizationProofConfig, AuthorizationVerifier, LeafConfig, VerifyError,
};
use stwo::core::fields::qm31::QM31;
use stwo::core::vcs::blake2_hash::Blake2sHash;

use crate::authorization_circuit::{AuthorizationWitness, build_leaf};
use crate::stwo_backend::{ProvenNode, deserialize_proof, prove_padded, serialize_proof};
use crate::tree_circuits::{LeafProvers, SetupError, TreeKeys, TreeProvers};
use crate::tx_signature::TxSignature;

/// Why no authorization proof was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProveError {
    /// The list is empty: there is nothing to prove.
    Empty,
    /// The signature at `signature_index` is of a scheme the config has no leaf of.
    UnsupportedScheme {
        signature_index: usize,
        scheme: SignatureScheme,
    },
    /// The signature at `signature_index` does not verify on its transaction hash under its key,
    /// so the statement is false.
    InvalidSignature { signature_index: usize },
    /// A circuit did not hold, or the proving backend failed, on a true statement: a fault of
    /// this crate or of the backend.
    ProvingFailed,
    /// A proof given to combine is not exactly one proof in the folds' layout.
    MalformedProof { side: CombinedSide },
    /// A proof given to combine is not a proof of the tree's fold circuit with the output
    /// given for it.
    RejectedProof { side: CombinedSide },
}

impl fmt::Display for ProveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "no signatures to prove"),
            Self::UnsupportedScheme {
                signature_index,
                scheme,
            } => write!(
                formatter,
                "signature {signature_index} is of {}, which the config proves no leaf of",
                scheme.name()
            ),
            Self::InvalidSignature { signature_index } => {
                write!(formatter, "signature {signature_index} does not verify")
            }
            Self::ProvingFailed => write!(formatter, "the proving backend failed"),
            Self::MalformedProof { side } => {
                write!(formatter, "the {} proof is malformed", side.name())
            }
            Self::RejectedProof { side } => write!(
                formatter,
                "the {} proof does not have the output given for it",
                side.name()
            ),
        }
    }
}

impl std::error::Error for ProveError {}

/// One of the two proofs [`AuthorizationProver::combine`] takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombinedSide {
    Left,
    Right,
}

impl CombinedSide {
    const fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Makes authorization proofs under one config. Holds the provers of the tree's circuits, with
/// their preprocessed traces and the commitments to them, which every proof borrows. Under
/// [`AuthorizationProofConfig::standard`], in a process whose allocator returns freed memory
/// (`spq-prover`'s image sets glibc's), a prover peaked at 126.4 GiB proving two
/// SLH-BLAKE2s-128s leaves with the four leaves committed, and with the two 128s leaves
/// alone at 98.8 GiB proving four SLH-DSA-SHA2-128s leaves and at 105.4 GiB proving two
/// leaves of each 128s scheme: the commitments, 34 GiB with the two 128s leaves and about
/// 21 GiB more with the four, and one proof's column buffers, which each proof drops when
/// it ends.
pub struct AuthorizationProver {
    provers: TreeProvers,
    keys: TreeKeys,
    /// The verifier of this tree's proofs, which checks a proof given to combine.
    verifier: AuthorizationVerifier,
}

impl AuthorizationProver {
    /// A prover for `config`'s tree. Builds and commits to its circuits, which takes seconds.
    ///
    /// # Errors
    ///
    /// The [`SetupError`] of a config whose circuits do not fit its target.
    pub fn new(config: &AuthorizationProofConfig) -> Result<Self, SetupError> {
        let provers = TreeProvers::build(config)?;
        provers.commit();
        let keys = provers.keys();
        // The circuits were built, so the config's leaves keep their invariant, and the keys
        // are of its leaves.
        let verifier = AuthorizationVerifier::new(config, &keys.circuit_keys())
            .map_err(SetupError::InvalidLeaves)?;
        Ok(Self {
            provers,
            keys,
            verifier,
        })
    }

    /// Proves of every one of `signatures` that its key signed its transaction, and returns
    /// the root proof's bytes. Its public output is the root output of the tree over the
    /// signatures' entries ([`TxSignature::entry`]) in this order; an
    /// [`crate::AuthorizationVerifier`] of the same config recomputes it.
    ///
    /// Each signature is first verified natively, so a false statement is reported with the
    /// signature it concerns rather than as a failed proof. Then, in the subtree of its scheme,
    /// the leaves are proven one by one, each folded in as soon as its partner exists: for a
    /// scheme with `n` signatures and `l = ⌈n / signatures⌉` leaves, `l` leaf proofs at the
    /// leaf's trace size, then `⌈l / 2⌉` leaf folds and `max(1, ⌈l / 2⌉ - 1)` folds at the
    /// folds' trace size; then one fold per subtree beyond the first. Beyond the signatures of
    /// an unproven leaf per scheme, the prover holds the circuit being proven and at most
    /// ⌊log2(⌈l / 2⌉)⌋ + 2 finished proofs per scheme.
    ///
    /// # Errors
    ///
    /// [`ProveError::Empty`] for no signatures; [`ProveError::UnsupportedScheme`] for the first
    /// one of a scheme the config has no leaf of; [`ProveError::InvalidSignature`] for the first
    /// one that does not verify; [`ProveError::ProvingFailed`] if a circuit does not hold or the
    /// backend fails.
    pub fn prove(&self, signatures: &[TxSignature]) -> Result<Vec<u8>, ProveError> {
        check_signatures(&self.provers.config.leaves, signatures)?;
        let mut proof = self.start();
        for signature in signatures {
            proof.push_checked(signature)?;
        }
        proof.finish()
    }

    /// A proof to which signatures are pushed as they arrive. Each leaf is proven, and folded
    /// in, as soon as its signatures are pushed, so [`ProofInProgress::finish`] has only each
    /// scheme's last leaf, its leaf fold and the folds of the trailing subtrees left to prove,
    /// and the folds of the schemes' roots.
    pub fn start(&self) -> ProofInProgress<'_> {
        ProofInProgress {
            prover: self,
            subtrees: self
                .provers
                .leaves
                .iter()
                .map(|leaf| SchemeSubtree {
                    leaf_witnesses: Vec::with_capacity(leaf.config.signatures),
                    tree: TreeBuilder::new(),
                    num_signatures: 0,
                })
                .collect(),
            num_signatures: 0,
            failed: false,
        }
    }

    /// Combines two proofs into one of the same size: the proof with output `left_output`,
    /// then the one with output `right_output`. Each is a proof of a list
    /// ([`Self::prove`]) or itself a combined proof, so a chain of lists is proven by one
    /// proof, extended one list at a time. The result's output is
    /// [`crate::AuthorizationVerifier::combined_output`] of the two, and it attests what both
    /// attest: every entry of every list under them.
    ///
    /// Each proof is verified first, so one that is not what it is said to be is reported,
    /// with its side, and not as a failed proof. Then one fold is proven, at the folds' trace
    /// size: the cost of one fold of a list's tree, whatever the proofs cover.
    ///
    /// # Errors
    ///
    /// [`ProveError::MalformedProof`] for bytes that are not one proof in the folds' layout;
    /// [`ProveError::RejectedProof`] for a proof that the fold circuit's verifier rejects for
    /// the output given; [`ProveError::ProvingFailed`] if the fold does not hold or the
    /// backend fails.
    pub fn combine(
        &self,
        left_proof: &[u8],
        left_output: &Digest,
        right_proof: &[u8],
        right_output: &Digest,
    ) -> Result<Vec<u8>, ProveError> {
        let left = self.verify_proof_to_fold(CombinedSide::Left, left_proof, left_output)?;
        let right = self.verify_proof_to_fold(CombinedSide::Right, right_proof, right_output)?;
        let combined = self.prove_fold(TreeFold::Fold, &left, &right)?;
        Ok(serialize_proof(&combined.proof))
    }

    /// `proof_bytes` as a node the fold verifies, once it is checked to be a proof of the fold
    /// circuit with output `output`.
    fn verify_proof_to_fold(
        &self,
        side: CombinedSide,
        proof_bytes: &[u8],
        output: &Digest,
    ) -> Result<ProvenNode, ProveError> {
        self.verifier
            .verify_output(proof_bytes, output)
            .map_err(|error| match error {
                VerifyError::Rejected => ProveError::RejectedProof { side },
                VerifyError::Malformed => ProveError::MalformedProof { side },
                VerifyError::Empty | VerifyError::UnprovenScheme(_) => {
                    unreachable!("verify_output checks a proof against an output, not a list")
                }
            })?;
        let proof = deserialize_proof(proof_bytes, &self.keys.circuit_config)
            .map_err(|_| ProveError::MalformedProof { side })?;
        Ok(ProvenNode {
            proof,
            preprocessed_root: self.keys.fold_root,
            output_digest: HashValue::from(Blake2sHash(*output.as_bytes())),
        })
    }

    /// Proves `leaf`'s circuit of `witnesses`, which are of its scheme.
    fn prove_leaf(
        &self,
        leaf: &LeafProvers,
        witnesses: &[AuthorizationWitness],
    ) -> Result<ProvenNode, ProveError> {
        // Every signature verified natively, so the circuit holds; one that does not is a
        // fault of this crate.
        let context = build_leaf::<QM31>(leaf.scheme, witnesses);
        if !context.is_circuit_valid() {
            return Err(ProveError::ProvingFailed);
        }
        prove_padded(context, &leaf.config.target_sizes, &leaf.leaf)
            .map_err(|_| ProveError::ProvingFailed)
    }

    /// Proves `fold` of `left` and then `right`: two leaf proofs of a scheme for its leaf fold,
    /// two proofs of any fold for the fold.
    fn prove_fold(
        &self,
        fold: TreeFold<'_>,
        left: &ProvenNode,
        right: &ProvenNode,
    ) -> Result<ProvenNode, ProveError> {
        let provers = &self.provers;
        let (children_shared_config, prover) = match fold {
            TreeFold::LeafFold(leaf) => (&leaf.shared_config, leaf.leaf_fold.as_ref()),
            TreeFold::Fold => (&provers.fold_shared_config, &provers.fold),
        };
        // Each child was proven here by the circuit `fold` takes its children from, or accepted
        // by the fold circuit's verifier for the output it is folded under
        // (`verify_proof_to_fold`), so the fold holds.
        let input = |node: &ProvenNode| CircuitVerifierInput {
            proof: node.proof.clone(),
            preprocessed_root: HashValue::from(node.preprocessed_root),
            output_digest: node.output_digest.clone(),
        };
        let context =
            build_multiverifier_circuit(vec![input(left), input(right)], children_shared_config);
        if !context.is_circuit_valid() {
            return Err(ProveError::ProvingFailed);
        }
        prove_padded(context, &provers.config.fold_target_sizes, prover)
            .map_err(|_| ProveError::ProvingFailed)
    }
}

/// One of the tree's folds.
#[derive(Clone, Copy)]
enum TreeFold<'provers> {
    /// Verifies two leaf proofs of a scheme: its leaf fold.
    LeafFold(&'provers LeafProvers),
    /// Verifies two proofs of any fold.
    Fold,
}

/// The subtree of one scheme's signatures, as it is built.
struct SchemeSubtree {
    /// The witnesses of the leaf not proven yet, fewer than the leaf's signatures.
    leaf_witnesses: Vec<AuthorizationWitness>,
    tree: TreeBuilder<ProvenNode>,
    num_signatures: usize,
}

impl SchemeSubtree {
    /// Proves `leaf`'s circuit of the full leaf's witnesses and folds it in.
    fn prove_full_leaf(
        &mut self,
        prover: &AuthorizationProver,
        leaf: &LeafProvers,
    ) -> Result<(), ProveError> {
        let witnesses = std::mem::take(&mut self.leaf_witnesses);
        let proven = prover.prove_leaf(leaf, &witnesses)?;
        self.tree.push_leaf(
            proven,
            &mut |left, right| prover.prove_fold(TreeFold::LeafFold(leaf), left, right),
            &mut |left, right| prover.prove_fold(TreeFold::Fold, left, right),
        )
    }
}

/// The proof of a list of signatures pushed one by one: [`AuthorizationProver::prove`] of the
/// same signatures in the same order gives the same proof.
///
/// It holds, per scheme, the witnesses of the leaf being filled and at most
/// ⌊log2(⌈leaves / 2⌉)⌋ + 2 finished proofs, not the signatures.
pub struct ProofInProgress<'prover> {
    prover: &'prover AuthorizationProver,
    /// The subtree of each scheme the config proves, one per leaf of `prover.provers`, in
    /// their order.
    subtrees: Vec<SchemeSubtree>,
    num_signatures: usize,
    /// A leaf or a fold failed, so a tree lost a node: every later call fails.
    failed: bool,
}

impl ProofInProgress<'_> {
    /// Adds `signature` after those pushed before. It is verified natively first; when it
    /// completes a leaf, the leaf and the folds it completes are proven before this returns.
    ///
    /// # Errors
    ///
    /// [`ProveError::UnsupportedScheme`] or [`ProveError::InvalidSignature`], with
    /// `signature_index` the signature's position in the list, if the prover cannot prove it:
    /// it is not added, and the proof can go on without it, as the proof of a list without it.
    /// A caller that must prove a given list, such as the signatures of a range of blocks,
    /// cannot use it then. [`ProveError::ProvingFailed`] if a circuit does not hold or the
    /// backend fails, now or on an earlier call: the proof is lost.
    pub fn push(&mut self, signature: &TxSignature) -> Result<(), ProveError> {
        if self.failed {
            return Err(ProveError::ProvingFailed);
        }
        check_signature(
            &self.prover.provers.config.leaves,
            self.num_signatures,
            signature,
        )?;
        self.push_checked(signature)
    }

    /// Signatures pushed so far.
    pub const fn num_signatures(&self) -> usize {
        self.num_signatures
    }

    /// The root proof's bytes over every signature pushed. Each scheme's last leaf, if not full,
    /// is filled by repeating its last signature, as [`AuthorizationProver::prove`] does; the
    /// roots of the schemes' subtrees are then folded from the left, in the order of the
    /// config's leaves.
    ///
    /// # Errors
    ///
    /// [`ProveError::Empty`] if nothing was pushed; [`ProveError::ProvingFailed`] if a circuit
    /// does not hold or the backend fails, now or on an earlier call.
    pub fn finish(mut self) -> Result<Vec<u8>, ProveError> {
        if self.failed {
            return Err(ProveError::ProvingFailed);
        }
        if self.num_signatures == 0 {
            return Err(ProveError::Empty);
        }
        let prover = self.prover;
        let mut root: Option<ProvenNode> = None;
        let subtrees = std::mem::take(&mut self.subtrees);
        for (leaf, mut subtree) in prover.provers.leaves.iter().zip(subtrees) {
            if subtree.num_signatures == 0 {
                continue;
            }
            if let Some(last) = subtree.leaf_witnesses.last().cloned() {
                subtree.leaf_witnesses.resize(leaf.config.signatures, last);
                subtree.prove_full_leaf(prover, leaf)?;
            }
            let subtree_root = subtree.tree.finish(
                &mut |left, right| prover.prove_fold(TreeFold::LeafFold(leaf), left, right),
                &mut |left, right| prover.prove_fold(TreeFold::Fold, left, right),
            )?;
            root = Some(match root {
                None => subtree_root,
                Some(left) => prover.prove_fold(TreeFold::Fold, &left, &subtree_root)?,
            });
        }
        let root = root.expect("a signature was pushed, so a subtree has one");
        Ok(serialize_proof(&root.proof))
    }

    /// [`Self::push`] of a signature that was verified natively.
    fn push_checked(&mut self, signature: &TxSignature) -> Result<(), ProveError> {
        let prover = self.prover;
        let witness = AuthorizationWitness::of(signature);
        let (leaf, subtree) = prover
            .provers
            .leaves
            .iter()
            .zip(&mut self.subtrees)
            .find(|(leaf, _)| leaf.scheme == witness.scheme)
            .expect("the signature's scheme was checked to be one the config has a leaf of");
        subtree.leaf_witnesses.push(witness);
        subtree.num_signatures += 1;
        self.num_signatures += 1;
        if subtree.leaf_witnesses.len() == leaf.config.signatures {
            // A leaf or a fold lost is a tree lost: the proof is marked failed.
            let result = subtree.prove_full_leaf(prover, leaf);
            self.failed = result.is_err();
            result?;
        }
        Ok(())
    }
}

/// Checks natively what the leaf circuits of a config with `leaves` prove of `signatures`, so a
/// list the prover cannot prove is refused before any circuit is built.
///
/// # Errors
///
/// [`ProveError::Empty`] for no signatures; [`ProveError::UnsupportedScheme`] for the first one
/// of a scheme `leaves` has no leaf of; [`ProveError::InvalidSignature`] for the first one that
/// does not verify.
fn check_signatures(leaves: &[LeafConfig], signatures: &[TxSignature]) -> Result<(), ProveError> {
    if signatures.is_empty() {
        return Err(ProveError::Empty);
    }
    for (signature_index, signature) in signatures.iter().enumerate() {
        check_signature(leaves, signature_index, signature)?;
    }
    Ok(())
}

/// Checks natively what the leaf circuit of its scheme proves of `signature`, at
/// `signature_index` in its list: that its key signed its transaction hash. The key's hash is
/// the entry's by construction ([`TxSignature::entry`]).
///
/// # Errors
///
/// [`ProveError::UnsupportedScheme`] if `leaves` has no leaf of its scheme;
/// [`ProveError::InvalidSignature`] if it does not verify.
fn check_signature(
    leaves: &[LeafConfig],
    signature_index: usize,
    signature: &TxSignature,
) -> Result<(), ProveError> {
    let scheme = signature.authorization.scheme();
    if !leaves.iter().any(|leaf| leaf.scheme == scheme) {
        return Err(ProveError::UnsupportedScheme {
            signature_index,
            scheme,
        });
    }
    if !signature
        .authorization
        .is_valid_signature(&signature.tx_hash)
    {
        return Err(ProveError::InvalidSignature { signature_index });
    }
    Ok(())
}

#[cfg(test)]
#[path = "authorization_prover_test.rs"]
mod authorization_prover_test;

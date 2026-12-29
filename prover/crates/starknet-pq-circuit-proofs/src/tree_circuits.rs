//! The circuits of an authorization proof tree, built once per config: for each scheme the
//! config proves, the leaf, which verifies `signatures` of its signatures, and the leaf fold,
//! which verifies two of its leaf proofs; and the fold, which verifies two proofs of any fold
//! (see `starknet_pq_proof_verifier::authorization_tree`). A leaf is padded to its config's
//! target sizes and every fold to the fold target sizes, and each must then have the
//! preprocessed layout its target prescribes, which is the layout the fold above it expects of
//! its children. The folds share theirs, as in the proving repo's homogeneous recursion (its
//! `CanonicalCircuit`); a leaf may have a larger one, since a fold's rows grow little with the
//! size of the proofs it verifies. A leaf fold depends on its leaf's layout alone, so leaves
//! padded to the same targets share one.
//!
//! A prover commits to every circuit once ([`TreeProvers::commit`]): every proof of a circuit
//! opens the same commitment to its preprocessed trace, so no proof makes it again.

use core::fmt;
use std::sync::Arc;

use circuit_common::finalize::{ComponentSizes, raw_component_sizes};
use circuit_verifier::multiverifier::{SharedConfig, shared_config};
use circuit_verifier::verify::CircuitConfig;
use circuits::context::FinalizedContext;
use circuits::ivalue::NoValue;
use starknet_pq_ledger_core::SignatureScheme;
use starknet_pq_proof_verifier::authorization_tree::{LeafHashes, TreeHashes};
use starknet_pq_proof_verifier::{
    AuthorizationProofConfig, CircuitKeys, InvalidLeavesError, LeafConfig, LeafKeys,
};
use stwo::core::fri::FriParams;
use stwo::core::vcs::blake2_hash::Blake2sHash;

use crate::authorization_circuit::{LeafScheme, leaf_shape};
use crate::stwo_backend::{Caches, CircuitProver, fold_shape, pad_and_build_prover};

/// One of the tree's circuits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeCircuit {
    /// The leaf of a scheme.
    Leaf(SignatureScheme),
    /// The leaf fold of a scheme.
    LeafFold(SignatureScheme),
    Fold,
}

/// Why a config cannot build a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// The config's leaves break their invariant.
    InvalidLeaves(InvalidLeavesError),
    /// `circuit` needs `rows` rows of `component` before padding, over its target's `target`.
    CircuitExceedsTarget {
        circuit: TreeCircuit,
        component: &'static str,
        rows: usize,
        target: usize,
    },
    /// Padded to its target, `circuit` does not have the layout the target prescribes, which
    /// the fold above it expects of its children.
    LayoutMismatch { circuit: TreeCircuit },
}

impl fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLeaves(error) => write!(formatter, "{error}"),
            Self::CircuitExceedsTarget {
                circuit,
                component,
                rows,
                target,
            } => write!(
                formatter,
                "the {circuit:?} circuit needs {rows} {component} rows, over the target's {target}"
            ),
            Self::LayoutMismatch { circuit } => write!(
                formatter,
                "padded to its target, the {circuit:?} circuit does not have the target's layout"
            ),
        }
    }
}

impl std::error::Error for SetupError {}

/// The provers of one scheme's leaf and leaf fold.
pub(crate) struct LeafProvers {
    pub config: LeafConfig,
    /// The scheme as the leaf circuit names it.
    pub scheme: LeafScheme,
    /// The config of a leaf proof, as the leaf fold verifies it.
    pub shared_config: SharedConfig,
    pub leaf: CircuitProver,
    /// Shared with every other leaf of the same targets, whose leaf fold is the same circuit.
    pub leaf_fold: Arc<CircuitProver>,
}

/// The provers of the circuits of a tree, padded and preprocessed, and the twiddles and column
/// pool they share: everything about proving a node that does not depend on what the node
/// proves. Each commits to its preprocessed trace once, on [`Self::commit`] or its first use,
/// and every proof opens that commitment.
pub(crate) struct TreeProvers {
    pub config: AuthorizationProofConfig,
    /// The leaf and leaf fold of each scheme, in the order of the config's leaves.
    pub leaves: Vec<LeafProvers>,
    /// The layout and commitment config of a proof of any fold, as the fold verifies it: that
    /// of every proof a verifier is given.
    pub fold_shared_config: SharedConfig,
    pub fold: CircuitProver,
}

impl TreeProvers {
    /// Builds and checks the provers of the circuits of `config`'s tree.
    ///
    /// # Errors
    ///
    /// [`SetupError::InvalidLeaves`] if `config.leaves` breaks its invariant, before any
    /// circuit is built; [`SetupError::CircuitExceedsTarget`] for the first component over its
    /// target, the circuits checked in the order built: each scheme's leaf then its leaf fold,
    /// in the leaves' order, a leaf fold once per layout, then the fold;
    /// [`SetupError::LayoutMismatch`] if a circuit padded to its target does not have the
    /// layout the target prescribes.
    pub(crate) fn build(config: &AuthorizationProofConfig) -> Result<Self, SetupError> {
        config.check_leaves().map_err(SetupError::InvalidLeaves)?;
        let fold_shared_config = shared_config_of(&config.fold_target_sizes, config.fri_params);
        let caches = Caches::default();
        let prover =
            |circuit, context, target_sizes: &ComponentSizes, shared_config: &SharedConfig| {
                checked_prover(
                    circuit,
                    context,
                    target_sizes,
                    shared_config,
                    config.fri_params,
                    &caches,
                )
            };
        let mut leaves: Vec<LeafProvers> = Vec::with_capacity(config.leaves.len());
        for leaf_config in &config.leaves {
            let scheme = LeafScheme::of(leaf_config.scheme);
            let shared_config = shared_config_of(&leaf_config.target_sizes, config.fri_params);
            let leaf = prover(
                TreeCircuit::Leaf(leaf_config.scheme),
                leaf_shape(scheme, leaf_config.signatures),
                &leaf_config.target_sizes,
                &shared_config,
            )?;
            let same_layout = leaves
                .iter()
                .find(|built| built.config.target_sizes == leaf_config.target_sizes);
            let leaf_fold = match same_layout {
                Some(built) => Arc::clone(&built.leaf_fold),
                None => Arc::new(prover(
                    TreeCircuit::LeafFold(leaf_config.scheme),
                    fold_shape(&shared_config),
                    &config.fold_target_sizes,
                    &fold_shared_config,
                )?),
            };
            leaves.push(LeafProvers {
                config: leaf_config.clone(),
                scheme,
                shared_config,
                leaf,
                leaf_fold,
            });
        }
        let fold = prover(
            TreeCircuit::Fold,
            fold_shape(&fold_shared_config),
            &config.fold_target_sizes,
            &fold_shared_config,
        )?;
        Ok(Self {
            config: config.clone(),
            leaves,
            fold_shared_config,
            fold,
        })
    }

    /// Every prover: each scheme's leaf and leaf fold in the leaves' order, a shared leaf fold
    /// as often as it is shared, then the fold.
    fn provers(&self) -> impl Iterator<Item = &CircuitProver> {
        self.leaves
            .iter()
            .flat_map(|leaf| [&leaf.leaf, leaf.leaf_fold.as_ref()])
            .chain([&self.fold])
    }

    /// Commits to every circuit's preprocessed trace, the costly part of setup, the largest
    /// trace first: the shared twiddle cache keeps the twiddles of the largest domain asked of
    /// it and serves the smaller ones from them, so they are computed once for all.
    pub(crate) fn commit(&self) {
        let mut provers: Vec<&CircuitProver> = self.provers().collect();
        provers.sort_by_key(|prover| {
            std::cmp::Reverse(prover.preprocessed_circuit().trace_log_size())
        });
        // A prover makes its commitment on the first call for its root and keeps it, so a
        // shared leaf fold, listed more than once, commits once.
        for prover in provers {
            prover.preprocessed_root();
        }
    }

    /// What proving and verifying need of the circuits: their hashes, the fold's root, and the
    /// folds' config.
    pub(crate) fn keys(&self) -> TreeKeys {
        TreeKeys {
            hashes: TreeHashes {
                leaves: self
                    .leaves
                    .iter()
                    .map(|leaf| LeafHashes {
                        scheme: leaf.config.scheme,
                        signatures: leaf.config.signatures,
                        leaf_circuit_hash: leaf.leaf.circuit_hash().0,
                        leaf_fold_circuit_hash: leaf.leaf_fold.circuit_hash().0,
                    })
                    .collect(),
                fold_circuit_hash: self.fold.circuit_hash().0,
            },
            circuit_config: self.fold_shared_config.circuit_config().clone(),
            fold_root: self.fold.preprocessed_root(),
        }
    }
}

/// What the prover and the verifier keep of a tree's circuits: a few hundred bytes.
pub(crate) struct TreeKeys {
    pub hashes: TreeHashes,
    /// The folds' config: that of every proof given to combine.
    pub circuit_config: CircuitConfig,
    pub fold_root: Blake2sHash,
}

impl TreeKeys {
    /// The part of the keys a verifier needs.
    pub(crate) fn circuit_keys(&self) -> CircuitKeys {
        CircuitKeys {
            leaves: self
                .hashes
                .leaves
                .iter()
                .map(|leaf| LeafKeys {
                    scheme: leaf.scheme,
                    leaf_circuit_hash: leaf.leaf_circuit_hash,
                    leaf_fold_circuit_hash: leaf.leaf_fold_circuit_hash,
                })
                .collect(),
            fold_circuit_hash: self.hashes.fold_circuit_hash,
            fold_root: self.fold_root.0,
        }
    }
}

/// The keys of the circuits of `config`'s tree, from building them and committing to their
/// preprocessed traces, which takes seconds: what a verifier of `config`'s proofs is made with,
/// and what a node pins per format.
///
/// # Errors
///
/// The [`SetupError`] of a config whose circuits do not fit their targets.
pub fn build_circuit_keys(config: &AuthorizationProofConfig) -> Result<CircuitKeys, SetupError> {
    let TreeProvers { leaves, fold, .. } = TreeProvers::build(config)?;
    // One commitment at a time, each scheme's leaf then leaf fold in the leaves' order, then
    // the fold: only the hashes are kept, so each prover is dropped before the next commits,
    // a shared leaf fold with the last leaf that shares it. Unlike `TreeProvers::commit`, this
    // computes the twiddles of a larger trace after a smaller one again: seconds, of a run
    // that takes minutes.
    let leaves = leaves
        .into_iter()
        .map(|leaf_provers| {
            let LeafProvers {
                config,
                leaf,
                leaf_fold,
                ..
            } = leaf_provers;
            let leaf_circuit_hash = leaf.circuit_hash().0;
            drop(leaf);
            LeafKeys {
                scheme: config.scheme,
                leaf_circuit_hash,
                leaf_fold_circuit_hash: leaf_fold.circuit_hash().0,
            }
        })
        .collect();
    Ok(CircuitKeys {
        leaves,
        fold_circuit_hash: fold.circuit_hash().0,
        fold_root: fold.preprocessed_root().0,
    })
}

/// The config of a proof of a circuit padded to `target_sizes`, as a fold verifies it.
fn shared_config_of(target_sizes: &ComponentSizes, fri_params: FriParams) -> SharedConfig {
    shared_config(CircuitConfig::padded_to(fri_params, target_sizes))
}

/// The prover of `context` padded to `target_sizes`, under `fri_params` and with `caches`,
/// once it is checked to fit them and to have, after padding, the layout of `shared_config`,
/// the one they prescribe.
fn checked_prover(
    circuit: TreeCircuit,
    context: FinalizedContext<NoValue>,
    target_sizes: &ComponentSizes,
    shared_config: &SharedConfig,
    fri_params: FriParams,
    caches: &Caches,
) -> Result<CircuitProver, SetupError> {
    check_fits(circuit, &raw_component_sizes(&context), target_sizes)?;
    let prover = pad_and_build_prover(context, target_sizes, fri_params, caches);
    let layout = prover.preprocessed_circuit().preprocessed_trace.log_sizes();
    if layout
        != shared_config
            .circuit_config()
            .preprocessed_column_log_sizes()
    {
        return Err(SetupError::LayoutMismatch { circuit });
    }
    Ok(prover)
}

/// Checks every component of `rows` against `target_sizes`, in the order padding visits them.
fn check_fits(
    circuit: TreeCircuit,
    rows: &ComponentSizes,
    target_sizes: &ComponentSizes,
) -> Result<(), SetupError> {
    let ComponentSizes {
        eq,
        qm31_ops,
        m31_to_u32,
        triple_xor,
        blake_g_gate,
        u32_add,
        sha256_schedule,
        sha256_rounds,
    } = rows;
    let ComponentSizes {
        eq: eq_target,
        qm31_ops: qm31_ops_target,
        m31_to_u32: m31_to_u32_target,
        triple_xor: triple_xor_target,
        blake_g_gate: blake_g_gate_target,
        u32_add: u32_add_target,
        sha256_schedule: sha256_schedule_target,
        sha256_rounds: sha256_rounds_target,
    } = target_sizes;
    let components = [
        ("eq", *eq, *eq_target),
        ("qm31_ops", *qm31_ops, *qm31_ops_target),
        ("triple_xor", *triple_xor, *triple_xor_target),
        ("m31_to_u32", *m31_to_u32, *m31_to_u32_target),
        ("blake_g_gate", *blake_g_gate, *blake_g_gate_target),
        ("u32_add", *u32_add, *u32_add_target),
        ("sha256_schedule", *sha256_schedule, *sha256_schedule_target),
        ("sha256_rounds", *sha256_rounds, *sha256_rounds_target),
    ];
    match components
        .into_iter()
        .find(|(_, component_rows, target)| component_rows > target)
    {
        Some((component, rows, target)) => Err(SetupError::CircuitExceedsTarget {
            circuit,
            component,
            rows,
            target,
        }),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "tree_circuits_test.rs"]
mod tree_circuits_test;

//! Building a config's circuits: the standard config's leaves are on 2^25-row (SLH-BLAKE2s-128s)
//! and 2^24-row (SLH-DSA-SHA2-128s) traces under 2^23-row folds, the insecure test format's
//! leaves have layouts of their own, and a config whose circuits do not fit is refused
//! with the circuit and the component at fault.
//!
//! Building the standard circuits takes about 17 GiB and committing to them about 26 GiB, over
//! a CI runner's 7 GB, so only ignored tests build them. The optional
//! full prover run includes these tests (`--run-ignored all`).

use std::sync::Arc;

use circuit_common::finalize::{ComponentSizes, raw_component_sizes};
use circuit_verifier::multiverifier::shared_config;
use circuit_verifier::verify::CircuitConfig;
use circuits_stark_verifier::order_hash_map::OrderedHashMap;
use stwo::core::fri::FriParams;
use stwo_constraint_framework::preprocessed_columns::PreProcessedColumnId;

use starknet_pq_ledger_core::SignatureScheme;
use starknet_pq_proof_verifier::{
    AuthorizationProofConfig, InvalidLeavesError, LeafConfig, ProofFormat,
};

use crate::stwo_backend::{CircuitProver, fold_shape};
use crate::tree_circuits::{SetupError, TreeCircuit, TreeProvers, build_circuit_keys, check_fits};

const SHA2: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;
const BLAKE2S_FAST: SignatureScheme = SignatureScheme::SlhBlake2s128f;
const SHA2_FAST: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;

#[test]
fn test_the_standard_leaves_are_on_2_24_and_2_25_row_traces_and_the_folds_on_2_23() {
    // As the commitment configs say, which are computed from the targets, so no circuit is built.
    let config = AuthorizationProofConfig::standard();
    let lifting_log_size = |target_sizes| {
        CircuitConfig::padded_to(config.fri_params, target_sizes)
            .pcs_config()
            .trace_lifting_log_size
    };
    // Lifted to the trace size times the blowup of 2; a 128f leaf is on its 128s counterpart's
    // targets.
    assert_eq!(
        [
            lifting_log_size(&leaf_of(&config, SHA2).target_sizes),
            lifting_log_size(&leaf_of(&config, BLAKE2S).target_sizes),
            lifting_log_size(&leaf_of(&config, BLAKE2S_FAST).target_sizes),
            lifting_log_size(&leaf_of(&config, SHA2_FAST).target_sizes),
            lifting_log_size(&config.fold_target_sizes)
        ],
        [25, 26, 26, 25, 24]
    );
}

#[test]
#[ignore = "builds the standard circuits, about 17 GiB, over a CI runner's 7 GB: run it with --run-ignored all"]
fn test_the_standard_circuits_have_their_targets_layouts() {
    let provers =
        TreeProvers::build(&AuthorizationProofConfig::standard()).expect("the config fits");
    assert_layouts_are_the_targets(&provers);
    assert_eq!(
        trace_log_sizes(&provers),
        [24, 23, 25, 23, 25, 23, 24, 23, 23]
    );
}

#[test]
fn test_the_insecure_test_leaves_have_layouts_of_their_own() {
    let provers = TreeProvers::build(&ProofFormat::InsecureTest.config()).expect("the config fits");
    assert_layouts_are_the_targets(&provers);
    // A fixed column of 2^20 rows sets the trace size of all nine.
    assert_eq!(trace_log_sizes(&provers), [20; 9]);
}

/// Each circuit of `provers`, padded, has the layout its target prescribes: a leaf its own, a
/// leaf fold or the fold the folds'. The folds verify children of different layouts, so they are
/// different circuits, and leaves of one layout share their leaf fold.
fn assert_layouts_are_the_targets(provers: &TreeProvers) {
    let fold_layout = provers
        .fold_shared_config
        .circuit_config()
        .preprocessed_column_log_sizes();
    assert_eq!(layout(&provers.fold), fold_layout);
    let schemes: Vec<SignatureScheme> = provers
        .leaves
        .iter()
        .map(|leaf| leaf.config.scheme)
        .collect();
    assert_eq!(schemes, SignatureScheme::ALL);
    for leaf in &provers.leaves {
        let leaf_layout = leaf
            .shared_config
            .circuit_config()
            .preprocessed_column_log_sizes();
        assert!(leaf_layout != fold_layout, "{:?}", leaf.config.scheme);
        assert_eq!(layout(&leaf.leaf), leaf_layout, "{:?}", leaf.config.scheme);
        assert_eq!(
            layout(&leaf.leaf_fold),
            fold_layout,
            "{:?}",
            leaf.config.scheme
        );
        assert!(leaf.leaf_fold.preprocessed_circuit() != provers.fold.preprocessed_circuit());
        for other in &provers.leaves {
            let same_layout = leaf.config.target_sizes == other.config.target_sizes;
            assert_eq!(
                Arc::ptr_eq(&leaf.leaf_fold, &other.leaf_fold),
                same_layout,
                "{:?} and {:?}",
                leaf.config.scheme,
                other.config.scheme
            );
            assert_eq!(
                leaf.leaf_fold.preprocessed_circuit() == other.leaf_fold.preprocessed_circuit(),
                same_layout,
                "{:?} and {:?}",
                leaf.config.scheme,
                other.config.scheme
            );
        }
    }
}

/// The trace sizes of each scheme's leaf and leaf fold, in the config's order, then the fold's.
fn trace_log_sizes(provers: &TreeProvers) -> Vec<u32> {
    provers
        .leaves
        .iter()
        .flat_map(|leaf| [&leaf.leaf, leaf.leaf_fold.as_ref()])
        .chain([&provers.fold])
        .map(|prover| prover.preprocessed_circuit().trace_log_size())
        .collect()
}

#[test]
fn test_a_leaf_on_a_larger_trace_than_its_folds_is_lifted_to_its_own_size() {
    // Four BLAKE2s signatures need 1,353,680 G-gate rows, so a 2^21-row leaf under the folds'
    // 2^20: its commitment config lifts its trees to its own trace size, not the folds'.
    let insecure_test = ProofFormat::InsecureTest.config();
    let config = AuthorizationProofConfig {
        leaves: vec![
            leaf_of(&insecure_test, SHA2).clone(),
            LeafConfig {
                scheme: BLAKE2S,
                signatures: 4,
                target_sizes: ComponentSizes {
                    eq: 1 << 16,
                    qm31_ops: 1 << 20,
                    m31_to_u32: 1 << 17,
                    triple_xor: 1 << 19,
                    blake_g_gate: 1 << 21,
                    u32_add: 0,
                    sha256_schedule: 0,
                    sha256_rounds: 0,
                },
            },
        ],
        ..insecure_test
    };
    let provers = TreeProvers::build(&config).expect("the config fits");
    assert_eq!(trace_log_sizes(&provers), [20, 20, 21, 20, 20]);
    // Lifted to the trace size times the blowup of 2.
    let [_, blake2s] = provers.leaves.as_slice() else {
        panic!("the two leaves, in tag order");
    };
    assert_eq!(
        [&blake2s.shared_config, &provers.fold_shared_config]
            .map(|shared| shared.circuit_config().pcs_config().trace_lifting_log_size),
        [22, 21]
    );
}

#[test]
fn test_the_commitments_a_prover_keeps_give_the_pinned_keys() {
    // The commitments a prover makes once and opens in every proof are those the keys are of:
    // under the test format, whose nine fit a CI runner's memory together, they give the keys a
    // node pins, the same as `build_circuit_keys`, which makes one commitment at a time.
    let format = ProofFormat::InsecureTest;
    let provers = TreeProvers::build(&format.config()).expect("the config fits");
    provers.commit();
    let roots: Vec<_> = provers
        .leaves
        .iter()
        .flat_map(|leaf| [&leaf.leaf, leaf.leaf_fold.as_ref()])
        .chain([&provers.fold])
        .map(|prover| prover.preprocessed_root())
        .collect();
    for (index, root) in roots.iter().enumerate() {
        assert!(
            roots[..index].iter().all(|other| other != root),
            "circuit {index} shares its root with an earlier one"
        );
    }
    let keys = provers.keys();
    let schemes: Vec<_> = keys
        .hashes
        .leaves
        .iter()
        .map(|leaf| (leaf.scheme, leaf.signatures))
        .collect();
    assert_eq!(
        schemes,
        [(SHA2, 1), (BLAKE2S, 1), (BLAKE2S_FAST, 1), (SHA2_FAST, 1)]
    );
    assert_eq!(keys.fold_root, provers.fold.preprocessed_root());
    assert_eq!(keys.circuit_keys(), format.circuit_keys());
}

#[test]
fn test_the_standard_folds_take_these_rows_to_verify_two_proofs() {
    // What the standard config's fold targets are sized from, as
    // `test_each_sha2_signature_adds_the_same_rows` and `test_each_signature_adds_the_same_rows`
    // are the leaves': verifying two SHA2 leaf proofs at its FRI config takes 7,893,440 G-gate
    // rows, so the trace is 2^23, 7,437,587 `qm31_ops` rows, of the 2^23, 1,475,402 `m31_to_u32`
    // rows, so 2^21 of them, and 547,302 `eq` rows, so 2^20. Two BLAKE2s leaf proofs or two fold
    // proofs take fewer of each. A 128f leaf proof has its 128s counterpart's layout, so it
    // takes the same.
    let config = AuthorizationProofConfig::standard();
    let rows_to_verify = |child_target_sizes| {
        let circuit_config = CircuitConfig::padded_to(config.fri_params, child_target_sizes);
        raw_component_sizes(&fold_shape(&shared_config(circuit_config)))
    };
    let two_sha2_leaves = ComponentSizes {
        eq: 547_302,
        qm31_ops: 7_437_587,
        m31_to_u32: 1_475_402,
        triple_xor: 789_344,
        blake_g_gate: 7_893_440,
        u32_add: 0,
        sha256_schedule: 0,
        sha256_rounds: 0,
    };
    let two_blake2s_leaves = ComponentSizes {
        eq: 125_922,
        qm31_ops: 4_061_835,
        m31_to_u32: 1_087_622,
        triple_xor: 600_080,
        blake_g_gate: 6_000_800,
        u32_add: 0,
        sha256_schedule: 0,
        sha256_rounds: 0,
    };
    let two_folds = ComponentSizes {
        eq: 122_454,
        qm31_ops: 3_705_249,
        m31_to_u32: 977_430,
        triple_xor: 533_952,
        blake_g_gate: 5_339_520,
        u32_add: 0,
        sha256_schedule: 0,
        sha256_rounds: 0,
    };
    assert_eq!(
        [
            rows_to_verify(&leaf_of(&config, SHA2).target_sizes),
            rows_to_verify(&leaf_of(&config, BLAKE2S).target_sizes),
            rows_to_verify(&leaf_of(&config, BLAKE2S_FAST).target_sizes),
            rows_to_verify(&leaf_of(&config, SHA2_FAST).target_sizes),
            rows_to_verify(&config.fold_target_sizes),
        ],
        [
            two_sha2_leaves.clone(),
            two_blake2s_leaves.clone(),
            two_blake2s_leaves,
            two_sha2_leaves,
            two_folds,
        ]
    );
}

#[test]
fn test_the_insecure_test_folds_take_these_rows_to_verify_two_proofs() {
    // What the insecure test format's fold targets are sized from: at 4 queries, verifying two
    // proofs of the SHA2 leaf's layout, of the BLAKE2s leaf's 2^19-row one, of either 128f
    // leaf's, or of the folds' 2^18-row one, fits 2^18 G-gate rows, 2^19 `qm31_ops` rows, 2^16
    // `m31_to_u32` rows, 2^15 `triple_xor` rows and 2^15 `eq` rows.
    let config = ProofFormat::InsecureTest.config();
    let rows_to_verify = |child_target_sizes| {
        let circuit_config = CircuitConfig::padded_to(config.fri_params, child_target_sizes);
        raw_component_sizes(&fold_shape(&shared_config(circuit_config)))
    };
    assert_eq!(
        [
            rows_to_verify(&leaf_of(&config, SHA2).target_sizes),
            rows_to_verify(&leaf_of(&config, BLAKE2S).target_sizes),
            rows_to_verify(&leaf_of(&config, BLAKE2S_FAST).target_sizes),
            rows_to_verify(&leaf_of(&config, SHA2_FAST).target_sizes),
            rows_to_verify(&config.fold_target_sizes),
        ],
        [
            ComponentSizes {
                eq: 23_876,
                qm31_ops: 356_409,
                m31_to_u32: 47_720,
                triple_xor: 25_408,
                blake_g_gate: 254_080,
                u32_add: 0,
                sha256_schedule: 0,
                sha256_rounds: 0,
            },
            ComponentSizes {
                eq: 4_648,
                qm31_ops: 113_579,
                m31_to_u32: 24_976,
                triple_xor: 14_016,
                blake_g_gate: 140_160,
                u32_add: 0,
                sha256_schedule: 0,
                sha256_rounds: 0,
            },
            ComponentSizes {
                eq: 4_648,
                qm31_ops: 113_579,
                m31_to_u32: 24_976,
                triple_xor: 14_016,
                blake_g_gate: 140_160,
                u32_add: 0,
                sha256_schedule: 0,
                sha256_rounds: 0,
            },
            ComponentSizes {
                eq: 23_876,
                qm31_ops: 356_410,
                m31_to_u32: 47_720,
                triple_xor: 25_408,
                blake_g_gate: 254_080,
                u32_add: 0,
                sha256_schedule: 0,
                sha256_rounds: 0,
            },
            ComponentSizes {
                eq: 4_648,
                qm31_ops: 113_579,
                m31_to_u32: 24_976,
                triple_xor: 14_016,
                blake_g_gate: 140_160,
                u32_add: 0,
                sha256_schedule: 0,
                sha256_rounds: 0,
            },
        ]
    );
}

#[test]
fn test_leaves_that_break_their_invariant_are_refused() {
    // Each is refused before any circuit is built.
    let standard = AuthorizationProofConfig::standard();
    let sha2_leaf = leaf_of(&standard, SHA2).clone();
    let blake2s_leaf = leaf_of(&standard, BLAKE2S).clone();
    let with_leaves = |leaves| AuthorizationProofConfig {
        leaves,
        ..AuthorizationProofConfig::standard()
    };
    let cases = [
        (
            with_leaves(vec![LeafConfig {
                signatures: 0,
                ..blake2s_leaf.clone()
            }]),
            SetupError::InvalidLeaves(InvalidLeavesError::NoSignatures { scheme: BLAKE2S }),
        ),
        (
            with_leaves(vec![]),
            SetupError::InvalidLeaves(InvalidLeavesError::NoLeaf),
        ),
        (
            with_leaves(vec![blake2s_leaf, sha2_leaf]),
            SetupError::InvalidLeaves(InvalidLeavesError::NotInTagOrder),
        ),
    ];
    for (config, expected) in cases {
        assert_eq!(
            TreeProvers::build(&config).err(),
            Some(expected),
            "{:?}",
            config.leaves
        );
    }
}

#[test]
fn test_a_leaf_over_the_target_is_refused() {
    // Each standard leaf holds the most that fit, and the component that fills first is named:
    // 100 BLAKE2s signatures need 33,840,080 G-gate rows, over 2^25, though every other component
    // fits; 66 SHA2 signatures need 2,111,472 `u32_add` rows, over 2^21, before `sha256_rounds`
    // is checked; the 128f leaves fill the same components, at 34 and 22. Components are
    // checked in the order padding visits them, before any is padded. A config of the leaf
    // under test alone, so that no other circuit is built before it.
    let standard = AuthorizationProofConfig::standard();
    let cases = [
        (SHA2, 66, "u32_add", 2_111_472, 1 << 21),
        (BLAKE2S, 100, "blake_g_gate", 33_840_080, 1 << 25),
        (BLAKE2S_FAST, 34, "blake_g_gate", 33_586_640, 1 << 25),
        (SHA2_FAST, 22, "u32_add", 2_126_608, 1 << 21),
    ];
    for (scheme, signatures, component, rows, target) in cases {
        let config = AuthorizationProofConfig {
            leaves: vec![LeafConfig {
                signatures,
                ..leaf_of(&standard, scheme).clone()
            }],
            ..standard.clone()
        };
        assert_eq!(
            TreeProvers::build(&config).err(),
            Some(SetupError::CircuitExceedsTarget {
                circuit: TreeCircuit::Leaf(scheme),
                component,
                rows,
                target,
            }),
            "{scheme:?}"
        );
    }
}

#[test]
fn test_a_fold_over_the_target_is_refused() {
    // At 200 queries, verifying two proofs does not fit the insecure test format's targets: the
    // SHA2 leaf fold, checked first, is refused.
    let config = AuthorizationProofConfig {
        fri_params: FriParams {
            pow_bits: 27,
            log_blowup_factor: 1,
            log_last_layer_degree_bound: 0,
            n_queries: 200,
            fold_step: 4,
            fold_pow_bits: 0,
        },
        ..ProofFormat::InsecureTest.config()
    };
    assert_eq!(
        TreeProvers::build(&config).err(),
        Some(SetupError::CircuitExceedsTarget {
            circuit: TreeCircuit::LeafFold(SHA2),
            component: "eq",
            rows: 706_646,
            target: 1 << 15,
        })
    );
}

#[test]
fn test_a_row_over_the_target_of_any_component_is_refused_with_its_name() {
    // Every component, the three SHA-256 ones included, which no circuit of a format uses yet
    // (a target of 0): a circuit that needs one row over a component's target is refused with
    // that component's name, and one at every target fits. The targets are taken apart without
    // `..`, so a component added later fails here until the table has it.
    let targets = ProofFormat::InsecureTest.config().fold_target_sizes;
    let ComponentSizes {
        eq,
        qm31_ops,
        m31_to_u32,
        triple_xor,
        blake_g_gate,
        u32_add,
        sha256_schedule,
        sha256_rounds,
    } = targets.clone();
    let components = [
        (
            "eq",
            eq,
            ComponentSizes {
                eq: eq + 1,
                ..targets.clone()
            },
        ),
        (
            "qm31_ops",
            qm31_ops,
            ComponentSizes {
                qm31_ops: qm31_ops + 1,
                ..targets.clone()
            },
        ),
        (
            "triple_xor",
            triple_xor,
            ComponentSizes {
                triple_xor: triple_xor + 1,
                ..targets.clone()
            },
        ),
        (
            "m31_to_u32",
            m31_to_u32,
            ComponentSizes {
                m31_to_u32: m31_to_u32 + 1,
                ..targets.clone()
            },
        ),
        (
            "blake_g_gate",
            blake_g_gate,
            ComponentSizes {
                blake_g_gate: blake_g_gate + 1,
                ..targets.clone()
            },
        ),
        (
            "u32_add",
            u32_add,
            ComponentSizes {
                u32_add: u32_add + 1,
                ..targets.clone()
            },
        ),
        (
            "sha256_schedule",
            sha256_schedule,
            ComponentSizes {
                sha256_schedule: sha256_schedule + 1,
                ..targets.clone()
            },
        ),
        (
            "sha256_rounds",
            sha256_rounds,
            ComponentSizes {
                sha256_rounds: sha256_rounds + 1,
                ..targets.clone()
            },
        ),
    ];
    assert_eq!(check_fits(TreeCircuit::Fold, &targets, &targets), Ok(()));
    for (component, target, rows) in components {
        assert_eq!(
            check_fits(TreeCircuit::Fold, &rows, &targets),
            Err(SetupError::CircuitExceedsTarget {
                circuit: TreeCircuit::Fold,
                component,
                rows: target + 1,
                target,
            }),
            "{component}"
        );
    }
}

/// The keys a node pins for the insecure test format (design §8.8) are the keys of the circuits
/// this workspace builds from its config. A failure here means a circuit, a config or the proving
/// revision changed what the proofs are: pin the new keys only as a new format, or where no
/// network runs the old one.
#[test]
fn test_the_pinned_insecure_test_keys_are_those_of_its_circuits() {
    assert_pinned_keys_are_built(ProofFormat::InsecureTest);
}

/// [`test_the_pinned_insecure_test_keys_are_those_of_its_circuits`] for the standard format, whose
/// leaves take more memory to commit to than a CI runner has.
#[test]
#[ignore = "commits to the standard circuits, about 26 GiB, over a CI runner's 7 GB: run it with --run-ignored all"]
fn test_the_pinned_standard_keys_are_those_of_its_circuits() {
    assert_pinned_keys_are_built(ProofFormat::Standard);
}

/// The layout of the preprocessed trace of `prover`'s circuit.
fn layout(prover: &CircuitProver) -> OrderedHashMap<PreProcessedColumnId, u32> {
    prover.preprocessed_circuit().preprocessed_trace.log_sizes()
}

/// Builds `format`'s circuits and fails, with the keys they give, unless those are the pinned
/// ones.
fn assert_pinned_keys_are_built(format: ProofFormat) {
    let built = build_circuit_keys(&format.config()).expect("the format's config fits");
    assert!(
        format.circuit_keys() == built,
        "the circuits give other keys than the pinned ones: {format:?}: leaves {}, \
         fold_circuit_hash {}, fold_root {}",
        built
            .leaves
            .iter()
            .map(|leaf| format!(
                "{:?}: leaf_circuit_hash {}, leaf_fold_circuit_hash {}",
                leaf.scheme,
                hex(&leaf.leaf_circuit_hash),
                hex(&leaf.leaf_fold_circuit_hash)
            ))
            .collect::<Vec<_>>()
            .join("; "),
        hex(&built.fold_circuit_hash),
        hex(&built.fold_root),
    );
}

/// The leaf of `scheme` in `config`.
fn leaf_of(config: &AuthorizationProofConfig, scheme: SignatureScheme) -> &LeafConfig {
    config
        .leaves
        .iter()
        .find(|leaf| leaf.scheme == scheme)
        .expect("the config has a leaf of the scheme")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

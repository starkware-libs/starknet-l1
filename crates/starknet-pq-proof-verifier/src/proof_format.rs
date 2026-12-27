//! The proof formats, by the one-byte tag a proof names its format with (design §8.1), each
//! with the config its proofs are made and checked with and the keys of its circuits.

use circuit_common::finalize::ComponentSizes;
use starknet_pq_authorization_proof::STANDARD_PROOF_FORMAT;
use starknet_pq_ledger_core::{DIGEST_BYTES, SignatureScheme};
use stwo::core::fri::FriParams;

use crate::authorization_verifier::{CircuitKeys, LeafKeys};
use crate::proof_config::{AuthorizationProofConfig, LeafConfig};

/// The tag of [`ProofFormat::InsecureTest`].
pub const INSECURE_TEST_PROOF_FORMAT: u8 = 255;

/// A proof format: the parameters of the proofs a network uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofFormat {
    /// [`AuthorizationProofConfig::standard`]: 103.5 bits in the query phase of FRI and 24 bits
    /// of grinding in its commit phase, a 1,185,700-byte proof, and about 105 GiB to prove a
    /// range of either scheme or both (design section 8.9).
    Standard,
    /// One signature per leaf of either scheme, the SLH-BLAKE2s-128s leaf padded to 2^19 G-gate
    /// rows and the SLH-DSA-SHA2-128s one to 2^16 `sha256_rounds` rows, folds padded to 2^18
    /// G-gate rows, and 4 FRI queries with 10 bits of grinding: **no security at all**. The same
    /// circuits and tree, each leaf on a layout of its own, for tests and local runs
    /// on a laptop; never for a network that settles anything. A prover holds the five
    /// circuits' commitments. Its proof is 33,032 bytes.
    InsecureTest,
}

impl ProofFormat {
    /// Every format this build knows.
    pub const ALL: [Self; 2] = [Self::Standard, Self::InsecureTest];

    /// The tag proofs of this format carry.
    pub const fn tag(self) -> u8 {
        match self {
            Self::Standard => STANDARD_PROOF_FORMAT,
            Self::InsecureTest => INSECURE_TEST_PROOF_FORMAT,
        }
    }

    /// The parameters proofs of this format are made and checked with.
    pub fn config(self) -> AuthorizationProofConfig {
        match self {
            Self::Standard => AuthorizationProofConfig::standard(),
            Self::InsecureTest => AuthorizationProofConfig {
                leaves: vec![
                    LeafConfig {
                        scheme: SignatureScheme::SlhDsaSha2_128s,
                        signatures: 1,
                        target_sizes: ComponentSizes {
                            eq: 1 << 11,
                            qm31_ops: 1 << 18,
                            m31_to_u32: 1 << 13,
                            triple_xor: 1 << 5,
                            blake_g_gate: 1 << 8,
                            u32_add: 1 << 15,
                            sha256_schedule: 1 << 15,
                            sha256_rounds: 1 << 16,
                        },
                    },
                    LeafConfig {
                        scheme: SignatureScheme::SlhBlake2s128s,
                        signatures: 1,
                        target_sizes: ComponentSizes {
                            eq: 1 << 14,
                            qm31_ops: 1 << 18,
                            m31_to_u32: 1 << 15,
                            triple_xor: 1 << 17,
                            blake_g_gate: 1 << 19,
                            u32_add: 0,
                            sha256_schedule: 0,
                            sha256_rounds: 0,
                        },
                    },
                ],
                fri_params: FriParams {
                    pow_bits: 10,
                    log_blowup_factor: 1,
                    log_last_layer_degree_bound: 0,
                    n_queries: 4,
                    fold_step: 4,
                    fold_pow_bits: 0,
                },
                // At 4 queries, verifying two SHA2 leaf proofs takes 254,080 G-gate rows,
                // 356,409 of `qm31_ops`, 47,720 of `m31_to_u32`, 25,408 of `triple_xor` and
                // 23,876 of `eq`; two BLAKE2s leaf proofs take 140,160 G-gate rows and fewer of
                // each other component.
                fold_target_sizes: ComponentSizes {
                    eq: 1 << 15,
                    qm31_ops: 1 << 19,
                    m31_to_u32: 1 << 16,
                    triple_xor: 1 << 15,
                    blake_g_gate: 1 << 18,
                    u32_add: 0,
                    sha256_schedule: 0,
                    sha256_rounds: 0,
                },
            },
        }
    }

    /// The circuit keys pinned by this proof format, the leaves' keys in the order of its
    /// config's leaves.
    pub fn circuit_keys(self) -> CircuitKeys {
        match self {
            Self::Standard => CircuitKeys {
                leaves: vec![
                    LeafKeys {
                        scheme: SignatureScheme::SlhDsaSha2_128s,
                        leaf_circuit_hash: digest_of_hex(
                            b"06cef78bea934e99fe4a15e52a2c62d7ad5a23759ac9ad6357f3214866e40337",
                        ),
                        leaf_fold_circuit_hash: digest_of_hex(
                            b"0134bd3671101d35d969c1c60ea9474dd16292265cd83cd282987bab6b7640a3",
                        ),
                    },
                    LeafKeys {
                        scheme: SignatureScheme::SlhBlake2s128s,
                        leaf_circuit_hash: digest_of_hex(
                            b"e1127a5776133d6b3a049c3d9fd442af09e7eaad9403460b9dc78b357f907bd9",
                        ),
                        leaf_fold_circuit_hash: digest_of_hex(
                            b"158b5f3a41fd1eb85e65e2095f80864f095ad897b0b3565d15329dd4267be9ec",
                        ),
                    },
                ],
                fold_circuit_hash: digest_of_hex(
                    b"8940a7476f699c9191b25d4260913c6bec1dc7733fa6b728d08a43a4658bd02e",
                ),
                fold_root: digest_of_hex(
                    b"a45529af6d94d6002b309dc54f93b174b24dc13b32460c7f9d2b3a0a2336527e",
                ),
            },
            Self::InsecureTest => CircuitKeys {
                leaves: vec![
                    LeafKeys {
                        scheme: SignatureScheme::SlhDsaSha2_128s,
                        leaf_circuit_hash: digest_of_hex(
                            b"14b4d1dd03a723729792306bf07682bdde2f03abf2ce0325e0196be66b84ab10",
                        ),
                        leaf_fold_circuit_hash: digest_of_hex(
                            b"ee6ddfb6731b0b6685af6682c3051cde54691ddb65481b11e93c9adb8376613c",
                        ),
                    },
                    LeafKeys {
                        scheme: SignatureScheme::SlhBlake2s128s,
                        leaf_circuit_hash: digest_of_hex(
                            b"0e4d9d8e6872019b7018f3235a4a8ffbca4fd5d263bad94fb29636b2be257b59",
                        ),
                        leaf_fold_circuit_hash: digest_of_hex(
                            b"c307e53b87cae0a128db57137c0f56012e1ac48757b7961f1989869e83f8825c",
                        ),
                    },
                ],
                fold_circuit_hash: digest_of_hex(
                    b"5631db43c9469f15e6e7acf1df3cba14830c02b24ac1a4831d7132b4687c8fc9",
                ),
                fold_root: digest_of_hex(
                    b"ab3894083c337e3908150091b09c10d92601658d94293db059184f64bf0ca233",
                ),
            },
        }
    }
}

/// The 32 bytes that `hex` writes as 64 lowercase hexadecimal digits. For the constants of
/// this module, which are compared with other tools' output digit by digit.
///
/// # Panics
///
/// If `hex` is not 64 digits of `0-9a-f`: at compile time where a constant calls it, and when
/// [`ProofFormat::circuit_keys`] runs where that does.
const fn digest_of_hex(hex: &[u8; 2 * DIGEST_BYTES]) -> [u8; DIGEST_BYTES] {
    const fn digit(character: u8) -> u8 {
        match character {
            b'0'..=b'9' => character - b'0',
            b'a'..=b'f' => character - b'a' + 10,
            _ => panic!("not a lowercase hexadecimal digit"),
        }
    }
    let mut bytes = [0; DIGEST_BYTES];
    let mut index = 0;
    while index < DIGEST_BYTES {
        bytes[index] = digit(hex[2 * index]) << 4 | digit(hex[2 * index + 1]);
        index += 1;
    }
    bytes
}

#[cfg(test)]
#[path = "proof_format_test.rs"]
mod proof_format_test;

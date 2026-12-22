//! The proof formats, by the one-byte tag a proof names its format with (design §8.1), each
//! with the config its proofs are made and checked with and the keys of its circuits.

use circuit_common::finalize::ComponentSizes;
use starknet_pq_authorization_proof::STANDARD_PROOF_FORMAT;
use starknet_pq_ledger_core::DIGEST_BYTES;
use stwo::core::fri::FriParams;

use crate::authorization_verifier::CircuitKeys;
use crate::proof_config::AuthorizationProofConfig;

/// The tag of [`ProofFormat::InsecureTest`].
pub const INSECURE_TEST_PROOF_FORMAT: u8 = 255;

/// A proof format: the parameters of the proofs a network uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofFormat {
    /// [`AuthorizationProofConfig::STANDARD`]: 103.5 bits in the query phase of FRI and 24 bits
    /// of grinding in its commit phase, a 1,185,700-byte proof, about 93 GiB to prove.
    Standard,
    /// One signature per leaf padded to 2^19 G-gate rows, folds padded to 2^18, and 4 FRI queries
    /// with 10 bits of grinding: **no security at all**. The same circuits and tree, with a leaf
    /// of a larger layout than its folds', for tests and local runs on a laptop; never for a
    /// network that settles anything. A prover peaks at up to 4.2 GB (on lists of 1, 4 and 8
    /// signatures, holding the three circuits' commitments). Its proof is 33,032 bytes.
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
            Self::Standard => AuthorizationProofConfig::STANDARD,
            Self::InsecureTest => AuthorizationProofConfig {
                leaf_signatures: 1,
                fri_params: FriParams {
                    pow_bits: 10,
                    log_blowup_factor: 1,
                    log_last_layer_degree_bound: 0,
                    n_queries: 4,
                    fold_step: 4,
                    fold_pow_bits: 0,
                },
                leaf_target_sizes: ComponentSizes {
                    eq: 1 << 14,
                    qm31_ops: 1 << 18,
                    m31_to_u32: 1 << 15,
                    triple_xor: 1 << 17,
                    blake_g_gate: 1 << 19,
                },
                // At 4 queries, verifying two proofs takes 140,160 G-gate rows, 113,580 of
                // `qm31_ops`, 24,976 of `m31_to_u32`, 14,016 of `triple_xor` and 4,648 of `eq`.
                fold_target_sizes: ComponentSizes {
                    eq: 1 << 13,
                    qm31_ops: 1 << 17,
                    m31_to_u32: 1 << 15,
                    triple_xor: 1 << 14,
                    blake_g_gate: 1 << 18,
                },
            },
        }
    }

    /// The circuit keys pinned by this proof format.
    pub const fn circuit_keys(self) -> CircuitKeys {
        match self {
            Self::Standard => CircuitKeys {
                leaf_circuit_hash: digest_of_hex(
                    b"e1127a5776133d6b3a049c3d9fd442af09e7eaad9403460b9dc78b357f907bd9",
                ),
                leaf_fold_circuit_hash: digest_of_hex(
                    b"01634ff008cdc9e269fba402df36a877795830308c8c3de10877afc2fc407a30",
                ),
                fold_circuit_hash: digest_of_hex(
                    b"29b70ac0085901b8803a0e5bdc21a49d70cc57a8beb803775a5d550b06202c25",
                ),
                fold_root: digest_of_hex(
                    b"448d8b101ee5ca45b651455fbf6ef54b0dfd6dff6220d74c03218e274785f794",
                ),
            },
            Self::InsecureTest => CircuitKeys {
                leaf_circuit_hash: digest_of_hex(
                    b"0e4d9d8e6872019b7018f3235a4a8ffbca4fd5d263bad94fb29636b2be257b59",
                ),
                leaf_fold_circuit_hash: digest_of_hex(
                    b"4c90390d404b1871863be083ec912d23cb38ab4d854da7f76aa98e5d0882c592",
                ),
                fold_circuit_hash: digest_of_hex(
                    b"feb11f74c39846cd23e3bb6edb8c91b5a60401668994395a19b7b0bd4622f6ea",
                ),
                fold_root: digest_of_hex(
                    b"39599e0cf40b214e6a15e42ef18dcc15c61d734daed93923e8d6a738c380fb01",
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
/// At compile time, if `hex` is not 64 digits of `0-9a-f`.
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

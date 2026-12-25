//! Measures a recursive authorization proof of a given number of signatures of one scheme,
//! SLH-BLAKE2s-128s unless named, under the standard config: setup and proving time and proof
//! size in one process, setup and verification time in another. Peak memory is the process's,
//! so run each phase under `/usr/bin/time -l` (macOS) or `/usr/bin/time -v` (Linux), in release:
//!
//! ```text
//! cargo run --release --example authorization_proof_cost -- prove 24 proof-24.bin
//! cargo run --release --example authorization_proof_cost -- verify 24 proof-24.bin
//! cargo run --release --example authorization_proof_cost -- prove 65 sha2-65.bin SLH-DSA-SHA2-128s
//! cargo run --release --example authorization_proof_cost -- verify 65 sha2-65.bin SLH-DSA-SHA2-128s
//! ```
//!
//! The transactions come from a fixed seed, so both phases, given the same scheme, see the same
//! list.

use std::time::Instant;

use num_traits::ToPrimitive;
use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_circuit_proofs::{
    AuthorizationProofConfig, AuthorizationProver, AuthorizationVerifier, ProofFormat, TxSignature,
};
use starknet_pq_ledger_core::SignatureScheme;
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};

/// Seed of the fake transactions both phases generate.
const SEED: u64 = 0xa17;
/// The scheme of the signatures both phases generate when none is named.
const DEFAULT_SCHEME: SignatureScheme = SignatureScheme::SlhBlake2s128s;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (phase, num_signatures, proof_path, scheme) = match args.as_slice() {
        [phase, num_signatures, proof_path] => (phase, num_signatures, proof_path, DEFAULT_SCHEME),
        [phase, num_signatures, proof_path, scheme] => (
            phase,
            num_signatures,
            proof_path,
            SignatureScheme::from_name_ignoring_case(scheme)
                .ok_or_else(|| format!("unknown scheme {scheme}"))?,
        ),
        _ => {
            return Err(
                "usage: authorization_proof_cost <prove|verify> <signatures> <proof file> [scheme]"
                    .into(),
            );
        }
    };
    let num_signatures: usize = num_signatures.parse()?;
    match phase.as_str() {
        "prove" => prove(num_signatures, proof_path, scheme),
        "verify" => verify(num_signatures, proof_path, scheme),
        other => Err(format!("unknown phase {other}").into()),
    }
}

fn prove(
    num_signatures: usize,
    proof_path: &str,
    scheme: SignatureScheme,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = AuthorizationProofConfig::standard();
    let leaf_signatures = config
        .leaves
        .iter()
        .find(|leaf| leaf.scheme == scheme)
        .ok_or("the standard format proves no signature of the scheme")?
        .signatures;
    let mut generator = FakeTxGenerator::with_scheme(SEED, scheme);
    let signatures = (0..num_signatures)
        .map(|_| {
            TxSignature::of_transaction(FAKE_NETWORK, &generator.action_transaction().transaction)
                .expect("the owner signs alone")
        })
        .collect::<Vec<_>>();
    let start = Instant::now();
    let prover = AuthorizationProver::new(&config)?;
    let setup_time = start.elapsed();
    let start = Instant::now();
    let proof = prover.prove(&signatures)?;
    let prove_time = start.elapsed();
    std::fs::write(proof_path, &proof)?;
    let num_leaves = num_signatures.div_ceil(leaf_signatures);
    let num_leaf_folds = num_leaves.div_ceil(2);
    let num_folds = num_leaf_folds.saturating_sub(1).max(1);
    let signature_bytes = scheme.signature_bytes() * num_signatures;
    println!(
        "signatures={num_signatures} leaves={num_leaves} leaf_folds={num_leaf_folds} folds={num_folds} setup_ms={} prove_ms={} proof_bytes={} signature_bytes={signature_bytes} proof_over_signatures={:.2}",
        setup_time.as_millis(),
        prove_time.as_millis(),
        proof.len(),
        proof.len().to_f64().ok_or("proof size out of range")?
            / signature_bytes
                .to_f64()
                .ok_or("signature size out of range")?,
    );
    Ok(())
}

fn verify(
    num_signatures: usize,
    proof_path: &str,
    scheme: SignatureScheme,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut generator = FakeTxGenerator::with_scheme(SEED, scheme);
    // The same stream as `prove`: signing draws nothing from it.
    let entries: Vec<TaggedAuthorizationEntry> = (0..num_signatures)
        .map(|_| {
            let account = generator.account();
            TaggedAuthorizationEntry {
                entry: AuthorizationEntry {
                    tx_hash: generator.tx_body(&account).tx_hash(FAKE_NETWORK),
                    key_hash: account.signing_key().public_key().key_hash(),
                },
                scheme,
            }
        })
        .collect();
    let proof = std::fs::read(proof_path)?;
    let start = Instant::now();
    let verifier = AuthorizationVerifier::of_format(ProofFormat::Standard);
    let setup_time = start.elapsed();
    let start = Instant::now();
    verifier.verify(&proof, &entries)?;
    let verify_time = start.elapsed();
    println!(
        "signatures={num_signatures} verifier_setup_ms={} verify_ms={}",
        setup_time.as_millis(),
        verify_time.as_millis(),
    );
    Ok(())
}

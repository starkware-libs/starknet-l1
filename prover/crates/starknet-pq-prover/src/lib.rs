//! `spq-prover`: the prover of a Starknet L1 development network (design section 8.9), and its
//! proving on several machines.
//!
//! A prover follows the chain and proves the authorizations of ranges of it with the recursive
//! proofs of `starknet-pq-circuit-proofs`, folded into one chain proof. It builds on the stable
//! workspace's crates by path, and lives in this workspace because the proving stack needs its
//! nightly toolchain.
//!
//! - [`chain_prover`]: the loop that follows a node's chain, closes ranges, has them proven,
//!   folds their proofs onto the chain proof and gives the node the result.
//! - [`chain_proof_window`]: the chain proofs the prover keeps to resume from after a reorg.
//! - [`range_policy`]: where a range closes.
//! - [`worker_protocol`], [`worker_pool`], [`worker_process`]: proving on several machines.
//!   What a prover and its proving workers say to each other, the prover's side, and the
//!   `spq-prover work` process.
//! - [`prover_process`]: the `spq-prover prove` process, a devnet node with the loop beside it.
//! - [`cli`]: the command line.

pub mod chain_proof_window;
pub mod chain_prover;
pub mod cli;
mod covered_signatures;
pub mod prover_process;
pub mod range_policy;
pub mod worker_pool;
pub mod worker_process;
pub mod worker_protocol;

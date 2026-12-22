//! `spq-tx-simulator`, the transaction simulator of a Starknet L1 development network: a devnet
//! node that produces no blocks, with a wallet that signs and sends fabricated payments in place
//! of real users, from accounts anyone can derive or, given its source account's key in a file,
//! from accounts only that key's holder can derive.
//!
//! It is its own crate so that the node, `starknet-pq-devnet`, links none of it (CI checks):
//!
//! - [`fake_payments`]: fabricated payments between simulator workers.
//! - [`simulator`]: the workload: its workers, their funding and the pace of its payments.
//! - [`tx_simulator`]: the transaction simulator as a process, a node that produces no blocks
//!   with the workload sending payments on it, and [`tx_simulator_cli`], its command line.
//! - [`wallet`]: the simulator's wallet, on a node that produces no blocks: the account keys
//!   and the pending transactions, one per account until its nonce is used (design §4.4).
//! - [`wallet_loop`]: reads the accounts' state from the node, sends orders, and announces
//!   pending transactions to peers again until they are included.

pub mod fake_payments;
pub mod simulator;
mod simulator_funding;
mod simulator_keys;
pub mod tx_simulator;
pub mod tx_simulator_cli;
pub mod wallet;
pub mod wallet_loop;
mod worker_settings;

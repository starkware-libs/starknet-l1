//! The processes of a Starknet L1 development network: `spq-devnet`, a node that may produce
//! blocks, and `spq-miner`, a miner. The transaction simulator, `spq-tx-simulator`, is the
//! `starknet-pq-tx-simulator` crate, which builds on this one.
//!
//! The real block producer is the `starknet-pq-producer` library. This crate is everything a development
//! network adds around it, none of which belongs in a real block producer:
//!
//! - [`chain_params`]: the genesis, `NodeConfig` and consensus rules every producer of a
//!   devnet derives from its network id, block interval, starting difficulty, gas price bounds
//!   and signature schemes.
//!   Anyone can derive the keys of the accounts funded at genesis.
//! - [`difficulty_adjustment`]: the target set again once per period of blocks from the time
//!   the period took, as in Bitcoin, so that the network holds its block interval.
//! - [`devnet_rules`]: the consensus rules made of the above.
//! - [`testnet_preset`]: the testnet's parameters, genesis accounts and genesis hash, for a
//!   node not told to join a development network (`--devnet`).
//! - [`devnet_producer`]: the block producer library composed with the above, and the run loop
//!   of a node, which processes built on the devnet extend.
//! - [`metrics_endpoint`]: the process's figures in the Prometheus text format, served over
//!   HTTP for a monitoring system.
//! - [`mining_rpc_config`]: the mining calls' port as the command line asks for it, and the
//!   credentials it makes of that.
//! - [`cli`]: the command line of `spq-devnet`.
//! - [`rpc_miner_config`]: the command line of `spq-miner`, a miner that is given its work over
//!   a producer's mining RPC and runs no node, and where its credentials come from.
//! - [`rpc_miner`]: that miner as a process: the hashing threads and the task that fetches their
//!   work (the `starknet-pq-miner` library), with status lines.
//! - [`process_runtime`]: the logs and the runtime every binary starts with.
//! - [`local_miner`]: that miner beside a launched process, on its mining calls served on a
//!   loopback port, for flows and demos that need blocks.
//!
//! Peers come from the command line and the storage is in memory; both are the block producer library's
//! current limits, not devnet choices.

pub mod chain_params;
pub mod cli;
pub mod devnet_producer;
pub mod devnet_rules;
pub mod difficulty_adjustment;
pub mod local_miner;
pub mod metrics_endpoint;
pub mod mining_rpc_config;
pub mod process_runtime;
pub mod rpc_miner;
pub mod rpc_miner_config;
pub mod testnet_preset;

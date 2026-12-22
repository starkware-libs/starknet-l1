//! A miner is given its work by a block producer, over the producer's mining RPC (design
//! §6.8), and searches for a proof of work for it on simulated Bitcoin mining jobs. The block
//! reward goes to the address the miner names when it asks for work. A miner is no node.
//!
//! [`hashing_thread`] is one thread of a miner: it hashes
//! batches of header nonces on extra nonces of its own, and [`hashing_pool`] runs several of
//! them on operating system threads, all on the latest work. [`aux_block`] is the work a producer
//! hands such a miner, as the answer to `createauxblock` writes it. [`aux_rpc_endpoint`] and
//! [`aux_rpc_credentials`] say where a producer serves that work and what the miner
//! authenticates with, [`aux_rpc_cookie_file`] reads that from the producer's cookie file, and [`aux_rpc_client`] is the client of the two calls: it asks for work
//! and hands in the proof. [`aux_work_fetcher`] is the task that puts them together: it asks
//! for work every second, gives it to the pool and hands in each proof the pool finds.

pub mod aux_block;
pub mod aux_rpc_client;
pub mod aux_rpc_cookie_file;
pub mod aux_rpc_credentials;
pub mod aux_rpc_endpoint;
pub mod aux_work_fetcher;
pub mod hashing_pool;
pub mod hashing_thread;

#[cfg(test)]
mod http_test_support;

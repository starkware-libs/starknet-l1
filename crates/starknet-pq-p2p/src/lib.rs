//! Starknet L1 peer protocol, without I/O.
//!
//! Implements the P2P design (`docs/agents/WORKING_DESIGN.md`, sections 2–6): the messages peers
//! exchange, the transaction pool, block relay with pending blocks,
//! headers-first sync with a block locator, the executor that holds the account state,
//! stateless validation of every block and state validation of the blocks that join the
//! current chain, fork choice by most work, block templates for a producer, the block
//! candidates a producer makes for the miners that call it. Of fast sync (section 8) it has the
//! node's side: the proven chain a node keeps, extends, serves and asks its peers for, and
//! the sync of an interval of blocks from proofs. Sockets, the one TCP connection per peer
//! and the connection manager are the `starknet-pq-net` crate.
//!
//! The core is a state machine: [`node::Node`] takes events (a peer connected, a message
//! arrived, the clock ticked, an AuxPoW was found) and emits [`node::Action`]s (send,
//! disconnect, ban, a head change) for the transport to carry out. Everything the
//! design leaves out of scope (the difficulty and reward rules) is
//! a trait the caller provides. Transactions, their signatures, accounts and gas are the ledger
//! crate's (`starknet-pq-ledger-core`).

pub mod authorization_record;
pub mod block;
mod block_state;
pub mod broken_invariant;
pub mod candidate_book;
pub mod chain;
pub mod chain_proof;
pub mod checkpoint_cap;
pub mod config;
mod delayed_queue_in_block;
pub mod duration_counts;
pub mod executor;
pub mod hash;
pub mod interval_size;
pub mod merkle;
pub mod message;
pub mod node;
pub mod peer;
pub mod peer_score;
pub mod pending;
pub mod pool;
pub mod pool_replacement;
pub mod producer;
pub mod proof_check;
pub mod proven_range;
pub mod proven_ranges_reply;
pub mod pruning;
pub mod range_digests_reply;
pub mod recent;
pub mod refusal_counts;
pub mod release_outcome;
mod release_phase;
pub mod retention;
pub mod rules;
pub mod signature_type;
pub use starknet_pq_ledger_core::scheme_set;
pub mod storage;
#[cfg(test)]
mod test_world;
pub mod transaction;
pub mod transfer_status;
pub mod tx_execution;
pub mod tx_list_entry;
pub mod units;
pub mod upgrades;

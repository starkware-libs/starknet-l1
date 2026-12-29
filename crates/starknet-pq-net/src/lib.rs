//! Starknet L1 networking: the peer protocol of `starknet-pq-p2p` on real sockets.
//!
//! - `address_answer_cache`, private to the crate: the answer a node keeps for the peers
//!   that ask it for addresses.
//! - `address_book_file` and `anchors_file`, private to the crate: the files a node keeps
//!   its address book and its anchors in over a restart, written through [`private_file`].
//! - `address_exchange`, private to the crate: what a node asks one peer about addresses,
//!   takes from it and forwards to it, and when it announces its own address to it.
//! - `inbound_eviction`, private to the crate: which inbound connection a node closes to
//!   take a new one when its inbound slots are full.
//! - `seed_schedule`, private to the crate: when a node asks its seeds for addresses.
//! - `stale_tip_watch`, private to the crate: when the tip of a node's chain is stale, and
//!   which outbound connection a node with one too many closes.
//! - `timer_after`, private to the crate: when a local timer of a node next fires.
//! - [`encrypted_stream`]: the encryption of a connection, TLS 1.3 with the hybrid
//!   `X25519MLKEM768` key exchange (design §1.4).
//! - [`framing`]: length-prefixed frames and the preamble that opens every connection.
//! - [`transport`]: the one TCP connection per peer (design §1.4), dialing, and reading the
//!   preamble of an accepted connection, each with the key exchange that follows.
//! - [`peer_manager`]: the connection manager after reth's design: slot refill, backoff
//!   and caps on inbound connections (all, and per IP).
//! - [`connection_summary`]: one connection as an operator reads it: its address, who opened
//!   it and what it is for.
//! - [`discovery_stats`]: the dials of peer discovery and how they ended, the addresses
//!   exchanged, and the sizes of the address book and of the connections by kind.
//! - [`message_stats`]: what the connections carried and what handling it cost, per kind of
//!   message.
//! - [`proof_check_stats`]: the authorization proofs the service verified for its node, off
//!   its own task.
//! - [`service`]: the loop that runs a node on its peers, and the handle to it.
//! - [`verification_stats`]: what verifying the signatures peers sent cost, per scheme.
//! - [`unix_clock`]: the wall clock every process of a node reads the time from.
//!
//! Not here yet:
//! - The rules of design §1 for the inbound slots: a node dials the peers its caller names
//!   and, into the outbound slots they leave free and those for blocks alone, addresses of
//!   its address book, and tests addresses of the book with feeler connections.
//!
//! A connection is encrypted and not authenticated: a node has no identity (design §1.2). Safety
//! does not depend on it, since everything relayed is self-verifying; liveness against an
//! attacker on the path does.

mod address_answer_cache;
mod address_book_file;
mod address_exchange;
mod anchors_file;
pub mod connection_summary;
pub mod discovery_stats;
pub mod encrypted_stream;
pub mod framing;
mod inbound_eviction;
pub mod message_stats;
pub mod peer_manager;
pub mod private_file;
pub mod proof_check_stats;
mod seed_schedule;
pub mod service;
mod stale_tip_watch;
mod timer_after;
pub mod transport;
pub mod unix_clock;
pub mod verification_stats;

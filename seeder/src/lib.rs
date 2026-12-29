//! A DNS seeder for Starknet L1: it crawls a network from the nodes it is given and answers DNS
//! queries for one name with the addresses of nodes that are up, so that a new node finds its
//! first peers. After Bitcoin's; the design, with what each part is taken from, is
//! `docs/agents/DNS_SEEDER_DESIGN.md`.
//!
//! - [`probe`]: one visit to a node: the handshake, then a question for addresses.
//! - [`reliability`]: how often a node was up, over windows from two hours to a month.
//! - [`node_table`]: the nodes the seeder knows, when each is next visited, and which are good.
//! - [`served_addresses`]: the good nodes queries are answered from, a bounded number per
//!   network group.
//! - [`crawler`]: the loop that visits nodes and publishes the addresses to serve.
//! - [`state_file`]: the known nodes on disk, across restarts.
//! - [`seed_zone`]: the answer to one DNS query, without I/O.
//! - [`query_limit`]: the limit on the queries one client gets answers to.
//! - [`dns_server`]: the DNS server, over UDP and TCP.
//! - [`seeder`]: the whole, from its configuration to its stop.
//! - [`seeder_cli`]: the command line of `spq-seeder`.
//!
//! The wire protocol, the rules for addresses and the network groups are the node's own crates.

pub mod crawler;
pub mod dns_server;
pub mod node_table;
pub mod probe;
pub mod query_limit;
pub mod reliability;
pub mod seed_zone;
pub mod seeder;
pub mod seeder_cli;
pub mod served_addresses;
pub mod state_file;

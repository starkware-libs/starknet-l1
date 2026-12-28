//! Starknet L1 peer discovery, without I/O. It follows Bitcoin's: a node has no identity, a
//! peer is an address, and what limits one party is the number of network groups its
//! addresses span, not the number of addresses.
//!
//! - [`peer_address`]: the address of a peer and its encoding. The one module that knows what
//!   an address is made of, so that another format replaces it there alone.
//! - [`net_group`]: the group of addresses one party is likely to control.
//! - [`address_policy`]: which addresses a network takes and how it groups them, for the
//!   internet and for a private network such as a development network on one machine.
//!
//! - [`address_book`]: the addresses a node has heard of and those it has connected to, in
//!   two tables whose slots a secret key assigns ([`book_key`]), with the choice of an address
//!   to dial, the replacement of an address a node has connected to, the addresses to tell a
//!   peer that asks for some, the peers to forward an address to, and the book as bytes to
//!   store and load.
//! - [`seen_address`]: an address with the time it was last seen, as nodes tell each other.
//!
//! The messages of address gossip are `starknet-pq-p2p`'s, and `starknet-pq-net` exchanges
//! them, dials the addresses the book chooses and tests them with feeler connections.

pub mod address_book;
pub mod address_policy;
pub mod book_key;
pub mod net_group;
pub mod peer_address;
pub mod seen_address;

pub use address_book::{AddressBook, AddressReport, AttemptOutcome, GoodOutcome, SelectFrom};
pub use address_policy::AddressPolicy;
pub use book_key::BookKey;
pub use net_group::NetGroup;
pub use peer_address::PeerAddress;
pub use seen_address::{SeenAddress, is_last_seen_believed};

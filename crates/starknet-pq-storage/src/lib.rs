//! The block producer's tables on disk, in the engine a node is given.
//!
//! - [`storage_engine`]: the engines, by name.
//! - [`disk_storage`]: what a node asks of every engine's storage, and the rules they share.
//! - [`redb_storage`]: [`starknet_pq_p2p::storage::Storage`] in a redb database file.
//! - [`rocks_storage`]: [`starknet_pq_p2p::storage::Storage`] in a RocksDB database directory.
//! - `table_names`: the names of the tables.
//! - [`table_rows`]: the byte encoding of the rows.
//! - [`connect_write_durations`]: how long a database's writes that connect a block took.

pub mod connect_write_durations;
pub mod disk_storage;
#[cfg(test)]
mod generated_state_rows;
pub mod redb_storage;
pub mod rocks_storage;
pub mod storage_engine;
mod table_names;
pub mod table_rows;

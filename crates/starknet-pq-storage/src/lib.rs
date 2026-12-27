//! The block producer's tables on disk.
//!
//! - [`disk_storage`]: [`starknet_pq_p2p::storage::Storage`] on a [`database::Database`].
//! - [`database`]: what it asks of a database engine.
//! - [`rocks_database`]: the engine a node uses, a RocksDB database directory.
//! - `table_names`: the names of the tables.
//! - [`table_rows`]: the byte encoding of the rows.
//! - [`connect_write_durations`]: how long a database's writes that connect a block took.

pub mod connect_write_durations;
pub mod database;
pub mod disk_storage;
#[cfg(test)]
mod generated_state_rows;
pub mod rocks_database;
mod table_names;
pub mod table_rows;

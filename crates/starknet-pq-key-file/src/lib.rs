//! An account's private key as a file of one line, the scheme's name, a space and the seed in
//! lowercase hex, and the commands of `spq-keygen`, which makes such a line to pipe into a secret
//! store.
//!
//! The node links none of this crate (CI checks).

mod account_key_file;
mod keygen_cli;

pub use account_key_file::{AccountKeyFile, KeyFileError};
pub use keygen_cli::{KeygenError, USAGE, run_keygen};

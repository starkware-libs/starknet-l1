//! The accounts a devnet funds at genesis: the scheme and the key seed of each, which anyone can
//! derive from the chain ID and the account's index, and the policy it starts with.
//!
//! The devnet node builds its genesis from them, and the demo wallet's signer, compiled to
//! WebAssembly, derives the same keys in a browser, so this crate depends on little beside
//! `starknet-pq-ledger-core`. Those seeds are public: they are not fit for an account of value.
//!
//! The accounts the transaction simulator makes for itself have such seeds too, unless it is
//! given a secret to derive them from ([`SeedSource`]).

mod funded_account;

pub use funded_account::{
    FUNDED_KEY_TAG, RECOVERED_ACCOUNT_INDEX, SeedSource, funded_account, funded_key, funded_policy,
    funded_seed, has_long_delay,
};

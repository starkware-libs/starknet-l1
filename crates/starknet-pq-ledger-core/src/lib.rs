//! Shared transaction encoding, hashing and authorization for wallets, producers and nodes.
//! Account policies define logical keys, transfer and change triplets, guardian and watcher
//! roles and delayed actions. This crate also defines account records, gas, fees, block
//! hashes and heights. The peer protocol defines the header and chain.
//!
//! The `serde` feature adds JSON output for the node API. Transactions enter a
//! node through their canonical binary encoding, which their signatures cover.

pub mod account;
pub mod account_policy;
pub mod account_policy_state;
pub mod authorization;
pub mod block_hash;
pub mod block_time;
mod decimal_string_json;
pub mod delay;
pub mod delay_params;
pub mod delayed_transfer;
pub mod domain_tags;
pub mod encoding;
pub mod fee;
pub mod gas;
pub mod hash;
pub mod height;
pub mod inclusion_gas;
pub mod logical_key;
pub mod lower_hex;
pub mod metadata;
pub mod pending_policy_change;
pub mod policy_authorization;
pub mod policy_execution;
pub mod quantities;
pub mod role_lists;
pub mod scheme_set;
pub mod slh_blake2s;
pub mod slh_dsa;
pub mod transaction;
pub mod triplet;
pub mod watcher_alert;
pub mod watcher_history;
pub mod watcher_state;

pub use account::AccountRecord;
pub use account_policy::{
    AccountPolicy, MAX_GUARDIAN_SIGNATURES, MAX_WATCHERS, PolicyError, PolicyRef,
};
pub use account_policy_state::{AccountPolicyState, CancelCount, PolicyInForce};
pub use authorization::{
    Authorization, MAX_AUTHORIZATION_BYTES, PublicKey, SchemeLengthError, SchemeMismatch,
    Signature, SignatureScheme, SigningError, SigningKey,
};
pub use block_hash::BlockHash;
pub use block_time::{MAX_BLOCK_TIMESTAMP, due, read_block_timestamp};
pub use delay::Delay;
pub use delay_params::{DelayParams, DelayParamsError};
pub use delayed_transfer::{
    DELAYED_TRANSFER_KEY_BYTES, DelayedTransfer, DelayedTransferError, DelayedTransferKey,
};
pub use encoding::{
    BoundedBytes, BoundedVec, Decode, DecodeError, Encode, OverCapError, Reader, decode_exact,
    decode_list, decode_option, decode_option_with, encode_len, encode_list, encode_option,
    encode_option_with,
};
pub use fee::{BalanceError, FeeParams, PriceBoundsError, balance_after};
pub use gas::{
    BLOCK_GAS_LIMIT, DELAYED_ROW_GAS, GasEffect, KIND_GAS_MAX, MAX_DELAYED_TRANSFER_WEIGHT,
    NumRequiredSignatures, action_gas, action_least_gas, action_max_cost, action_max_gas,
    delayed_transfer_weight, num_new_recipients, num_required_signatures,
};
pub use hash::{
    DIGEST_BYTES, Digest, DomainTag, LedgerHash, LedgerHasher, MAX_DOMAIN_TAG_BYTES, hash_encoded,
    hash_pair,
};
pub use height::Height;
pub use logical_key::{LogicalKey, RepeatedHash};
pub use lower_hex::{HEX_PREFIX, lower_hex_digit_value, push_lower_hex, to_prefixed_hex};
pub use metadata::{METADATA_BYTES, Metadata};
pub use pending_policy_change::{PendingPolicyChange, PolicyChangeError};
pub use policy_authorization::{PolicyAction, SignerError};
pub use policy_execution::{
    PreparationError, PreparedAction, ReleaseDecision, prepare_action, release_decision,
};
pub use quantities::{GasAmount, GasPrice};
pub use role_lists::{MAX_SIGNATURES, RoleListError, RoleLists, SignaturePosition};
pub use scheme_set::{SchemeSet, SchemeSetError};
pub use transaction::{
    Action, Address, Amount, KeyHash, NetworkId, Nonce, Transaction, TransactionDecodeError,
    TransactionVersion, Transfer, Transfers, TxBody, TxBodyError, TxHash, UNIT_DECIMALS,
};
pub use triplet::{MAX_LOGICAL_KEYS, MAX_TRIPLETS, Triplet, TripletError, TripletIndex};
pub use watcher_alert::{AlertTransitionError, WatcherAlert};
pub use watcher_history::{MAX_WATCHER_HISTORY, WatcherHistory};
pub use watcher_state::WatcherState;

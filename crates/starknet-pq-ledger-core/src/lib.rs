//! Shared transaction encoding, hashing and authorization for wallets, producers and nodes.
//! Account policies define logical keys, transfer and change triplets, guardian and watcher
//! roles and delayed actions. This crate defines account records, gas and fees. It
//! re-exports the shared encoding, hash and identifiers from `starknet-pq-primitives`.
//!
//! The `serde` feature adds JSON output for the node API. Transactions enter a
//! node through their canonical binary encoding, which their signatures cover.

pub mod account;
pub mod account_policy;
pub mod account_policy_state;
pub mod authorization;
pub mod block_time;
pub mod delay;
pub mod delay_params;
pub mod delayed_transfer;
pub mod domain_tags;
pub mod fee;
pub mod gas;
pub mod inclusion_gas;
pub mod logical_key;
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

pub use starknet_pq_primitives::{
    Address, BlockHash, BoundedBytes, BoundedVec, DIGEST_BYTES, Decode, DecodeError, Digest,
    DomainTag, Encode, HEX_PREFIX, Height, LedgerHash, LedgerHasher, MAX_DOMAIN_TAG_BYTES,
    OverCapError, Reader, decode_exact, decode_list, decode_option, decode_option_with, encode_len,
    encode_list, encode_option, encode_option_with, encoding, hash, hash_encoded, hash_pair,
    impl_digest_newtype, lower_hex_digit_value, push_lower_hex, to_prefixed_hex,
};

pub use account::AccountRecord;
pub use account_policy::{
    AccountPolicy, MAX_GUARDIAN_SIGNATURES, MAX_WATCHERS, PolicyError, PolicyRef,
};
pub use account_policy_state::{AccountPolicyState, CancelCount, PolicyInForce};
pub use authorization::{
    Authorization, MAX_AUTHORIZATION_BYTES, PublicKey, SchemeLengthError, SchemeMismatch,
    Signature, SignatureScheme, SigningError, SigningKey,
};
pub use block_time::{MAX_BLOCK_TIMESTAMP, due, read_block_timestamp};
pub use delay::Delay;
pub use delay_params::{DelayParams, DelayParamsError};
pub use delayed_transfer::{
    DELAYED_TRANSFER_KEY_BYTES, DelayedTransfer, DelayedTransferError, DelayedTransferKey,
};
pub use fee::{BalanceError, FeeParams, PriceBoundsError, balance_after};
pub use gas::{
    BLOCK_GAS_LIMIT, DELAYED_ROW_GAS, GasEffect, MAX_DELAYED_TRANSFER_WEIGHT, MAX_TX_GAS,
    MAX_TXS_PER_BLOCK, NumRequiredSignatures, action_gas, action_least_gas, action_max_cost,
    action_max_gas, delayed_transfer_weight, num_new_recipients, num_required_signatures,
};
pub use logical_key::{LogicalKey, RepeatedHash};
pub use metadata::{METADATA_BYTES, Metadata};
pub use pending_policy_change::{PendingPolicyChange, PolicyChangeError};
pub use policy_authorization::{PolicyAction, SignerError};
pub use policy_execution::{
    MAX_RELEASE_GAS, PreparationError, PreparedAction, ReleaseDecision, prepare_action,
    release_decision,
};
pub use quantities::{GasAmount, GasPrice};
pub use role_lists::{MAX_SIGNATURES, RoleListError, RoleLists, SignaturePosition};
pub use scheme_set::{SchemeSet, SchemeSetError};
pub use transaction::{
    Action, Amount, KeyHash, NetworkId, Nonce, Transaction, TransactionDecodeError,
    TransactionVersion, Transfer, Transfers, TxBody, TxBodyError, TxHash, UNIT_DECIMALS,
};
pub use triplet::{MAX_LOGICAL_KEYS, MAX_TRIPLETS, Triplet, TripletError, TripletIndex};
pub use watcher_alert::{AlertTransitionError, WatcherAlert};
pub use watcher_history::{MAX_WATCHER_HISTORY, WatcherHistory};
pub use watcher_state::WatcherState;

//! The names of the tables on disk, and the keys of the rows that are one of a kind. Every engine
//! uses the same.

/// Transaction hash → protocol body, shared by all copies.
pub(crate) const TX_BODIES: &str = "tx_bodies";
/// Transaction hash then signer keys hash → authorization or proven mark (design §8.7).
pub(crate) const TXS: &str = "txs";
/// Block hash → header, height, total work and status.
pub(crate) const HEADERS: &str = "headers";
/// Block hash → AuxPoW, in its protocol encoding. Genesis has no row.
pub(crate) const AUX_POWS: &str = "aux_pows";
/// Block hash → transaction list, each hash with the public keys of the block's copy.
pub(crate) const BLOCK_TXS: &str = "block_txs";
/// Transaction hash, then the hash of a block that lists it, then its position there (`u32`,
/// big-endian) → an empty row.
pub(crate) const TX_BLOCKS: &str = "tx_blocks";
/// Height (`u64`, big-endian) → block hash of the current chain.
pub(crate) const MAIN_CHAIN: &str = "main_chain";
/// Address → account record. An empty record has no row.
pub(crate) const ACCOUNTS: &str = "accounts";
/// Address → stored policy with tagged public keys, cancellation count and any pending change.
/// Accounts using the initial rules have no row.
pub(crate) const ACCOUNT_POLICY_STATES: &str = "account_policy_states";
/// Watcher address → current level with its bounded history of strict increases.
pub(crate) const WATCHER_HISTORY: &str = "watcher_history";
/// The key of a delayed transfer, its release time then its sequence number, each big-endian →
/// the encoded transfer that waits in the queue (`docs/agents/ACCOUNT_TX_DESIGN.md`, 2.1). The
/// table's order is the order of its key bytes, which is the queue's.
pub(crate) const DELAYED_TRANSFERS: &str = "delayed_transfers";
/// The one row of the queue's counter, under [`NEXT_SEQUENCE_NUMBER_KEY`]; no row while it is
/// 0.
pub(crate) const DELAYED_META: &str = "delayed_meta";
/// Block hash → undo record, for a block of the current chain.
pub(crate) const BLOCK_UNDO: &str = "block_undo";
/// IP address, as text → its bad points, one byte.
pub(crate) const PEER_SCORES: &str = "peer_scores";
/// The rows under [`HEAD_KEY`], [`LATEST_CHAIN_PROOF_KEY`], [`NETWORK_PARAMS_KEY`],
/// [`PRUNE_FLOORS_KEY`], [`PRUNE_LEFTOVER_KEY`] and [`FORMAT_VERSION_KEY`].
pub(crate) const CHAIN_META: &str = "chain_meta";
/// `after` → the encoded range of the proven chain that starts after that block (design §8.4).
pub(crate) const PROVEN_RANGES: &str = "proven_ranges";
/// Block hash → the records of the block's transactions, in block order (design §8.2).
pub(crate) const BLOCK_RECORDS: &str = "block_records";
/// Block hash → the keys that signed each of the block's transactions
/// (`table_rows::encode_block_signer_keys`), for a block of the current chain above genesis.
pub(crate) const BLOCK_SIGNER_KEYS: &str = "block_signer_keys";
/// Block hash → each row the block's release phase examined, with its hash and local effect
/// (`table_rows::encode_block_releases`), for every block of the current chain above genesis. A local
/// table, not state.
pub(crate) const BLOCK_RELEASES: &str = "block_releases";
/// The hash of the transaction that requested a delayed transfer, then the hash of a block of
/// the current chain → what the block did with the transfer, encoded as `TransferStatusEntry`
/// encodes, for every transfer that waits a block of the current chain requested or examined. The
/// status index (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.4): a local table, not state.
pub(crate) const TRANSFER_STATUS: &str = "transfer_status";
/// The height a checkpoint ends at (`u64`, big-endian) → the encoded chain proof (design §8.4).
pub(crate) const CHECKPOINTS: &str = "checkpoints";

/// Every table.
pub(crate) const TABLES: [&str; 21] = [
    TX_BODIES,
    TXS,
    HEADERS,
    AUX_POWS,
    BLOCK_TXS,
    TX_BLOCKS,
    MAIN_CHAIN,
    ACCOUNTS,
    ACCOUNT_POLICY_STATES,
    WATCHER_HISTORY,
    DELAYED_TRANSFERS,
    DELAYED_META,
    BLOCK_UNDO,
    PEER_SCORES,
    CHAIN_META,
    PROVEN_RANGES,
    BLOCK_RECORDS,
    BLOCK_SIGNER_KEYS,
    BLOCK_RELEASES,
    TRANSFER_STATUS,
    CHECKPOINTS,
];

/// The `delayed_meta` row of the sequence number that the next transfer put in the queue takes.
pub(crate) const NEXT_SEQUENCE_NUMBER_KEY: &str = "next_sequence_number";
pub(crate) const HEAD_KEY: &str = "head";
/// The `chain_meta` row of the node's latest chain proof (design §8.4); absent while it holds
/// none.
pub(crate) const LATEST_CHAIN_PROOF_KEY: &str = "latest_chain_proof";
pub(crate) const NETWORK_PARAMS_KEY: &str = "network_params";
/// The `chain_meta` row of how far the pruning pass got (`table_rows::encode_prune_floors`);
/// absent until a pass writes it, which reads as the start.
pub(crate) const PRUNE_FLOORS_KEY: &str = "prune_floors";
/// The `chain_meta` row of what the pruning pass left of the last block it took the list of
/// (`table_rows::encode_prune_leftover`); absent when it left nothing.
pub(crate) const PRUNE_LEFTOVER_KEY: &str = "prune_leftover";
/// File signature and version of the tables and row encodings.
pub(crate) const FORMAT_VERSION_KEY: &str = "storage_format";

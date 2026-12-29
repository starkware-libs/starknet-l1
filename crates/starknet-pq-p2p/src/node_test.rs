//! Scenario tests for the node state machine, one per flow of the design.

use starknet_pq_ledger_core::{
    AccountPolicy, AccountPolicyState, BLOCK_GAS_LIMIT, BoundedVec, CancelCount, ChainId,
    DecodeError, Delay, Encode as _, FeeParams, GasAmount, GasPrice, LogicalKey, MAX_TXS_PER_BLOCK,
    Metadata, PreparationError, RoleLists, SignaturePosition, SignerError, SigningKey, TokenId,
    Triplet, TripletIndex, TxBodyError, decode_exact,
    inclusion_gas::{self, InclusionGasContext},
};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};
use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber, span};

use super::header_sync::TX_LIST_RETRY_WAIT_SECS;
use super::*;
use crate::block::test_support::{
    aux_pow, aux_pow_with_extra_nonce, header, relayed, with_aux_pow,
};
use crate::block::{HeaderWithAuxPow, RelayedBlock};
use crate::candidate_book::{Candidate, CandidateCap};
use crate::chain_proof::ChainProof;
use crate::config::test_support::config;
use crate::config::{GenesisParams, ProducerConfig};
use crate::finality::{FinalityParams, FinalityState, FirstLock, LockReason, PendingPin};
use crate::merkle::tx_list_root;
use crate::message::{BlockTxHashes, BlockTxHashesReply, BodiesReply, GetHeaders, TxsReply};
use crate::node::fast_sync::fast_sync_test::HashingVerifier;
use crate::peer_score::HALVING_INTERVAL_SECS;
use crate::pool::PoolEntry;
use crate::pool_replacement::minimum_bump;
use crate::proven_range::ProvenRange;
use crate::release_outcome::{
    FinalRelease, ReleaseEffect, ReleaseListEntry, ReleaseOutcome, release_commitment,
};
use crate::rules::FixedTargetRules;
use crate::rules::test_support::rules;
use crate::signature_type::{SignatureTypeTotals, TypeTotals};
use crate::storage::{
    Arrival, ArrivalSource, BlockStatus, BlockTx, BlockUndo, DelayedTransfer, DelayedTransferKey,
    MemoryStorage, PruneFloors, PruneLeftover, StateStorage, WatcherState,
};
use crate::test_world::transfers;
use crate::transaction::size_bytes;
use crate::transaction::test_support::{
    TEST_NETWORK, TEST_SCHEME, address, body, forged, one_transfer_gas, one_transfer_gas_creating,
    signed_by, signing_key, transaction,
};
use crate::transaction::test_support::{configured, first_row, policy};
use crate::transaction::{Action as TxAction, Amount, Nonce, TxBody};
use crate::transfer_status::{
    DelayedState, DelayedStatus, DropReason, TransferEffect, TransferStatusEntry,
};
use crate::tx_list_entry::test_support::{entry_of_hash, keys};
use crate::tx_list_entry::{TxListEntry, listed_tx_hashes};
use crate::units::PingNonce;
use crate::upgrades::Upgrade;
use crate::upgrades::test_support::{SECOND_UPGRADE, TWO_UPGRADES};
use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::aux_pow::{
    AUX_POW_CHAIN_ID, BITCOIN_HEADER_BYTES, CoinbaseError, Sha256dHash,
};
use starknet_pq_pow::compact_target::CompactTarget;

pub(super) type TestNode<S = MemoryStorage> = Node<S, FixedTargetRules>;

pub(super) const NOW: u64 = 1_700_000_000;
/// The number the node under test sends on every connection of a test.
pub(super) const OUR_NONCE: ConnectionNonce = ConnectionNonce(1);
/// The number the peers of a test send, which the node did not send.
const PEER_NONCE: ConnectionNonce = ConnectionNonce(2);
/// The account test blocks pay their reward to.
pub(super) const PRODUCER: u8 = 200;
/// The constant block reward of the test rules.
pub(super) const REWARD: u128 = 1_000_000;
/// What the genesis state gives a funded test account.
pub(super) const FUNDS: u128 = 10_000_000;

/// The gas of a test transaction (one transfer) whose recipient has a record, as a `u128`.
pub(super) fn gas() -> u128 {
    u128::from(one_transfer_gas().0)
}

/// The gas of a test transaction whose transfer creates the recipient's record, as a `u128`.
fn gas_creating() -> u128 {
    u128::from(one_transfer_gas_creating().0)
}

/// A config whose genesis state funds account `seed` with `balance`, for each pair.
pub(super) fn funded(accounts: &[(u8, u128)]) -> NodeConfig {
    let mut config = config();
    config.genesis_accounts = accounts
        .iter()
        .map(|(seed, balance)| (address(*seed), Amount(*balance)))
        .collect();
    config
}

pub(super) fn node_with(config: NodeConfig) -> TestNode {
    let mut node = Node::new(config, MemoryStorage::new(), rules(), NOW).unwrap();
    node.drain_actions();
    node
}

/// Start a test at a state where a policy change has already taken effect.
pub(super) fn node_with_policy(config: NodeConfig, seed: u8, policy: AccountPolicy) -> TestNode {
    let mut node = node_with(config);
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(seed),
            Some(configured(policy)),
        ))]);
    node
}

/// A node where accounts 1, 2 and 3 hold [`FUNDS`] each.
fn new_node() -> TestNode {
    node_with(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]))
}

pub(super) fn with_producer(mut config: NodeConfig) -> NodeConfig {
    config.producer = Some(ProducerConfig {
        maturity_secs: 0,
        rebuild_interval_secs: 1,
        candidate_cap: CandidateCap::DEFAULT,
    });
    config
}

pub(super) fn ip(id: u64) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, u8::try_from(id).unwrap()))
}

/// The address a test's peers see the node at.
fn node_address() -> PeerAddress {
    PeerAddress::new(SocketAddr::from(([10, 0, 1, 1], 9000)))
}

/// The address a test's node sees peer `id` at: [`ip`] and one port.
pub(super) fn peer_socket_addr(id: u64) -> SocketAddr {
    SocketAddr::new(ip(id), 9000)
}

pub(super) fn handshake<S: Storage>(
    node: &Node<S, FixedTargetRules>,
    relay_txs: bool,
    work: Work,
) -> Message {
    Message::Handshake(Handshake {
        version: node.config().protocol_version,
        chain_id: node.config().chain_id,
        relay_txs,
        head: node.head().hash,
        work,
        nonce: PEER_NONCE,
        observed_address: node_address(),
    })
}

/// Connects peer `id` claiming `work`, returning the resulting actions.
pub(super) fn connect_with_work<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    id: u64,
    relay_txs: bool,
    work: Work,
) -> Vec<Action> {
    let peer = PeerId(id);
    node.peer_connected(
        peer,
        peer_socket_addr(id),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(peer, handshake(node, relay_txs, work), NOW);
    node.drain_actions()
}

/// Connects a pool peer claiming genesis work.
pub(super) fn pool_peer<S: Storage>(node: &mut Node<S, FixedTargetRules>, id: u64) -> PeerId {
    connect_with_work(node, id, true, Work::from(2));
    PeerId(id)
}

/// Connects a peer without a pool (a wallet, an observer) claiming genesis work.
fn plain_peer(node: &mut TestNode, id: u64) -> PeerId {
    connect_with_work(node, id, false, Work::from(2));
    PeerId(id)
}

pub(super) fn messages_to(actions: &[Action], peer: PeerId) -> Vec<Message> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Send { peer: to, message } if *to == peer => Some(message.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn disconnects(actions: &[Action]) -> Vec<(PeerId, DisconnectReason)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Disconnect { peer, reason } => Some((*peer, *reason)),
            _ => None,
        })
        .collect()
}

fn bans(actions: &[Action]) -> Vec<PeerId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Ban { peer, .. } => Some(*peer),
            _ => None,
        })
        .collect()
}

fn head_changes(actions: &[Action]) -> Vec<ChainHead> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::HeadChanged(head) => Some(*head),
            _ => None,
        })
        .collect()
}

pub(super) fn txs_reply(txs: &[&Transaction]) -> Message {
    Message::Txs(TxsReply {
        txs: txs.iter().map(|tx| (*tx).clone()).collect(),
        not_found: vec![],
    })
}

/// `peer` announces `tx`, which a pending block misses, and serves the copy the block lists
/// when asked for it. Returns the actions of the delivery.
pub(super) fn deliver_listed<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    peer: PeerId,
    tx: &Transaction,
) -> Vec<Action> {
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let asked = node.drain_actions();
    assert_eq!(
        messages_to(&asked, peer),
        vec![listed_request(&[tx])],
        "the node asks the announcer for the block's copy"
    );
    node.handle_message(peer, txs_reply(&[tx]), NOW);
    node.drain_actions()
}

/// `peer` announces `tx` and serves it when asked. Returns the actions of the delivery.
pub(super) fn deliver<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    peer: PeerId,
    tx: &Transaction,
) -> Vec<Action> {
    let tx_hash = tx.tx_hash(node.config.chain_id);
    node.handle_message(peer, Message::TxAnnounce(vec![tx_hash]), NOW);
    let asked = node.drain_actions();
    assert_eq!(
        messages_to(&asked, peer),
        vec![Message::GetTxs(vec![tx_hash])],
        "the node asks the announcer"
    );
    node.handle_message(peer, txs_reply(&[tx]), NOW);
    node.drain_actions()
}

/// A block on `parent` holding `txs`, valid by the stateless rules, whose header carries the
/// gas of transactions that create no record: every recipient has one already. `salt` tells
/// siblings apart.
pub(super) fn block_on(parent: BlockHash, txs: &[&Transaction], salt: u64) -> RelayedBlock {
    let gas: u64 = txs
        .iter()
        .map(|tx| {
            let signers = tx.authorization.signers();
            inclusion_gas::calculate(&tx.body, &signers, InclusionGasContext::INITIAL)
                .unwrap()
                .0
        })
        .sum();
    block_with_gas(parent, txs, salt, u128::from(gas))
}

/// A block on `parent` holding `txs` whose header carries `gas` as its `gas_used`, mined. `salt` tells siblings
/// apart, through the timestamp.
pub(super) fn block_with_gas(
    parent: BlockHash,
    txs: &[&Transaction],
    salt: u64,
    gas: u128,
) -> RelayedBlock {
    let tx_list: Vec<TxListEntry> = txs
        .iter()
        .map(|tx| TxListEntry::of_transaction(tx, TEST_NETWORK))
        .collect();
    relayed(
        BlockHeader {
            tx_list_commitment: tx_list_root(&tx_list),
            release_commitment: release_commitment(&[]),
            gas_used: GasAmount(u64::try_from(gas).unwrap()),
            reward_address: address(PRODUCER),
            timestamp: NOW + salt,
            ..header(parent, salt)
        },
        tx_list,
    )
}

/// `block` with an AuxPoW of its header as it now stands: for a block whose header a test changed
/// after it was mined.
fn mined_again(mut block: RelayedBlock) -> RelayedBlock {
    block.aux_pow = Box::new(aux_pow(&block.header));
    block
}

pub(super) fn announce<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    peer: PeerId,
    block: &RelayedBlock,
) -> Vec<Action> {
    node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW);
    node.drain_actions()
}

/// The header of `block` as a peer pushes it without the block's transaction list.
pub(super) fn header_announce(block: &RelayedBlock) -> Message {
    Message::HeaderAnnounce(Box::new(HeaderWithAuxPow {
        header: block.header,
        aux_pow: *block.aux_pow.clone(),
    }))
}

/// Announces the blocks of a fork in order. The node holds a block of less work than its
/// chain as a header, and asks `peer` for the lists of those headers once the fork has the
/// chain's work: they are given here.
pub(super) fn announce_fork<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    peer: PeerId,
    blocks: &[RelayedBlock],
) {
    announce_fork_at(node, peer, blocks, NOW);
}

/// [`announce_fork`] at `now`.
fn announce_fork_at<S: Storage>(
    node: &mut Node<S, FixedTargetRules>,
    peer: PeerId,
    blocks: &[RelayedBlock],
    now: u64,
) {
    for block in blocks {
        node.handle_message(peer, Message::BlockAnnounce(block.clone()), now);
        let mut actions = node.drain_actions();
        loop {
            let asked: Vec<BlockHash> = messages_to(&actions, peer)
                .into_iter()
                .filter_map(|message| match message {
                    Message::GetBlockTxHashes(block_hashes) => Some(block_hashes),
                    _ => None,
                })
                .flatten()
                .collect();
            if asked.is_empty() {
                break;
            }
            let listed: Vec<RelayedBlock> = blocks
                .iter()
                .filter(|block| asked.contains(&block.hash()))
                .cloned()
                .collect();
            node.handle_message(peer, tx_hashes_reply(&listed), now);
            actions = node.drain_actions();
        }
    }
}

/// [`announce_fork`] of a fork of empty blocks on `parent`, one per salt. Returns its tip.
pub(super) fn announce_empty_fork(
    node: &mut TestNode,
    peer: PeerId,
    parent: BlockHash,
    salts: impl IntoIterator<Item = u64>,
) -> BlockHash {
    let mut blocks: Vec<RelayedBlock> = Vec::new();
    for salt in salts {
        let on = blocks.last().map_or(parent, RelayedBlock::hash);
        blocks.push(block_on(on, &[], salt));
    }
    announce_fork(node, peer, &blocks);
    blocks.last().map_or(parent, RelayedBlock::hash)
}

fn bid(from: u8, to: u8, price: u128) -> Transaction {
    transaction(from, 0, price, to, 100)
}

pub(super) fn balance(node: &TestNode, seed: u8) -> u128 {
    *node.account(address(seed)).balance
}

fn nonce(node: &TestNode, seed: u8) -> u64 {
    *node.account(address(seed)).nonce
}

// Handshake (design §2.1).

#[test]
fn a_pool_peer_counts_from_its_relay_handshake_until_disconnect() {
    let mut node = new_node();
    plain_peer(&mut node, 1);
    let peer = PeerId(2);
    node.peer_connected(
        peer,
        peer_socket_addr(2),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    assert!(!node.has_pool_peer());
    node.handle_message(peer, handshake(&node, true, Work::from(2)), NOW);
    assert!(node.has_pool_peer());
    node.peer_disconnected(peer, NOW);
    assert!(!node.has_pool_peer());
    pool_peer(&mut node, 3);
    assert!(node.has_pool_peer());
}

fn handshake_with_nonce(node: &TestNode, nonce: ConnectionNonce) -> Message {
    let Message::Handshake(handshake) = handshake(node, true, Work::from(2)) else {
        unreachable!("a handshake");
    };
    Message::Handshake(Handshake { nonce, ..handshake })
}

/// The handshake of a peer of `version` whose chain has more work than `node`'s.
fn handshake_with_version(node: &TestNode, version: ProtocolVersion) -> Message {
    let Message::Handshake(handshake) = handshake(node, true, Work::from(100)) else {
        unreachable!("a handshake");
    };
    Message::Handshake(Handshake {
        version,
        ..handshake
    })
}

#[test]
fn handshake_with_a_number_sent_on_an_outbound_connection_is_a_self_connection() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Outbound,
        ConnectionNonce(7),
        NOW,
    );
    node.peer_connected(
        PeerId(2),
        peer_socket_addr(2),
        Direction::Inbound,
        ConnectionNonce(8),
        NOW,
    );
    node.drain_actions();
    node.handle_message(
        PeerId(2),
        handshake_with_nonce(&node, ConnectionNonce(7)),
        NOW,
    );
    // Both ends of the connection end: the one the number came back on and the one it was
    // sent on.
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![
            (PeerId(2), DisconnectReason::SelfConnection),
            (PeerId(1), DisconnectReason::SelfConnection)
        ]
    );
    // The address is the node's own: no points.
    assert_eq!(node.score(ip(1), NOW), 0);
    assert_eq!(node.score(ip(2), NOW), 0);
    assert_eq!(
        node.peer_counts(),
        PeerCounts {
            num_inbound: 0,
            num_outbound: 0
        }
    );
}

/// The handshakes of the two ends of a connection of the node to itself cross: the one the
/// inbound end sent can reach the outbound end first. The outbound end then is no peer whose
/// handshake the node took, which the address book would count as an address that answered.
#[test]
fn handshake_on_an_outbound_connection_with_a_number_sent_on_an_inbound_one_is_a_self_connection() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Outbound,
        ConnectionNonce(7),
        NOW,
    );
    node.peer_connected(
        PeerId(2),
        peer_socket_addr(2),
        Direction::Inbound,
        ConnectionNonce(8),
        NOW,
    );
    node.drain_actions();
    node.handle_message(
        PeerId(1),
        handshake_with_nonce(&node, ConnectionNonce(8)),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![
            (PeerId(1), DisconnectReason::SelfConnection),
            (PeerId(2), DisconnectReason::SelfConnection)
        ]
    );
    assert_eq!(node.score(ip(1), NOW), 0);
    assert_eq!(node.score(ip(2), NOW), 0);
    assert_eq!(
        node.peer_counts(),
        PeerCounts {
            num_inbound: 0,
            num_outbound: 0
        }
    );
}

/// A number the node sent to a peer that dialed it can come back from that peer's own node,
/// which is no connection of the node to itself.
#[test]
fn handshake_with_a_number_sent_on_an_inbound_connection_is_accepted() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Inbound,
        ConnectionNonce(7),
        NOW,
    );
    node.peer_connected(
        PeerId(2),
        peer_socket_addr(2),
        Direction::Inbound,
        ConnectionNonce(8),
        NOW,
    );
    node.drain_actions();
    node.handle_message(
        PeerId(2),
        handshake_with_nonce(&node, ConnectionNonce(7)),
        NOW,
    );
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert!(node.has_pool_peer());
}

#[test]
fn ping_and_pong_that_reach_the_node_change_nothing() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    node.drain_actions();
    node.handle_message(peer, Message::Ping(PingNonce(7)), NOW);
    node.handle_message(peer, Message::Pong(PingNonce(7)), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.score(ip(1), NOW), 0);
    assert!(node.peer(peer).is_some());
}

#[test]
fn address_messages_that_reach_the_node_change_nothing() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    node.drain_actions();
    node.handle_message(peer, Message::GetAddr, NOW);
    node.handle_message(peer, Message::Addr(vec![]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(node.peer(peer).is_some());
}

#[test]
fn get_addr_before_the_handshake_disconnects() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    node.handle_message(PeerId(1), Message::GetAddr, NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(1), DisconnectReason::MessageBeforeHandshake)]
    );
}

#[test]
fn ping_before_the_handshake_disconnects() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    node.handle_message(PeerId(1), Message::Ping(PingNonce(7)), NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(1), DisconnectReason::MessageBeforeHandshake)]
    );
}

#[test]
fn peer_that_sends_no_handshake_is_dropped_at_the_deadline() {
    let mut node = new_node();
    let timeout_secs = node.config().request_timeout_secs;
    let silent_peer = PeerId(1);
    node.peer_connected(
        silent_peer,
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    let handshaken_peer = pool_peer(&mut node, 2);
    node.drain_actions();

    node.tick(NOW + timeout_secs - 1);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    node.tick(NOW + timeout_secs);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(silent_peer, DisconnectReason::HandshakeTimedOut)]
    );
    assert_eq!(node.score(ip(1), NOW + timeout_secs), DISCONNECT_POINTS);
    // The peer that sent its handshake stays.
    assert!(node.peer(handshaken_peer).is_some());
    assert!(node.peer(silent_peer).is_none());
}

#[test]
fn handshake_is_sent_first_and_mismatches_disconnect() {
    let mut node = new_node();
    node.peer_connected(
        PeerId(1),
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    let sent = messages_to(&node.drain_actions(), PeerId(1));
    // The node says the one version it speaks.
    let Message::Handshake(mut expected) = handshake(&node, true, Work::from(2)) else {
        unreachable!("a handshake");
    };
    expected.version = ProtocolVersion::V1;
    expected.nonce = OUR_NONCE;
    // The node tells the peer the address it sees it at.
    expected.observed_address = PeerAddress::new(peer_socket_addr(1));
    assert_eq!(sent, vec![Message::Handshake(expected)]);

    // A message before the handshake.
    node.handle_message(PeerId(1), Message::GetTxs(vec![]), NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(1), DisconnectReason::MessageBeforeHandshake)]
    );

    node.peer_connected(
        PeerId(2),
        peer_socket_addr(2),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    let wrong_network = Message::Handshake(Handshake {
        version: ProtocolVersion::V1,
        chain_id: ChainId::from_static("DEV_99"),
        relay_txs: true,
        head: node.head().hash,
        work: Work::from(2),
        nonce: PEER_NONCE,
        observed_address: node_address(),
    });
    node.handle_message(PeerId(2), wrong_network, NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(
            PeerId(2),
            DisconnectReason::WrongNetwork {
                theirs: ChainId::from_static("DEV_99")
            }
        )]
    );

    let peer = pool_peer(&mut node, 3);
    node.handle_message(peer, handshake(&node, true, Work::from(2)), NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(peer, DisconnectReason::DuplicateHandshake)]
    );
    assert_eq!(node.num_peers(), 0);
}

#[test]
fn a_peer_older_than_the_launch_rules_is_refused_and_one_of_a_later_version_accepted() {
    let mut node = new_node();
    let earlier = PeerId(1);
    node.peer_connected(
        earlier,
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    let theirs = ProtocolVersion(ProtocolVersion::V1.0 - 1);
    let message = handshake_with_version(&node, theirs);
    node.handle_message(earlier, message, NOW);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(earlier, DisconnectReason::OutdatedPeer { theirs })]
    );
    assert_eq!(node.num_peers(), 0);

    let later = PeerId(2);
    node.peer_connected(
        later,
        peer_socket_addr(2),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    let later_version = ProtocolVersion(ProtocolVersion::V1.0 + 1);
    let message = handshake_with_version(&node, later_version);
    node.handle_message(later, message, NOW);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert_eq!(node.num_peers(), 1);
    // Peers are counted by who opened the connection, one whose handshake is not done too.
    assert_eq!(
        node.peer_counts(),
        PeerCounts {
            num_inbound: 1,
            num_outbound: 0
        }
    );
    node.peer_connected(
        PeerId(3),
        peer_socket_addr(3),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    node.peer_connected(
        PeerId(4),
        peer_socket_addr(4),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    assert_eq!(
        node.peer_counts(),
        PeerCounts {
            num_inbound: 1,
            num_outbound: 2
        }
    );
    assert_eq!(node.num_peers(), 3);
    assert_eq!(node.peer(later).unwrap().version, Some(later_version));
}

// Transactions (design §2.2, §4.3, §4.4).

#[test]
fn a_transaction_is_fetched_verified_pooled_and_announced_to_pool_peers() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    let actions = deliver(&mut node, first, &tx);
    assert!(node.pool().contains(tx.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(tx.tx_hash(TEST_NETWORK))
    );
    // Announced to the other pool peer; not back to the announcer, not to the peer without a
    // pool.
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)])]
    );
    assert!(messages_to(&actions, first).is_empty());
    assert!(messages_to(&actions, observer).is_empty());
    assert_eq!(node.metrics().signatures_verified, 1);
    assert_eq!(node.metrics().pool_bytes, count_of(size_bytes(&tx)));

    // A second announcement of a held transaction asks for nothing.
    node.handle_message(
        second,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert!(node.drain_actions().is_empty());
}

/// A peer dialed for blocks alone is told the node wants no transaction announcements, where
/// any other peer of the same node is told it wants them.
#[test]
fn the_handshake_to_a_blocks_only_peer_asks_for_no_transaction_announcements() {
    let mut node = new_node();
    assert!(node.config().relay_txs);
    let (blocks_only, other) = (PeerId(1), PeerId(2));
    node.blocks_only_peer_connected(blocks_only, peer_socket_addr(1), OUR_NONCE, NOW);
    node.peer_connected(
        other,
        peer_socket_addr(2),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    let actions = node.drain_actions();

    let relay_txs_told = |peer| match messages_to(&actions, peer).as_slice() {
        [Message::Handshake(handshake)] => handshake.relay_txs,
        messages => panic!("not one handshake: {messages:?}"),
    };
    assert!(!relay_txs_told(blocks_only));
    assert!(relay_txs_told(other));
}

/// A blocks-only peer that keeps a pool is announced no transaction, and one it announces is
/// not asked for, while another pool peer is announced it and is asked.
#[test]
fn no_transaction_is_announced_to_a_blocks_only_peer_or_fetched_from_it() {
    let mut node = new_node();
    let blocks_only = PeerId(1);
    node.blocks_only_peer_connected(blocks_only, peer_socket_addr(1), OUR_NONCE, NOW);
    node.handle_message(blocks_only, handshake(&node, true, Work::from(2)), NOW);
    node.drain_actions();
    let (first, second) = (pool_peer(&mut node, 2), pool_peer(&mut node, 3));

    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    node.handle_message(blocks_only, Message::TxAnnounce(vec![tx_hash]), NOW);
    assert!(node.drain_actions().is_empty());

    // The announcer is asked, which `deliver` checks.
    let actions = deliver(&mut node, first, &tx);
    assert!(node.pool().contains(tx_hash));
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx_hash])]
    );
    assert!(messages_to(&actions, blocks_only).is_empty());
}

/// A feeler only tests an address: before and after its handshake it is none of the peers
/// the node counts, and no peer that keeps a pool.
#[test]
fn a_feeler_is_not_counted_among_the_peers() {
    let mut node = new_node();
    let feeler = PeerId(1);
    node.feeler_connected(feeler, peer_socket_addr(1), OUR_NONCE, NOW);
    let no_peers = PeerCounts {
        num_inbound: 0,
        num_outbound: 0,
    };
    assert_eq!((node.num_peers(), node.peer_counts()), (0, no_peers));

    node.handle_message(feeler, handshake(&node, true, Work::from(1)), NOW);
    assert!(node.peer(feeler).is_some_and(Peer::is_handshaken));
    assert_eq!((node.num_peers(), node.peer_counts()), (0, no_peers));
    assert!(!node.has_pool_peer());
}

/// A feeler's peer that claims more work is asked for nothing, where the same claim on any
/// other connection starts a sync.
#[test]
fn the_handshake_of_a_feeler_starts_no_sync() {
    let mut node = new_node();
    let more_work = Work::from(1_000);
    let feeler = PeerId(1);
    node.feeler_connected(feeler, peer_socket_addr(1), OUR_NONCE, NOW);
    node.drain_actions();
    node.handle_message(feeler, handshake(&node, true, more_work), NOW);
    assert!(node.peer(feeler).is_some_and(Peer::is_handshaken));
    assert_eq!(node.drain_actions(), vec![]);

    let actions = connect_with_work(&mut node, 2, true, more_work);
    let messages = messages_to(&actions, PeerId(2));
    let [Message::Handshake(_), asked] = messages.as_slice() else {
        panic!("not a handshake and one request: {actions:?}");
    };
    assert!(
        matches!(asked, Message::GetHeaders(_) | Message::GetProvenRanges(_)),
        "not the start of a sync: {asked:?}"
    );
}

#[test]
fn any_node_serves_the_bodies_it_holds_and_ignores_a_bodies_reply() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let held = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &held);
    let unknown = transaction(2, 0, 3, 2, 100);

    // The body of what it holds, in the order asked, and the rest as not found.
    node.handle_message(
        peer,
        Message::GetBodies(vec![
            unknown.tx_hash(TEST_NETWORK),
            held.tx_hash(TEST_NETWORK),
        ]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::Bodies(BodiesReply {
            bodies: vec![held.body.clone()],
            not_found: vec![unknown.tx_hash(TEST_NETWORK)],
        })]
    );

    // The node asks nobody for bodies, so a reply is one it did not ask for: nothing is
    // taken from it, and its sender is not penalized.
    let before = node.metrics();
    node.handle_message(
        peer,
        Message::Bodies(BodiesReply {
            bodies: vec![unknown.body.clone()],
            not_found: vec![held.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    assert!(node.drain_actions().is_empty());
    assert!(!node.storage().has_tx(unknown.tx_hash(TEST_NETWORK)));
    assert!(node.pool().contains(held.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics(), before);
}

#[test]
fn test_pooled_signatures_do_not_overwrite_a_proven_body_with_other_signers() {
    // Account 1 is signed for by either of two keys alone, so its body has two valid copies.
    let policy = policy(&[1, 9], Delay::Zero, vec![]);
    let tx = transaction(1, 1, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    let entry = TxListEntry::of_transaction(&tx, TEST_NETWORK);
    let after = BlockHash::from([9; 32]);
    let mut storage = MemoryStorage::new();
    storage.write(vec![
        WriteOp::PutStateRow(StateRow::Account(
            address(1),
            AccountRecord {
                balance: Amount(FUNDS),
                nonce: Nonce(1),
                ..AccountRecord::default()
            },
        )),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(1),
            Some(configured(policy)),
        )),
        WriteOp::PutTx {
            tx_hash,
            transaction: tx.clone(),
        },
        WriteOp::MarkProven {
            entry: entry.clone(),
            after,
        },
    ]);
    let mut node = Node::new(funded(&[(2, FUNDS)]), storage, rules(), NOW).unwrap();
    node.drain_actions();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));

    // The pool can serve the other key without changing the stored block.
    let other_copy = signed_by(9, body(1, 1, 2, 2, 100));
    assert_eq!(other_copy.tx_hash(TEST_NETWORK), tx_hash);
    let actions = deliver(&mut node, first, &other_copy);
    assert_eq!(node.metrics().signatures_verified, 1);
    assert_eq!(node.storage().required_proof(&entry), Some(after));
    assert_eq!(node.storage().listed_tx(&entry), None);
    assert!(
        !node
            .storage()
            .has_entry(&TxListEntry::of_transaction(&other_copy, TEST_NETWORK))
    );
    node.handle_message(second, Message::GetTxs(vec![tx_hash]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![txs_reply(&[&other_copy])]
    );
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx_hash])]
    );

    // Submitted locally, either copy finds it in the pool.
    assert_eq!(node.submit_transaction(tx, NOW), SubmitOutcome::Pool);
    assert_eq!(node.pool().transaction(tx_hash), Some(&other_copy));
}

#[test]
fn a_policy_without_a_pending_change_needs_no_watcher_history() {
    let active = policy(&[1], Delay::TenMinutes, vec![address(5)]);
    let mut node = Node::new(
        funded(&[(1, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(1),
            Some(configured(active.clone())),
        ))]);
    let state = node.account_policy_state(address(1), false);
    assert_eq!(state.watcher_alert_levels, None);
    assert_eq!(node.storage.num_watcher_reads.get(), 1);
    assert_eq!(state.active, Some(active));
    assert_eq!(state.pending, None);
    assert!(state.history_watchers.is_empty());
}

#[test]
fn test_at_the_two_week_cutoff_only_the_self_watchers_alert_is_read() {
    let mut node = Node::new(
        funded(&[(1, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    let now = node.chain.head_timestamp();
    let requested_at = now - Delay::TwoWeeks.seconds();
    let previous_row = configured(policy(&[1], Delay::TenMinutes, vec![address(5)]));
    let active_policy = policy(&[1], Delay::Zero, vec![address(1)]);
    let idle_watcher = WatcherState::default();
    let row = AccountPolicyState::request(
        Some(&previous_row),
        active_policy.clone(),
        first_row(),
        true,
        requested_at,
        |_| &idle_watcher,
    )
    .unwrap();
    let mut alert = WatcherState::default();
    alert.transition(Delay::TwoHours, now).unwrap();
    node.storage.write(vec![
        WriteOp::PutStateRow(StateRow::AccountPolicyState(address(1), Some(row))),
        WriteOp::PutStateRow(StateRow::Watcher(address(1), alert.clone())),
    ]);

    let view = node.account_policy_state(address(1), false);
    assert_eq!(view.active, Some(active_policy));
    assert_eq!(view.pending, None);
    assert!(view.history_watchers.is_empty());
    assert_eq!(view.watcher, alert);
    assert_eq!(node.storage.num_watcher_reads.take(), 1);

    let with_delay = node.account_policy_state(address(1), true);
    assert_eq!(with_delay.watcher_alert_levels, Some(vec![Delay::TwoHours]));
    assert!(with_delay.history_watchers.is_empty());
    assert_eq!(node.storage.num_watcher_reads.take(), 1);

    let signers = RoleLists::from_single_signers(Some(signing_key(1).public_key().clone()), None);
    let outcome = node
        .executor
        .check_action_at_head(
            &node.storage,
            &node.next_block_params(),
            now,
            &body(1, 0, 2, 2, 100),
            &signers,
        )
        .unwrap();
    assert_eq!(outcome.release_time, Some(now + Delay::TwoHours.seconds()));
    assert_eq!(node.storage.num_watcher_reads.get(), 1);
}

#[test]
fn test_account_policy_state_resolves_pending_changes_and_watcher_holds_at_the_head() {
    let mut node = Node::new(config(), CountingStorage::default(), rules(), NOW).unwrap();
    let now = node.chain.head_timestamp();
    let mut addresses = [address(5), address(6), address(7)];
    addresses.sort();
    let [idle_watcher, shared_watcher, new_watcher] = addresses;
    let proposal = policy(&[9], Delay::Zero, vec![shared_watcher, new_watcher]);
    let idle = WatcherState::default();
    let request = |time, watchers| {
        let initial = configured(policy(&[1], Delay::TenMinutes, watchers));
        AccountPolicyState::request(
            Some(&initial),
            proposal.clone(),
            first_row(),
            true,
            time,
            |_| &idle,
        )
        .unwrap()
    };
    let mut alert = WatcherState::default();
    alert.transition(Delay::TwoHours, now - 60).unwrap();
    let mut longer_alert = WatcherState::default();
    longer_alert.transition(Delay::SixHours, now).unwrap();
    let watchers = vec![idle_watcher, shared_watcher];
    node.storage.write(vec![
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(1),
            Some(request(now, vec![])),
        )),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(2),
            Some(request(now - 600, vec![idle_watcher])),
        )),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(3),
            Some(request(now - 600, watchers.clone())),
        )),
        WriteOp::PutStateRow(StateRow::Watcher(shared_watcher, alert)),
        WriteOp::PutStateRow(StateRow::Watcher(new_watcher, longer_alert)),
    ]);
    let pending = node.account_policy_state(address(1), false);
    assert_eq!(pending.pending.unwrap().1, now + 600);
    let due = node.account_policy_state(address(2), true);
    assert_eq!(
        due.watcher_alert_levels,
        Some(vec![Delay::TwoHours, Delay::SixHours])
    );
    assert_eq!(due.history_watchers, vec![idle_watcher]);
    assert_eq!(due.active, Some(proposal));
    assert_eq!(due.pending, None);
    node.storage.num_watcher_reads.set(0);
    let held = node.account_policy_state(address(3), true);
    assert_eq!(node.storage.num_watcher_reads.get(), 3);
    assert_eq!(
        held.watcher_alert_levels,
        Some(vec![Delay::Zero, Delay::TwoHours])
    );
    // Only the shared watcher held the change, but both histories were read in policy order.
    assert_eq!(held.history_watchers, watchers);
    assert_eq!(held.pending.unwrap().1, now - 600 + 7200);
}

pub(super) fn store_proven_entry(storage: &mut impl Storage, tx: &Transaction) -> TxListEntry {
    let entry = TxListEntry::of_transaction(tx, TEST_NETWORK);
    storage.write(vec![
        WriteOp::PutTx {
            tx_hash: entry.tx_hash,
            transaction: tx.clone(),
        },
        WriteOp::MarkProven {
            entry: entry.clone(),
            after: BlockHash::from([9; 32]),
        },
    ]);
    entry
}

#[test]
fn a_row_held_as_its_body_alone_is_served_as_a_body_until_a_verified_copy_replaces_it() {
    let tx = transaction(1, 0, 2, 2, 100);
    let mut storage = MemoryStorage::new();
    let entry = store_proven_entry(&mut storage, &tx);
    let tx_hash = entry.tx_hash;
    let mut node = Node::new(funded(&[(1, FUNDS), (2, FUNDS)]), storage, rules(), NOW).unwrap();
    node.drain_actions();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));

    // No signature of it was verified: it is not served as a transaction, and is as a body.
    node.handle_message(first, Message::GetTxs(vec![tx_hash]), NOW);
    node.handle_message(first, Message::GetBodies(vec![tx_hash]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), first),
        vec![
            Message::Txs(TxsReply {
                txs: vec![],
                not_found: vec![tx_hash],
            }),
            Message::Bodies(BodiesReply {
                bodies: vec![tx.body.clone()],
                not_found: vec![],
            }),
        ]
    );
    assert!(!node.pool().contains(tx_hash));

    // In no block and listed by no pending block, it counts as not held: an announced copy
    // is fetched, and once its signature verifies it replaces the row and is pooled.
    let actions = deliver(&mut node, first, &tx);
    assert_eq!(node.storage().required_proof(&entry), None);
    assert_eq!(node.storage().tx(tx_hash), Some(tx.clone()));
    assert!(node.pool().contains(tx_hash));
    assert_eq!(node.metrics().signatures_verified, 1);
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx_hash])]
    );
    node.handle_message(second, Message::GetTxs(vec![tx_hash]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![Message::Txs(TxsReply {
            txs: vec![tx],
            not_found: vec![],
        })]
    );
}

#[test]
fn a_reply_batches_restorations_despite_unrelated_pending_blocks_or_interval_sync() {
    let first = bid(1, 2, 2);
    let second = bid(2, 1, 2);
    let pool_payment = bid(3, 1, 2);
    for (with_pending_block, with_interval_sync) in [(false, false), (true, false), (false, true)] {
        let config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
        let mut node = Node::new(config, CountingStorage::default(), rules(), NOW).unwrap();
        let peer = pool_peer(&mut node, 1);
        let entries = [&first, &second].map(|tx| store_proven_entry(&mut node.storage, tx));
        if with_pending_block {
            let block = block_on(node.head().hash, &[&bid(4, 1, 2)], 1);
            announce(&mut node, peer, &block);
            assert!(node.pending().contains(block.hash()));
        }
        if with_interval_sync {
            node.set_proof_verifier(Box::new(HashingVerifier));
            connect_with_work(&mut node, 2, true, Work::from(4));
            assert!(node.is_syncing_interval_from(PeerId(2)));
            assert!(node.pending().is_empty());
        }
        let txs = [&first, &pool_payment, &second];
        let hashes = txs.map(|tx| tx.tx_hash(TEST_NETWORK)).to_vec();
        node.handle_message(peer, Message::TxAnnounce(hashes.clone()), NOW);
        assert_eq!(
            messages_to(&node.drain_actions(), peer),
            vec![Message::GetTxs(hashes)]
        );
        let writes_before_reply = node.storage.num_writes;
        node.handle_message(peer, txs_reply(&txs), NOW);
        assert_eq!(node.storage.num_writes - writes_before_reply, 1);
        for (entry, tx) in entries.iter().zip([&first, &second]) {
            assert_eq!(node.storage.listed_tx(entry).as_ref(), Some(tx));
        }
        let tx_hash = pool_payment.tx_hash(TEST_NETWORK);
        assert_eq!(node.pool().transaction(tx_hash), Some(&pool_payment));
        assert!(!node.storage.has_tx(tx_hash));
    }
}

#[test]
fn a_reply_commits_restorations_before_validating_a_parent_and_batches_the_rest() {
    let accounts: Vec<_> = (1..=6).map(|seed| (seed, FUNDS)).collect();
    let mut node = Node::new(funded(&accounts), CountingStorage::default(), rules(), NOW).unwrap();
    let peer = pool_peer(&mut node, 1);
    let payments = payment_from_each(6);
    let [
        first_tx,
        second_tx,
        third_tx,
        fourth_tx,
        parent_tx,
        child_tx,
    ] = payments.as_slice()
    else {
        unreachable!("six payments")
    };
    let restored_txs = [first_tx, second_tx, third_tx, fourth_tx];
    let entries = restored_txs.map(|tx| store_proven_entry(&mut node.storage, tx));
    let parent = block_on(node.head().hash, &[parent_tx], 1);
    let child = block_on(parent.hash(), &[child_tx], 2);
    announce(&mut node, peer, &parent);
    announce(&mut node, peer, &child);
    let hashes = listed_tx_hashes(&entries);
    node.handle_message(peer, Message::TxAnnounce(hashes.clone()), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::GetTxs(hashes)]
    );

    // The child gets its last transaction first, but still needs its parent.
    let writes_before_reply = node.storage.num_writes;
    node.handle_message(
        peer,
        txs_reply(&[
            first_tx, child_tx, second_tx, parent_tx, third_tx, fourth_tx,
        ]),
        NOW,
    );
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(
        node.storage.restoration_writes,
        vec![(writes_before_reply + 1, 2), (node.storage.num_writes, 2)]
    );
    for (entry, tx) in entries.iter().zip(restored_txs) {
        assert_eq!(node.storage.listed_tx(entry).as_ref(), Some(tx));
    }
}

#[test]
fn a_reply_restores_earlier_signatures_before_disconnect_and_drops_the_invalid_request() {
    let config = funded(&[(1, FUNDS), (2, FUNDS)]);
    let mut node = Node::new(config, CountingStorage::default(), rules(), NOW).unwrap();
    let peer = pool_peer(&mut node, 1);
    let fallback = pool_peer(&mut node, 2);
    let payment = bid(1, 2, 2);
    let below_minimum = bid(2, 1, 0);
    let entry = store_proven_entry(&mut node.storage, &payment);
    let hashes = vec![entry.tx_hash, below_minimum.tx_hash(TEST_NETWORK)];
    node.handle_message(peer, Message::TxAnnounce(hashes.clone()), NOW);
    node.handle_message(fallback, Message::TxAnnounce(hashes), NOW);
    node.drain_actions();

    let writes_before_reply = node.storage.num_writes;
    node.handle_message(peer, txs_reply(&[&payment, &below_minimum]), NOW);
    let actions = node.drain_actions();
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::NeverIncludableTx)]
    );
    assert_eq!(node.storage.listed_tx(&entry), Some(payment));
    assert_eq!(node.storage.num_writes, writes_before_reply + 2);
    assert_eq!(node.storage.last_score_write, Some(writes_before_reply + 2));
    assert_eq!(messages_to(&actions, fallback), vec![]);
}

#[test]
fn a_reply_restores_only_the_verified_prefix_before_banning_the_peer() {
    let config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, FUNDS)]);
    let mut node = Node::new(config, CountingStorage::default(), rules(), NOW).unwrap();
    let peer = pool_peer(&mut node, 1);
    let fallback = pool_peer(&mut node, 2);
    let payments = payment_from_each(4);
    let entries: Vec<_> = payments
        .iter()
        .map(|tx| store_proven_entry(&mut node.storage, tx))
        .collect();
    let hashes = listed_tx_hashes(&entries);
    node.handle_message(peer, Message::TxAnnounce(hashes.clone()), NOW);
    node.handle_message(fallback, Message::TxAnnounce(hashes.clone()), NOW);
    node.drain_actions();
    let [first, second, third, last] = payments.as_slice() else {
        unreachable!("payment_from_each(4) yields one payment for each of four senders")
    };
    let invalid_copy = forged(3, third.body.clone());
    let writes_before_reply = node.storage.num_writes;
    node.handle_message(peer, txs_reply(&[first, second, &invalid_copy, last]), NOW);
    let actions = node.drain_actions();
    assert_eq!(bans(&actions), vec![peer]);
    assert_eq!(node.metrics().signatures_verified, 3);
    assert_eq!(node.storage.num_writes, writes_before_reply + 2);
    assert_eq!(node.storage.last_score_write, Some(writes_before_reply + 2));
    for (entry, tx) in entries[..2].iter().zip([first, second]) {
        assert_eq!(node.storage.listed_tx(entry).as_ref(), Some(tx));
    }
    for entry in &entries[2..] {
        assert_eq!(
            node.storage.required_proof(entry),
            Some(BlockHash::from([9; 32]))
        );
    }
    let requests = requested_hashes(messages_to(&actions, fallback));
    let retried: HashSet<_> = requests.into_iter().flatten().collect();
    assert_eq!(retried, hashes[2..].iter().copied().collect());
}

#[test]
fn anyone_can_send_a_transaction() {
    let mut node = new_node();
    let wallet = plain_peer(&mut node, 1);
    let relay = pool_peer(&mut node, 2);
    let tx = transaction(1, 0, 2, 2, 100);
    let actions = deliver(&mut node, wallet, &tx);
    assert!(node.pool().contains(tx.tx_hash(TEST_NETWORK)));
    assert_eq!(
        messages_to(&actions, relay),
        vec![Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn an_unrequested_transaction_is_ignored() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    node.handle_message(peer, txs_reply(&[&tx]), NOW);
    assert!(node.drain_actions().is_empty());
    assert!(!node.pool().contains(tx.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().signatures_verified, 0);
}

#[test]
fn test_signature_verdicts_apply_only_to_identical_signed_copies() {
    // Each cache holds exactly one copy. The valid and invalid copies must coexist.
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.invalid_cache_size = 1;
    let mut node = node_with(config);
    let tx = transaction(1, 0, 2, 2, 100);
    let invalid_copy = forged(1, tx.body.clone());
    for _ in 0..2 {
        assert!(node.authorization_verifies(&tx));
        assert!(!node.authorization_verifies(&invalid_copy));
        assert_eq!(node.metrics().signatures_verified, 2);
    }
}

#[test]
fn an_invalid_authorization_bans_the_peer_and_the_next_announcer_is_asked() {
    let mut node = new_node();
    let (liar, honest) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let forged = forged(1, tx.body.clone());
    node.handle_message(
        liar,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.handle_message(
        honest,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.drain_actions();
    node.handle_message(liar, txs_reply(&[&forged]), NOW);
    let actions = node.drain_actions();
    assert_eq!(bans(&actions), vec![liar]);
    assert!(node.is_banned(ip(1), NOW));
    // 16 points fall below 3 at the third halving.
    assert!(!node.is_banned(ip(1), NOW + 3 * HALVING_INTERVAL_SECS));
    assert_eq!(node.metrics().invalid_signatures, 1);
    // The fallback announcer is asked, and its valid authorization of the same body is accepted.
    assert_eq!(
        messages_to(&actions, honest),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );
    node.handle_message(honest, txs_reply(&[&tx]), NOW);
    assert!(node.pool().contains(tx.tx_hash(TEST_NETWORK)));

    // A banned address is refused at connection.
    node.peer_connected(
        PeerId(9),
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(9), DisconnectReason::Banned)]
    );
}

#[test]
fn an_invalid_authorization_is_counted_whoever_offers_the_transaction() {
    let mut node = new_node();
    // The node's own user submits a transaction with a forged authorization.
    let tx = transaction(1, 0, 2, 2, 100);
    let forged_tx = forged(1, tx.body.clone());
    assert_eq!(
        node.submit_transaction(forged_tx, NOW),
        SubmitOutcome::InvalidSignature
    );
    assert_eq!(node.metrics().invalid_signatures, 1);
    assert_eq!(node.metrics().signatures_verified, 1);
    // A peer sends another one: counted the same way.
    let liar = pool_peer(&mut node, 1);
    let other_tx = transaction(2, 0, 2, 3, 100);
    node.handle_message(
        liar,
        Message::TxAnnounce(vec![other_tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let other_forged_tx = forged(2, other_tx.body.clone());
    node.handle_message(liar, txs_reply(&[&other_forged_tx]), NOW);
    assert_eq!(node.metrics().invalid_signatures, 2);
    assert_eq!(node.metrics().signatures_verified, 2);
}

#[test]
fn a_restarted_node_still_refuses_an_address_by_its_stored_score() {
    let mut node = new_node();
    let liar = pool_peer(&mut node, 1);
    send_forged_tx(&mut node, liar, 1);
    assert_eq!(bans(&node.drain_actions()), vec![liar]);

    // Time spent down halves nothing.
    let started_at = NOW + 10_000;
    let restarted = Node::new(
        node.config().clone(),
        node.into_storage(),
        rules(),
        started_at,
    )
    .unwrap();

    assert_eq!(restarted.score(ip(1), started_at), INVALID_DATA_POINTS);
    let ban_end = started_at + 3 * HALVING_INTERVAL_SECS;
    assert!(restarted.is_banned(ip(1), ban_end - 1));
    assert!(!restarted.is_banned(ip(1), ban_end));
}

#[test]
fn a_tick_halves_the_stored_scores_and_deletes_those_at_zero() {
    let mut node = new_node();
    let liar = pool_peer(&mut node, 1);
    send_forged_tx(&mut node, liar, 1);

    node.tick(NOW + HALVING_INTERVAL_SECS);
    assert_eq!(node.storage().peer_scores(), vec![(ip(1), 8)]);

    node.tick(NOW + 5 * HALVING_INTERVAL_SECS);
    assert_eq!(node.storage().peer_scores(), vec![]);
    assert_eq!(node.num_scores(), 0);
}

#[test]
fn a_third_late_transaction_reply_within_a_minute_refuses_the_address() {
    let mut node = new_node();
    let slow = pool_peer(&mut node, 1);
    let mut now = NOW;
    for sender in 1..=3 {
        let tx = transaction(sender, 0, 2, 3, 100);
        node.handle_message(
            slow,
            Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
            now,
        );
        assert_eq!(bans(&node.drain_actions()), vec![]);
        now += node.config().request_timeout_secs;
        node.tick(now);
        assert_eq!(node.score(ip(1), now), sender);
    }
    assert_eq!(bans(&node.drain_actions()), vec![slow]);
}

#[test]
fn a_block_announcer_late_with_a_transaction_of_a_forgotten_block_is_no_fault() {
    let mut node = new_node();
    let peers: Vec<PeerId> = (1..=3).map(|n| pool_peer(&mut node, n)).collect();
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    for peer in &peers {
        announce(&mut node, *peer, &block);
    }
    node.drain_actions();

    // The second announcer is asked for the listed copy, and the block is forgotten.
    let forgotten_at =
        NOW + node.config().pending_forget_intervals * node.config().block_interval_secs + 1;
    node.tick(forgotten_at);
    node.drain_actions();

    // The third is then asked for any copy, which it never said it holds.
    let asked_at = forgotten_at + node.config().request_timeout_secs;
    node.tick(asked_at);
    assert_eq!(
        messages_to(&node.drain_actions(), peers[2]),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );

    let timed_out_at = asked_at + node.config().request_timeout_secs;
    node.tick(timed_out_at);
    assert_eq!(node.score(ip(3), timed_out_at), 0);
}

#[test]
fn the_third_reply_nothing_asked_for_disconnects_and_refuses() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    for points in 1..=2 {
        node.handle_message(peer, txs_reply(&[]), NOW);
        assert_eq!(node.score(ip(1), NOW), points);
        assert_eq!(disconnects(&node.drain_actions()), vec![]);
    }
    node.handle_message(peer, txs_reply(&[]), NOW);
    let actions = node.drain_actions();
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::RepeatedMinorFaults)]
    );
    assert_eq!(bans(&actions), vec![peer]);
}

#[test]
fn a_reply_that_comes_after_its_request_timed_out_is_no_second_fault() {
    let mut node = new_node();
    let slow = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 3, 100);
    node.handle_message(
        slow,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let later = NOW + node.config().request_timeout_secs;
    node.tick(later);
    node.handle_message(slow, txs_reply(&[&tx]), later);
    assert_eq!(node.score(ip(1), later), 1);
}

#[test]
fn a_fault_disconnects_its_connection_and_leaves_others_at_the_address() {
    let mut node = new_node();
    let liar = pool_peer(&mut node, 1);
    let honest = PeerId(2);
    node.peer_connected(
        honest,
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(honest, handshake(&node, true, Work::from(2)), NOW);
    node.drain_actions();

    send_forged_tx(&mut node, liar, 1);
    let actions = node.drain_actions();
    assert_eq!(
        disconnects(&actions),
        vec![(liar, DisconnectReason::InvalidAuthorization)]
    );
    assert_eq!(bans(&actions), vec![liar]);

    // The address is refused, and a point of the other connection's own does not drop it.
    node.handle_message(honest, txs_reply(&[]), NOW);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert_eq!(node.peer_counts().num_inbound, 1);
    // Once gone, it cannot come back until the refusal ends.
    node.peer_disconnected(honest, NOW);
    node.peer_connected(
        PeerId(3),
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(3), DisconnectReason::Banned)]
    );
}

/// `peer` announces a transaction of `sender` and replies with a forged authorization.
fn send_forged_tx(node: &mut Node<MemoryStorage, FixedTargetRules>, peer: PeerId, sender: u8) {
    let tx = transaction(sender, 0, 2, 3, 100);
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let forged = forged(sender, tx.body.clone());
    node.handle_message(peer, txs_reply(&[&forged]), NOW);
}

#[test]
fn the_rest_of_a_reply_from_a_banned_peer_is_ignored() {
    let mut node = new_node();
    let (liar, honest) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (first, second) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 3, 100));
    let forged = forged(1, first.body.clone());
    node.handle_message(
        liar,
        Message::TxAnnounce(vec![
            first.tx_hash(TEST_NETWORK),
            second.tx_hash(TEST_NETWORK),
        ]),
        NOW,
    );
    node.handle_message(
        honest,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.drain_actions();
    // The forged authorization bans the peer; the valid transaction after it in the same reply is
    // not taken from it, and is asked for from the other announcer.
    node.handle_message(liar, txs_reply(&[&forged, &second]), NOW);
    let actions = node.drain_actions();
    assert_eq!(bans(&actions), vec![liar]);
    assert!(node.pool().is_empty());
    assert_eq!(node.metrics().signatures_verified, 1);
    assert_eq!(
        messages_to(&actions, honest),
        vec![Message::GetTxs(vec![second.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn the_same_failed_authorization_is_not_verified_twice() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let forged = forged(1, tx.body.clone());
    node.handle_message(
        first,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.handle_message(
        second,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.handle_message(first, txs_reply(&[&forged]), NOW);
    node.handle_message(second, txs_reply(&[&forged]), NOW);
    assert_eq!(bans(&node.drain_actions()), vec![first, second]);
    assert_eq!(node.metrics().signatures_verified, 1);
    assert_eq!(node.metrics().invalid_signatures, 2);
}

#[test]
fn a_transaction_outside_the_networks_limits_disconnects_its_sender() {
    // A body that breaks a rule it is held to on its own: a transfer of no amount.
    let no_amount = signed_by(1, body(1, 0, 2, 2, 0));
    for (tx, reason) in [
        (bid(2, 1, 0), TxFailure::PriceBelowMinimum),
        (no_amount, TxFailure::Body(TxBodyError::ZeroTransferAmount)),
    ] {
        let mut config = funded(&[(1, FUNDS)]);
        config
            .genesis_accounts
            .push((tx.body.sender, Amount(FUNDS)));
        let mut node = node_with(config);
        let peer = pool_peer(&mut node, 1);
        let actions = deliver(&mut node, peer, &tx);
        assert_eq!(
            disconnects(&actions),
            vec![(peer, DisconnectReason::NeverIncludableTx)]
        );
        assert!(node.pool().is_empty());
        assert_eq!(node.metrics().signatures_verified, 0);
        assert_eq!(
            node.submit_transaction(tx, NOW),
            SubmitOutcome::NeverIncludable(reason)
        );
        assert_eq!(node.metrics().txs_refused, RefusalCounts::default());
    }
}

#[test]
fn an_out_of_bounds_bid_cannot_compete_or_trigger_signature_verification() {
    let mut config = funded(&[(1, FUNDS)]);
    config.fee_params = FeeParams::new(GasPrice(7), GasPrice(10)).unwrap();
    let mut node = node_with(config);
    let incumbent = bid(1, 2, 7);
    let hash = incumbent.tx_hash(TEST_NETWORK);
    assert_eq!(node.submit_transaction(incumbent, NOW), SubmitOutcome::Pool);
    for (price, reason) in [
        (6, TxFailure::PriceBelowMinimum),
        (11, TxFailure::PriceAboveMaximum),
    ] {
        assert_eq!(
            node.submit_transaction(bid(1, 2, price), NOW),
            SubmitOutcome::NeverIncludable(reason)
        );
    }
    assert_eq!(node.metrics().signatures_verified, 1);
    assert!(node.pool().get(hash).unwrap().checked_bid.is_none());
}

#[test]
fn transactions_signed_under_two_schemes_share_a_block() {
    // An SLH-DSA-SHA2-128s account at the hash of its key, so with its key's initial policy.
    let sha2_key = SigningKey::slh_dsa_sha2_128s(&[6; 48]);
    let mut config = with_producer(funded(&[(1, FUNDS), (3, FUNDS)]));
    config
        .genesis_accounts
        .push((sha2_key.address(), Amount(FUNDS)));
    let sha2_body = TxBody {
        sender: sha2_key.address(),
        ..body(1, 0, 2, 3, 100)
    };
    let sha2_owner = sha2_key.authorize_tx(&sha2_body.tx_hash(TEST_NETWORK));
    let sha2_tx = Transaction {
        body: sha2_body,
        authorization: RoleLists::from_single_signers(Some(sha2_owner), None),
    };
    // The test accounts' scheme, SLH-BLAKE2s-128s.
    let blake2s_tx = transaction(1, 0, 2, 3, 100);
    let mut node = node_with(config);
    for tx in [&blake2s_tx, &sha2_tx] {
        assert!(matches!(
            node.submit_transaction(tx.clone(), NOW),
            SubmitOutcome::Pool
        ));
    }

    // Both sign the same rate. SHA2-128s costs 10,000 more gas than BLAKE2s-128s.
    let template = node.request_template(NOW + 1).unwrap().clone();
    let mut tx_hashes = listed_tx_hashes(&template.tx_list);
    tx_hashes.sort();
    let mut expected = vec![
        blake2s_tx.tx_hash(TEST_NETWORK),
        sha2_tx.tx_hash(TEST_NETWORK),
    ];
    expected.sort();
    assert_eq!(tx_hashes, expected);
    assert_eq!(
        template.header(address(PRODUCER)).gas_used,
        GasAmount(2 * one_transfer_gas().0 + 10_000)
    );
    let candidate = mine_candidate(&mut node, address(PRODUCER), NOW + 1);
    assert_eq!(candidate.header, template.header(address(PRODUCER)));
    assert_eq!(balance(&node, 3), FUNDS + 200);
}

#[test]
fn transactions_not_valid_on_the_state_are_refused_without_penalty() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    // Balance not covered: 10,000 does not pay 10,000 plus the fee. Not kept at all.
    let unfunded = transaction(1, 0, 2, 2, FUNDS);
    // An account that does not exist.
    let nobody = transaction(50, 0, 2, 2, 1);
    // A nonce ahead of the account's.
    let hole = transaction(2, 2, 2, 3, 1);
    // Refused by the state before its authorization is looked at: a forged signature on a
    // transaction that cannot execute costs no verification and brings no ban.
    let forged_hole = forged(3, body(3, 5, 2, 2, 1));
    for tx in [&unfunded, &nobody, &hole, &forged_hole] {
        let actions = deliver(&mut node, peer, tx);
        assert!(actions.is_empty(), "no penalty, nothing forwarded");
        assert!(!node.pool().contains(tx.tx_hash(TEST_NETWORK)));
        assert!(!node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
    }
    // Two nonces ahead of the account's, and two senders that cannot pay.
    assert_eq!(
        node.metrics().txs_refused,
        RefusalCounts([0, 2, 2, 0, 0, 0, 0])
    );
    assert_eq!(node.metrics().signatures_verified, 0);
    assert_eq!(node.num_peers(), 1);
}

#[test]
fn the_next_announcer_is_asked_after_a_foreign_key_but_not_after_a_row_the_policy_lacks() {
    let foreign_key = signed_by(77, body(3, 0, 2, 2, 1));
    let mut missing_row_body = body(3, 0, 2, 2, 1);
    let TxAction::Transfer { triplet_index, .. } = &mut missing_row_body.action else {
        unreachable!()
    };
    *triplet_index = TripletIndex::new(1).unwrap();
    let missing_row = signed_by(3, missing_row_body);
    let next_request = Message::GetTxs(vec![foreign_key.tx_hash(TEST_NETWORK)]);
    for (tx, error, next_requests) in [
        (
            foreign_key,
            SignerError::UnauthorizedKey(SignaturePosition::Sender(0)),
            vec![next_request],
        ),
        (
            missing_row,
            SignerError::MissingTriplet {
                index: 1,
                num_rows: 1,
            },
            vec![],
        ),
    ] {
        let mut node = new_node();
        let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
        let tx_hash = tx.tx_hash(TEST_NETWORK);
        assert_eq!(tx.authorization.verify_signatures(&tx_hash), Ok(()));
        for announcer in [peer, other] {
            node.handle_message(announcer, Message::TxAnnounce(vec![tx_hash]), NOW);
        }
        node.drain_actions();
        node.handle_message(peer, txs_reply(&[&tx]), NOW);
        let actions = node.drain_actions();
        assert!(bans(&actions).is_empty());
        assert!(!node.pool().contains(tx_hash));
        assert!(!node.storage().has_tx(tx_hash));
        assert_eq!(node.metrics().invalid_signatures, 0);
        assert_eq!(messages_to(&actions, other), next_requests);
        assert_eq!(
            node.submit_transaction(tx, NOW),
            SubmitOutcome::Refused(Refusal::RuleNotMet(TxFailure::Preparation(
                PreparationError::Signers(error)
            )))
        );
    }
}

#[test]
fn an_account_has_a_single_live_transaction() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (first, second) = (transaction(1, 0, 2, 2, 100), transaction(1, 1, 2, 2, 100));
    deliver(&mut node, peer, &first);
    // The following nonce is not valid on the state yet: refused, not kept, no penalty.
    let actions = deliver(&mut node, peer, &second);
    assert!(actions.is_empty());
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.num_peers(), 2);

    // Once a block includes the first one, the wallet sends the second, which is now the
    // account's live transaction.
    let block = block_on(node.head().hash, &[&first], 1);
    announce(&mut node, peer, &block);
    assert!(node.pool().is_empty());
    let actions = deliver(&mut node, peer, &second);
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn a_same_nonce_transaction_that_misses_the_margin_is_refused_before_its_authorization() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let pooled = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &pooled);
    let signatures_verified = node.metrics().signatures_verified;
    let txs_refused = node.metrics().txs_refused.total();

    // The same price to another recipient: it would not replace the pool's, so
    // it goes no further. Nothing of it is kept, nothing is verified and nobody is told.
    let rival = transaction(1, 0, 10, 3, 100);
    let actions = deliver(&mut node, peer, &rival);
    assert_eq!(node.metrics().signatures_verified, signatures_verified);
    assert_eq!(node.metrics().txs_refused.total(), txs_refused + 1);
    assert!(!node.storage().has_tx(rival.tx_hash(TEST_NETWORK)));
    assert_eq!(messages_to(&actions, other), vec![]);
    // It is not held, so the node answers a request for it with "not found".
    node.handle_message(
        other,
        Message::GetTxs(vec![rival.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), other),
        vec![not_found(&rival)]
    );
    // The same for one whose signature does not verify: it is refused before anyone looks at
    // the signature, so its sender is not banned.
    let unverifiable = forged(1, body(1, 0, 10, 3, 1_001));
    let actions = deliver(&mut node, peer, &unverifiable);
    assert_eq!(node.metrics().signatures_verified, signatures_verified);
    assert_eq!(node.metrics().invalid_signatures, 0);
    assert_eq!(node.metrics().txs_refused.total(), txs_refused + 2);
    assert_eq!(bans(&actions), vec![]);
    assert_eq!(disconnects(&actions), vec![]);
    // A local submission is refused the same way.
    assert_eq!(
        node.submit_transaction(transaction(1, 0, 10, 3, 1_002), NOW),
        SubmitOutcome::Refused(Refusal::ReplacementUnderpriced {
            pool_tx_hash: pooled.tx_hash(TEST_NETWORK)
        })
    );
    assert_eq!(node.metrics().signatures_verified, signatures_verified);
    assert_eq!(node.metrics().txs_refused.total(), txs_refused + 3);

    // One that meets the margin is verified and takes the pool slot.
    let dear = transaction(1, 0, 12, 2, 100);
    deliver(&mut node, peer, &dear);
    assert_eq!(node.metrics().signatures_verified, signatures_verified + 1);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(dear.tx_hash(TEST_NETWORK))
    );
}

#[test]
fn a_block_that_lists_a_refused_transaction_is_fetched_and_applied() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let pooled = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &pooled);
    let rival = transaction(1, 0, 10, 3, 100);
    deliver(&mut node, peer, &rival);
    assert!(!node.storage().has_tx(rival.tx_hash(TEST_NETWORK)));

    // Another producer put the rival in a block. The node does not hold it, so it asks the
    // announcer; with the transaction the block is applied, and the pool's transaction with
    // that nonce is expired.
    let block = block_on(node.head().hash, &[&rival], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(messages_to(&actions, peer), vec![listed_request(&[&rival])]);
    node.handle_message(peer, txs_reply(&[&rival]), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert!(node.storage().has_tx(rival.tx_hash(TEST_NETWORK)));
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(pooled.tx_hash(TEST_NETWORK)));
}

#[test]
fn test_admission_replacement_and_eviction_never_write_to_storage() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    // Room for one.
    config.max_pool_bytes = size_bytes(&transaction(1, 0, 2, 2, 100));
    let mut node = Node::new(config, CountingStorage::default(), rules(), NOW).unwrap();
    for tx in [
        transaction(1, 0, 2, 2, 100),
        transaction(1, 0, 5, 2, 100),
        transaction(2, 0, 9, 1, 100),
    ] {
        let hash = tx.tx_hash(TEST_NETWORK);
        let before = node.storage().num_writes;
        assert_eq!(node.submit_transaction(tx, NOW), SubmitOutcome::Pool);
        assert_eq!(node.storage().num_writes, before);
        assert!(node.pool().contains(hash));
    }
}

#[test]
fn test_rejected_replacements_do_not_read_the_incumbent_from_storage() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let peer = pool_peer(&mut node, 1);
    let pooled = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &pooled);
    let expected_hash = pooled.tx_hash(TEST_NETWORK);
    let rival = transaction(1, 0, 10, 2, 101);
    let check = |node: &mut Node<CountingStorage, FixedTargetRules>| {
        let before = node.storage().num_tx_reads.get();
        // Check both transactions on the first offer at each head, only the rival thereafter.
        for expected_policy_reads in [2, 1] {
            node.storage().num_policy_reads.set(0);
            assert!(matches!(
                node.check_offered_tx(&rival),
                Err(NotAdmitted::Refused(Refusal::ReplacementUnderpriced { pool_tx_hash }))
                    if pool_tx_hash == expected_hash
            ));
            assert_eq!(node.storage().num_policy_reads.get(), expected_policy_reads);
        }
        assert_eq!(node.storage().num_tx_reads.get(), before);
    };
    check(&mut node);
    let block = block_on(node.head().hash, &[], 1);
    announce(&mut node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    check(&mut node);
}

#[test]
fn test_replacement_margin_is_exact_up_to_the_largest_values() {
    let is_bumped = |new: GasPrice, old, percent| {
        minimum_bump(old, percent).is_some_and(|minimum| new >= minimum)
    };

    // Strictly higher, and by at least the margin.
    assert!(!is_bumped(GasPrice(100), GasPrice(100), 10));
    assert!(!is_bumped(GasPrice(99), GasPrice(100), 10));
    assert!(!is_bumped(GasPrice(109), GasPrice(100), 10));
    assert!(is_bumped(GasPrice(110), GasPrice(100), 10));
    // The required increase is rounded up: 10% of 101 is 10.1.
    assert!(!is_bumped(GasPrice(111), GasPrice(101), 10));
    assert!(is_bumped(GasPrice(112), GasPrice(101), 10));
    // From zero, and at a margin of zero, any increase.
    assert!(is_bumped(GasPrice(1), GasPrice(0), 10));
    assert!(!is_bumped(GasPrice(0), GasPrice(0), 10));
    assert!(is_bumped(GasPrice(101), GasPrice(100), 0));
    assert!(!is_bumped(GasPrice(100), GasPrice(100), 0));

    // Where `old × 100` no longer fits a `u128`, the margin still holds.
    let old = u128::MAX / 100 + 1;
    let required_increase = old.div_ceil(10);
    assert!(!is_bumped(GasPrice(old + 1), GasPrice(old), 10));
    assert!(!is_bumped(
        GasPrice(old + required_increase - 1),
        GasPrice(old),
        10
    ));
    assert!(is_bumped(
        GasPrice(old + required_increase),
        GasPrice(old),
        10
    ));
    let old = u128::MAX / 2;
    assert!(!is_bumped(GasPrice(old + 1), GasPrice(old), 10));
    assert!(!is_bumped(GasPrice(old + old / 10), GasPrice(old), 10));
    assert!(is_bumped(GasPrice(old + old / 10 + 1), GasPrice(old), 10));
    // An increase no `u128` reaches.
    assert!(!is_bumped(
        GasPrice(u128::MAX),
        GasPrice(u128::MAX / 2),
        200
    ));
    assert!(!is_bumped(GasPrice(u128::MAX), GasPrice(u128::MAX - 1), 10));
    assert!(!is_bumped(
        GasPrice(u128::MAX),
        GasPrice(1 << 100),
        u64::MAX
    ));
    assert!(is_bumped(GasPrice(u128::MAX), GasPrice(u128::MAX / 2), 100));
}

#[test]
fn test_state_rows_touch_their_address_and_queue_rows_touch_none() {
    let account = address(1);
    assert_eq!(
        touched_address(&StateRow::Account(account, AccountRecord::default())),
        Some(account)
    );
    assert_eq!(
        touched_address(&StateRow::AccountPolicyState(account, None)),
        Some(account)
    );
    assert_eq!(
        touched_address(&StateRow::Watcher(account, WatcherState::default())),
        Some(account)
    );
    let key = DelayedTransferKey {
        release_time: 5,
        sequence_number: 0,
    };
    assert_eq!(touched_address(&StateRow::DelayedTransfer(key, None)), None);
    assert_eq!(touched_address(&StateRow::DelayedSequence(1)), None);
}

#[test]
fn the_next_block_is_stamped_now_or_a_second_after_a_head_that_is_not_before_now() {
    let node = new_node();
    let head_timestamp = node.config().genesis.timestamp;
    assert_eq!(node.chain().next_block_timestamp(NOW), NOW);
    assert_eq!(
        node.chain().next_block_timestamp(head_timestamp + 1),
        head_timestamp + 1
    );
    assert_eq!(
        node.chain().next_block_timestamp(head_timestamp),
        head_timestamp + 1
    );
    assert_eq!(
        node.chain().next_block_timestamp(head_timestamp - 60),
        head_timestamp + 1
    );
}

#[test]
fn a_sufficient_bid_replaces_and_discards_the_old_transaction() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let cheap = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &cheap);
    // Not enough of a bump (10% is required): refused, with nothing of it kept.
    let barely = transaction(1, 0, 10, 3, 100);
    // A lower price.
    let lower = transaction(1, 0, 5, 2, 100);
    for refused in [&barely, &lower] {
        deliver(&mut node, peer, refused);
        assert_eq!(
            node.pool().of_sender(address(1)),
            Some(cheap.tx_hash(TEST_NETWORK))
        );
        assert!(!node.storage().has_tx(refused.tx_hash(TEST_NETWORK)));
    }
    assert_eq!(node.metrics().txs_refused.total(), 2);
    // The higher bid displaces the incumbent.
    let dear = transaction(1, 0, 12, 2, 100);
    let actions = deliver(&mut node, peer, &dear);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(dear.tx_hash(TEST_NETWORK))
    );
    assert!(!node.storage().has_tx(cheap.tx_hash(TEST_NETWORK)));
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::TxAnnounce(vec![dear.tx_hash(TEST_NETWORK)])]
    );
    assert_eq!(node.pool().len(), 1);
}

#[test]
fn a_transaction_held_only_for_a_pending_block_does_not_compete_on_head_change() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let pooled = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &pooled);
    // The pending block still needs the refused copy at the same price.
    let rival = transaction(1, 0, 10, 2, 101);
    let never_arrives = transaction(3, 0, 2, 2, 1);
    let pending = block_on(node.head().hash, &[&rival, &never_arrives], 9);
    announce(&mut node, peer, &pending);
    node.handle_message(
        peer,
        Message::Txs(TxsReply {
            txs: vec![rival.clone()],
            not_found: vec![never_arrives.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    node.drain_actions();
    assert!(node.pending().contains(pending.hash()));
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(pooled.tx_hash(TEST_NETWORK))
    );
    assert!(node.pending().holds(rival.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_refused.total(), 1);

    // Paying the sender triggers a recheck. Offering the rival again would count a second refusal.
    let payment = transaction(2, 0, 2, 1, 5);
    deliver(&mut node, peer, &payment);
    let block = block_on(node.head().hash, &[&payment], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(balance(&node, 1), FUNDS + 5);
    assert_eq!(node.metrics().txs_refused.total(), 1);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(pooled.tx_hash(TEST_NETWORK))
    );
    assert!(node.pending().holds(rival.tx_hash(TEST_NETWORK)));
    // The rival did not enter the pool, so it is not announced: the block is all that is sent.
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::BlockAnnounce(block)]
    );
}

#[test]
fn a_full_pool_admits_only_a_price_above_its_lowest() {
    let (low, mid) = (transaction(1, 0, 5, 9, 1), transaction(2, 0, 7, 9, 1));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, FUNDS)]);
    config.max_pool_bytes = size_bytes(&low) + size_bytes(&mid);
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    deliver(&mut node, peer, &low);
    deliver(&mut node, peer, &mid);
    // Not above the lowest: refused, and nothing is evicted.
    let equal = transaction(3, 0, 5, 9, 1);
    deliver(&mut node, peer, &equal);
    assert!(!node.pool().contains(equal.tx_hash(TEST_NETWORK)));
    assert!(node.pool().contains(low.tx_hash(TEST_NETWORK)));
    // Above the lowest: the lowest is evicted.
    let high = transaction(3, 0, 6, 9, 1);
    deliver(&mut node, peer, &high);
    assert!(node.pool().contains(high.tx_hash(TEST_NETWORK)));
    assert!(!node.pool().contains(low.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(low.tx_hash(TEST_NETWORK)));
    // Submitted again, it would be announced to the peer that sent it.
    assert!(
        !node.peers[&peer]
            .known_inventory
            .contains(&low.tx_hash(TEST_NETWORK).0)
    );
    // The bid is below the last evicted price.
    let cheap = transaction(4, 0, 4, 9, 1);
    deliver(&mut node, peer, &cheap);
    assert!(!node.pool().contains(cheap.tx_hash(TEST_NETWORK)));
    assert_eq!(node.pool().len(), 2);
}

#[test]
fn requests_fall_back_on_not_found_timeout_and_disconnect() {
    let mut node = new_node();
    let (first, second, third) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        pool_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    for peer in [first, second, third] {
        node.handle_message(
            peer,
            Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
            NOW,
        );
    }
    node.drain_actions();
    // NotFound: the next announcer is asked.
    node.handle_message(
        first,
        Message::Txs(TxsReply {
            txs: vec![],
            not_found: vec![tx.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );
    // Timeout: the next one.
    node.tick(NOW + node.config().request_timeout_secs);
    assert_eq!(
        messages_to(&node.drain_actions(), third),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );
    // The last source disconnects: the request is dropped, and a new announcement starts over.
    node.peer_disconnected(third, NOW);
    node.drain_actions();
    node.handle_message(
        first,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), first),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );
}

/// A node where accounts 1 to `count` hold [`FUNDS`] each, whose blocks have room for a
/// transaction from each of them.
fn node_with_senders(count: u8) -> TestNode {
    let accounts: Vec<(u8, u128)> = (1..=count).map(|seed| (seed, FUNDS)).collect();
    let mut config = funded(&accounts);
    config.block_gas_limit = GasAmount(u64::from(count) * one_transfer_gas_creating().0);
    config.max_txs_per_block = usize::from(count);
    node_with(config)
}

/// A payment from each of accounts 1 to `count` to the next account, the last paying account 1.
fn payment_from_each(count: u8) -> Vec<Transaction> {
    (1..=count)
        .map(|from| transaction(from, 0, 2, from % count + 1, 100))
        .collect()
}

/// The hash lists of the `GetTxs` among `messages`, in order; panics on any other message.
fn requested_hashes(messages: Vec<Message>) -> Vec<Vec<TxHash>> {
    messages
        .into_iter()
        .map(|message| match message {
            Message::GetTxs(tx_hashes) => tx_hashes,
            other => panic!("expected GetTxs, got {other:?}"),
        })
        .collect()
}

/// The hashes of the entries each `GetListedTxs` among `messages` asks for, in order; panics on
/// any other message.
fn requested_listed_hashes(messages: Vec<Message>) -> Vec<Vec<TxHash>> {
    messages
        .into_iter()
        .map(|message| match message {
            Message::GetListedTxs(entries) => entries.iter().map(|entry| entry.tx_hash).collect(),
            other => panic!("expected GetListedTxs, got {other:?}"),
        })
        .collect()
}

/// The request for the copies of `txs` that a pending block lists: each transaction's entry,
/// its hash with the public keys that signed it.
fn listed_request(txs: &[&Transaction]) -> Message {
    Message::GetListedTxs(
        txs.iter()
            .map(|tx| TxListEntry::of_transaction(tx, TEST_NETWORK))
            .collect(),
    )
}

/// The transactions of `txs` with the hashes `tx_hashes`, in the order of `tx_hashes`.
fn with_hashes<'a>(txs: &'a [Transaction], tx_hashes: &[TxHash]) -> Vec<&'a Transaction> {
    tx_hashes
        .iter()
        .map(|tx_hash| {
            txs.iter()
                .find(|tx| tx.tx_hash(TEST_NETWORK) == *tx_hash)
                .expect("a hash of one of the transactions")
        })
        .collect()
}

/// A synthetic transaction hash, distinct for each `index`.
fn synthetic_tx_hash(index: u16) -> TxHash {
    let mut bytes = [0; 32];
    bytes[..2].copy_from_slice(&index.to_be_bytes());
    TxHash(Digest(bytes))
}

#[test]
fn a_reply_that_pools_many_transactions_announces_them_to_a_peer_in_one_message() {
    // A block's transactions that arrive before the rest of the block enter the pool, and are
    // announced. When a node catches up, every reply of its sync is such a batch: announced
    // one message per transaction, they filled the other peers' send queues on the devnet and
    // the node was dropped by all of them.
    // 35 transactions, each signed and verified: the fewest that fill one request of 32 and
    // leave a second whose reply holds two that pool together and one that completes the block.
    let mut node = node_with_senders(35);
    let (source, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let txs = payment_from_each(35);
    let block = block_on(node.head().hash, &txs.iter().collect::<Vec<_>>(), 1);
    let requests =
        requested_listed_hashes(messages_to(&announce(&mut node, source, &block), source));
    assert_eq!(
        requests.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![32, 3],
        "asked of the announcer in requests of up to 32"
    );

    // The first reply's 32 transactions enter the pool while the block waits for the rest,
    // and go to the other pool peer in one announcement, in the order they arrived.
    node.handle_message(source, txs_reply(&with_hashes(&txs, &requests[0])), NOW);
    let actions = node.drain_actions();
    assert_eq!(node.pool().len(), 32);
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::TxAnnounce(requests[0].clone())]
    );

    // The second reply's first 2 enter the pool the same way and go in one announcement; its
    // last completes the block, which joins the chain with every transaction it lists.
    node.handle_message(source, txs_reply(&with_hashes(&txs, &requests[1])), NOW);
    let actions = node.drain_actions();
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::TxAnnounce(requests[1][..2].to_vec())]
    );
    assert_eq!(node.head().hash, block.hash());
    assert!(node.pool().is_empty());
}

#[test]
fn requests_handed_to_a_fallback_together_go_in_full_messages() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    // Hashes alone: no transaction is delivered here, so none is built or signed.
    let tx_hashes: Vec<TxHash> = (0..40).map(synthetic_tx_hash).collect();
    node.handle_message(first, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(
        requested_hashes(messages_to(&node.drain_actions(), first)),
        vec![tx_hashes[..32].to_vec(), tx_hashes[32..].to_vec()]
    );
    node.handle_message(second, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert!(
        node.drain_actions().is_empty(),
        "the second announcer is a fallback"
    );

    // The first announcer goes away: its 40 requests move to the fallback one by one, and go
    // out in a request of 32 and one of 8.
    node.peer_disconnected(first, NOW);
    let requests = requested_hashes(messages_to(&node.drain_actions(), second));
    assert_eq!(
        requests.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![32, 8]
    );
    let requested: HashSet<TxHash> = requests.into_iter().flatten().collect();
    assert_eq!(requested, tx_hashes.into_iter().collect::<HashSet<_>>());
}

#[test]
fn test_requests_for_listed_copies_join_up_to_the_request_limit_and_never_other_kinds() {
    let entry = |index: u16| entry_of_hash(synthetic_tx_hash(index));
    let limit = u16::try_from(MAX_TX_HASHES_PER_REQUEST).expect("the limit fits a u16");
    let mut queued = Message::GetListedTxs(vec![entry(0)]);
    assert!(append_tx_hashes(
        &mut queued,
        &Message::GetListedTxs(vec![entry(1)])
    ));
    assert_eq!(queued, Message::GetListedTxs(vec![entry(0), entry(1)]));
    // A request for any copy does not join one for listed copies, nor the other way round.
    let any_copy = Message::GetTxs(vec![synthetic_tx_hash(2)]);
    assert!(!append_tx_hashes(&mut queued, &any_copy));
    assert!(!append_tx_hashes(&mut any_copy.clone(), &queued));
    // Up to the limit they join; the first entry past it does not, and changes nothing.
    let rest: Vec<TxListEntry> = (2..limit).map(entry).collect();
    assert!(append_tx_hashes(&mut queued, &Message::GetListedTxs(rest)));
    let full = Message::GetListedTxs((0..limit).map(entry).collect());
    assert_eq!(queued, full);
    assert!(!append_tx_hashes(
        &mut queued,
        &Message::GetListedTxs(vec![entry(limit)])
    ));
    assert_eq!(queued, full);
}

/// Connects a pool peer that opened the connection itself.
fn inbound_pool_peer(node: &mut TestNode, id: u64) -> PeerId {
    let peer = PeerId(id);
    node.peer_connected(
        peer,
        peer_socket_addr(id),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(peer, handshake(node, true, Work::from(2)), NOW);
    node.drain_actions();
    peer
}

fn delay_of(batch: u64) -> Action {
    Action::DelayTxRequests {
        batch,
        delay_millis: 300,
    }
}

/// A node that asks one peer for `max_tx_requests_in_flight` transactions at once and
/// remembers `max_tx_announces_tracked` it announced.
fn node_with_announce_limits(
    max_tx_requests_in_flight: usize,
    max_tx_announces_tracked: usize,
) -> TestNode {
    let mut config = config();
    config.max_tx_requests_in_flight_per_peer = max_tx_requests_in_flight;
    config.max_tx_announces_tracked_per_peer = max_tx_announces_tracked;
    node_with(config)
}

/// A reply that holds none of `tx_hashes`.
fn none_found(tx_hashes: &[TxHash]) -> Message {
    Message::Txs(TxsReply {
        txs: vec![],
        not_found: tx_hashes.to_vec(),
    })
}

fn waiting_tx_announces(node: &TestNode, peer: PeerId) -> Vec<TxHash> {
    let waiting = &node.peer(peer).unwrap().waiting_tx_announces;
    waiting.iter().copied().collect()
}

#[test]
fn a_peer_is_asked_for_as_many_transactions_as_the_limit_and_for_the_next_as_requests_end() {
    let mut node = node_with_announce_limits(2, 5);
    let peer = pool_peer(&mut node, 1);
    let tx_hashes: Vec<TxHash> = (1..=8).map(synthetic_tx_hash).collect();
    node.handle_message(peer, Message::TxAnnounce(tx_hashes[..7].to_vec()), NOW);
    // Two are asked for, three wait, and the last two are past what the node remembers.
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(tx_hashes[..2].to_vec())
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), tx_hashes[2..5]);

    // A request that ends leaves room for the first that waits, and for no more.
    node.handle_message(peer, none_found(&tx_hashes[..1]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(vec![tx_hashes[2]])
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), tx_hashes[3..5]);

    // Two in flight and two waiting: one more is remembered, the one after it is not.
    node.handle_message(peer, Message::TxAnnounce(tx_hashes[6..].to_vec()), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        waiting_tx_announces(&node, peer),
        [tx_hashes[3], tx_hashes[4], tx_hashes[6]]
    );
}

#[test]
fn a_transaction_past_what_the_node_remembers_is_dropped_though_a_request_is_left_for_it() {
    let mut node = node_with_announce_limits(3, 2);
    let peer = pool_peer(&mut node, 1);
    let tx_hashes = [1, 2, 3].map(synthetic_tx_hash);
    node.handle_message(peer, Message::TxAnnounce(tx_hashes.to_vec()), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(tx_hashes[..2].to_vec())
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), vec![]);
}

#[test]
fn a_transaction_announced_again_while_it_waits_keeps_one_place() {
    let mut node = node_with_announce_limits(1, 3);
    let peer = pool_peer(&mut node, 1);
    let tx_hashes: Vec<TxHash> = (1..=3).map(synthetic_tx_hash).collect();
    node.handle_message(peer, Message::TxAnnounce(tx_hashes[..2].to_vec()), NOW);
    node.drain_actions();
    // Twice more, the second time twice in one message.
    node.handle_message(peer, Message::TxAnnounce(vec![tx_hashes[1]]), NOW);
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx_hashes[1], tx_hashes[1]]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hashes[1]]);
    // One in flight and one waiting: the repeats took none of the three places.
    node.handle_message(peer, Message::TxAnnounce(vec![tx_hashes[2]]), NOW);
    assert_eq!(waiting_tx_announces(&node, peer), tx_hashes[1..]);
}

#[test]
fn a_transaction_named_twice_in_one_announcement_takes_one_place() {
    let mut node = node_with_announce_limits(1, 2);
    let peer = pool_peer(&mut node, 1);
    let tx_hashes: Vec<TxHash> = (1..=3).map(synthetic_tx_hash).collect();
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx_hashes[0], tx_hashes[0], tx_hashes[1], tx_hashes[2]]),
        NOW,
    );
    // The first is asked for once, and the second takes the other place the node has: the
    // repeat took none, and the third is past the limit.
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(vec![tx_hashes[0]])
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hashes[1]]);
}

#[test]
fn a_delayed_transaction_is_asked_for_though_a_pending_block_filled_what_the_node_remembers() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 1;
    let mut node = node_with(config);
    let (inbound, outbound) = (inbound_pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let announced = synthetic_tx_hash(1);
    node.handle_message(inbound, Message::TxAnnounce(vec![announced]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);

    // A block the other peer announced misses a transaction, which the inbound peer announces:
    // its request is delayed whatever the limit, and counts toward it.
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, outbound, &block);
    node.handle_message(
        inbound,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![delay_of(1)]);
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 2);

    // The first delay over, the transaction that passed the limit when announced is asked for.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(vec![announced])
        }]
    );
}

#[test]
fn a_request_that_times_out_leaves_room_for_a_transaction_that_waited() {
    let mut node = node_with_announce_limits(1, 5);
    let peer = pool_peer(&mut node, 1);
    let tx_hashes = vec![synthetic_tx_hash(1), synthetic_tx_hash(2)];
    node.handle_message(peer, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(vec![tx_hashes[0]])
        }]
    );
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW + timeout - 1);
    assert_eq!(node.drain_actions(), vec![]);
    node.tick(NOW + timeout);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(vec![tx_hashes[1]])
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), vec![]);
}

#[test]
fn a_transaction_that_waits_for_one_peer_is_asked_of_another_that_announces_it() {
    let mut node = node_with_announce_limits(1, 5);
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx_hashes = vec![synthetic_tx_hash(1), synthetic_tx_hash(2)];
    node.handle_message(first, Message::TxAnnounce(tx_hashes.clone()), NOW);
    node.drain_actions();
    assert_eq!(waiting_tx_announces(&node, first), vec![tx_hashes[1]]);

    node.handle_message(second, Message::TxAnnounce(vec![tx_hashes[1]]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: second,
            message: Message::GetTxs(vec![tx_hashes[1]])
        }]
    );
    // Its turn with the first peer come, the request is in flight: that peer is its
    // fallback, and is asked for nothing.
    node.handle_message(first, none_found(&tx_hashes[..1]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(waiting_tx_announces(&node, first), vec![]);
    let request = node.in_flight.get(&tx_hashes[1]).unwrap();
    assert_eq!(request.asked(), second);
    assert_eq!(request.fallbacks, VecDeque::from([first]));
}

#[test]
fn the_delayed_requests_of_an_inbound_peer_count_toward_what_the_node_remembers_of_it() {
    let mut node = node_with_announce_limits(1, 2);
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx_hashes: Vec<TxHash> = (1..=3).map(synthetic_tx_hash).collect();
    node.handle_message(inbound, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 2);
    // Nothing more is remembered of it while the two are delayed.
    node.handle_message(inbound, Message::TxAnnounce(vec![tx_hashes[2]]), NOW);
    assert_eq!(node.drain_actions(), vec![]);

    // The delay over, the limit on the requests in flight applies: one is asked for, one waits.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(vec![tx_hashes[0]])
        }]
    );
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 0);
    assert_eq!(waiting_tx_announces(&node, inbound), vec![tx_hashes[1]]);
}

#[test]
fn a_delayed_request_counts_toward_what_the_node_remembers_of_each_of_its_announcers() {
    let mut node = node_with_announce_limits(1, 2);
    let (first, second) = (
        inbound_pool_peer(&mut node, 1),
        inbound_pool_peer(&mut node, 2),
    );
    let tx_hashes: Vec<TxHash> = (1..=3).map(synthetic_tx_hash).collect();
    node.handle_message(first, Message::TxAnnounce(tx_hashes[..2].to_vec()), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);

    // The second peer announces the two held back already, and one more: the two are
    // remembered of it as well, which leaves no place for the third.
    node.handle_message(second, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.peer(first).unwrap().num_delayed_tx_announces, 2);
    assert_eq!(node.peer(second).unwrap().num_delayed_tx_announces, 2);
    // Announced again, they are not counted twice.
    node.handle_message(second, Message::TxAnnounce(tx_hashes[..2].to_vec()), NOW);
    assert_eq!(node.peer(second).unwrap().num_delayed_tx_announces, 2);

    // The delay over, each peer is asked for the one its limit on requests leaves room for.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![
            Action::Send {
                peer: first,
                message: Message::GetTxs(vec![tx_hashes[0]])
            },
            Action::Send {
                peer: second,
                message: Message::GetTxs(vec![tx_hashes[1]])
            },
        ]
    );
    assert_eq!(node.peer(first).unwrap().num_delayed_tx_announces, 0);
    assert_eq!(node.peer(second).unwrap().num_delayed_tx_announces, 0);
    assert_eq!(waiting_tx_announces(&node, first), vec![tx_hashes[1]]);
    assert_eq!(waiting_tx_announces(&node, second), vec![]);
}

#[test]
fn the_transactions_a_pending_block_misses_are_asked_for_past_the_limit() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 1;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    node.handle_message(peer, Message::TxAnnounce(vec![synthetic_tx_hash(1)]), NOW);
    node.drain_actions();
    assert_eq!(node.in_flight.num_asked_of(peer), 1);

    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(messages_to(&actions, peer), vec![listed_request(&[&tx])]);
    assert_eq!(node.in_flight.num_asked_of(peer), 2);
}

#[test]
fn a_transaction_a_pending_block_misses_takes_a_place_from_those_announced_with_it() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 2;
    let mut node = node_with(config);
    let (announcer, peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    // A block is pending for a transaction its announcer says it does not have.
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, announcer, &block);
    node.handle_message(announcer, none_found(&[tx_hash]), NOW);
    node.drain_actions();
    assert_eq!(node.in_flight.get(&tx_hash), None);

    // Another peer announces it with two more: it is asked for whatever the limits, and
    // takes the one request and one of the two places, so one more waits and one is ignored.
    let tx_hashes: Vec<TxHash> = (1..=2).map(synthetic_tx_hash).collect();
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx_hash, tx_hashes[0], tx_hashes[1]]),
        NOW,
    );
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: listed_request(&[&tx])
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hashes[0]]);
}

#[test]
fn a_waiting_transaction_whose_request_moves_to_the_peer_waits_no_longer() {
    let mut node = node_with_announce_limits(1, 3);
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx_hashes: Vec<TxHash> = (1..=2).map(synthetic_tx_hash).collect();
    node.handle_message(peer, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hashes[1]]);
    // Another peer announces the one that waits and is asked; announced again, the first
    // peer is its fallback.
    node.handle_message(other, Message::TxAnnounce(vec![tx_hashes[1]]), NOW);
    node.handle_message(peer, Message::TxAnnounce(vec![tx_hashes[1]]), NOW);
    node.drain_actions();
    assert_eq!(node.in_flight.get(&tx_hashes[1]).unwrap().asked(), other);

    // The other peer does not have it: the request moves to the first peer, past its limit,
    // and the transaction is remembered of it once, as asked for.
    node.handle_message(other, none_found(&[tx_hashes[1]]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: Message::GetTxs(vec![tx_hashes[1]])
        }]
    );
    assert_eq!(node.in_flight.num_asked_of(peer), 2);
    assert_eq!(waiting_tx_announces(&node, peer), vec![]);
}

#[test]
fn a_transaction_a_pending_block_misses_is_asked_for_before_one_announced_ahead_of_it() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 3;
    let mut node = node_with(config);
    let (announcer, peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, announcer, &block);
    node.handle_message(announcer, none_found(&[tx_hash]), NOW);
    node.drain_actions();

    // Announced with it, another transaction finds the one request taken, and waits.
    let other = synthetic_tx_hash(1);
    node.handle_message(peer, Message::TxAnnounce(vec![other, tx_hash]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: listed_request(&[&tx])
        }]
    );
    assert_eq!(node.in_flight.num_asked_of(peer), 1);
    assert_eq!(waiting_tx_announces(&node, peer), vec![other]);
}

#[test]
fn test_a_local_block_read_leaves_a_pending_requests_peer_and_limit_unchanged() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 3;
    let mut node = node_with(config);
    let (reader, peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    let first = block_on(node.head().hash, &[&tx], 1);
    deliver(&mut node, reader, &tx);
    announce(&mut node, reader, &first);
    let other_copy = signed_by(2, tx.body.clone());
    let block = block_on(first.header.parent_hash, &[&other_copy], 2);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&other_copy])]
    );
    assert_eq!(node.block_transactions(first.hash()), Some(vec![tx]));
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.in_flight.get(&tx_hash).unwrap().asked(), peer);
    assert_eq!(node.in_flight.num_asked_of(reader), 0);
    assert_eq!(node.in_flight.num_asked_of(peer), 1);
    // One the peer announces then finds its one request taken, and waits.
    let other = synthetic_tx_hash(1);
    node.handle_message(peer, Message::TxAnnounce(vec![other]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(waiting_tx_announces(&node, peer), vec![other]);
}

#[test]
fn a_delayed_transaction_a_pending_block_asks_the_inbound_peer_for_is_delayed_no_longer() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 5;
    config.max_tx_announces_tracked_per_peer = 2;
    let mut node = node_with(config);
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    node.handle_message(inbound, Message::TxAnnounce(vec![tx_hash]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 1);

    // A block the peer announces misses the transaction, and the peer is asked at once.
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, inbound, &block);
    assert_eq!(messages_to(&actions, inbound), vec![listed_request(&[&tx])]);
    assert_eq!(node.in_flight.num_asked_of(inbound), 1);
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 0);

    // Remembered once, it leaves the second place to another the peer announces.
    let other = synthetic_tx_hash(1);
    node.handle_message(inbound, Message::TxAnnounce(vec![other]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(1)]);
    // Its own delay over, nothing is left to ask for.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(node.drain_actions(), vec![]);
}

#[test]
fn a_transaction_a_pending_block_misses_that_an_inbound_peer_is_asked_for_is_not_delayed_too() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 5;
    config.max_tx_announces_tracked_per_peer = 2;
    let mut node = node_with(config);
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    // The peer announces a block and is asked for the transaction it misses.
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, inbound, &block);
    assert_eq!(messages_to(&actions, inbound), vec![listed_request(&[&tx])]);
    assert_eq!(node.in_flight.num_asked_of(inbound), 1);

    // It announces that transaction with another: remembered once, as asked for, it leaves
    // the second place to the other, which alone is delayed.
    let other = synthetic_tx_hash(1);
    node.handle_message(inbound, Message::TxAnnounce(vec![tx_hash, other]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    assert_eq!(node.peer(inbound).unwrap().num_delayed_tx_announces, 1);
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(vec![other])
        }]
    );
}

#[test]
fn a_waiting_transaction_that_arrived_by_its_turn_is_asked_for_nothing() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 5;
    let mut node = node_with(config);
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    let requested = synthetic_tx_hash(1);
    node.handle_message(first, Message::TxAnnounce(vec![requested, tx_hash]), NOW);
    node.drain_actions();
    assert_eq!(waiting_tx_announces(&node, first), vec![tx_hash]);

    // Another peer announces and gives the one that waits.
    deliver(&mut node, second, &tx);
    assert!(node.pool().contains(tx_hash));
    node.drain_actions();

    // Its turn with the first peer come, it is in the pool: nothing is asked.
    node.handle_message(first, none_found(&[requested]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(waiting_tx_announces(&node, first), vec![]);
    assert_eq!(node.in_flight.num_asked_of(first), 0);
}

#[test]
fn a_waiting_transaction_a_pending_block_comes_to_miss_takes_no_second_place() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 3;
    let mut node = node_with(config);
    let (announcer, peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    // One request in flight with the peer, and the transaction waits: two places of three.
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![synthetic_tx_hash(1), tx_hash]),
        NOW,
    );
    // A block is pending for it, which its announcer says it does not have.
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, announcer, &block);
    node.handle_message(announcer, none_found(&[tx_hash]), NOW);
    node.drain_actions();
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hash]);

    // Announced again with another: it is asked for now, in the place it had, and the
    // third place is the other's.
    let other = synthetic_tx_hash(2);
    node.handle_message(peer, Message::TxAnnounce(vec![tx_hash, other]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer,
            message: listed_request(&[&tx])
        }]
    );
    assert_eq!(waiting_tx_announces(&node, peer), vec![other]);
}

#[test]
fn a_peer_seen_again_under_the_id_of_one_that_left_is_not_an_announcer_of_its_delayed_requests() {
    let mut node = new_node();
    let inbound = inbound_pool_peer(&mut node, 1);
    node.handle_message(
        inbound,
        Message::TxAnnounce(vec![synthetic_tx_hash(1)]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    node.peer_disconnected(inbound, NOW);
    let again = inbound_pool_peer(&mut node, 1);
    assert_eq!(node.peer(again).unwrap().num_delayed_tx_announces, 0);

    // The delay over, the peer that connected since is asked for nothing it did not announce.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.peer(again).unwrap().num_delayed_tx_announces, 0);
}

#[test]
fn a_waiting_transaction_that_a_pending_block_has_asked_for_waits_no_longer() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_tx_requests_in_flight_per_peer = 1;
    config.max_tx_announces_tracked_per_peer = 3;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![synthetic_tx_hash(1), tx_hash]),
        NOW,
    );
    node.drain_actions();
    assert_eq!(waiting_tx_announces(&node, peer), vec![tx_hash]);

    // A block that misses the waiting transaction has it asked for whatever the limit.
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(messages_to(&actions, peer), vec![listed_request(&[&tx])]);
    assert_eq!(node.in_flight.num_asked_of(peer), 2);
    assert_eq!(waiting_tx_announces(&node, peer), vec![]);
    // Remembered once, as asked for, it leaves the third place to another transaction.
    let next = synthetic_tx_hash(2);
    node.handle_message(peer, Message::TxAnnounce(vec![next]), NOW);
    assert_eq!(waiting_tx_announces(&node, peer), vec![next]);
}

#[test]
fn an_inbound_announcer_is_asked_only_once_its_delay_ended() {
    let mut node = new_node();
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx_hashes = vec![synthetic_tx_hash(0), synthetic_tx_hash(1)];
    node.handle_message(inbound, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    // Repeating the announcement neither asks nor starts another delay.
    node.handle_message(inbound, Message::TxAnnounce(tx_hashes.clone()), NOW);
    assert_eq!(node.drain_actions(), vec![]);

    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(tx_hashes)
        }]
    );
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(node.drain_actions(), vec![], "a batch is due once");
}

#[test]
fn an_outbound_announcer_is_asked_while_an_inbound_one_waits() {
    let mut node = new_node();
    let (inbound, outbound) = (inbound_pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    node.handle_message(
        inbound,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    node.handle_message(
        outbound,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: outbound,
            message: Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])
        }]
    );

    // Its delay over, the inbound announcer is the fallback of the request in flight.
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(node.drain_actions(), vec![]);
    node.handle_message(outbound, not_found(&tx), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), inbound),
        vec![Message::GetTxs(vec![tx.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn a_delayed_transaction_that_arrived_meanwhile_is_not_asked_for() {
    let mut node = new_node();
    let (inbound, outbound) = (inbound_pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    node.handle_message(
        inbound,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.drain_actions();
    deliver(&mut node, outbound, &tx);
    assert!(node.pool().contains(tx.tx_hash(TEST_NETWORK)));

    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(node.drain_actions(), vec![]);
}

#[test]
fn inbound_announcers_of_one_transaction_are_asked_in_the_order_they_announced() {
    let mut node = new_node();
    let peers: Vec<PeerId> = (1..=3).map(|id| inbound_pool_peer(&mut node, id)).collect();
    let (early, late) = (synthetic_tx_hash(0), synthetic_tx_hash(1));
    node.handle_message(peers[0], Message::TxAnnounce(vec![early]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    // A later announcer of the same transaction does not get a delay of its own for it: only
    // the transaction that is new waits in the second batch.
    node.handle_message(peers[1], Message::TxAnnounce(vec![early, late]), NOW);
    assert_eq!(node.drain_actions(), vec![delay_of(1)]);
    node.handle_message(peers[2], Message::TxAnnounce(vec![early]), NOW);
    assert_eq!(node.drain_actions(), vec![]);

    // The first announcer left: the second is asked, and the third is its fallback.
    node.peer_disconnected(peers[0], NOW);
    node.delayed_tx_requests_due(0, NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: peers[1],
            message: Message::GetTxs(vec![early])
        }]
    );
    node.peer_disconnected(peers[1], NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: peers[2],
            message: Message::GetTxs(vec![early])
        }]
    );
    // The second batch is due with its only announcer gone.
    node.delayed_tx_requests_due(1, NOW);
    assert_eq!(node.drain_actions(), vec![]);
}

#[test]
fn with_no_delay_an_inbound_announcer_is_asked_at_once() {
    let mut config = funded(&[(1, FUNDS)]);
    config.inbound_tx_request_delay_millis = 0;
    let mut node = node_with(config);
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx_hash = synthetic_tx_hash(0);
    node.handle_message(inbound, Message::TxAnnounce(vec![tx_hash]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(vec![tx_hash])
        }]
    );
}

#[test]
fn consecutive_announcements_and_requests_to_a_peer_join_up_to_their_limits_in_order() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx_hashes: Vec<TxHash> = (0..1_030).map(synthetic_tx_hash).collect();

    // 1,030 announcements to one peer, one at a time: a message of 1,024 hashes and one of the
    // other 6. An announcement to another peer in between goes in that peer's own message.
    for (index, tx_hash) in tx_hashes.iter().enumerate() {
        node.send(first, Message::TxAnnounce(vec![*tx_hash]));
        if index == 0 {
            node.send(second, Message::TxAnnounce(vec![*tx_hash]));
        }
    }
    let actions = node.drain_actions();
    assert_eq!(
        messages_to(&actions, first),
        vec![
            Message::TxAnnounce(tx_hashes[..MAX_TX_HASHES_PER_ANNOUNCE].to_vec()),
            Message::TxAnnounce(tx_hashes[MAX_TX_HASHES_PER_ANNOUNCE..].to_vec()),
        ]
    );
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx_hashes[0]])]
    );

    // Requests join up to 32 hashes. A bulk message in between does not end the join; a
    // control message of another kind does, so the order of the control messages stays as sent.
    for tx_hash in &tx_hashes[..33] {
        node.send(first, Message::GetTxs(vec![*tx_hash]));
    }
    let reply = Message::Txs(TxsReply {
        txs: vec![],
        not_found: vec![tx_hashes[40]],
    });
    node.send(first, reply.clone());
    node.send(first, Message::GetTxs(vec![tx_hashes[33]]));
    let get_headers = Message::GetHeaders(GetHeaders {
        locator: vec![node.head().hash],
        stop_hash: None,
    });
    node.send(first, get_headers.clone());
    node.send(first, Message::GetTxs(vec![tx_hashes[34]]));
    node.send(first, Message::TxAnnounce(vec![tx_hashes[35]]));
    assert_eq!(
        messages_to(&node.drain_actions(), first),
        vec![
            Message::GetTxs(tx_hashes[..MAX_TX_HASHES_PER_REQUEST].to_vec()),
            Message::GetTxs(tx_hashes[32..34].to_vec()),
            reply,
            get_headers,
            Message::GetTxs(vec![tx_hashes[34]]),
            Message::TxAnnounce(vec![tx_hashes[35]]),
        ]
    );

    // Draining ends every join: an announcement after it starts a message of its own, even
    // where the drained one stood first.
    node.send(first, Message::TxAnnounce(vec![tx_hashes[36]]));
    node.drain_actions();
    node.send(second, Message::TxAnnounce(vec![tx_hashes[37]]));
    node.send(first, Message::TxAnnounce(vec![tx_hashes[38]]));
    let actions = node.drain_actions();
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::TxAnnounce(vec![tx_hashes[37]])]
    );
    assert_eq!(
        messages_to(&actions, first),
        vec![Message::TxAnnounce(vec![tx_hashes[38]])]
    );
}

#[test]
fn a_local_submission_is_placed_and_announced() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let pool_tx_hash = tx.tx_hash(TEST_NETWORK);
    assert_eq!(
        node.submit_transaction(tx.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::TxAnnounce(vec![pool_tx_hash])]
    );
    let num_verified_signatures = node.metrics().signatures_verified;
    assert_eq!(node.submit_transaction(tx, NOW), SubmitOutcome::Pool);
    assert_eq!(
        node.submit_transaction(transaction(1, 0, 1, 2, 100), NOW),
        SubmitOutcome::Refused(Refusal::ReplacementUnderpriced { pool_tx_hash })
    );
    assert_eq!(
        node.submit_transaction(transaction(1, 1, 2, 2, 100), NOW),
        SubmitOutcome::Refused(Refusal::NonceTooHigh {
            expected_nonce: Nonce(0)
        })
    );
    assert_eq!(
        node.submit_transaction(transaction(1, 0, 2, 2, FUNDS), NOW),
        SubmitOutcome::Refused(Refusal::InsufficientFunds)
    );
    // An exact retry and the three refusals above need no further signature checks.
    assert_eq!(node.metrics().signatures_verified, num_verified_signatures);
    assert_eq!(node.metrics().txs_refused.total(), 3);
    assert_eq!(node.pool().len(), 1);
    let forged = forged(3, body(3, 0, 2, 2, 100));
    assert_eq!(
        node.submit_transaction(forged, NOW),
        SubmitOutcome::InvalidSignature
    );
}

#[test]
fn a_replacement_refusal_names_the_current_incumbent() {
    // The capped bid must cover the payment without paying to create its recipient.
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.fee_params = FeeParams::new(GasPrice(1), GasPrice(10)).unwrap();
    let mut node = node_with(config);
    assert_eq!(
        node.submit_transaction(bid(1, 2, 7), NOW),
        SubmitOutcome::Pool
    );
    let rival = bid(1, 2, 9);

    // A bid at the cap takes the slot before the rival arrives.
    let capped_bid = bid(1, 2, 10);
    let pool_tx_hash = capped_bid.tx_hash(TEST_NETWORK);
    assert_eq!(
        node.submit_transaction(capped_bid, NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.submit_transaction(rival, NOW),
        SubmitOutcome::Refused(Refusal::ReplacementNotAllowed { pool_tx_hash })
    );
}

#[test]
fn direct_submission_checks_the_balance_before_the_signature() {
    let mut node = new_node();
    // Account 9 has no record: it cannot pay, whatever its signature.
    let unfunded_payment = forged(9, body(9, 0, 2, 2, 100));
    assert_eq!(
        node.submit_transaction(unfunded_payment, NOW),
        SubmitOutcome::Refused(Refusal::InsufficientFunds)
    );
    assert_eq!(node.metrics().signatures_verified, 0);
    // A forged one that passes the state checks is left to its authorization.
    let funded_payment = forged(1, body(1, 0, 2, 2, 100));
    assert_eq!(
        node.submit_transaction(funded_payment, NOW),
        SubmitOutcome::InvalidSignature
    );
}

#[test]
fn a_local_retry_reports_inclusion_only_for_the_same_body() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, peer, &block);
    node.submit_transaction(tx.clone(), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        node.submit_transaction(tx, NOW),
        SubmitOutcome::AlreadyIncluded
    );
    // Another copy of the same nonce is spent.
    assert_eq!(
        node.submit_transaction(transaction(1, 0, 2, 2, 101), NOW),
        SubmitOutcome::Refused(Refusal::NonceTooLow {
            expected_nonce: Nonce(1)
        })
    );
}

#[test]
fn an_originator_can_announce_its_transaction_to_one_peer_only() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    assert_eq!(node.pool_peer_ids(), vec![first, second]);
    let tx = transaction(1, 0, 2, 2, 100);
    let announce = Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]);
    for _ in 0..2 {
        // The second call finds it in the pool and repeats the announcement.
        assert_eq!(
            node.submit_transaction_to(tx.clone(), second, NOW),
            SubmitOutcome::Pool
        );
        let actions = node.drain_actions();
        assert_eq!(messages_to(&actions, second), vec![announce.clone()]);
        assert!(messages_to(&actions, first).is_empty());
    }
    // A peer without a pool is not announced to, and a refused transaction to nobody.
    node.submit_transaction_to(tx, observer, NOW);
    let unfunded = transaction(1, 0, 2, 2, FUNDS);
    node.submit_transaction_to(unfunded, first, NOW);
    let actions = node.drain_actions();
    assert!(messages_to(&actions, observer).is_empty());
    assert!(messages_to(&actions, first).is_empty());
}

#[test]
fn the_originator_can_announce_its_pool_transaction_again() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    node.submit_transaction(tx.clone(), NOW);
    node.drain_actions();
    // Both pool peers were told already; a rebroadcast tells them again, and nobody else.
    assert!(node.rebroadcast_transaction(tx.tx_hash(TEST_NETWORK)));
    let actions = node.drain_actions();
    let announce = Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]);
    assert_eq!(messages_to(&actions, first), vec![announce.clone()]);
    assert_eq!(messages_to(&actions, second), vec![announce]);
    assert!(messages_to(&actions, observer).is_empty());
    // A transaction that is not in the pool is not announced.
    assert!(!node.rebroadcast_transaction(transaction(2, 0, 2, 3, 1).tx_hash(TEST_NETWORK)));
    assert!(node.drain_actions().is_empty());
}

#[test]
fn pool_expiry_drops_only_transactions_older_than_the_limit() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let pooled = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &pooled);
    node.tick(NOW + node.config().pool_tx_ttl_secs);
    assert!(node.pool().contains(pooled.tx_hash(TEST_NETWORK)));
    node.tick(NOW + node.config().pool_tx_ttl_secs + 1);
    assert!(!node.pool().contains(pooled.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(pooled.tx_hash(TEST_NETWORK)));
}

// Blocks (design §2.5, §4.5).

#[test]
fn a_block_whose_transactions_are_held_is_forwarded_validated_and_applied() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, first, &tx);
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, second, &block);

    // To the other pool peer on arrival, to the peer without a pool after validation, and
    // not back to the announcer. No transaction traffic at all.
    let relayed = Message::BlockAnnounce(block.clone());
    assert_eq!(messages_to(&actions, first), vec![relayed.clone()]);
    assert_eq!(messages_to(&actions, observer), vec![relayed]);
    assert!(messages_to(&actions, second).is_empty());
    assert_eq!(head_changes(&actions).len(), 1);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(node.head().height, Height(1));

    assert_eq!(balance(&node, 1), FUNDS - 100 - 2 * gas());
    assert_eq!(nonce(&node, 1), 1);
    assert_eq!(balance(&node, 2), FUNDS + 100);
    assert_eq!(balance(&node, PRODUCER), REWARD + 2 * gas());
    // The pool: the transaction left it; its data stays with the block.
    assert!(node.pool().is_empty());
    assert!(node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
}

#[test]
fn a_block_with_a_missing_transaction_is_pending_until_it_arrives() {
    let mut node = new_node();
    let (announcer, other, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, announcer, &block);
    // Fetched from the announcer; relayed to every other peer before validation.
    assert_eq!(
        messages_to(&actions, announcer),
        vec![listed_request(&[&tx])]
    );
    for peer in [other, observer] {
        assert_eq!(
            messages_to(&actions, peer),
            vec![Message::BlockAnnounce(block.clone())]
        );
    }
    assert!(node.pending().contains(block.hash()));
    assert_eq!(node.head().height, Height::GENESIS);

    // Another announcer becomes a fallback source; the hash list is served while pending.
    node.handle_message(other, Message::BlockAnnounce(block.clone()), NOW);
    node.handle_message(other, Message::GetBlockTxHashes(vec![block.hash()]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), other),
        vec![Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![BlockTxHashes {
                block_hash: block.hash(),
                tx_list: block.tx_list.clone()
            }],
            not_found: vec![]
        })]
    );
    node.handle_message(
        announcer,
        Message::Txs(TxsReply {
            txs: vec![],
            not_found: vec![tx.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), other),
        vec![listed_request(&[&tx])]
    );

    node.handle_message(other, txs_reply(&[&tx]), NOW);
    let actions = node.drain_actions();
    assert_eq!(node.head().hash, block.hash());
    assert!(node.pending().is_empty());
    assert!(
        messages_to(&actions, observer).is_empty(),
        "relayed once, on arrival"
    );
    assert!(node.pool().is_empty(), "included, so not in the pool");
    assert_eq!(balance(&node, 2), FUNDS + 100);
}

/// The reply of a peer that does not hold `tx`.
fn not_found(tx: &Transaction) -> Message {
    Message::Txs(TxsReply {
        txs: vec![],
        not_found: vec![tx.tx_hash(TEST_NETWORK)],
    })
}

#[test]
fn a_later_announcer_of_a_pending_block_is_asked_once_the_first_request_was_given_up() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, first, &block);
    assert_eq!(messages_to(&actions, first), vec![listed_request(&[&tx])]);
    // The first peer forwarded the block before it held the transaction, as peers do. No
    // other peer has announced the block yet, so the request is given up.
    node.handle_message(first, not_found(&tx), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(node.pending().contains(block.hash()));

    // The second peer announces the same block: it is asked for what is still missing.
    let actions = announce(&mut node, second, &block);
    assert_eq!(messages_to(&actions, second), vec![listed_request(&[&tx])]);
    node.handle_message(second, txs_reply(&[&tx]), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert!(node.pending().is_empty());
}

#[test]
fn the_only_announcer_of_a_pending_block_is_asked_again_every_request_timeout() {
    let mut node = new_node();
    let only = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let request = listed_request(&[&tx]);
    let actions = announce(&mut node, only, &block);
    assert_eq!(messages_to(&actions, only), vec![request.clone()]);
    // The peer forwarded the block before it held the transaction, and no other peer will
    // announce the block: the request is given up.
    node.handle_message(only, not_found(&tx), NOW);
    assert_eq!(node.drain_actions(), vec![]);

    // The announcer may have fetched the transaction since. It is asked again once a
    // request's time has passed since the block's transactions were last asked for, and not
    // before.
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW + timeout - 1);
    assert_eq!(node.drain_actions(), vec![]);
    node.tick(NOW + timeout);
    assert_eq!(
        messages_to(&node.drain_actions(), only),
        vec![request.clone()]
    );

    // Still not held there: the same wait again, counted from the last request.
    node.handle_message(only, not_found(&tx), NOW + timeout);
    node.tick(NOW + 2 * timeout - 1);
    assert_eq!(node.drain_actions(), vec![]);
    node.tick(NOW + 2 * timeout);
    assert_eq!(messages_to(&node.drain_actions(), only), vec![request]);

    node.handle_message(only, txs_reply(&[&tx]), NOW + 2 * timeout);
    assert_eq!(node.head().hash, block.hash());
    assert!(node.pending().is_empty());
    // Nothing is left to ask for.
    node.drain_actions();
    node.tick(NOW + 3 * timeout);
    assert_eq!(node.drain_actions(), vec![]);
}

#[test]
fn every_connected_announcer_of_a_pending_block_is_asked_again_in_turn() {
    let mut node = new_node();
    let (first, second, third) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        pool_peer(&mut node, 3),
    );
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let request = listed_request(&[&tx]);
    for peer in [first, second, third] {
        announce(&mut node, peer, &block);
    }
    // None of the three holds the transaction yet, and the first one leaves.
    node.handle_message(first, not_found(&tx), NOW);
    node.handle_message(second, not_found(&tx), NOW);
    node.handle_message(third, not_found(&tx), NOW);
    node.peer_disconnected(first, NOW);
    assert!(node.pending().contains(block.hash()));
    node.drain_actions();

    // One request, to the earliest announcer still connected; the next is its fallback.
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW + timeout);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, first), vec![]);
    assert_eq!(messages_to(&actions, second), vec![request.clone()]);
    assert_eq!(messages_to(&actions, third), vec![]);
    node.handle_message(second, not_found(&tx), NOW + timeout);
    assert_eq!(messages_to(&node.drain_actions(), third), vec![request]);
    node.handle_message(third, txs_reply(&[&tx]), NOW + timeout);
    assert_eq!(node.head().hash, block.hash());
}

#[test]
fn a_pending_block_with_a_request_in_flight_is_not_asked_for_twice() {
    let mut node = new_node();
    let (announcer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (held_back, announced_alone) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 3, 100));
    let block = block_on(node.head().hash, &[&held_back, &announced_alone], 1);
    announce(&mut node, announcer, &block);
    node.handle_message(
        announcer,
        Message::Txs(TxsReply {
            txs: vec![],
            not_found: vec![
                held_back.tx_hash(TEST_NETWORK),
                announced_alone.tx_hash(TEST_NETWORK),
            ],
        }),
        NOW,
    );
    node.drain_actions();
    // Another peer announces one of the two transactions shortly before the announcer is due
    // to be asked again: that request is still in flight then.
    let timeout = node.config().request_timeout_secs;
    node.handle_message(
        other,
        Message::TxAnnounce(vec![announced_alone.tx_hash(TEST_NETWORK)]),
        NOW + timeout - 1,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), other),
        vec![listed_request(&[&announced_alone])]
    );

    // The announcer is asked for the other one alone.
    node.tick(NOW + timeout);
    let actions = node.drain_actions();
    assert_eq!(
        messages_to(&actions, announcer),
        vec![listed_request(&[&held_back])]
    );
    assert_eq!(messages_to(&actions, other), vec![]);
}

#[test]
fn a_peer_that_repeats_its_announcement_does_not_put_off_asking_the_others_again() {
    let mut node = new_node();
    let (honest, repeating) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let request = listed_request(&[&tx]);
    announce(&mut node, honest, &block);
    announce(&mut node, repeating, &block);
    // The honest peer forwarded the block before it held the transaction; the other never
    // holds it.
    node.handle_message(honest, not_found(&tx), NOW);
    node.handle_message(repeating, not_found(&tx), NOW);
    node.drain_actions();

    // The second peer announces the block again just before the node is due to ask again,
    // and is asked at once.
    let timeout = node.config().request_timeout_secs;
    node.handle_message(
        repeating,
        Message::BlockAnnounce(block.clone()),
        NOW + timeout - 1,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), repeating),
        vec![request.clone()]
    );
    // The node is still due then: the honest peer is next in line for that request.
    node.tick(NOW + timeout);
    assert_eq!(node.drain_actions(), vec![]);
    node.handle_message(repeating, not_found(&tx), NOW + timeout);
    assert_eq!(messages_to(&node.drain_actions(), honest), vec![request]);
    node.handle_message(honest, txs_reply(&[&tx]), NOW + timeout);
    assert_eq!(node.head().hash, block.hash());
}

#[test]
fn one_tick_asks_again_for_at_most_a_sync_pass_of_transactions_lowest_block_first() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_sync_txs_per_pass = 2;
    let mut node = node_with(config);
    let only = pool_peer(&mut node, 1);
    let txs = [
        transaction(1, 0, 2, 2, 100),
        transaction(2, 0, 2, 3, 100),
        transaction(3, 0, 2, 1, 100),
    ];
    // Three pending blocks in a chain, each lacking one transaction.
    let first = block_on(node.head().hash, &[&txs[0]], 1);
    let second = block_on(first.hash(), &[&txs[1]], 2);
    let third = block_on(second.hash(), &[&txs[2]], 3);
    for (block, tx) in [&first, &second, &third].into_iter().zip(&txs) {
        announce(&mut node, only, block);
        node.handle_message(only, not_found(tx), NOW);
    }
    assert_eq!(node.pending().len(), 3);
    node.drain_actions();

    // Two transactions at the first tick, of the two lowest blocks, joined in one request;
    // the third block's at the next tick, though no more time has passed.
    let due = NOW + node.config().request_timeout_secs;
    node.tick(due);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: only,
            message: listed_request(&[&txs[0], &txs[1]])
        }]
    );
    node.tick(due);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: only,
            message: listed_request(&[&txs[2]])
        }]
    );
    node.tick(due);
    assert_eq!(node.drain_actions(), vec![]);
}

/// No header backs the sync a node starts on the work a peer's `Handshake` claims: nothing
/// has checked the claim. A header the peer then gives, with its proof of work, backs it
/// until its block is stored.
#[test]
fn a_header_the_node_checked_backs_a_sync_until_its_block_is_stored() {
    let mut node = new_node();
    let block = block_on(node.head().hash, &[], 1);
    // The work of the peer's chain: genesis and the block.
    connect_with_work(&mut node, 1, true, Work::from(4));
    let source = PeerId(1);
    assert!(node.peer(source).unwrap().headers_in_flight);
    assert!(!node.is_synced());
    assert!(!node.has_header_backed_sync());

    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    assert_eq!(node.head().height, Height(0));
    assert!(node.has_header_backed_sync());

    node.handle_message(source, tx_hashes_reply(std::slice::from_ref(&block)), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert!(!node.has_header_backed_sync());
}

#[test]
fn a_block_that_came_by_a_header_sync_is_left_to_its_sync() {
    let mut node = new_node();
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    connect_with_work(&mut node, 1, true, Work::from(4));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    node.handle_message(source, Message::Headers(vec![]), NOW);
    node.handle_message(source, tx_hashes_reply(std::slice::from_ref(&block)), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), source).last(),
        Some(&listed_request(&[&tx]))
    );
    // The peer listed the header and does not hold the transaction: the request is given up.
    node.handle_message(source, not_found(&tx), NOW);
    node.drain_actions();
    let pending = node.pending().get(block.hash()).unwrap();
    assert_eq!(pending.origin, BlockOrigin::Sync);
    assert_eq!(pending.announcers, vec![source]);

    // The block lacks a transaction and its announcer is connected, as an announced block's
    // would be, yet the peer is not asked again here: the sync asks, within its window, when
    // the peer lists the block again.
    node.tick(NOW + node.config().request_timeout_secs);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(node.pending().contains(block.hash()));
}

/// Three nodes in a line, as on the devnet: a producer, a node without a pool that follows it
/// (the prover), and a node with a pool whose only peer is that one (a node that syncs from
/// the prover). `route` passes the messages they send each other until none is left.
struct Line {
    producer: TestNode,
    relay: TestNode,
    follower: TestNode,
}

impl Line {
    const PRODUCER_ID: u64 = 1;
    const RELAY_ID: u64 = 2;
    const FOLLOWER_ID: u64 = 3;

    fn new() -> Self {
        let accounts = [(1, FUNDS), (2, FUNDS), (3, FUNDS)];
        let mut relay_config = funded(&accounts);
        relay_config.relay_txs = false;
        let mut line = Self {
            producer: node_with(funded(&accounts)),
            relay: node_with(relay_config),
            follower: node_with(funded(&accounts)),
        };
        connect_with_work(&mut line.producer, Self::RELAY_ID, false, Work::from(2));
        connect_with_work(&mut line.relay, Self::PRODUCER_ID, true, Work::from(2));
        connect_with_work(&mut line.relay, Self::FOLLOWER_ID, true, Work::from(2));
        connect_with_work(&mut line.follower, Self::RELAY_ID, false, Work::from(2));
        line
    }

    fn node(&mut self, id: u64) -> &mut TestNode {
        match id {
            Self::PRODUCER_ID => &mut self.producer,
            Self::RELAY_ID => &mut self.relay,
            Self::FOLLOWER_ID => &mut self.follower,
            other => panic!("no node {other} in the line"),
        }
    }

    /// Delivers what the three nodes have to send, and what they send in answer, in the order
    /// sent, at time `now`.
    fn route(&mut self, now: u64) {
        let mut in_transit: VecDeque<(u64, PeerId, Message)> = VecDeque::new();
        loop {
            for from in [Self::PRODUCER_ID, Self::RELAY_ID, Self::FOLLOWER_ID] {
                for action in self.node(from).drain_actions() {
                    if let Action::Send { peer, message } = action {
                        in_transit.push_back((from, peer, message));
                    }
                }
            }
            let Some((from, to, message)) = in_transit.pop_front() else {
                return;
            };
            self.node(to.0).handle_message(PeerId(from), message, now);
        }
    }
}

#[test]
fn a_node_behind_a_peer_without_a_pool_follows_the_blocks_that_peer_forwards() {
    let mut line = Line::new();
    let (first, last) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 3, 100));
    let block = block_on(line.producer.head().hash, &[&first, &last], 1);
    // The producer holds the block's transactions and the block: it announces the block to the
    // node without a pool once it has validated it.
    for tx in [&first, &last] {
        assert_eq!(
            line.producer.submit_transaction(tx.clone(), NOW),
            SubmitOutcome::Pool
        );
    }
    let miner = pool_peer(&mut line.producer, 9);
    line.producer
        .handle_message(miner, Message::BlockAnnounce(block.clone()), NOW);
    assert_eq!(line.producer.head().hash, block.hash());
    line.route(NOW);

    // The node without a pool forwarded the block before it held a transaction of it, so it
    // could serve none to the follower's first request. It then fetched them and joined the
    // block, announcing the first as it pooled it, and never the last: that one completed the
    // block, and a transaction that joins the chain is not announced on its own.
    assert_eq!(line.relay.head().hash, block.hash());
    let pending = line.follower.pending().get(block.hash()).unwrap();
    assert_eq!(
        pending.missing.iter().copied().collect::<Vec<_>>(),
        vec![last.tx_hash(TEST_NETWORK)]
    );
    assert_eq!(line.follower.head().height, Height::GENESIS);

    // Its only peer never announces the block again. The follower asks it again by itself.
    let asked_again_at = NOW + line.follower.config().request_timeout_secs;
    line.follower.tick(asked_again_at);
    line.route(asked_again_at);
    assert_eq!(line.follower.head().hash, block.hash());
    assert!(line.follower.pending().is_empty());
}

#[test]
#[should_panic(expected = "disconnect: a block of the current chain has an undo record")]
fn leaving_a_block_whose_undo_record_is_gone_panics() {
    let mut node = node_with(funded(&[(1, FUNDS)]));
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    announce(&mut node, peer, &block_on(genesis, &[], 1));
    let block_hash = node.head().hash;
    node.storage
        .write(vec![WriteOp::DeleteBlockUndo { block_hash }]);

    // The heavier branch forces the node to undo this block.
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    announce(&mut node, peer, &side_a);
    announce(&mut node, peer, &side_b);
}

/// Counts write batches and reads of transactions, accounts, policies and watcher rows.
#[derive(Default)]
pub(super) struct CountingStorage {
    inner: MemoryStorage,
    read_only: bool,
    pub(super) num_writes: usize,
    last_score_write: Option<usize>,
    /// Write number and batch size for each write of signatures alone.
    pub(super) restoration_writes: Vec<(usize, usize)>,
    num_tx_reads: std::cell::Cell<usize>,
    num_watcher_reads: std::cell::Cell<usize>,
    num_account_reads: std::cell::Cell<usize>,
    num_policy_reads: std::cell::Cell<usize>,
}

impl CountingStorage {
    fn count_tx_read(&self) {
        self.num_tx_reads.set(self.num_tx_reads.get() + 1);
    }
}

impl StateStorage for CountingStorage {
    fn account(&self, address: Address) -> AccountRecord {
        self.num_account_reads.set(self.num_account_reads.get() + 1);
        self.inner.account(address)
    }
    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.num_policy_reads.set(self.num_policy_reads.get() + 1);
        self.inner.account_policy_state(address)
    }
    fn watcher(&self, address: Address) -> WatcherState {
        self.num_watcher_reads.set(self.num_watcher_reads.get() + 1);
        self.inner.watcher(address)
    }
    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        self.inner.first_delayed_transfer(from)
    }
    fn next_delayed_sequence_number(&self) -> u64 {
        self.inner.next_delayed_sequence_number()
    }
}

impl Storage for CountingStorage {
    fn write(&mut self, ops: Vec<WriteOp>) {
        assert!(!self.read_only, "unexpected storage write");
        self.num_writes += 1;
        if ops.iter().all(|op| matches!(op, WriteOp::PutTx { .. })) {
            self.restoration_writes.push((self.num_writes, ops.len()));
        }
        if matches!(ops.as_slice(), [WriteOp::PutScore { .. }]) {
            self.last_score_write = Some(self.num_writes);
        }
        self.inner.write(ops);
    }
    fn tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        self.count_tx_read();
        self.inner.tx(tx_hash)
    }
    fn tx_body(&self, tx_hash: TxHash) -> Option<TxBody> {
        self.count_tx_read();
        self.inner.tx_body(tx_hash)
    }
    fn has_tx(&self, tx_hash: TxHash) -> bool {
        self.count_tx_read();
        self.inner.has_tx(tx_hash)
    }
    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction> {
        self.count_tx_read();
        self.inner.listed_tx(entry)
    }
    fn has_entry(&self, entry: &TxListEntry) -> bool {
        self.count_tx_read();
        self.inner.has_entry(entry)
    }
    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash> {
        self.count_tx_read();
        self.inner.proven_by(entry)
    }
    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow> {
        self.inner.aux_pow(block_hash)
    }
    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.inner.header(block_hash)
    }
    fn headers(&self) -> Vec<(BlockHash, StoredHeader)> {
        self.inner.headers()
    }
    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>> {
        self.inner.block_txs(block_hash)
    }
    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)> {
        self.count_tx_read();
        self.inner.blocks_including(tx_hash)
    }
    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)> {
        self.inner.main_chain()
    }
    fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        self.inner.main_chain_at(height)
    }
    fn head(&self) -> Option<ChainHead> {
        self.inner.head()
    }
    fn block_undo(&self, block_hash: BlockHash) -> Option<BlockUndo> {
        self.inner.block_undo(block_hash)
    }
    fn block_releases(&self, block_hash: BlockHash) -> Option<Vec<ReleaseListEntry>> {
        self.inner.block_releases(block_hash)
    }
    fn transfer_status(&self, tx_hash: TxHash) -> Vec<(BlockHash, TransferStatusEntry)> {
        self.inner.transfer_status(tx_hash)
    }
    fn peer_scores(&self) -> Vec<(IpAddr, u8)> {
        self.inner.peer_scores()
    }
    fn finality_state(&self) -> Option<FinalityState> {
        self.inner.finality_state()
    }
    fn proven_range(&self, after: BlockHash) -> Option<ProvenRange> {
        self.inner.proven_range(after)
    }
    fn chain_proof(&self) -> Option<ChainProof> {
        self.inner.chain_proof()
    }
    fn prune_floors(&self) -> PruneFloors {
        self.inner.prune_floors()
    }

    fn prune_leftover(&self) -> Option<PruneLeftover> {
        self.inner.prune_leftover()
    }
}

/// The storage reads an announcement of `tx` by `peer` costs, and what the node sends to
/// `peer` in answer.
fn reads_and_reply_on_announcement(
    node: &mut Node<CountingStorage, FixedTargetRules>,
    peer: PeerId,
    tx: &Transaction,
) -> (usize, Vec<Message>) {
    let num_tx_reads = node.storage().num_tx_reads.get();
    node.handle_message(
        peer,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let reply = messages_to(&node.drain_actions(), peer);
    (node.storage().num_tx_reads.get() - num_tx_reads, reply)
}

#[test]
fn an_announcement_reads_storage_only_for_what_memory_does_not_account_for() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));

    // Unknown to the node: one read says it is not stored, and it is asked for.
    let pooled = transaction(1, 0, 10, 2, 100);
    assert_eq!(
        reads_and_reply_on_announcement(&mut node, first, &pooled),
        (1, vec![Message::GetTxs(vec![pooled.tx_hash(TEST_NETWORK)])])
    );
    // In flight: the second announcer is a fallback, with no read and no second request.
    assert_eq!(
        reads_and_reply_on_announcement(&mut node, second, &pooled),
        (0, vec![])
    );
    // In the pool.
    node.handle_message(first, txs_reply(&[&pooled]), NOW);
    node.drain_actions();
    assert!(node.pool().contains(pooled.tx_hash(TEST_NETWORK)));
    assert_eq!(
        reads_and_reply_on_announcement(&mut node, second, &pooled),
        (0, vec![])
    );
    // In a block of the current chain: one read says it is stored, one finds its block.
    let included = transaction(2, 0, 2, 3, 5);
    deliver(&mut node, first, &included);
    let block = block_on(node.head().hash, &[&included], 1);
    announce(&mut node, first, &block);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        reads_and_reply_on_announcement(&mut node, second, &included),
        (2, vec![])
    );

    // Held only for a pending block, and ahead of its account's nonce so the pool refused
    // it: held in memory, so offering it again reads no storage.
    let (ahead, missing) = (transaction(3, 1, 2, 2, 5), transaction(3, 0, 2, 2, 5));
    let pending = block_on(node.head().hash, &[&ahead, &missing], 2);
    announce(&mut node, first, &pending);
    node.handle_message(
        first,
        Message::Txs(TxsReply {
            txs: vec![ahead.clone()],
            not_found: vec![missing.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    node.drain_actions();
    assert!(node.pending().contains(pending.hash()));
    assert!(node.pending().holds(ahead.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(ahead.tx_hash(TEST_NETWORK)));
    assert!(!node.pool().contains(ahead.tx_hash(TEST_NETWORK)));
    assert_eq!(
        reads_and_reply_on_announcement(&mut node, second, &ahead),
        (0, vec![])
    );
    assert!(!node.pool().contains(ahead.tx_hash(TEST_NETWORK)));
}

#[test]
fn applying_a_block_reads_only_the_tx_bodies_and_each_touched_account_once() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let peer = pool_peer(&mut node, 1);
    // Two payments: one to an account that has a record, one that creates a record.
    let (to_known, to_new) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 7, 5));
    deliver(&mut node, peer, &to_known);
    deliver(&mut node, peer, &to_new);
    let block = block_with_gas(
        node.head().hash,
        &[&to_known, &to_new],
        1,
        gas() + gas_creating(),
    );
    let num_tx_reads = node.storage().num_tx_reads.get();
    let num_account_reads = node.storage().num_account_reads.get();
    announce(&mut node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(node.storage().num_tx_reads.get() - num_tx_reads, 2);
    // Accounts 1, 2 and 7 and the producer's: four records, none of them in the executor's
    // cache before the block, each read from storage once.
    assert_eq!(
        node.storage().num_account_reads.get(),
        num_account_reads + 4
    );
    assert_eq!(*node.account(address(7)).balance, 5);
    assert_eq!(
        *node.account(address(2)).balance,
        FUNDS + 100 - 5 - 2 * gas_creating()
    );
}

#[test]
fn test_an_announcement_of_a_transaction_a_pending_block_misses_reads_its_inclusion_once() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, first_peer, &block);
    assert!(node.pending().contains(block.hash()));

    // The node holds the transaction nowhere: whether the current chain includes it is read
    // once, and so is its row.
    let num_tx_reads = node.storage().num_tx_reads.get();
    node.handle_message(
        second_peer,
        Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads + 2);
}

#[test]
fn test_rebuilding_templates_reads_pooled_transactions_from_memory() {
    let mut node = Node::new(
        with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.submit_transaction(transaction(1, 0, 2, 2, 100), NOW);
    node.submit_transaction(transaction(2, 0, 3, 1, 100), NOW);
    let built = node.request_template(NOW + 1).unwrap().clone();
    node.drain_actions();
    assert_eq!(built.tx_list.len(), 2);
    let num_tx_reads = node.storage().num_tx_reads.get();
    let at = |timestamp: u64| {
        Some(Arc::new(SharedTemplate {
            timestamp,
            ..SharedTemplate::clone(&built)
        }))
    };

    // One second can change a deadline, so execute both transactions again.
    assert_eq!(node.request_template(NOW + 2), at(NOW + 2).as_ref());

    assert_eq!(node.request_template(NOW + 2), at(NOW + 2).as_ref());

    // The first sync pauses production, which resumes on the same head at a later timestamp,
    // so execute again.
    let timeout = node.config().request_timeout_secs;
    connect_with_work(&mut node, 9, true, Work::from(u128::MAX));
    assert!(node.template().is_none());
    node.tick(NOW + 2 + timeout);
    assert_eq!(node.template(), at(NOW + 2 + timeout).as_ref());
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);

    // Another transaction changes the selection.
    let third = transaction(3, 0, 4, 1, 100);
    node.submit_transaction(third.clone(), NOW);
    let num_tx_reads = node.storage().num_tx_reads.get();
    let rebuilt = node.request_template(NOW + 41 + timeout).unwrap();
    assert_eq!(rebuilt.tx_list.len(), 3);
    assert_eq!(rebuilt.tx_list[0].tx_hash, third.tx_hash(TEST_NETWORK));
    assert_eq!(
        rebuilt.header(address(PRODUCER)).tx_list_commitment,
        tx_list_root(&rebuilt.tx_list)
    );
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);
}

#[test]
fn test_an_announced_block_reads_only_missing_transactions_from_storage() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let peer = pool_peer(&mut node, 1);
    // One transaction the node holds, in its pool, and two it does not.
    let held = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &held);
    let (missing, other_missing) = (transaction(2, 0, 2, 1, 100), transaction(3, 0, 2, 1, 100));
    let block = block_on(node.head().hash, &[&held, &missing, &other_missing], 1);
    let num_tx_reads = node.storage().num_tx_reads.get();

    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&missing, &other_missing])]
    );
    assert!(node.pending().contains(block.hash()));
    assert_eq!(node.storage().num_tx_reads.get() - num_tx_reads, 2);
}

#[test]
fn a_repeated_announcement_of_a_pending_block_reads_no_storage() {
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS)]),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (tx, other_tx) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 1, 100));
    let block = block_on(node.head().hash, &[&tx, &other_tx], 1);
    let actions = announce(&mut node, first, &block);
    assert_eq!(
        messages_to(&actions, first),
        vec![listed_request(&[&tx, &other_tx])]
    );
    let num_tx_reads = node.storage().num_tx_reads.get();

    // The same peer again, and another one: the requests are in flight, so the second peer
    // becomes a fallback. Neither message makes the node look a missing transaction up.
    assert_eq!(announce(&mut node, first, &block), vec![]);
    assert_eq!(announce(&mut node, second, &block), vec![]);
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);

    // With the requests given up, an announcement asks again, still without a lookup.
    let neither_found = Message::Txs(TxsReply {
        txs: vec![],
        not_found: vec![tx.tx_hash(TEST_NETWORK), other_tx.tx_hash(TEST_NETWORK)],
    });
    node.handle_message(first, neither_found.clone(), NOW);
    node.handle_message(second, neither_found.clone(), NOW);
    node.drain_actions();
    let num_tx_reads = node.storage().num_tx_reads.get();
    let mut missing_tx_hashes = vec![tx.tx_hash(TEST_NETWORK), other_tx.tx_hash(TEST_NETWORK)];
    missing_tx_hashes.sort();
    let asked_of_first = |node: &mut Node<CountingStorage, FixedTargetRules>| {
        let mut asked = messages_to(&node.drain_actions(), first);
        assert_eq!(asked.len(), 1);
        let Some(Message::GetListedTxs(asked_entries)) = asked.pop() else {
            panic!("the node asks the announcer for the missing transactions");
        };
        let mut asked_tx_hashes: Vec<TxHash> =
            asked_entries.iter().map(|entry| entry.tx_hash).collect();
        asked_tx_hashes.sort();
        asked_tx_hashes
    };
    node.handle_message(first, Message::BlockAnnounce(block.clone()), NOW);
    assert_eq!(asked_of_first(&mut node), missing_tx_hashes);
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);

    // So does the node when it asks the announcers again by itself.
    node.handle_message(first, neither_found.clone(), NOW);
    node.handle_message(second, neither_found, NOW);
    node.drain_actions();
    node.tick(NOW + node.config().request_timeout_secs);
    assert_eq!(asked_of_first(&mut node), missing_tx_hashes);
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);
}

#[test]
fn a_later_announcer_of_a_pending_block_is_asked_once_the_first_request_timed_out() {
    let mut node = new_node();
    let timeout = node.config().request_timeout_secs;
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, first, &block);
    let request = listed_request(&[&tx]);
    // The first peer never answers. The request is given up with nobody else to ask, and the
    // block's only announcer is asked again.
    node.tick(NOW + timeout);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, first), vec![request.clone()]);
    assert_eq!(actions.len(), 1);

    // The second peer announces the block while that request is in flight: it is the
    // fallback, asked when the first peer has not answered this time either.
    node.handle_message(second, Message::BlockAnnounce(block.clone()), NOW + timeout);
    assert_eq!(node.drain_actions(), vec![]);
    node.tick(NOW + 2 * timeout);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, second), vec![request]);
    assert_eq!(actions.len(), 1);
    node.handle_message(second, txs_reply(&[&tx]), NOW + 2 * timeout);
    assert_eq!(node.head().hash, block.hash());
}

#[test]
fn a_header_sync_asks_for_the_missing_transactions_of_a_block_that_is_already_pending() {
    let mut node = new_node();
    let first = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(genesis, &[&tx], 1);
    let child = block_on(block.hash(), &[], 2);
    announce(&mut node, first, &block);
    node.handle_message(first, not_found(&tx), NOW);
    node.drain_actions();

    // A peer with the longer chain connects. Its headers cover the pending block, which is
    // known, and its child, which is not.
    connect_with_work(&mut node, 2, true, Work::from(6));
    let second = PeerId(2);
    node.handle_message(
        second,
        Message::Headers(vec![with_aux_pow(block.header), with_aux_pow(child.header)]),
        NOW,
    );
    // The pending block joins the sync: the hash list of the new header is asked for, then the
    // transaction the pending block lacks.
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![
            Message::GetBlockTxHashes(vec![child.hash()]),
            listed_request(&[&tx]),
        ]
    );
    node.handle_message(second, tx_hashes_reply(std::slice::from_ref(&child)), NOW);
    node.handle_message(second, txs_reply(&[&tx]), NOW);
    assert_eq!(node.head().hash, child.hash());
    assert!(node.pending().is_empty());
    assert!(node.is_synced());
}

#[test]
fn a_sync_pass_asks_for_no_more_transactions_than_its_cap_and_never_splits_a_block() {
    // Three blocks of 2, 2 and 1 transactions, a window wide enough for all, and a cap of 3
    // transactions a pass: the second block would pass the cap, so it waits for the next
    // pass, where it goes with the third.
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, FUNDS), (5, FUNDS)]);
    config.max_blocks_in_flight_per_peer = 8;
    config.max_sync_txs_per_pass = 3;
    let mut node = node_with(config);
    let txs: Vec<Transaction> = (1..=5)
        .map(|from| transaction(from, 0, 2, from % 5 + 1, 100))
        .collect();
    let mut blocks = Vec::new();
    let mut parent = node.head().hash;
    for (nonce, block_txs) in (1..).zip([&txs[..2], &txs[2..4], &txs[4..]]) {
        let block = block_on(parent, &block_txs.iter().collect::<Vec<_>>(), nonce);
        parent = block.hash();
        blocks.push(block);
    }
    connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);
    let headers: Vec<_> = blocks
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    node.handle_message(source, Message::Headers(headers), NOW);
    node.handle_message(source, Message::Headers(vec![]), NOW);
    node.drain_actions();
    // The hashes each `GetListedTxs` of a pass asks for; within a request they come in no set
    // order.
    let tx_hashes = |range: std::ops::Range<usize>| -> HashSet<TxHash> {
        txs[range]
            .iter()
            .map(|tx| tx.tx_hash(TEST_NETWORK))
            .collect()
    };
    let tx_requests = |node: &mut TestNode| -> Vec<HashSet<TxHash>> {
        messages_to(&node.drain_actions(), source)
            .into_iter()
            .filter_map(|message| match message {
                Message::GetListedTxs(entries) => {
                    Some(entries.iter().map(|entry| entry.tx_hash).collect())
                }
                _ => None,
            })
            .collect()
    };

    node.handle_message(source, tx_hashes_reply(&blocks), NOW);
    assert_eq!(tx_requests(&mut node), vec![tx_hashes(0..2)]);
    // The first block is stored: the next pass takes the other two, 3 transactions.
    node.handle_message(source, txs_reply(&[&txs[0], &txs[1]]), NOW);
    assert_eq!(node.head().hash, blocks[0].hash());
    assert_eq!(tx_requests(&mut node), vec![tx_hashes(2..5)]);
    node.handle_message(source, txs_reply(&[&txs[2], &txs[3], &txs[4]]), NOW);
    assert_eq!(node.head().hash, blocks[2].hash());

    // A block that alone lacks more than the cap is still asked for whole.
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_sync_txs_per_pass = 1;
    let mut node = node_with(config);
    let block = block_on(node.head().hash, &[&txs[0], &txs[1]], 1);
    connect_with_work(&mut node, 1, true, Work::from(4));
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    node.drain_actions();
    node.handle_message(source, tx_hashes_reply(std::slice::from_ref(&block)), NOW);
    assert_eq!(tx_requests(&mut node), vec![tx_hashes(0..2)]);
}

#[test]
fn a_header_sync_asks_for_what_pending_blocks_lack_within_its_window_of_blocks_in_flight() {
    // Three pending blocks in a row, each lacking its transaction, and a window of two blocks
    // (`max_blocks_in_flight_per_peer` of the test config). A node that catches up on the
    // devnet held a thousand such blocks, and asked a peer whose headers covered them for all
    // they lacked at once: more requests than the peer's send queue holds, so the peer was
    // dropped at every redial.
    let mut node = new_node();
    assert_eq!(node.config().max_blocks_in_flight_per_peer, 2);
    let first = pool_peer(&mut node, 1);
    let txs = [
        transaction(1, 0, 2, 2, 100),
        transaction(2, 0, 2, 3, 100),
        transaction(3, 0, 2, 1, 100),
    ];
    let mut blocks = Vec::new();
    let mut parent = node.head().hash;
    for (nonce, tx) in (1..).zip(&txs) {
        let block = block_on(parent, &[tx], nonce);
        parent = block.hash();
        announce(&mut node, first, &block);
        node.handle_message(first, not_found(tx), NOW);
        blocks.push(block);
    }
    node.drain_actions();
    assert_eq!(node.pending().len(), 3);

    // A peer with the longer chain connects, and its headers cover all three. The page is
    // full (three headers), so the next page is asked for too; only the transaction requests
    // are looked at here.
    connect_with_work(&mut node, 2, true, Work::from(8));
    let second = PeerId(2);
    let tx_requests = |node: &mut TestNode| -> Vec<Message> {
        messages_to(&node.drain_actions(), second)
            .into_iter()
            .filter(|message| matches!(message, Message::GetListedTxs(_)))
            .collect()
    };
    let headers: Vec<_> = blocks
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    node.handle_message(second, Message::Headers(headers.clone()), NOW);
    assert_eq!(
        tx_requests(&mut node),
        vec![listed_request(&[&txs[0], &txs[1]])],
        "two blocks in flight, and the third waits"
    );
    // The same headers again queue nothing twice: the third block waits once, and the two in
    // flight, whose requests are out, stay in the window. The page ends at no more work than
    // the one before it, so the listing ends there.
    let waiting = |node: &TestNode| -> Vec<BlockHash> {
        node.peers[&second].sync_queue.iter().copied().collect()
    };
    assert_eq!(waiting(&node), vec![blocks[2].hash()]);
    node.handle_message(second, Message::Headers(headers.clone()), NOW);
    assert_eq!(tx_requests(&mut node), vec![]);
    assert_eq!(waiting(&node), vec![blocks[2].hash()]);
    assert_eq!(
        node.peers[&second].sync_in_flight,
        BTreeSet::from([blocks[0].hash(), blocks[1].hash()])
    );

    // The peer does not hold the first two blocks' transactions after all, and no other peer
    // is a source of them: the requests are given up. When the peer lists the blocks again,
    // here in a listing asked up to a block it announces with a gap under it, they are asked
    // for again, in chain order and ahead of the third, which still waits: they are not left
    // in the window with nothing asked.
    node.handle_message(second, not_found(&txs[1]), NOW);
    node.handle_message(second, not_found(&txs[0]), NOW);
    assert_eq!(tx_requests(&mut node), vec![]);
    let orphan = block_on(BlockHash::from([7; 32]), &[], 4);
    announce(&mut node, second, &orphan);
    node.handle_message(second, Message::Headers(headers), NOW);
    assert_eq!(
        tx_requests(&mut node),
        vec![listed_request(&[&txs[0], &txs[1]])]
    );
    assert_eq!(waiting(&node), vec![blocks[2].hash()]);

    // The first block is stored: its place in the window goes to the third.
    node.handle_message(second, txs_reply(&[&txs[0]]), NOW);
    assert_eq!(node.head().hash, blocks[0].hash());
    assert_eq!(tx_requests(&mut node), vec![listed_request(&[&txs[2]])]);
    node.handle_message(second, txs_reply(&[&txs[1], &txs[2]]), NOW);
    assert_eq!(node.head().hash, blocks[2].hash());
    assert!(node.pending().is_empty());
    // Both listings ended at a full page of held headers: the sync is over.
    assert!(node.is_synced());
}

#[test]
fn an_announcer_of_a_pending_block_becomes_a_fallback_while_a_request_is_in_flight() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, first, &block);
    // The request to the first peer is still in flight: the second is not asked as well.
    let actions = announce(&mut node, second, &block);
    assert_eq!(messages_to(&actions, second), vec![]);
    // The same peer announcing twice changes nothing either.
    let actions = announce(&mut node, first, &block);
    assert_eq!(messages_to(&actions, first), vec![]);
    node.handle_message(first, not_found(&tx), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![listed_request(&[&tx])]
    );
}

#[test]
fn test_a_pending_blocks_transaction_signed_under_keys_that_are_not_the_accounts_is_refused() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    // Account 1's first transaction.
    let first = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&first], 1);
    announce(&mut node, first_peer, &block);
    node.handle_message(first_peer, txs_reply(&[&first]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, block.hash());

    // Its second names no key. A copy signed by account 9's key, whose signature verifies,
    // has the same hash: the hash covers the body alone.
    let second = transaction(1, 1, 2, 2, 100);
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    assert_eq!(impostor.tx_hash(TEST_NETWORK), second.tx_hash(TEST_NETWORK));
    assert_eq!(
        impostor
            .authorization
            .verify_signatures(&impostor.tx_hash(TEST_NETWORK))
            .map(|_| ()),
        Ok(())
    );
    let next = block_on(block.hash(), &[&second], 2);
    announce(&mut node, first_peer, &next);
    announce(&mut node, second_peer, &next);

    // The node asked for the copy the block lists, so this one is refused before any state is
    // read, without a ban, and the request waits for its deadline.
    node.handle_message(first_peer, txs_reply(&[&impostor]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(!node.is_banned(ip(1), NOW));
    assert!(!node.pending().holds(second.tx_hash(TEST_NETWORK)));
    assert!(node.pending().contains(next.hash()));
    assert_eq!(node.head().hash, block.hash());
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW + timeout);
    assert_eq!(
        messages_to(&node.drain_actions(), second_peer),
        vec![listed_request(&[&second])]
    );

    // The real copy completes the block, which joins the chain.
    node.handle_message(second_peer, txs_reply(&[&second]), NOW + timeout);
    node.drain_actions();
    assert_eq!(node.head().hash, next.hash());
    assert_eq!(balance(&node, 2), FUNDS + 200);
}

#[test]
fn test_a_block_listing_other_keys_than_the_pools_copy_asks_for_its_own_and_runs_under_them() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (block, second) = node_past_account_1s_first_transaction(&mut node, peer);
    deliver(&mut node, peer, &second);
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));

    // A block lists the copy signed by account 9's key. The pool's copy is not the block's,
    // so the block waits and asks for its own.
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let next = block_on(block.hash(), &[&impostor], 2);
    let actions = announce(&mut node, peer, &next);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&impostor])]
    );
    assert!(node.pending().contains(next.hash()));

    // The block's copy is held though its keys are no account's: the block executes under the
    // keys it lists, and fails on them, as on every node. The pool keeps its own copy.
    node.handle_message(peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(next.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(
        node.pool().transaction(second.tx_hash(TEST_NETWORK)),
        Some(&second)
    );
    assert_eq!(
        node.storage().tx(second.tx_hash(TEST_NETWORK)),
        Some(impostor)
    );
    assert!(!node.is_banned(ip(1), NOW));
}

#[test]
fn test_a_copy_of_other_keys_than_a_pending_block_lists_is_pooled_and_the_next_announcer_asked() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    // The first peer announces the transaction: any copy of it is asked for.
    node.handle_message(
        first_peer,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), first_peer),
        vec![Message::GetTxs(vec![second.tx_hash(TEST_NETWORK)])]
    );
    // A block lists the copy account 9's key signed. The request is in flight: the block's
    // announcers become its fallbacks, and neither is asked for anything.
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let next = block_on(block.hash(), &[&impostor], 2);
    let actions = announce(&mut node, first_peer, &next);
    assert_eq!(messages_to(&actions, first_peer), vec![]);
    let actions = announce(&mut node, second_peer, &next);
    assert_eq!(messages_to(&actions, second_peer), vec![]);

    // Account 1's own copy answers the request for any copy: it is pooled and announced, but
    // it is not the block's. The block still misses its copy, and the next announcer is asked
    // for that one.
    node.handle_message(first_peer, txs_reply(&[&second]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second_peer),
        vec![
            Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
            listed_request(&[&impostor])
        ]
    );
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert_eq!(
        node.pending().get(next.hash()).unwrap().missing,
        BTreeSet::from([second.tx_hash(TEST_NETWORK)])
    );
    assert!(
        node.pending()
            .held_copy(&TxListEntry::of_transaction(&second, TEST_NETWORK))
            .is_none()
    );

    node.handle_message(second_peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert!(!node.pending().contains(next.hash()));
    assert_eq!(
        node.storage().header(next.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
}

#[test]
fn test_a_copy_one_pending_block_awaits_moves_the_request_on_for_another_blocks_copy() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    // Two blocks on the head list the transaction, the second signed by account 9's key.
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let own = block_on(block.hash(), &[&second], 2);
    let other = block_on(block.hash(), &[&impostor], 3);
    let actions = announce(&mut node, first_peer, &own);
    assert_eq!(
        messages_to(&actions, first_peer),
        vec![listed_request(&[&second])]
    );
    let actions = announce(&mut node, second_peer, &other);
    assert_eq!(asked_of(&actions, second_peer), vec![]);

    // The first block's copy completes it, and the request moves on to the other block's
    // announcer, which may hold the copy that block lists.
    node.handle_message(first_peer, txs_reply(&[&second]), NOW);
    let actions = node.drain_actions();
    assert_eq!(node.head().hash, own.hash());
    assert_eq!(
        asked_of(&actions, second_peer),
        vec![listed_request(&[&impostor])]
    );
    assert!(node.pending().contains(other.hash()));
}

#[test]
fn test_a_peer_that_declines_one_blocks_copy_is_asked_for_another_blocks_copy() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    let (own, other, impostor) = two_blocks_listing_one_transaction(&mut node, block, &second);
    announce_both(
        &mut node,
        (first_peer, second_peer),
        (&own, &second),
        &other,
    );

    // The first peer holds only the other block's copy: it is asked for that one before the
    // request moves on.
    node.handle_message(first_peer, not_found(&second), NOW);
    let actions = node.drain_actions();
    assert_eq!(
        asked_of(&actions, first_peer),
        vec![listed_request(&[&impostor])]
    );
    assert_eq!(asked_of(&actions, second_peer), vec![]);
    node.handle_message(first_peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(other.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert!(node.pending().contains(own.hash()));
}

#[test]
fn test_a_peer_that_declines_every_blocks_copy_leaves_the_request_to_the_next_announcer() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    let (own, other, impostor) = two_blocks_listing_one_transaction(&mut node, block, &second);
    announce_both(
        &mut node,
        (first_peer, second_peer),
        (&own, &second),
        &other,
    );

    node.handle_message(first_peer, not_found(&second), NOW);
    node.drain_actions();
    node.handle_message(first_peer, not_found(&impostor), NOW);
    let actions = node.drain_actions();
    assert_eq!(asked_of(&actions, first_peer), vec![]);
    // The next announcer is asked anew, from the copy the lowest block hash lists.
    let first_listed = if own.hash() < other.hash() {
        &second
    } else {
        &impostor
    };
    assert_eq!(
        asked_of(&actions, second_peer),
        vec![listed_request(&[first_listed])]
    );
}

#[test]
fn test_a_hash_a_reply_names_twice_as_not_found_declines_one_entry() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    let (own, other, impostor) = two_blocks_listing_one_transaction(&mut node, block, &second);
    announce_both(
        &mut node,
        (first_peer, second_peer),
        (&own, &second),
        &other,
    );

    // The reply names the transaction twice: the entry asked for is declined once, and the
    // peer is asked for the other block's copy, which it then sends.
    let reply = Message::Txs(TxsReply {
        txs: vec![],
        not_found: vec![second.tx_hash(TEST_NETWORK), second.tx_hash(TEST_NETWORK)],
    });
    node.handle_message(first_peer, reply, NOW);
    let actions = node.drain_actions();
    assert_eq!(
        asked_of(&actions, first_peer),
        vec![listed_request(&[&impostor])]
    );
    assert_eq!(asked_of(&actions, second_peer), vec![]);
    node.handle_message(first_peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(other.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
}

#[test]
fn test_an_announcer_of_a_pooled_transaction_is_asked_for_the_copy_a_pending_block_misses() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    deliver(&mut node, first_peer, &second);
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let next = block_on(block.hash(), &[&impostor], 2);
    announce(&mut node, first_peer, &next);
    // The only announcer does not hold the block's copy: the request is given up.
    node.handle_message(first_peer, not_found(&impostor), NOW);
    node.drain_actions();

    // Another peer announces the transaction the pool holds: it is asked, since the block
    // still misses its copy.
    node.handle_message(
        second_peer,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), second_peer),
        vec![listed_request(&[&impostor])]
    );
    node.handle_message(second_peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(next.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
}

#[test]
fn test_an_unauthorized_copy_stored_with_an_invalid_block_gives_way_to_an_announced_copy() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let second = node_holding_an_unauthorized_copy(&mut node, first_peer);
    let num_refused = node.metrics().txs_refused.total();

    // The held copy is refused for its keys, so the announced copy is fetched.
    node.handle_message(
        second_peer,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), second_peer),
        vec![Message::GetTxs(vec![second.tx_hash(TEST_NETWORK)])]
    );
    node.handle_message(second_peer, txs_reply(&[&second]), NOW);
    node.drain_actions();
    assert_eq!(
        node.pool().transaction(second.tx_hash(TEST_NETWORK)),
        Some(&second)
    );
    // The held copy gave way: only the copy that arrived is counted, and it was pooled.
    assert_eq!(node.metrics().txs_refused.total(), num_refused);
}

#[test]
fn test_an_unauthorized_copy_stored_with_an_invalid_block_gives_way_to_a_submitted_copy() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let second = node_holding_an_unauthorized_copy(&mut node, peer);
    let num_refused = node.metrics().txs_refused.total();
    assert_eq!(
        node.submit_transaction(second.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.pool().transaction(second.tx_hash(TEST_NETWORK)),
        Some(&second)
    );
    assert_eq!(node.metrics().txs_refused.total(), num_refused);

    // The block listing the pooled copy only wins when its child arrives.
    let parent = node.head().hash;
    let first = block_on(parent, &[], 3);
    let other = transaction(2, 0, 2, 1, 1);
    let sibling = block_on(parent, &[&second, &other], 4);
    announce(&mut node, peer, &first);
    announce(&mut node, peer, &sibling);
    assert_eq!(node.head().hash, first.hash());
    assert!(node.pending().contains(sibling.hash()));
    // A replacement removes the copy while the sibling still waits for its other transaction.
    assert_eq!(
        node.submit_transaction(transaction(1, 1, 5, 2, 110), NOW),
        SubmitOutcome::Pool
    );
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    node.handle_message(peer, txs_reply(&[&other]), NOW);
    assert!(node.chain().contains(sibling.hash()));
    let child = block_on(sibling.hash(), &[], 5);
    announce(&mut node, peer, &child);
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(
        node.block_transactions(sibling.hash()),
        Some(vec![second, other])
    );
}

#[test]
fn test_a_peer_is_served_the_pools_copy_while_a_pending_block_holds_one_of_other_keys() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    deliver(&mut node, first_peer, &second);
    // A block lists the copy signed by account 9's key and a transaction no peer holds: that
    // copy is held for it, and it waits.
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let stranger = transaction(3, 0, 2, 2, 100);
    let next = block_on(block.hash(), &[&impostor, &stranger], 2);
    announce(&mut node, first_peer, &next);
    node.handle_message(first_peer, txs_and_not_found(&[&impostor], &stranger), NOW);
    node.drain_actions();
    assert!(node.pending().contains(next.hash()));
    assert_eq!(
        node.pending()
            .held_copy(&TxListEntry::of_transaction(&impostor, TEST_NETWORK)),
        Some(&impostor)
    );

    // A peer that asks for the transaction gets the copy the node announced: the pool's.
    node.handle_message(
        second_peer,
        Message::GetTxs(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), second_peer),
        vec![txs_reply(&[&second])]
    );
}

#[test]
fn test_a_held_copy_is_offered_to_the_pool_when_announced_while_a_block_misses_another() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let (block, second) = node_past_account_1s_first_transaction(&mut node, first_peer);
    // A block lists the account's transaction after `second`, and one no peer holds: that
    // copy is held for the block, and the pool refuses it, the account being at `second`.
    let third = transaction(1, 2, 2, 2, 100);
    let stranger = transaction(3, 0, 2, 2, 100);
    let waiting_block = block_on(block.hash(), &[&third, &stranger], 2);
    announce(&mut node, first_peer, &waiting_block);
    node.handle_message(first_peer, txs_and_not_found(&[&third], &stranger), NOW);
    node.drain_actions();
    assert!(node.pending().holds(third.tx_hash(TEST_NETWORK)));
    assert!(!node.pool().contains(third.tx_hash(TEST_NETWORK)));

    // `second` joins the chain, which takes the account to the nonce of `third`.
    let next = block_on(block.hash(), &[&second], 3);
    announce(&mut node, first_peer, &next);
    node.handle_message(first_peer, txs_reply(&[&second]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, next.hash());
    assert!(!node.pool().contains(third.tx_hash(TEST_NETWORK)));

    // Another block lists `third` signed by account 9's key, and misses that copy.
    let impostor = signed_by(9, third.body.clone());
    let other_block = block_on(next.hash(), &[&impostor], 4);
    announce(&mut node, first_peer, &other_block);
    node.drain_actions();

    // Another peer announces `third`: it is a source of the copy the block misses, and the
    // copy held for the first block is pooled meanwhile.
    node.handle_message(
        second_peer,
        Message::TxAnnounce(vec![third.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    node.drain_actions();
    assert!(node.pool().contains(third.tx_hash(TEST_NETWORK)));
    assert_eq!(
        node.pool().transaction(third.tx_hash(TEST_NETWORK)),
        Some(&third)
    );
}

#[test]
fn test_a_submitted_copy_of_other_keys_leaves_the_request_for_a_pending_blocks_copy() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (block, second) = node_past_account_1s_first_transaction(&mut node, peer);
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let next = block_on(block.hash(), &[&impostor], 2);
    announce(&mut node, peer, &next);

    // The account's own copy is submitted while the peer is asked for the block's.
    assert_eq!(
        node.submit_transaction(second.clone(), NOW),
        SubmitOutcome::Pool
    );
    node.drain_actions();

    // The peer's answer is the block's copy, which completes the block.
    node.handle_message(peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(next.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
}

#[test]
fn a_block_can_include_a_displaced_transaction_after_fetching_it_again() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (cheap, dear) = (transaction(1, 0, 5, 2, 100), transaction(1, 0, 11, 2, 100));
    deliver(&mut node, peer, &cheap);
    deliver(&mut node, peer, &dear);
    assert!(!node.storage().has_tx(cheap.tx_hash(TEST_NETWORK)));
    let block = block_on(node.head().hash, &[&cheap], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(messages_to(&actions, peer), vec![listed_request(&[&cheap])]);
    node.handle_message(peer, txs_reply(&[&cheap]), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert!(node.storage().has_tx(cheap.tx_hash(TEST_NETWORK)));
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(dear.tx_hash(TEST_NETWORK)));
}

#[test]
fn test_a_request_for_listed_copies_is_served_only_the_copies_their_keys_signed() {
    let mut node = new_node();
    let (announcer, asker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    // The pool holds account 1's own copy of its second transaction. A pending block lists the
    // copy account 9's key signed, which is held for it, and a transaction the node does not
    // hold yet.
    let (block, second) = node_past_account_1s_first_transaction(&mut node, announcer);
    deliver(&mut node, announcer, &second);
    let by_other_key = signed_by(9, second.body.clone());
    let next = block_on(
        block.hash(),
        &[&by_other_key, &transaction(1, 2, 2, 2, 100)],
        2,
    );
    announce(&mut node, announcer, &next);
    node.handle_message(announcer, txs_reply(&[&by_other_key]), NOW);
    node.drain_actions();
    assert!(node.pending().contains(next.hash()));

    // Each entry is served the copy its keys signed, from the pool or the copy held
    // for the block. No copy here is signed by account 10's key: that entry is not found,
    // though the node holds two other copies of the transaction.
    let unheld = signed_by(10, second.body.clone());
    let request = listed_request(&[&second, &by_other_key, &unheld]);
    node.handle_message(asker, request, NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), asker),
        vec![Message::Txs(TxsReply {
            txs: vec![second.clone(), by_other_key],
            not_found: vec![second.tx_hash(TEST_NETWORK)],
        })]
    );
}

#[test]
fn test_a_forged_copy_signed_by_the_keys_a_block_lists_bans_its_sender_and_the_block_waits() {
    let mut node = new_node();
    let (liar, honest) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    // Account 1's key, a signature that does not verify: the entry the block lists.
    let forged = forged(1, tx.body.clone());
    assert_eq!(
        TxListEntry::of_transaction(&forged, TEST_NETWORK),
        TxListEntry::of_transaction(&tx, TEST_NETWORK)
    );
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, liar, &block);
    announce(&mut node, honest, &block);
    node.drain_actions();

    // The copy is the one asked for, so its signatures are checked: its sender is banned,
    // nothing is held, the block waits, and the next announcer is asked.
    node.handle_message(liar, txs_reply(&[&forged]), NOW);
    let actions = node.drain_actions();
    assert_eq!(bans(&actions), vec![liar]);
    assert!(!node.pending().holds(tx.tx_hash(TEST_NETWORK)));
    assert!(node.pending().contains(block.hash()));
    assert_eq!(messages_to(&actions, honest), vec![listed_request(&[&tx])]);

    node.handle_message(honest, txs_reply(&[&tx]), NOW);
    assert_eq!(node.head().hash, block.hash());
}

#[test]
fn a_block_failing_state_validation_is_marked_invalid_without_penalty() {
    let mut node = new_node();
    let (announcer, observer) = (pool_peer(&mut node, 1), plain_peer(&mut node, 2));
    // Nonce 5 on an account at nonce 0.
    let bad = transaction(1, 5, 2, 2, 100);
    let block = block_on(node.head().hash, &[&bad], 1);
    announce(&mut node, announcer, &block);
    node.handle_message(announcer, txs_reply(&[&bad]), NOW);
    let actions = node.drain_actions();
    assert!(disconnects(&actions).is_empty() && bans(&actions).is_empty());
    assert!(messages_to(&actions, observer).is_empty());
    assert!(head_changes(&actions).is_empty());
    assert_eq!(node.head().height, Height::GENESIS);
    assert_eq!(balance(&node, 1), FUNDS);
    assert_eq!(balance(&node, PRODUCER), 0);
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert!(node.chain().is_invalid(block.hash()));
    assert_eq!(
        node.storage().header(block.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );

    // A child of the invalid block is invalid too, again without penalty. Its header is
    // held and relayed all the same, without its list: its proof of work was paid for.
    let child = block_on(block.hash(), &[], 2);
    let actions = announce(&mut node, announcer, &child);
    assert_eq!(
        actions,
        vec![Action::Send {
            peer: observer,
            message: header_announce(&child)
        }]
    );
    assert!(!node.pending().contains(child.hash()));
    assert_eq!(
        node.storage().header(child.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert_eq!(node.storage().block_txs(child.hash()), None);
    assert_eq!(node.metrics().invalid_blocks, 0);
    assert_eq!(node.num_peers(), 2);
}

#[test]
fn a_wrong_key_payload_is_not_held_for_a_block_and_the_real_transaction_validates_it() {
    let mut node = new_node();
    let (liar, honest) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let tx = transaction(1, 0, 2, 2, 100);
    // A valid signature under a key that is not account 1's, on the same body: the same
    // transaction hash, so the block lists it either way.
    let wrong_key = signed_by(77, tx.body.clone());
    assert_eq!(wrong_key.tx_hash(TEST_NETWORK), tx.tx_hash(TEST_NETWORK));
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, liar, &block);
    announce(&mut node, honest, &block);
    node.drain_actions();

    // The node asked for the copy the block lists, so the wrong key's copy is not the reply:
    // it is refused before any state is read, with no penalty, nothing is kept, and the block
    // and the request still wait.
    node.handle_message(liar, txs_reply(&[&wrong_key]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(!node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
    assert!(node.pending().contains(block.hash()));
    assert_eq!(node.metrics().state_invalid_blocks, 0);

    // At the request's deadline the other announcer is asked.
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW + timeout);
    assert_eq!(
        messages_to(&node.drain_actions(), honest),
        vec![listed_request(&[&tx])]
    );
    node.handle_message(honest, txs_reply(&[&tx]), NOW + timeout);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(nonce(&node, 1), 1);
    assert_eq!(
        node.storage().header(block.hash()).unwrap().status,
        BlockStatus::Stored
    );
}

#[test]
fn resubmission_checks_changed_signatures_for_a_pooled_body() {
    let mut node = new_node();
    let tx = transaction(1, 0, 5, 2, 100);
    let mut unsigned = tx.clone();
    unsigned.authorization = RoleLists::from_single_signers(None, None);
    assert_eq!(
        node.submit_transaction(tx.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.submit_transaction(unsigned, NOW),
        SubmitOutcome::Refused(Refusal::RuleNotMet(TxFailure::Preparation(
            PreparationError::Signers(SignerError::SenderCount {
                expected: 1,
                actual: 0,
            })
        )))
    );
    assert_eq!(
        node.submit_transaction(tx.clone(), NOW),
        SubmitOutcome::Pool
    );
}

fn guarded_transfer_policy() -> AccountPolicy {
    AccountPolicy::new(
        BoundedVec::new(policy(&[1], Delay::Zero, vec![]).keys().to_vec()).unwrap(),
        BoundedVec::new(vec![Triplet::new(true, 1, Delay::Zero).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        Some(address(2)),
        BoundedVec::new(vec![]).unwrap(),
        None,
        None,
    )
    .unwrap()
}

#[test]
fn test_replacement_byte_limit_counts_only_the_new_copy_and_other_senders() {
    let original = transaction(1, 0, 2, 2, 100);
    let other = transaction(3, 0, 1, 2, 100);
    let mut larger = body(1, 0, 20, 2, 100);
    larger.metadata = Some(Metadata([7; 32]));
    let replacement = signed_by(1, larger);
    let exact = size_bytes(&other) + size_bytes(&replacement);
    let hash = original.tx_hash(TEST_NETWORK);
    for limit in [exact - 1, exact] {
        let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
        config.max_pool_bytes = limit;
        let mut node = node_with(config);
        for tx in [&other, &original] {
            assert_eq!(
                node.submit_transaction(tx.clone(), NOW),
                SubmitOutcome::Pool
            );
        }
        let result = node.submit_transaction(replacement.clone(), NOW + 1);
        if limit == exact {
            assert_eq!(result, SubmitOutcome::Pool);
            assert_eq!(
                node.pool().of_sender(address(1)),
                Some(replacement.tx_hash(TEST_NETWORK))
            );
            assert!(!node.storage().has_tx(hash));
        } else {
            assert_eq!(result, SubmitOutcome::Refused(Refusal::PoolFull));
            assert_eq!(node.pool().of_sender(address(1)), Some(hash));
            assert_eq!(node.pool().transaction(hash), Some(&original));
        }
        assert_eq!(
            node.pool().of_sender(address(3)),
            Some(other.tx_hash(TEST_NETWORK))
        );
    }
}

#[test]
fn test_resubmission_keeps_the_original_copy_when_the_new_authorization_does_not_fit() {
    let original = transaction(1, 0, 2, 2, 100);
    let hash = original.tx_hash(TEST_NETWORK);
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    let other = transaction(2, 0, 1, 1, 100);
    config.max_pool_bytes = size_bytes(&original) + size_bytes(&other);
    let mut node = node_with(config);
    assert_eq!(
        node.submit_transaction(other.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.submit_transaction(original.clone(), NOW),
        SubmitOutcome::Pool
    );
    // The same body now needs a guardian too, but only the smaller copy fits.
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(1),
            Some(configured(guarded_transfer_policy())),
        ))]);
    let larger = Transaction {
        body: original.body.clone(),
        authorization: RoleLists::from_single_signers(
            Some(signing_key(1).authorize_tx(&hash)),
            Some(signing_key(2).authorize_tx(&hash)),
        ),
    };
    assert_eq!(
        node.submit_transaction(larger.clone(), NOW + 1),
        SubmitOutcome::Refused(Refusal::PoolFull)
    );
    assert_eq!(node.pool().of_sender(address(1)), Some(hash));
    assert_eq!(
        node.pool().of_sender(address(2)),
        Some(other.tx_hash(TEST_NETWORK))
    );
    assert_eq!(node.pool().transaction(hash), Some(&original));
}

#[test]
fn test_resubmission_replaces_stale_guardian_signatures() {
    let mut node = node_with_policy(
        with_producer(funded(&[(1, FUNDS), (2, FUNDS)])),
        1,
        guarded_transfer_policy(),
    );
    let transfer = body(1, 0, 2, 2, 100);
    let hash = transfer.tx_hash(TEST_NETWORK);
    let co_signed = |guardian| Transaction {
        body: transfer.clone(),
        authorization: RoleLists::from_single_signers(
            Some(signing_key(1).authorize_tx(&hash)),
            Some(signing_key(guardian).authorize_tx(&hash)),
        ),
    };
    let original = co_signed(2);
    assert_eq!(
        node.submit_transaction(original.clone(), NOW),
        SubmitOutcome::Pool
    );
    node.tick(NOW + 1);
    node.request_candidate(address(PRODUCER), NOW + 1).unwrap();
    // The guardian rotated its key without spending the sender's nonce.
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(2),
            Some(configured(policy(&[3], Delay::Zero, vec![]))),
        ))]);
    let replacement = co_signed(3);
    assert_eq!(
        node.submit_transaction(replacement.clone(), NOW + 1),
        SubmitOutcome::Pool
    );
    assert_eq!(node.pool().transaction(hash), Some(&replacement));
    assert_eq!(kept_candidate_txs(&node), vec![(hash, original)]);
}

#[test]
fn test_submission_reports_inclusion_when_it_completes_a_pending_block() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, peer, &block);
    assert!(node.pending().contains(block.hash()));
    assert_eq!(
        node.submit_transaction(tx, NOW),
        SubmitOutcome::AlreadyIncluded
    );
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        node.submit_transaction(transaction(1, 0, 2, 2, 101), NOW),
        SubmitOutcome::Refused(Refusal::NonceTooLow {
            expected_nonce: Nonce(1)
        })
    );
}

#[test]
fn a_wrong_key_local_submission_is_refused_and_not_held() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let wrong_key = signed_by(77, tx.body.clone());
    let block = block_on(node.head().hash, &[&tx], 1);
    announce(&mut node, peer, &block);
    // The body names no key: the state says that key 77 is not the account's.
    assert_eq!(
        node.submit_transaction(wrong_key, NOW),
        SubmitOutcome::Refused(Refusal::RuleNotMet(TxFailure::Preparation(
            PreparationError::Signers(SignerError::UnauthorizedKey(SignaturePosition::Sender(0)))
        )))
    );
    assert!(!node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
}

fn node_with_two_owner_keys(threshold: u8) -> TestNode {
    let row = Triplet::new(false, threshold, Delay::Zero).unwrap();
    let keys =
        [1, 2].map(|seed| LogicalKey::new(signing_key(seed).public_key().clone(), None).unwrap());
    let policy = AccountPolicy::new(
        BoundedVec::new(keys.to_vec()).unwrap(),
        BoundedVec::new(vec![row]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    node_with_policy(with_producer(funded(&[(1, FUNDS), (2, FUNDS)])), 1, policy)
}

fn competing_copies(node: &mut TestNode, peer: PeerId) -> [(BlockHash, Transaction); 2] {
    let first_copy = transaction(1, 0, 2, 2, 100);
    let other_copy = signed_by(2, first_copy.body.clone());
    let first_block = block_on(node.head().hash, &[&first_copy], 1);
    let other_block = block_on(node.head().hash, &[&other_copy], 2);
    deliver(node, peer, &first_copy);
    announce(node, peer, &first_block);
    let actions = announce(node, peer, &other_block);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&other_copy])]
    );
    node.handle_message(peer, txs_reply(&[&other_copy]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, first_block.hash());
    assert!(node.chain().contains(other_block.hash()));
    [
        (first_block.hash(), first_copy),
        (other_block.hash(), other_copy),
    ]
}

fn assert_serves_copies(node: &mut TestNode, peer: PeerId, forks: &[(BlockHash, Transaction)]) {
    for (block, tx) in forks {
        assert_eq!(node.block_transactions(*block), Some(vec![tx.clone()]));
        assert_eq!(node.drain_actions(), vec![]);
        node.handle_message(peer, listed_request(&[tx]), NOW);
        assert_eq!(
            messages_to(&node.drain_actions(), peer),
            vec![txs_reply(&[tx])]
        );
        assert_eq!(node.in_flight.num_asked_of(peer), 0);
    }
}

#[test]
fn test_both_forks_serve_their_listed_copies_before_and_after_a_switch_and_restart() {
    let mut node = node_with_two_owner_keys(1);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let forks = competing_copies(&mut node, peer);
    let [(first_hash, _), (other_hash, tx)] = &forks;
    assert_serves_copies(&mut node, peer, &forks);
    let child = block_on(*other_hash, &[], 3);
    announce(&mut node, peer, &child);
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(nonce(&node, 1), 1);
    assert_serves_copies(&mut node, peer, &forks);

    let config = node.config().clone();
    let mut node = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    node.drain_actions();
    let peer = pool_peer(&mut node, 1);
    assert_eq!(node.head().hash, child.hash());
    assert_serves_copies(&mut node, peer, &forks);

    // A header sync can store another block listing the same entry immediately.
    let sibling = block_on(genesis, &[tx], 4);
    let hash = sibling.hash();
    node.on_block(peer, sibling, BlockOrigin::Sync, NOW);
    assert!(node.chain().contains(hash));
    assert_eq!(node.block_transactions(hash), Some(vec![tx.clone()]));
    assert_eq!(node.in_flight.num_asked_of(peer), 0);

    // Switch back. A late unsolicited reply leaves both entries as they were.
    let child = block_on(*first_hash, &[], 5);
    announce(&mut node, peer, &child);
    let head = block_on(child.hash(), &[], 6);
    announce(&mut node, peer, &head);
    assert_eq!(node.head().hash, head.hash());
    node.handle_message(peer, txs_reply(&[tx]), NOW);
    assert_serves_copies(&mut node, peer, &forks);
}

#[test]
fn test_a_proven_entry_is_shared_and_only_the_other_keys_can_serve_a_signed_copy() {
    let mut node = node_with_two_owner_keys(1);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let [(first_hash, tx), (other_hash, signed_copy)] = competing_copies(&mut node, peer);
    let entry = TxListEntry::of_transaction(&tx, TEST_NETWORK);
    node.storage.write(vec![WriteOp::MarkProven {
        entry: entry.clone(),
        after: genesis,
    }]);
    let sibling = block_on(genesis, &[&tx], 3);
    let actions = announce(&mut node, peer, &sibling);
    assert_eq!(messages_to(&actions, peer), vec![]);
    assert!(node.chain().contains(sibling.hash()));
    assert_eq!(node.storage().required_proof(&entry), Some(genesis));
    assert_eq!(node.block_transactions(first_hash), None);
    assert_eq!(node.block_transactions(sibling.hash()), None);
    assert_eq!(
        node.block_transactions(other_hash),
        Some(vec![signed_copy.clone()])
    );
    assert_eq!(node.drain_actions(), vec![]);
    node.handle_message(peer, listed_request(&[&tx]), NOW);
    node.handle_message(peer, listed_request(&[&signed_copy]), NOW);
    node.handle_message(peer, Message::GetTxs(vec![entry.tx_hash]), NOW);
    node.handle_message(peer, Message::GetBodies(vec![entry.tx_hash]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![
            not_found(&tx),
            txs_reply(&[&signed_copy]),
            txs_reply(&[&signed_copy]),
            Message::Bodies(BodiesReply {
                bodies: vec![tx.body.clone()],
                not_found: vec![]
            }),
        ]
    );

    let empty_block = block_on(genesis, &[], 4);
    let child = block_on(empty_block.hash(), &[], 5);
    announce(&mut node, peer, &empty_block);
    announce(&mut node, peer, &child);
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(node.pool().transaction(entry.tx_hash), None);
    assert_eq!(
        node.submit_transaction(tx.clone(), NOW),
        SubmitOutcome::Pool
    );
    // The peer had this copy before the reorg, and is told of it again.
    assert_eq!(
        tx_announcements(&node.drain_actions(), peer),
        vec![Message::TxAnnounce(vec![entry.tx_hash])]
    );
    assert_eq!(node.pool().transaction(entry.tx_hash), Some(&tx));
    assert_eq!(node.block_transactions(first_hash), Some(vec![tx.clone()]));
    assert_eq!(node.block_transactions(sibling.hash()), Some(vec![tx]));
    assert_eq!(node.block_transactions(other_hash), Some(vec![signed_copy]));
}

#[test]
fn test_a_late_pending_reply_reuses_the_mark_of_an_included_entry() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    let entry = TxListEntry::of_transaction(&tx, TEST_NETWORK);
    let genesis = node.head().hash;
    let pending_block = block_on(genesis, &[&tx], 1);
    let actions = announce(&mut node, peer, &pending_block);
    assert_eq!(messages_to(&actions, peer), vec![listed_request(&[&tx])]);

    // Supply the entry as proof sync does while the peer's reply is in flight.
    node.storage.write(vec![
        WriteOp::PutTx {
            tx_hash: entry.tx_hash,
            transaction: tx.clone(),
        },
        WriteOp::MarkProven {
            entry: entry.clone(),
            after: genesis,
        },
    ]);
    let sibling = block_on(genesis, &[&tx], 2);
    announce(&mut node, peer, &sibling);
    assert_eq!(node.head().hash, sibling.hash());
    assert!(node.pending().contains(pending_block.hash()));
    node.handle_message(peer, txs_reply(&[&tx]), NOW);
    assert!(node.chain().contains(pending_block.hash()));
    assert_eq!(node.storage().required_proof(&entry), Some(genesis));
    assert_eq!(node.block_transactions(pending_block.hash()), None);
    assert_eq!(node.block_transactions(sibling.hash()), None);
    assert_eq!(node.in_flight.num_asked_of(peer), 0);
}

#[test]
fn test_the_pool_gets_the_undone_blocks_listed_copy() {
    for switch_first in [false, true] {
        let mut node = node_with_two_owner_keys(1);
        let peer = pool_peer(&mut node, 1);
        let genesis = node.head().hash;
        let [(first_hash, first_tx), (other_hash, other_tx)] = competing_copies(&mut node, peer);
        let returning_tx = if switch_first {
            let child = block_on(other_hash, &[], 3);
            announce(&mut node, peer, &child);
            assert_eq!(node.head().hash, child.hash());
            other_tx
        } else {
            assert_eq!(node.head().hash, first_hash);
            first_tx
        };
        let parent = announce_empty_fork(&mut node, peer, genesis, 4..=6);
        assert_eq!(node.head().hash, parent);
        assert_eq!(
            node.pool().transaction(returning_tx.tx_hash(TEST_NETWORK)),
            Some(&returning_tx)
        );
    }
}

#[test]
fn test_pending_requests_for_new_keys_are_independent_of_reads_on_both_forks() {
    let mut node = node_with_two_owner_keys(1);
    let peer = pool_peer(&mut node, 1);
    let fallback = pool_peer(&mut node, 2);
    let last = pool_peer(&mut node, 3);
    let genesis = node.head().hash;
    let forks = competing_copies(&mut node, peer);
    let [(_, tx), _] = &forks;
    let third_copy = signed_by(3, tx.body.clone());
    let sibling = block_on(genesis, &[&third_copy], 3);
    let actions = announce(&mut node, peer, &sibling);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&third_copy])]
    );
    announce(&mut node, fallback, &sibling);
    announce(&mut node, last, &sibling);
    for (block, copy) in &forks {
        assert_eq!(node.block_transactions(*block), Some(vec![copy.clone()]));
        assert_eq!(node.drain_actions(), vec![]);
    }
    node.handle_message(peer, not_found(&third_copy), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), fallback),
        vec![listed_request(&[&third_copy])]
    );
    node.handle_message(
        fallback,
        txs_reply(&[&forged(3, third_copy.body.clone())]),
        NOW,
    );
    assert_eq!(node.metrics().invalid_signatures, 1);
    assert_eq!(
        messages_to(&node.drain_actions(), last),
        vec![listed_request(&[&third_copy])]
    );
    node.handle_message(last, txs_reply(&[&third_copy]), NOW);
    node.drain_actions();
    assert!(node.chain().contains(sibling.hash()));
    assert_eq!(
        node.block_transactions(sibling.hash()),
        Some(vec![third_copy])
    );
    assert_serves_copies(&mut node, peer, &forks);
}

#[test]
fn test_the_pool_copy_survives_for_a_pending_sibling_with_different_signers() {
    let mut node = node_with_two_owner_keys(1);
    let peer = pool_peer(&mut node, 1);
    let pooled = transaction(1, 0, 2, 2, 100);
    let listed = signed_by(2, pooled.body.clone());
    let hash = pooled.tx_hash(TEST_NETWORK);
    deliver(&mut node, peer, &pooled);
    assert!(node.pool().contains(hash));
    let other = transaction(2, 0, 2, 1, 1);
    let sibling = block_on(node.head().hash, &[&pooled, &other], 2);
    announce(&mut node, peer, &sibling);

    let block = block_on(node.head().hash, &[&listed], 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&listed])]
    );
    node.handle_message(peer, txs_reply(&[&listed]), NOW);

    assert_eq!(node.head().hash, block.hash());
    assert!(!node.pool().contains(hash));
    assert_eq!(node.storage().tx(hash), Some(listed.clone()));

    // A second sibling can use the held signature without taking it from the first.
    let competing = block_on(block.header.parent_hash, &[&pooled], 3);
    announce(&mut node, peer, &competing);
    assert!(node.chain().contains(competing.hash()));
    node.drain_actions();
    node.handle_message(peer, listed_request(&[&pooled]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![txs_reply(&[&pooled])]
    );

    // After a switch, the other signature is the one a pending block needs.
    let waiting = block_on(block.header.parent_hash, &[&listed, &other], 4);
    announce(&mut node, peer, &waiting);
    let child = block_on(competing.hash(), &[], 5);
    announce(&mut node, peer, &child);
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(
        node.block_transactions(competing.hash()),
        Some(vec![pooled])
    );
    assert_eq!(node.block_transactions(block.hash()), Some(vec![listed]));
    assert_eq!(node.pending().held(hash), None);
    node.handle_message(peer, txs_reply(&[&other]), NOW);
    assert!(node.chain().contains(sibling.hash()));
    assert!(node.chain().contains(waiting.hash()));
}

#[test]
fn test_multiple_sender_keys_are_authorized_and_relayed() {
    let mut node = node_with_two_owner_keys(2);
    node.drain_actions();
    let mut tx = transaction(1, 0, 2, 2, 100);
    let other = signed_by(2, tx.body.clone());
    let mut auth = vec![
        tx.authorization.sender()[0].clone(),
        other.authorization.sender()[0].clone(),
    ];
    auth.sort_by(|a, b| a.public_key().cmp(b.public_key()));
    tx.authorization = RoleLists::new(
        BoundedVec::new(auth).unwrap(),
        BoundedVec::new(vec![]).unwrap(),
    )
    .unwrap();
    assert_eq!(
        node.submit_transaction(tx.clone(), NOW),
        SubmitOutcome::Pool
    );
    let template = node.request_template(NOW + 1).unwrap().clone();
    assert_eq!(
        template.tx_list,
        vec![TxListEntry::of_transaction(&tx, TEST_NETWORK)]
    );
    let block = relayed(template.header(address(PRODUCER)), template.tx_list.clone());
    let peer = pool_peer(&mut node, 1);
    node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW + 1);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(balance(&node, 2), FUNDS + 100);
}

#[test]
fn test_default_slot_limit_binds_before_gas_for_cheap_transfers() {
    let mut config = config();
    config.block_gas_limit = BLOCK_GAS_LIMIT;
    config.max_txs_per_block = MAX_TXS_PER_BLOCK;
    let over_slots = GasAmount(4_097 * one_transfer_gas().0);
    assert!(over_slots < config.block_gas_limit);

    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let mut block = block_on(node.head().hash, &[], 1);
    block.tx_list = (0..4_097)
        .map(|index| entry_of_hash(synthetic_tx_hash(index)))
        .collect();
    block.header.tx_list_commitment = tx_list_root(&block.tx_list);
    block.header.gas_used = over_slots;
    let actions = announce(&mut node, peer, &mined_again(block));
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::TooManyTxs { count: 4_097 })]
    );
}

#[test]
fn header_violations_disconnect_the_relayer() {
    let genesis = new_node().head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    let good = block_on(genesis, &[&tx], 1);
    let rebuilt = |header: BlockHeader, tx_hashes: Vec<TxHash>| {
        let tx_list: Vec<TxListEntry> = tx_hashes.into_iter().map(entry_of_hash).collect();
        relayed(
            BlockHeader {
                tx_list_commitment: tx_list_root(&tx_list),
                release_commitment: release_commitment(&[]),
                ..header
            },
            tx_list,
        )
    };
    let cases = [
        (
            RelayedBlock {
                tx_list: vec![],
                ..good.clone()
            },
            DisconnectReason::CommitmentMismatch,
        ),
        // The same hash under keys the header does not commit to: the leaf covers the keys.
        (
            RelayedBlock {
                tx_list: vec![TxListEntry {
                    keys: keys(&[2], &[]),
                    ..TxListEntry::of_transaction(&tx, TEST_NETWORK)
                }],
                ..good.clone()
            },
            DisconnectReason::CommitmentMismatch,
        ),
        (
            rebuilt(
                good.header,
                vec![tx.tx_hash(TEST_NETWORK), tx.tx_hash(TEST_NETWORK)],
            ),
            DisconnectReason::DuplicateTxHash,
        ),
        (
            rebuilt(
                good.header,
                (0..9u8).map(|byte| TxHash::from([byte; 32])).collect(),
            ),
            DisconnectReason::TooManyTxs { count: 9 },
        ),
        (
            mined_again(RelayedBlock {
                header: BlockHeader {
                    difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
                    ..good.header
                },
                ..good.clone()
            }),
            DisconnectReason::WrongTarget,
        ),
        // The height of the parent, genesis, and the height after the one the block is at.
        (
            mined_again(RelayedBlock {
                header: BlockHeader {
                    height: Height::GENESIS,
                    ..good.header
                },
                ..good.clone()
            }),
            DisconnectReason::WrongHeight,
        ),
        (
            mined_again(RelayedBlock {
                header: BlockHeader {
                    height: Height(2),
                    ..good.header
                },
                ..good.clone()
            }),
            DisconnectReason::WrongHeight,
        ),
        (
            mined_again(RelayedBlock {
                header: BlockHeader {
                    timestamp: config().genesis.timestamp,
                    ..good.header
                },
                ..good.clone()
            }),
            DisconnectReason::TimestampNotAfterParent,
        ),
        (
            mined_again(RelayedBlock {
                header: BlockHeader {
                    timestamp: MAX_BLOCK_TIMESTAMP + 1,
                    ..good.header
                },
                ..good.clone()
            }),
            DisconnectReason::TimestampPastBound,
        ),
    ];
    for (block, reason) in cases {
        let mut node = new_node();
        let peer = pool_peer(&mut node, 1);
        let actions = announce(&mut node, peer, &block);
        assert_eq!(disconnects(&actions), vec![(peer, reason)]);
        assert!(node.pending().is_empty());
    }
}

/// A config of [`TWO_UPGRADES`], for a node of the release that added the second.
pub(super) fn upgraded(mut config: NodeConfig) -> NodeConfig {
    config.upgrades = TWO_UPGRADES;
    config.protocol_version = SECOND_UPGRADE.min_version;
    config
}

/// `node`'s head moves to the block of [`block_on`] holding `txs`, with the ID of its height.
pub(super) fn extend_by(node: &mut TestNode, peer: PeerId, txs: &[&Transaction]) {
    let head = node.head();
    let height = head.next_height();
    let mut block = block_on(head.hash, txs, height.0);
    block.header.upgrade_id = node.config().upgrades.at(height).id;
    let block = mined_again(block);
    announce(node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
}

/// `node`'s head moves through empty blocks, each with the ID of its height, up to `height`.
fn extend_to(node: &mut TestNode, peer: PeerId, height: Height) {
    while node.head().height < height {
        extend_by(node, peer, &[]);
    }
}

/// A config that funds accounts 1, 2 and 3 on a network of [`TWO_UPGRADES`].
pub(super) fn backup_key_config() -> NodeConfig {
    upgraded(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]))
}

/// The first key of accounts 1 and 3 on [`node_with_a_backup_key`], of a scheme that
/// [`SECOND_UPGRADE`] flags as unsafe.
pub(super) fn first_key() -> SigningKey {
    SigningKey::slh_dsa_sha2_128f(&[1; 48])
}

/// `body` signed by [`first_key`].
pub(super) fn signed_by_first_key(body: TxBody) -> Transaction {
    let owner = first_key().authorize_tx(&body.tx_hash(TEST_NETWORK));
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

/// A node on `config` where accounts 1 and 3 have the same logical key: [`first_key`] signs
/// until [`SECOND_UPGRADE`], and the test key of account 1 from then on.
pub(super) fn node_with_a_backup_key(config: NodeConfig) -> TestNode {
    let logical_key = LogicalKey::new(
        first_key().public_key().clone(),
        Some(signing_key(1).public_key().clone()),
    )
    .unwrap();
    let policy = AccountPolicy::new(
        BoundedVec::new(vec![logical_key]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    let mut node = node_with_policy(config, 1, policy.clone());
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(3),
            Some(configured(policy)),
        ))]);
    node
}

#[test]
fn when_the_activation_is_next_a_waiting_payment_leaves_the_pool_until_its_backup_key_signs_it() {
    let mut node = node_with_a_backup_key(with_producer(backup_key_config()));
    let peer = pool_peer(&mut node, 1);
    let last_old_height = SECOND_UPGRADE.height.minus(1).unwrap();
    extend_to(&mut node, peer, last_old_height.minus(1).unwrap());
    let payment = body(1, 0, 2, 2, 100);
    let by_first_key = signed_by_first_key(payment.clone());
    let by_backup_key = signed_by(1, payment);
    let announcement = Message::TxAnnounce(vec![by_first_key.tx_hash(TEST_NETWORK)]);
    let wrong_scheme = SubmitOutcome::Refused(Refusal::RuleNotMet(TxFailure::Preparation(
        PreparationError::Signers(SignerError::WrongScheme(SignaturePosition::Sender(0))),
    )));
    assert_eq!(
        node.submit_transaction(by_backup_key.clone(), NOW),
        wrong_scheme
    );
    assert_eq!(
        node.submit_transaction(by_first_key.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        tx_announcements(&node.drain_actions(), peer),
        vec![announcement.clone()]
    );

    // The block does not touch the payment's sender, so only the change of upgrade has the
    // payment checked again.
    extend_to(&mut node, peer, last_old_height);
    assert!(node.pool().is_empty());
    assert_eq!(
        node.submit_transaction(by_first_key.clone(), NOW),
        wrong_scheme
    );

    // Three peers announce the hash. Only the second has the copy signed again: it is asked once
    // the first sent the old one, and the other two are told of its copy.
    let second = pool_peer(&mut node, 2);
    let third = pool_peer(&mut node, 3);
    for announcer in [peer, second, third] {
        node.handle_message(announcer, announcement.clone(), NOW);
    }
    node.drain_actions();
    node.handle_message(peer, txs_reply(&[&by_first_key]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![Message::GetTxs(vec![by_backup_key.tx_hash(TEST_NETWORK)])]
    );
    node.handle_message(second, txs_reply(&[&by_backup_key]), NOW);
    let actions = node.drain_actions();
    assert_eq!(tx_announcements(&actions, peer), vec![announcement.clone()]);
    assert_eq!(tx_announcements(&actions, third), vec![announcement]);
    let template = node.request_template(NOW + 1).unwrap();
    assert_eq!(template.height, SECOND_UPGRADE.height);
    assert_eq!(
        template.tx_list,
        vec![TxListEntry::of_transaction(&by_backup_key, TEST_NETWORK)]
    );
}

#[test]
fn a_sibling_block_that_takes_the_old_copy_leaves_the_backup_copy_to_the_next_announcer() {
    let mut node = node_with_a_backup_key(backup_key_config());
    let (peer, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let last_old_height = SECOND_UPGRADE.height.minus(1).unwrap();
    extend_to(&mut node, peer, last_old_height.minus(1).unwrap());
    let parent = node.head().hash;
    extend_to(&mut node, peer, last_old_height);

    let payment = body(1, 0, 2, 2, 100);
    let by_first_key = signed_by_first_key(payment.clone());
    let by_backup_key = signed_by(1, payment);
    let tx_hash = by_backup_key.tx_hash(TEST_NETWORK);
    let announcement = Message::TxAnnounce(vec![tx_hash]);
    let sibling = block_on(parent, &[&by_first_key], last_old_height.0);
    let actions = announce(&mut node, peer, &sibling);
    assert_eq!(
        messages_to(&actions, peer),
        vec![listed_request(&[&by_first_key])]
    );
    node.handle_message(second, announcement.clone(), NOW);
    assert_eq!(node.drain_actions(), vec![]);

    // The sibling takes the copy it lists, which the block after the head cannot include.
    node.handle_message(peer, txs_reply(&[&by_first_key]), NOW);
    assert!(node.pending().is_empty());
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![Message::GetTxs(vec![tx_hash])]
    );
    node.handle_message(second, txs_reply(&[&by_backup_key]), NOW);
    assert_eq!(node.pool().transaction(tx_hash), Some(&by_backup_key));
    assert_eq!(
        tx_announcements(&node.drain_actions(), peer),
        vec![announcement]
    );
}

#[test]
fn a_block_of_another_upgrade_costs_3_points_whatever_else_is_wrong() {
    let mut node = node_with(upgraded(config()));
    let peer = pool_peer(&mut node, 1);
    extend_to(&mut node, peer, SECOND_UPGRADE.height.minus(1).unwrap());
    let base_block = block_on(node.head().hash, &[], 1);
    // Wrong in every check. The ID is that of the stated height, but the parent's height decides.
    let block = RelayedBlock {
        header: BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
            height: Height(1),
            timestamp: 0,
            ..base_block.header
        },
        aux_pow: base_block.aux_pow,
        tx_list: (0..9u8)
            .map(|byte| entry_of_hash(TxHash::from([byte; 32])))
            .collect(),
    };
    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        disconnects(&actions),
        vec![(
            peer,
            DisconnectReason::WrongUpgradeId {
                theirs: Upgrade::LAUNCH.id
            }
        )]
    );
    assert_eq!(node.score(ip(1), NOW), 3);

    let next_peer = pool_peer(&mut node, 2);
    extend_to(&mut node, next_peer, SECOND_UPGRADE.height);
}

#[test]
fn a_child_of_the_highest_height_is_refused_for_its_height() {
    let node = node_with(upgraded(config()));
    let block = block_on(node.head().hash, &[], 1);
    let genesis = node.block_view(node.head().hash).unwrap();
    // The block's ID is that of no height this far up, but its parent can have no child at all.
    let parent = StoredHeader {
        height: Height(u64::MAX),
        ..genesis
    };
    assert_eq!(
        node.check_header(&block.header, &block.aux_pow, &parent, &|_| None),
        Err(HeaderRefusal::Violation(DisconnectReason::WrongHeight))
    );
}

#[test]
fn the_template_on_the_last_old_block_carries_the_new_id() {
    let mut node = node_with(with_producer(upgraded(config())));
    let peer = pool_peer(&mut node, 1);
    let last_old_height = SECOND_UPGRADE.height.minus(1).unwrap();
    for (head_height, expected_id) in [
        (last_old_height.minus(1).unwrap(), Upgrade::LAUNCH.id),
        (last_old_height, SECOND_UPGRADE.id),
    ] {
        extend_to(&mut node, peer, head_height);
        let header = node
            .request_template(NOW + 1)
            .unwrap()
            .header(address(PRODUCER));
        assert_eq!(header.upgrade_id, expected_id, "on {head_height}");
    }
}

#[test]
fn an_older_peer_is_synced_from_at_head_h_minus_2_and_refused_at_h_minus_1() {
    let mut node = node_with(upgraded(config()));
    let source = pool_peer(&mut node, 1);
    let older_version = ProtocolVersion(SECOND_UPGRADE.min_version.0 - 1);
    let refusal = DisconnectReason::OutdatedPeer {
        theirs: older_version,
    };
    let last_old_height = SECOND_UPGRADE.height.minus(1).unwrap();
    for (id, head_height, is_refused) in [
        (2, last_old_height.minus(1).unwrap(), false),
        (3, last_old_height, true),
    ] {
        extend_to(&mut node, source, head_height);
        let peer = PeerId(id);
        node.peer_connected(
            peer,
            peer_socket_addr(id),
            Direction::Outbound,
            OUR_NONCE,
            NOW,
        );
        let [Message::Handshake(own_handshake)] = &messages_to(&node.drain_actions(), peer)[..]
        else {
            panic!("the node sends its handshake alone");
        };
        assert_eq!(own_handshake.version, SECOND_UPGRADE.min_version);

        let message = handshake_with_version(&node, older_version);
        let get_headers = Message::GetHeaders(GetHeaders {
            locator: node.chain.locator(),
            stop_hash: None,
        });
        node.handle_message(peer, message, NOW);
        let actions = node.drain_actions();
        let (expected_messages, expected_disconnects) = if is_refused {
            (vec![], vec![(peer, refusal)])
        } else {
            (vec![get_headers], vec![])
        };
        assert_eq!(messages_to(&actions, peer), expected_messages);
        assert_eq!(disconnects(&actions), expected_disconnects);
        assert_eq!(node.score(ip(id), NOW), 0);
    }
}

/// Counts the lines logged at `level` about `target`.
#[derive(Clone)]
pub(super) struct LogCounter {
    level: Level,
    target: &'static str,
    num_lines: Arc<AtomicUsize>,
}

impl LogCounter {
    pub(super) fn new(level: Level, target: &'static str) -> Self {
        Self {
            level,
            target,
            num_lines: Arc::default(),
        }
    }

    pub(super) fn num_lines(&self) -> usize {
        self.num_lines.load(Ordering::Relaxed)
    }
}

impl Subscriber for LogCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == self.level && metadata.target() == self.target
    }
    fn event(&self, _event: &Event<'_>) {
        self.num_lines.fetch_add(1, Ordering::Relaxed);
    }
    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        unreachable!("the node opens no span at this target")
    }
    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
    fn enter(&self, _span: &span::Id) {}
    fn exit(&self, _span: &span::Id) {}
}

#[test]
fn one_warning_is_logged_once_more_than_half_of_the_dialed_peers_are_newer() {
    let mut node = new_node();
    let own_version = node.config().protocol_version;
    let newer_version = ProtocolVersion(own_version.0 + 1);
    // Six dialed peers, so the fourth newer one is more than half, and the fifth logs no second
    // warning. The two peers that dialed the node do not count.
    let peers = [
        (Direction::Inbound, newer_version, 0),
        (Direction::Inbound, newer_version, 0),
        (Direction::Outbound, own_version, 0),
        (Direction::Outbound, newer_version, 0),
        (Direction::Outbound, newer_version, 0),
        (Direction::Outbound, newer_version, 0),
        (Direction::Outbound, newer_version, 1),
        (Direction::Outbound, newer_version, 1),
    ];
    for (id, (direction, ..)) in (1..).zip(peers) {
        node.peer_connected(PeerId(id), peer_socket_addr(id), direction, OUR_NONCE, NOW);
    }
    let warnings = LogCounter::new(Level::WARN, "producer::peers");
    for (id, (_, version, num_warnings)) in (1..).zip(peers) {
        let message = handshake_with_version(&node, version);
        with_default(warnings.clone(), || {
            node.handle_message(PeerId(id), message, NOW);
        });
        assert_eq!(warnings.num_lines(), num_warnings, "after peer {id}");
    }
}

#[test]
fn a_header_missing_its_target_disconnects_the_relayer() {
    let mut config = funded(&[(1, FUNDS)]);
    config.genesis.difficulty_target = CompactTarget::HARDEST;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let mut block = block_on(node.head().hash, &[], 1);
    block.header.difficulty_target = CompactTarget::HARDEST;
    // The AuxPoW is the header's: all it lacks is the work.
    let block = mined_again(block);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::InvalidProofOfWork)]
    );
}

#[test]
fn a_header_that_fails_is_refused_before_the_hash_list_is_looked_at() {
    // The hash list of each block neither matches the header's commitment nor is free of
    // repeats. The header's own failure is the one reported: hashing a list of up to the
    // largest block is work a peer could otherwise have for a header that cost it nothing.
    let repeated_hash = TxHash::from([7; 32]);
    let cases = [
        (
            CompactTarget::HARDEST,
            BlockHeader {
                difficulty_target: CompactTarget::HARDEST,
                ..block_on(BlockHash::default(), &[], 1).header
            },
            DisconnectReason::InvalidProofOfWork,
        ),
        (
            CompactTarget::EASIEST,
            BlockHeader {
                difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
                ..block_on(BlockHash::default(), &[], 1).header
            },
            DisconnectReason::WrongTarget,
        ),
    ];
    for (target, header, reason) in cases {
        let mut config = funded(&[(1, FUNDS)]);
        config.genesis.difficulty_target = target;
        let mut node = node_with(config);
        let peer = pool_peer(&mut node, 1);
        let header = BlockHeader {
            parent_hash: node.head().hash,
            ..header
        };
        let block = RelayedBlock {
            header,
            aux_pow: Box::new(aux_pow(&header)),
            tx_list: vec![entry_of_hash(repeated_hash), entry_of_hash(repeated_hash)],
        };
        let actions = announce(&mut node, peer, &block);
        assert_eq!(disconnects(&actions), vec![(peer, reason)]);
        assert!(node.pending().is_empty());
    }
}

#[test]
fn blocks_breaking_a_rule_on_their_transactions_are_invalid_without_penalty() {
    let mut node = node_with(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]));
    let peer = pool_peer(&mut node, 1);
    let first = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &first);

    // The header's `gas_used` is above the block gas limit.
    let mut over_limit = block_on(node.head().hash, &[&first], 1);
    over_limit.header.gas_used = GasAmount(node.config().block_gas_limit.0 + 1);
    let over_limit = mined_again(over_limit);
    assert!(announce(&mut node, peer, &over_limit).is_empty());
    assert_eq!(node.metrics().invalid_blocks, 1);

    // A child of a block that failed stateless validation is invalid too, without a header
    // request: the parent is not unknown, it is known to be invalid.
    let child = block_on(over_limit.hash(), &[], 9);
    assert!(announce(&mut node, peer, &child).is_empty());
    assert!(node.chain().is_invalid(child.hash()));
    assert_eq!(
        node.metrics().invalid_blocks,
        1,
        "the child itself failed nothing"
    );

    // Seed a stored body below the network minimum. Admission would refuse it.
    let underpriced = transaction(2, 0, 0, 1, 100);
    let block = block_on(node.head().hash, &[&underpriced], 2);
    node.storage.write(vec![WriteOp::PutTx {
        tx_hash: underpriced.tx_hash(TEST_NETWORK),
        transaction: underpriced,
    }]);
    assert!(announce(&mut node, peer, &block).is_empty());
    assert_eq!(node.metrics().invalid_blocks, 2);
    assert_eq!(node.num_peers(), 1);
}

#[test]
fn the_gas_rule_is_a_state_rule_and_a_block_failing_it_is_marked_invalid() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &tx);
    // The header's `gas_used` is not the sum of its transactions' gas in the state they execute
    // against. Stateless validation cannot tell: the block is stored, and fails when applied.
    let wrong_gas = block_with_gas(genesis, &[&tx], 1, gas() + 1);
    let actions = announce(&mut node, peer, &wrong_gas);
    assert!(disconnects(&actions).is_empty() && bans(&actions).is_empty());
    assert_eq!(node.metrics().invalid_blocks, 0);
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(
        node.storage().header(wrong_gas.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.storage().num_block_undos(), 0);

    // The gas of a transfer depends on whether it creates the recipient's record: the same
    // transfer to a new address needs the higher gas in the header.
    let to_new = transaction(2, 0, 2, 9, 100);
    deliver(&mut node, peer, &to_new);
    let as_if_existing = block_on(genesis, &[&to_new], 2);
    announce(&mut node, peer, &as_if_existing);
    assert_eq!(node.metrics().state_invalid_blocks, 2);
    let exact = block_with_gas(genesis, &[&to_new], 3, gas_creating());
    announce(&mut node, peer, &exact);
    assert_eq!(node.head().hash, exact.hash());
    assert_eq!(balance(&node, 9), 100);
    assert_eq!(node.storage().num_block_undos(), 1);
}

#[test]
fn a_block_may_hold_two_transactions_of_one_account() {
    // One transaction per account is a rule of the pool, not of a block.
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (first, second) = (transaction(1, 0, 2, 2, 100), transaction(1, 1, 2, 2, 100));
    deliver(&mut node, peer, &first);
    // The pool refuses the second while the first is live: its nonce is ahead.
    let block = block_on(node.head().hash, &[&first, &second], 1);
    announce(&mut node, peer, &block);
    assert!(node.pending().contains(block.hash()));
    node.handle_message(peer, txs_reply(&[&second]), NOW);
    assert!(disconnects(&node.drain_actions()).is_empty());
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(nonce(&node, 1), 2);
    assert_eq!(balance(&node, 2), FUNDS + 200);
    assert_eq!(node.metrics().invalid_blocks, 0);
    assert!(node.pool().is_empty());
}

#[test]
fn an_announced_block_with_an_unknown_parent_starts_a_header_request() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let orphan = block_on(BlockHash::from([9; 32]), &[], 1);
    let actions = announce(&mut node, peer, &orphan);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![node.head().hash],
            stop_hash: Some(orphan.hash())
        })]
    );
    assert!(node.pending().is_empty());
}

#[test]
fn a_peer_that_never_answers_a_header_request_is_dropped_and_mining_resumes() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    // A pool calls: the node builds templates until no call comes for a while.
    node.request_template(NOW);
    let timeout = node.config().request_timeout_secs;
    node.tick(NOW);
    node.drain_actions();
    assert!(node.template().is_some());

    // A handshake claiming more work than we have starts a header sync, and mining stops.
    connect_with_work(&mut node, 1, true, Work::from(u128::MAX));
    assert!(node.template().is_none());
    assert!(!node.is_synced());

    // The peer says nothing. Until the request times out, the node waits for it.
    node.tick(NOW + timeout - 1);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert!(!node.is_synced());
    assert_eq!(node.num_peers(), 1);

    node.tick(NOW + timeout);
    let actions = node.drain_actions();
    assert_eq!(
        disconnects(&actions),
        vec![(PeerId(1), DisconnectReason::SyncRequestTimedOut)]
    );
    assert_eq!(node.num_peers(), 0);
    assert!(node.is_synced());
    assert_eq!(node.template().unwrap().parent_hash, node.head().hash);
}

#[test]
fn a_silent_peer_after_a_block_with_an_unknown_parent_is_dropped_and_mining_goes_on() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    // A pool calls: the node builds templates until no call comes for a while.
    node.request_template(NOW);
    let timeout = node.config().request_timeout_secs;
    let peer = pool_peer(&mut node, 1);
    node.tick(NOW);
    node.drain_actions();
    let template = node.template().cloned();
    assert!(template.is_some());

    // The parent is unknown, so the proof of work is of the target the block itself claims, and
    // the node asks for the headers before it. It has caught up, so it keeps its template.
    let orphan = block_on(BlockHash::from([9; 32]), &[], 1);
    let actions = announce(&mut node, peer, &orphan);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![node.head().hash],
            stop_hash: Some(orphan.hash())
        })]
    );
    assert!(!node.is_synced());
    assert_eq!(node.template(), template.as_ref());

    node.tick(NOW + timeout - 1);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    node.tick(NOW + timeout);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(peer, DisconnectReason::SyncRequestTimedOut)]
    );
    assert!(node.is_synced());
    assert_eq!(node.template(), template.as_ref());
}

#[test]
fn a_peer_that_answers_headers_but_never_the_hash_lists_is_dropped() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])));
    // A pool calls: the node builds templates until no call comes for a while.
    node.request_template(NOW);
    let timeout = node.config().request_timeout_secs;
    let genesis = node.head().hash;
    let (blocks, _, _) = three_blocks(genesis);
    let headers: Vec<HeaderWithAuxPow> = blocks
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(RelayedBlock::hash).collect();
    connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);

    // The headers come two seconds later, in time: a full page, so the node asks for the next
    // one and for the hash lists of this one. The next page comes at once, and is empty.
    let headers_at = NOW + 2;
    node.handle_message(source, Message::Headers(headers), headers_at);
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![
            Message::GetHeaders(GetHeaders {
                locator: vec![hashes[2], genesis],
                stop_hash: None
            }),
            Message::GetBlockTxHashes(hashes),
        ]
    );
    node.handle_message(source, Message::Headers(vec![]), headers_at);
    assert_eq!(node.drain_actions(), vec![]);

    // The deadline of the first header request passes: it was answered, so nothing happens.
    // The hash lists have their own deadline, counted from their request.
    node.tick(NOW + timeout);
    node.tick(headers_at + timeout - 1);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert_eq!(node.num_peers(), 1);
    assert!(!node.is_synced());

    node.tick(headers_at + timeout);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(source, DisconnectReason::SyncRequestTimedOut)]
    );
    assert!(node.is_synced());
    assert!(node.template().is_some());
}

#[test]
fn silent_peers_are_dropped_in_the_order_of_their_ids_and_a_peer_that_owes_nothing_is_kept() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let timeout = node.config().request_timeout_secs;
    connect_with_work(&mut node, 3, true, Work::from(8));
    connect_with_work(&mut node, 1, true, Work::from(8));
    // Peer 2 claims no more work than ours, so nothing was asked of it.
    pool_peer(&mut node, 2);

    node.tick(NOW + timeout);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![
            (PeerId(1), DisconnectReason::SyncRequestTimedOut),
            (PeerId(3), DisconnectReason::SyncRequestTimedOut)
        ]
    );
    assert_eq!(node.num_peers(), 1);
    assert!(node.is_synced());
}

#[test]
fn a_pending_block_is_forgotten_and_its_held_transactions_released() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    // One transaction that the pool refuses (a hole), one that never arrives.
    let (unplaceable, missing) = (transaction(1, 3, 2, 2, 100), transaction(2, 0, 2, 2, 100));
    let block = block_on(node.head().hash, &[&unplaceable, &missing], 1);
    announce(&mut node, peer, &block);
    node.handle_message(peer, txs_reply(&[&unplaceable]), NOW);
    node.drain_actions();
    assert!(
        node.pending().holds(unplaceable.tx_hash(TEST_NETWORK)),
        "held for the pending block"
    );
    assert!(
        !node.storage().has_tx(unplaceable.tx_hash(TEST_NETWORK)),
        "in memory only"
    );
    assert_eq!(
        node.metrics().held_bytes,
        u64::try_from(size_bytes(&unplaceable)).unwrap()
    );
    assert!(node.pending().contains(block.hash()));

    let forget = node.config().pending_forget_intervals * node.config().block_interval_secs;
    node.tick(NOW + forget);
    assert!(node.pending().contains(block.hash()));
    node.tick(NOW + forget + 1);
    assert!(node.pending().is_empty());
    assert!(!node.pending().holds(unplaceable.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().held_bytes, 0);
    assert!(!node.storage().has_tx(unplaceable.tx_hash(TEST_NETWORK)));
    // The block is handled as new if it comes back.
    announce(&mut node, peer, &block);
    assert!(node.pending().contains(block.hash()));
}

#[test]
fn a_header_sync_paused_behind_blocks_the_peer_announced_resumes_and_then_times_out() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    // A pool calls: the node builds templates until no call comes for a while.
    node.request_template(NOW);
    let config = node.config().clone();
    node.tick(NOW);
    node.drain_actions();
    let genesis = node.head().hash;
    connect_with_work(&mut node, 1, true, Work::from(u128::MAX));
    let peer = PeerId(1);

    // The peer announces as many blocks as its header backlog may hold and withholds a
    // transaction of the first, so all of them are pending.
    let withheld = transaction(1, 0, 2, 2, 100);
    let mut blocks = vec![block_on(genesis, &[&withheld], 1)];
    for nonce in 2..=u64::try_from(config.max_pending_headers_per_peer).unwrap() {
        let parent = blocks.last().expect("one block above").hash();
        blocks.push(block_on(parent, &[], nonce));
    }
    for block in &blocks {
        announce(&mut node, peer, block);
    }
    // It answers the header request with a full page of headers the node already holds.
    // Nothing is queued and the backlog is at its cap, so the header sync is paused with no
    // request in flight.
    let page: Vec<HeaderWithAuxPow> = blocks[..config.max_headers_per_reply]
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    let last_of_page = blocks[config.max_headers_per_reply - 1].hash();
    node.handle_message(peer, Message::Headers(page), NOW);
    assert_eq!(messages_to(&node.drain_actions(), peer), vec![]);
    assert!(node.peer(peer).unwrap().headers_paused);
    assert!(!node.is_synced());

    // The peer says nothing more. Its pending blocks are forgotten, the backlog is empty, and
    // the header sync resumes from the last header it sent.
    let forgotten_at = NOW + config.pending_forget_intervals * config.block_interval_secs + 1;
    node.tick(forgotten_at);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![last_of_page, genesis],
            stop_hash: None
        })]
    );
    assert!(!node.peer(peer).unwrap().headers_paused);

    // That request has a deadline like any other: the silent peer is dropped and the node
    // mines again.
    node.tick(forgotten_at + config.request_timeout_secs);
    let actions = node.drain_actions();
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::SyncRequestTimedOut)]
    );
    assert!(node.is_synced());
    assert_eq!(node.template().unwrap().parent_hash, node.head().hash);
}

// Fork choice and state validation (design §4.5 step 10, §4.6, §5.4).

#[test]
fn a_competing_block_is_relayed_stored_unvalidated_and_adopted_when_its_branch_is_heavier() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, first, &tx);
    let block_a = block_on(genesis, &[&tx], 1);
    announce(&mut node, first, &block_a);
    assert_eq!(node.head().hash, block_a.hash());
    assert_eq!(
        (
            node.metrics().blocks_connected,
            node.metrics().txs_connected
        ),
        (1, 1)
    );

    // A competitor at the same height spends the same nonce differently.
    let rival_tx = transaction(1, 0, 2, 3, 500);
    let rival = block_on(genesis, &[&rival_tx], 2);
    let actions = announce(&mut node, second, &rival);
    // Relayed on arrival to every other peer, though it is not on the node's chain.
    for peer in [first, observer] {
        assert_eq!(
            messages_to(&actions, peer),
            vec![Message::BlockAnnounce(rival.clone())]
        );
    }
    assert_eq!(node.pending().len(), 1);
    node.handle_message(second, txs_reply(&[&rival_tx]), NOW);
    let actions = node.drain_actions();
    // The service tells by this count that the message cost more than its signature.
    assert!(node.pending().is_empty());
    // Stored, not relayed again, and its state not looked at: the head and the state stay.
    assert!(node.chain().contains(rival.hash()));
    assert!(messages_to(&actions, first).is_empty());
    assert!(messages_to(&actions, observer).is_empty());
    assert_eq!(node.head().hash, block_a.hash());
    assert_eq!(balance(&node, 3), FUNDS);
    assert!(
        node.storage().has_tx(rival_tx.tx_hash(TEST_NETWORK)),
        "kept with its block"
    );
    assert!(
        !node.pool().contains(rival_tx.tx_hash(TEST_NETWORK)),
        "expired on our chain"
    );

    // A block on the competitor makes its branch heavier: revert, apply, validate.
    let child = block_on(rival.hash(), &[], 3);
    let actions = announce(&mut node, second, &child);
    assert_eq!(node.head().hash, child.hash());
    assert_eq!(head_changes(&actions).len(), 1);
    assert_eq!(node.metrics().reorgs, 1);
    // Our block and its transaction left the chain; the competitor, with its transaction,
    // and its empty child joined.
    assert_eq!(
        (
            node.metrics().blocks_disconnected,
            node.metrics().txs_disconnected
        ),
        (1, 1)
    );
    assert_eq!(
        (
            node.metrics().blocks_connected,
            node.metrics().txs_connected
        ),
        (3, 2)
    );
    // Both transactions, the reverted one too, by the one scheme that signs here. Each
    // offered 2 per unit of gas.
    let gas_connected = 2 * one_transfer_gas().0;
    assert_eq!(
        node.metrics().connected_by_signature_type,
        SignatureTypeTotals([
            TypeTotals::default(),
            TypeTotals {
                num_txs: 2,
                gas: GasAmount(gas_connected),
                fees: Amount(2 * u128::from(gas_connected)),
            },
            TypeTotals::default(),
            TypeTotals::default(),
            TypeTotals::default(),
        ])
    );
    assert_eq!(balance(&node, 1), FUNDS - 500 - 2 * gas());
    assert_eq!(balance(&node, 2), FUNDS, "the reverted payment is gone");
    assert_eq!(balance(&node, 3), FUNDS + 500);
    assert_eq!(balance(&node, PRODUCER), 2 * REWARD + 2 * gas());
    // The child was relayed on arrival, like the competitor before it: the switch sends
    // no block again.
    for peer in [first, observer] {
        assert_eq!(
            messages_to(&actions, peer),
            vec![Message::BlockAnnounce(child.clone())]
        );
    }
    // The reverted block's transaction is expired on the new chain: not in the pool, but
    // kept with its block, so a switch back needs nothing.
    assert!(node.pool().is_empty());
    assert!(node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));
}

#[test]
fn a_fork_that_fails_state_validation_is_abandoned_for_the_old_chain() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &tx);
    let block_a = block_on(genesis, &[&tx], 1);
    let block_b = block_on(block_a.hash(), &[], 2);
    announce(&mut node, peer, &block_a);
    announce(&mut node, peer, &block_b);
    let state_before = (
        balance(&node, 1),
        balance(&node, 2),
        balance(&node, PRODUCER),
    );

    // A side branch of three blocks whose second holds a transaction with a wrong nonce.
    let bad = transaction(3, 7, 2, 2, 100);
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[&bad], 12);
    let side_c = block_on(side_b.hash(), &[], 13);
    announce_fork(&mut node, peer, &[side_a.clone(), side_b.clone()]);
    node.handle_message(peer, txs_reply(&[&bad]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, block_b.hash(), "a tie stays");
    assert!(!node.chain().is_invalid(side_b.hash()), "not validated yet");

    let actions = announce(&mut node, peer, &side_c);
    // Reverted to genesis, applied the first side block, failed on the second, came back.
    assert_eq!(node.head().hash, block_b.hash());
    assert_eq!(
        (
            balance(&node, 1),
            balance(&node, 2),
            balance(&node, PRODUCER)
        ),
        state_before
    );
    assert!(node.chain().is_invalid(side_b.hash()));
    assert!(node.chain().is_invalid(side_c.hash()));
    assert!(!node.chain().is_invalid(side_a.hash()));
    let forks = node.chain().forks(None);
    assert_eq!(forks.head.hash, block_b.hash());
    assert_eq!(forks.blocks.len(), 1);
    assert_eq!(forks.blocks[0].hash, side_a.hash());
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(node.metrics().reorgs, 0);
    assert!(disconnects(&actions).is_empty() && bans(&actions).is_empty());
    assert!(node.chain().is_on_main_chain(block_a.hash()));
    assert!(
        node.pool().is_empty(),
        "the old chain's transaction is included again"
    );

    // The invalid branch is never tried again: a fourth block on it is refused.
    let side_d = block_on(side_c.hash(), &[], 14);
    assert!(announce(&mut node, peer, &side_d).is_empty());
    assert_eq!(node.head().hash, block_b.hash());
}

#[test]
fn test_a_failed_switch_keeps_the_first_seen_head_and_its_candidate_signatures() {
    let mut node = node_with_two_owner_keys(1);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first_seen = block_on(genesis, &[], 1);
    announce(&mut node, peer, &first_seen);
    let original = transaction(1, 0, 10, 2, 5);
    deliver(&mut node, peer, &original);
    let candidate = node.request_candidate(address(50), NOW + 1).unwrap();

    let alternate = signed_by(2, original.body.clone());
    let competitor = block_on(genesis, &[&alternate], 11);
    announce(&mut node, peer, &competitor);
    node.handle_message(peer, txs_reply(&[&alternate]), NOW);
    assert_eq!(node.head().hash, first_seen.hash(), "a tie stays");

    // A block on the competitor gives its branch more work, so the node switches: it applies
    // the competitor, and the block on it fails (a nonce the account does not have).
    let bad = transaction(1, 9, 2, 2, 100);
    let invalid = block_on(competitor.hash(), &[&bad], 12);
    announce(&mut node, peer, &invalid);
    node.handle_message(peer, txs_reply(&[&bad]), NOW);
    node.drain_actions();
    assert!(node.chain().is_invalid(invalid.hash()));
    assert!(!node.chain().is_invalid(competitor.hash()));
    // What is left of the branch ties with the block the node stood on: it goes back to it,
    // since only strictly more work moves it.
    assert_eq!(node.head().hash, first_seen.hash());
    assert!(node.chain().is_on_main_chain(first_seen.hash()));
    assert!(!node.chain().is_on_main_chain(competitor.hash()));
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(node.metrics().reorgs, 0);

    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW + 2),
        Ok(candidate.block_hash)
    );
    assert_eq!(
        node.block_transactions(candidate.block_hash),
        Some(vec![original])
    );
}

#[test]
fn fork_choice_searches_the_stored_blocks_only_at_startup() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    // Extensions of the head, a block that ties with it, and a branch that becomes heavier:
    // each time, the block just stored is the only one that can beat the head.
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    let tie = block_on(first.hash(), &[], 3);
    let heavier = block_on(tie.hash(), &[], 4);
    for (block, head_after) in [
        (&first, first.hash()),
        (&second, second.hash()),
        (&tie, second.hash()),
        (&heavier, heavier.hash()),
    ] {
        announce(&mut node, peer, block);
        assert_eq!(node.head().hash, head_after);
    }
    assert_eq!(node.metrics().reorgs, 1);
    // The one search was at startup.
    assert_eq!(node.metrics().stored_block_scans, 1);

    // A branch from genesis that ties with the chain at three blocks, then a fourth block
    // that fails state validation (a nonce its account does not have). The switch fails
    // part of the way and the node is back where it stood, with no search: nothing stored
    // had more work than the block it stood on, and a tie goes to that block.
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    let side_c = block_on(side_b.hash(), &[], 13);
    let bad = transaction(1, 9, 2, 2, 100);
    let invalid = block_on(side_c.hash(), &[&bad], 14);
    announce_fork(
        &mut node,
        peer,
        &[side_a, side_b, side_c.clone(), invalid.clone()],
    );
    node.handle_message(peer, txs_reply(&[&bad]), NOW);
    node.drain_actions();
    assert!(node.chain().is_invalid(invalid.hash()));
    assert_eq!(node.head().hash, heavier.hash());
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(node.metrics().stored_block_scans, 1);

    // A restart finds the head immediately. Even a failed switch after that needs no scan.
    let mut node: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(node.metrics().stored_block_scans, 1);
    node.drain_actions();
    let peer = pool_peer(&mut node, 1);
    let wrong_gas_block = block_with_gas(side_c.hash(), &[], 15, 1);
    announce(&mut node, peer, &wrong_gas_block);
    assert!(node.chain().is_invalid(wrong_gas_block.hash()));
    assert_eq!(node.head().hash, heavier.hash());
    assert_eq!(node.metrics().stored_block_scans, 1);

    let next = block_on(heavier.hash(), &[], 5);
    let after = block_on(next.hash(), &[], 6);
    announce(&mut node, peer, &next);
    announce(&mut node, peer, &after);
    assert_eq!(node.head().hash, after.hash());
    assert_eq!(node.metrics().stored_block_scans, 1);
}

#[test]
fn a_valid_block_reaches_every_peer_though_an_invalid_one_came_first_at_its_height() {
    let mut node = new_node();
    let (first, second, observer) = (
        pool_peer(&mut node, 1),
        pool_peer(&mut node, 2),
        plain_peer(&mut node, 3),
    );
    let bad = transaction(1, 9, 2, 2, 100);
    let invalid = block_on(node.head().hash, &[&bad], 1);
    let actions = announce(&mut node, first, &invalid);
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::BlockAnnounce(invalid.clone())],
        "relayed before validation"
    );
    node.handle_message(first, txs_reply(&[&bad]), NOW);
    node.drain_actions();
    assert!(node.chain().is_invalid(invalid.hash()));

    // The valid competitor is relayed on arrival too, to every peer that lacks it.
    let valid = block_on(node.head().hash, &[], 2);
    let actions = announce(&mut node, second, &valid);
    assert_eq!(node.head().hash, valid.hash());
    assert_eq!(
        messages_to(&actions, first),
        vec![Message::BlockAnnounce(valid.clone())]
    );
    assert_eq!(
        messages_to(&actions, observer),
        vec![Message::BlockAnnounce(valid)]
    );
}

#[test]
fn a_block_of_a_fork_with_less_work_is_relayed_and_kept_as_a_header_alone() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=2);
    assert_eq!(node.head().hash, head);
    node.drain_actions();

    // A block on genesis, with a transaction the node does not hold: one block of work
    // against the chain's two.
    let tx = transaction(1, 0, 2, 2, 100);
    let side = block_on(genesis, &[&tx], 11);
    let actions = announce(&mut node, first, &side);
    // Its header is relayed to the other peer, without the list; nothing is asked of the
    // announcer.
    assert_eq!(
        actions,
        vec![Action::Send {
            peer: second,
            message: header_announce(&side)
        }]
    );
    assert!(node.pending().is_empty());
    assert_eq!(
        node.storage().header(side.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
    assert_eq!(
        node.storage().aux_pow(side.hash()),
        Some(*side.aux_pow.clone())
    );
    assert_eq!(node.storage().block_txs(side.hash()), None);
    assert!(!node.storage().has_tx(tx.tx_hash(TEST_NETWORK)));

    // Announced again, by the other peer: known, and relayed to nobody.
    assert_eq!(announce(&mut node, second, &side), vec![]);
    // The node has no list of it to serve.
    node.handle_message(second, Message::GetBlockTxHashes(vec![side.hash()]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![],
            not_found: vec![side.hash()]
        })]
    );

    // The header outlives a restart.
    let node: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(node.head().hash, head);
    assert_eq!(
        node.chain().get(side.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
}

#[test]
fn a_fork_that_reaches_the_work_of_the_chain_is_fetched_from_its_announcer_lowest_block_first() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=2);
    let tx = transaction(1, 0, 2, 2, 100);
    let side_a = block_on(genesis, &[&tx], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    let side_c = block_on(side_b.hash(), &[], 13);
    announce(&mut node, first, &side_a);

    // The second block of the fork gives it the chain's work: its header is relayed, without
    // the list while the node lacks the block under it, and the lists of both are asked of
    // its announcer, not of the first block's.
    let actions = announce(&mut node, second, &side_b);
    assert_eq!(messages_to(&actions, first), vec![header_announce(&side_b)]);
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::GetBlockTxHashes(vec![
            side_a.hash(),
            side_b.hash()
        ])]
    );
    node.handle_message(
        second,
        tx_hashes_reply(&[side_a.clone(), side_b.clone()]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![listed_request(&[&tx])]
    );
    node.handle_message(second, txs_reply(&[&tx]), NOW);
    node.drain_actions();
    for block in [&side_a, &side_b] {
        assert_eq!(
            node.storage().header(block.hash()).unwrap().status,
            BlockStatus::Stored
        );
    }
    assert_eq!(node.head().hash, head, "a tie stays");

    // One more block and the fork has more work: its blocks are held, so the node moves.
    announce(&mut node, second, &side_c);
    assert_eq!(node.head().hash, side_c.hash());
    assert_eq!(balance(&node, 2), FUNDS + 100);
}

#[test]
fn a_fork_whose_relay_is_still_fetching_its_lists_is_asked_again_and_followed() {
    let mut node = new_node();
    let (first, relay) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    announce_empty_fork(&mut node, first, genesis, 1..=2);
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    let side_c = block_on(side_b.hash(), &[], 13);

    // The relay pushes each header of the fork as it gets it, before the block's list.
    node.handle_message(relay, header_announce(&side_a), NOW);
    assert_eq!(messages_to(&node.drain_actions(), relay), vec![]);
    node.handle_message(relay, header_announce(&side_b), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), relay),
        vec![Message::GetBlockTxHashes(vec![
            side_a.hash(),
            side_b.hash()
        ])]
    );
    // It holds neither list yet. The fork stays queued: no header sync starts over.
    node.handle_message(
        relay,
        Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![],
            not_found: vec![side_a.hash(), side_b.hash()],
        }),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![]);

    // Asked again after the wait, it holds the first list alone.
    let retry_wait_secs = TX_LIST_RETRY_WAIT_SECS;
    node.tick(NOW + retry_wait_secs);
    assert_eq!(
        messages_to(&node.drain_actions(), relay),
        vec![Message::GetBlockTxHashes(vec![
            side_a.hash(),
            side_b.hash()
        ])]
    );
    node.handle_message(
        relay,
        Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![BlockTxHashes {
                block_hash: side_a.hash(),
                tx_list: vec![],
            }],
            not_found: vec![side_b.hash()],
        }),
        NOW + retry_wait_secs,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        node.storage().header(side_a.hash()).unwrap().status,
        BlockStatus::Stored
    );

    // Then the second, and the node holds the fork.
    node.tick(NOW + 2 * retry_wait_secs);
    assert_eq!(
        messages_to(&node.drain_actions(), relay),
        vec![Message::GetBlockTxHashes(vec![side_b.hash()])]
    );
    node.handle_message(
        relay,
        tx_hashes_reply(std::slice::from_ref(&side_b)),
        NOW + 2 * retry_wait_secs,
    );
    node.drain_actions();
    assert_eq!(
        node.storage().header(side_b.hash()).unwrap().status,
        BlockStatus::Stored
    );
    assert!(node.is_synced());

    // One more block and the fork has more work: the node moves to it.
    announce(&mut node, relay, &side_c);
    assert_eq!(node.head().hash, side_c.hash());
}

#[test]
fn a_fork_that_fell_behind_the_chain_is_not_asked_for_again() {
    let mut node = new_node();
    let (first, relay) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=1);
    // A block with the work of the chain, which its relay does not hold the list of.
    let side = block_on(genesis, &[], 11);
    node.handle_message(relay, header_announce(&side), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), relay),
        vec![Message::GetBlockTxHashes(vec![side.hash()])]
    );
    // The chain grows before the relay answers.
    announce_empty_fork(&mut node, first, head, 2..=2);
    node.handle_message(
        relay,
        Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![],
            not_found: vec![side.hash()],
        }),
        NOW,
    );
    node.tick(NOW + TX_LIST_RETRY_WAIT_SECS);
    assert_eq!(messages_to(&node.drain_actions(), relay), vec![]);
    assert!(node.is_synced());
}

#[test]
fn a_block_past_its_announcers_cap_of_pending_blocks_is_relayed_as_a_header_alone() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_pending_blocks_per_peer = 1;
    let mut node = node_with(config);
    let (announcer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    // A block that stays pending for a transaction: the node keeps its list and relays it.
    let tx = transaction(1, 0, 2, 2, 100);
    let kept = block_on(genesis, &[&tx], 1);
    let actions = announce(&mut node, announcer, &kept);
    assert_eq!(
        messages_to(&actions, other),
        vec![Message::BlockAnnounce(kept.clone())]
    );
    assert!(node.pending().contains(kept.hash()));

    // One more from the same peer is past its cap: the node keeps no list of it to serve,
    // and relays its header alone.
    let other_tx = transaction(2, 0, 2, 3, 100);
    let dropped = block_on(genesis, &[&other_tx], 2);
    let actions = announce(&mut node, announcer, &dropped);
    assert_eq!(
        messages_to(&actions, other),
        vec![header_announce(&dropped)]
    );
    assert!(!node.pending().contains(dropped.hash()));
    node.handle_message(other, Message::GetBlockTxHashes(vec![dropped.hash()]), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), other),
        vec![Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![],
            not_found: vec![dropped.hash()]
        })]
    );
}

#[test]
fn a_block_announced_again_over_its_held_header_keeps_the_proof_of_work_that_was_checked() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_pending_blocks_per_peer = 1;
    let mut node = node_with(config);
    let (announcer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    announce(&mut node, announcer, &block_on(genesis, &[&tx], 1));
    // Past its announcer's cap of pending blocks: the header is held, its proof checked.
    let other_tx = transaction(2, 0, 2, 3, 100);
    let block = block_on(genesis, &[&other_tx], 2);
    announce(&mut node, announcer, &block);
    assert!(!node.pending().contains(block.hash()));

    // Another peer announces the block with a proof that proves nothing.
    let mut forged = block.clone();
    forged.aux_pow.bitcoin_header = [0; BITCOIN_HEADER_BYTES];
    assert_ne!(forged.aux_pow, block.aux_pow);
    announce(&mut node, other, &forged);

    // The block is fetched, with the proof that was checked, which is the one stored.
    assert_eq!(
        node.pending().get(block.hash()).unwrap().aux_pow,
        block.aux_pow
    );
    node.handle_message(other, txs_reply(&[&other_tx]), NOW);
    assert_eq!(
        node.storage().header(block.hash()).unwrap().status,
        BlockStatus::Stored
    );
    assert_eq!(
        node.storage().aux_pow(block.hash()),
        Some(*block.aux_pow.clone())
    );
}

#[test]
fn the_lists_of_queued_headers_are_asked_for_no_more_once_the_head_has_more_work() {
    let mut node = new_node();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    announce(&mut node, peer, &first);
    // A fork that ties the chain, then passes it: the list of its first block is asked for,
    // and its second header waits behind that request.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    node.handle_message(forker, header_announce(&fork_first), NOW);
    node.handle_message(forker, header_announce(&fork_second), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![fork_first.hash()])]
    );
    // The node's chain grows past the fork meanwhile.
    announce_empty_fork(&mut node, peer, first.hash(), 2..=3);
    node.drain_actions();

    // The reply comes: the header that waited is of a chain with less work now.
    node.handle_message(
        forker,
        tx_hashes_reply(std::slice::from_ref(&fork_first)),
        NOW,
    );
    assert_eq!(messages_to(&node.drain_actions(), forker), vec![]);
    assert!(node.peer(forker).unwrap().header_queue.is_empty());
    assert_eq!(
        node.chain().get(fork_second.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
}

#[test]
fn a_queue_of_two_chains_loses_only_the_headers_of_the_one_the_head_passed() {
    let mut node = new_node();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let second = announce_empty_fork(&mut node, peer, genesis, 1..=2);
    node.drain_actions();
    // One peer's queue, behind a request for the next block of the node's chain: the block
    // after it, then a fork from genesis that ties the chain.
    let third = block_on(second, &[], 3);
    let fourth = block_on(third.hash(), &[], 4);
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    for block in [&third, &fourth, &fork_first, &fork_second] {
        node.handle_message(forker, header_announce(block), NOW);
    }
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![third.hash()])]
    );
    assert_eq!(node.peer(forker).unwrap().header_queue.len(), 3);

    // The third block is stored: the fork has less work now, and the chain's own next block
    // is asked for.
    node.handle_message(forker, tx_hashes_reply(std::slice::from_ref(&third)), NOW);
    assert_eq!(node.head().hash, third.hash());
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![fourth.hash()])]
    );
    assert!(node.peer(forker).unwrap().header_queue.is_empty());
}

#[test]
fn a_list_asked_for_again_is_not_of_a_chain_the_head_passed_while_it_was_asked_for() {
    let mut node = new_node();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let second = announce_empty_fork(&mut node, peer, genesis, 1..=2);
    node.drain_actions();
    // The lists of a fork that ties the chain are asked for, and the next two blocks of the
    // node's chain wait behind that request.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    let third = block_on(second, &[], 3);
    let fourth = block_on(third.hash(), &[], 4);
    for block in [&fork_first, &fork_second, &third, &fourth] {
        node.handle_message(forker, header_announce(block), NOW);
    }
    let fork = vec![fork_first.hash(), fork_second.hash()];
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(fork.clone())]
    );
    // The peer lacks the fork's lists once, and is asked again.
    let lacks_the_fork = BlockTxHashesReply {
        blocks: vec![],
        not_found: fork.clone(),
    };
    node.handle_message(forker, Message::BlockTxHashes(lacks_the_fork), NOW);
    let asked_again_at = NOW + TX_LIST_RETRY_WAIT_SECS;
    node.tick(asked_again_at);
    let all_queued = vec![fork[0], fork[1], third.hash(), fourth.hash()];
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(all_queued.clone())]
    );
    assert_eq!(node.peer(forker).unwrap().bad_points, 1);
    // The node's chain passes the fork, from another peer, and the queue is looked through
    // while the fork's lists are still asked for.
    announce(&mut node, peer, &third);
    assert_eq!(node.head().hash, third.hash());
    node.tick(asked_again_at);
    node.drain_actions();

    // The peer lacks them again: they are not asked for again, the rest is, and the retry
    // counted for the fork does not count against the rest.
    let lacks_them_all = BlockTxHashesReply {
        blocks: vec![],
        not_found: all_queued,
    };
    node.handle_message(
        forker,
        Message::BlockTxHashes(lacks_them_all),
        asked_again_at,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![third.hash(), fourth.hash()])]
    );
    assert_eq!(node.peer(forker).unwrap().bad_points, 1);
}

#[test]
fn a_chain_queued_after_one_the_head_passed_does_not_wait_out_that_one_s_retry() {
    let mut node = new_node();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let second = announce_empty_fork(&mut node, peer, genesis, 1..=2);
    node.drain_actions();
    // The lists of a fork that ties the chain are asked for and missing: a retry waits.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    for block in [&fork_first, &fork_second] {
        node.handle_message(forker, header_announce(block), NOW);
    }
    let lacks_the_fork = BlockTxHashesReply {
        blocks: vec![],
        not_found: vec![fork_first.hash(), fork_second.hash()],
    };
    node.handle_message(forker, Message::BlockTxHashes(lacks_the_fork), NOW);
    assert_eq!(node.peer(forker).unwrap().bad_points, 1);
    node.drain_actions();

    // The node's chain passes the fork. The peer then announces the header after the head:
    // its list is asked for at once, with no retry counted.
    let third = block_on(second, &[], 3);
    announce(&mut node, peer, &third);
    node.drain_actions();
    let fourth = block_on(third.hash(), &[], 4);
    node.handle_message(forker, header_announce(&fourth), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![fourth.hash()])]
    );
    assert_eq!(node.peer(forker).unwrap().bad_points, 1);
}

#[test]
fn an_announced_header_of_a_fork_with_less_work_is_stored_and_relayed_once_without_a_list() {
    let mut node = new_node();
    let (first, second) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=2);
    let side = block_on(genesis, &[], 11);

    node.handle_message(first, header_announce(&side), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: second,
            message: header_announce(&side)
        }]
    );
    assert_eq!(
        node.storage().header(side.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
    assert_eq!(
        node.storage().aux_pow(side.hash()),
        Some(*side.aux_pow.clone())
    );

    // Announced again, by the other peer: known, relayed to nobody, and nothing is asked.
    node.handle_message(second, header_announce(&side), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.head().hash, head);
}

#[test]
fn an_announced_header_with_the_work_of_the_chain_has_its_list_asked_of_each_announcer() {
    let mut node = new_node();
    let peers = [1, 2, 3].map(|id| pool_peer(&mut node, id));
    let [first, second, third] = peers;
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=1);
    // A block with the work of the chain: a tie.
    let tx = transaction(1, 0, 2, 2, 100);
    let rival = block_on(genesis, &[&tx], 11);

    node.handle_message(second, header_announce(&rival), NOW);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, first), vec![header_announce(&rival)]);
    assert_eq!(messages_to(&actions, third), vec![header_announce(&rival)]);
    let asks = vec![Message::GetBlockTxHashes(vec![rival.hash()])];
    assert_eq!(messages_to(&actions, second), asks);

    // Another peer that announces the header is one more source of the list.
    node.handle_message(third, header_announce(&rival), NOW);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, third), asks);
    assert_eq!(messages_to(&actions, first), vec![]);
    assert_eq!(messages_to(&actions, second), vec![]);

    node.handle_message(second, tx_hashes_reply(std::slice::from_ref(&rival)), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), second),
        vec![listed_request(&[&tx])]
    );
    node.handle_message(second, txs_reply(&[&tx]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(rival.hash()).unwrap().status,
        BlockStatus::Stored
    );
    assert_eq!(node.head().hash, head, "a tie stays");
}

#[test]
fn an_announced_header_is_held_to_its_proof_of_work_with_and_without_its_parent() {
    for parent in [None, Some(BlockHash::from([7; 32]))] {
        let mut node = new_node();
        let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
        let block = block_on(parent.unwrap_or(node.head().hash), &[], 1);
        let forged = RelayedBlock {
            aux_pow: block_on(BlockHash::from([8; 32]), &[], 2).aux_pow,
            ..block
        };
        node.handle_message(peer, header_announce(&forged), NOW);
        let actions = node.drain_actions();
        assert_eq!(
            disconnects(&actions),
            vec![(peer, DisconnectReason::InvalidProofOfWork)]
        );
        assert_eq!(messages_to(&actions, other), vec![]);
        assert!(!node.chain().contains(forged.hash()));
    }
}

#[test]
fn an_announced_header_with_an_unknown_parent_starts_a_header_request_up_to_it() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let orphan = block_on(BlockHash::from([7; 32]), &[], 1);
    node.handle_message(peer, header_announce(&orphan), NOW);
    let actions = node.drain_actions();
    // Never relayed before its parent is held.
    assert_eq!(messages_to(&actions, other), vec![]);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(orphan.hash()),
        })]
    );
    assert!(!node.chain().contains(orphan.hash()));
}

#[test]
fn a_block_announced_with_a_gap_under_it_is_relayed_as_a_header_once_the_gap_is_filled() {
    let mut node = new_node();
    let first = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=3);
    let source = pool_peer(&mut node, 2);
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);

    let actions = announce(&mut node, source, &side_b);
    assert_eq!(messages_to(&actions, first), vec![]);
    assert_eq!(
        messages_to(&actions, source),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(side_b.hash())
        })]
    );
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(side_a.header),
            with_aux_pow(side_b.header),
        ]),
        NOW,
    );
    let actions = node.drain_actions();
    // The announced block alone: a peer that lacks the header under it asks for it.
    assert_eq!(messages_to(&actions, first), vec![header_announce(&side_b)]);
    // The fork has less work than the chain: nothing more is asked of its announcer.
    assert_eq!(messages_to(&actions, source), vec![]);
    assert_eq!(node.head().hash, head);
}

#[test]
fn synced_headers_of_a_chain_with_less_work_are_stored_and_their_lists_are_not_asked_for() {
    let mut node = new_node();
    let first = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let head = announce_empty_fork(&mut node, first, genesis, 1..=2);
    let side = block_on(genesis, &[], 11);

    // The peer claims the work of one block on genesis, less than the chain's: it is not
    // asked for headers. It announces a block the node cannot link, and is.
    connect_with_work(&mut node, 2, true, Work::from(2));
    let source = PeerId(2);
    let orphan = block_on(BlockHash::from([7; 32]), &[], 12);
    assert_eq!(
        messages_to(&announce(&mut node, source, &orphan), source),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(orphan.hash())
        })]
    );
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(side.header)]),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(messages_to(&actions, source), vec![]);
    assert_eq!(
        messages_to(&actions, first),
        vec![],
        "a synced header is not relayed"
    );
    assert_eq!(
        node.storage().header(side.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
    assert_eq!(node.head().hash, head);
    assert!(node.is_synced());
}

/// The arrival this node recorded of a header it holds.
fn arrival_of<S: Storage, R: ConsensusRules>(node: &Node<S, R>, block_hash: BlockHash) -> Arrival {
    node.chain().get(block_hash).unwrap().arrival
}

#[test]
fn a_header_announced_without_its_list_is_live_and_one_that_filled_a_gap_is_synced() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    announce_empty_fork(&mut node, peer, genesis, 1..=3);
    let side_a = block_on(genesis, &[], 11);
    node.handle_message(peer, header_announce(&side_a), NOW + 5);
    assert_eq!(
        arrival_of(&node, side_a.hash()),
        Arrival {
            time_secs: NOW + 5,
            source: ArrivalSource::Live,
        }
    );

    // A header announced before the one under it is held comes in the listing asked for.
    let side_b = block_on(side_a.hash(), &[], 12);
    let side_c = block_on(side_b.hash(), &[], 13);
    node.handle_message(peer, header_announce(&side_c), NOW + 6);
    node.handle_message(
        peer,
        Message::Headers(vec![
            with_aux_pow(side_b.header),
            with_aux_pow(side_c.header),
        ]),
        NOW + 7,
    );
    assert_eq!(
        arrival_of(&node, side_c.hash()),
        Arrival {
            time_secs: NOW + 7,
            source: ArrivalSource::Synced,
        }
    );
}

#[test]
fn an_announced_header_is_live_at_the_time_it_came_and_keeps_that_when_its_block_is_stored() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    assert_eq!(arrival_of(&node, genesis), Arrival::GENESIS);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(genesis, &[&tx], 1);
    node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW + 5);
    let live = Arrival {
        time_secs: NOW + 5,
        source: ArrivalSource::Live,
    };
    assert_eq!(node.pending().len(), 1);
    assert_eq!(arrival_of(&node, block.hash()), live);
    assert_eq!(node.chain().get(block.hash()).unwrap().validated_secs, None);

    // The transaction comes later: the block is stored, and its time is the header's.
    node.handle_message(peer, txs_reply(&[&tx]), NOW + 20);
    assert_eq!(node.head().hash, block.hash());
    let stored = *node.chain().get(block.hash()).unwrap();
    assert_eq!(stored.status, BlockStatus::Stored);
    assert_eq!(stored.arrival, live);
    // Validated when the transaction came.
    assert_eq!(stored.validated_secs, Some(NOW + 20));
    assert_eq!(node.storage().header(block.hash()), Some(stored));

    // It outlives a restart.
    let node: TestNode = Node::new(
        node.config().clone(),
        node.into_storage(),
        rules(),
        NOW + 30,
    )
    .unwrap();
    assert_eq!(arrival_of(&node, block.hash()), live);
}

#[test]
fn a_header_that_came_in_reply_to_a_request_is_synced_and_stays_so_when_announced() {
    let mut node = new_node();
    let genesis = node.head().hash;
    connect_with_work(&mut node, 1, true, Work::from(4));
    let peer = PeerId(1);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(genesis, &[&tx], 1);
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW + 7,
    );
    let synced = Arrival {
        time_secs: NOW + 7,
        source: ArrivalSource::Synced,
    };
    assert_eq!(arrival_of(&node, block.hash()), synced);
    // Announced afterwards, and its transaction fetched: the first arrival stands.
    node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW + 9);
    node.handle_message(peer, txs_reply(&[&tx]), NOW + 10);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(arrival_of(&node, block.hash()), synced);
}

#[test]
fn a_header_stored_when_the_clock_stepped_back_takes_the_time_of_its_parent() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let parent = block_on(node.head().hash, &[], 1);
    let child = block_on(parent.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(parent.clone()), NOW + 5);
    node.handle_message(peer, Message::BlockAnnounce(child.clone()), NOW + 1);
    assert_eq!(arrival_of(&node, parent.hash()).time_secs, NOW + 5);
    // Validated no earlier than it arrived.
    assert_eq!(
        node.chain().get(child.hash()).unwrap().validated_secs,
        Some(NOW + 5)
    );
    assert_eq!(
        arrival_of(&node, child.hash()),
        Arrival {
            time_secs: NOW + 5,
            source: ArrivalSource::Live
        }
    );
}

#[test]
fn a_block_mined_here_is_live_at_the_time_its_proof_came() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let candidate = mine_candidate(&mut node, address(PRODUCER), NOW + 3);
    assert_eq!(
        arrival_of(&node, candidate.block_hash),
        Arrival {
            time_secs: NOW + 3,
            source: ArrivalSource::Live
        }
    );
}

/// A node whose finality windows have `D` = 100 and `L` = 10: a block whose first child
/// arrives at `NOW` + 10 has its window start at + 110, pin at + 120 and end at + 130.
fn node_with_finality_windows() -> TestNode {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.finality = Some(FinalityParams::new(100, 10).unwrap());
    node_with(config)
}

#[test]
fn a_node_pins_and_finalizes_the_chain_it_follows_and_stores_what_it_decided() {
    assert_eq!(new_node().finality_state(), None);
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    assert_eq!(node.head().hash, second.hash());

    node.tick(NOW + 119);
    assert_eq!(
        node.finality_state(),
        Some(&FinalityState::at_genesis(genesis))
    );
    assert_eq!(node.storage().finality_state(), None);

    node.tick(NOW + 120);
    let pinned = FinalityState {
        decided: first.hash(),
        last_final: genesis,
        first_locked: None,
        pending_pins: VecDeque::from([PendingPin {
            root: genesis,
            pinned: first.hash(),
            start_secs: NOW + 110,
        }]),
        halted_start_secs: None,
    };
    assert_eq!(node.finality_state(), Some(&pinned));
    assert_eq!(node.storage().finality_state(), Some(pinned));

    node.tick(NOW + 130);
    let decided = FinalityState {
        decided: first.hash(),
        last_final: first.hash(),
        first_locked: None,
        pending_pins: VecDeque::new(),
        halted_start_secs: None,
    };
    assert_eq!(node.finality_state(), Some(&decided));
    assert_eq!(node.storage().finality_state(), Some(decided));
}

#[test]
fn the_window_of_a_block_opens_when_its_first_child_header_arrives() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let tx = transaction(1, 0, 2, 2, 100);
    let first = block_on(genesis, &[&tx], 1);
    // The header comes at + 10 and the transaction at + 20: validated then, before the start.
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, txs_reply(&[&tx]), NOW + 20);
    assert_eq!(node.head().hash, first.hash());
    node.tick(NOW + 119);
    assert_eq!(
        node.finality_state(),
        Some(&FinalityState::at_genesis(genesis))
    );
    // A window from the validation would pin at + 130.
    node.tick(NOW + 120);
    assert_eq!(
        node.finality_state().unwrap().pending_pins,
        VecDeque::from([PendingPin {
            root: genesis,
            pinned: first.hash(),
            start_secs: NOW + 110,
        }])
    );
    node.tick(NOW + 130);
    assert_eq!(node.finality_state().unwrap().last_final, first.hash());
}

#[test]
fn a_node_does_not_leave_a_pinned_block_for_a_chain_with_more_work_and_locks_the_block() {
    let mut node = node_with_finality_windows();
    let (peer, observer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    node.drain_actions();

    // A fork from genesis that grows past the chain's work after the pin. Its headers are
    // stored and relayed, without their lists; its transactions are not asked for, and the
    // head stays.
    let mut parent = genesis;
    let mut fork = Vec::new();
    for salt in 11..=13 {
        let block = block_on(parent, &[], salt);
        parent = block.hash();
        node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW + 121);
        let actions = node.drain_actions();
        assert_eq!(messages_to(&actions, peer), vec![]);
        assert_eq!(
            messages_to(&actions, observer),
            vec![header_announce(&block)]
        );
        fork.push(block);
    }
    assert!(node.chain().get(parent).unwrap().total_work > node.head().total_work);
    assert_eq!(node.head().hash, second.hash());
    assert!(node.pending().is_empty());
    for block in &fork {
        assert_eq!(
            node.chain().get(block.hash()).unwrap().status,
            BlockStatus::HeaderOnly
        );
    }

    // At the end of the window the fork has more work than the candidate had at the start:
    // the pinned block is locked, not final.
    node.tick(NOW + 130);
    let state = node.finality_state().unwrap();
    assert_eq!(state.last_final, genesis);
    assert_eq!(
        state.first_locked,
        Some(FirstLock {
            block: first.hash(),
            reason: LockReason::RivalWork {
                rival: fork[0].hash(),
            },
        })
    );
    assert_eq!(node.head().hash, second.hash());
}

/// A node with finality windows, and its peers 1 and 2, whose first block is final: the
/// node is on two blocks, announced by peer 1, and the window of the first ended clean at
/// `NOW` + 130. Returns the node and the two blocks. `max_headers_per_reply` is 2.
fn node_with_a_final_block() -> (TestNode, RelayedBlock, RelayedBlock) {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.finality = Some(FinalityParams::new(100, 10).unwrap());
    config.max_headers_per_reply = 2;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    pool_peer(&mut node, 2);
    let first = block_on(node.head().hash, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.tick(NOW + 120);
    node.tick(NOW + 130);
    assert_eq!(node.finality_state().unwrap().last_final, first.hash());
    assert_eq!(node.head().hash, second.hash());
    node.drain_actions();
    (node, first, second)
}

#[test]
fn a_header_is_taken_only_if_its_chain_passes_through_the_last_final_block() {
    let (mut node, first, _) = node_with_a_final_block();
    let (peer, observer) = (PeerId(1), PeerId(2));
    let genesis = node.chain().genesis_hash();

    // A fork from the last final block: stored and relayed.
    let at_floor = block_on(first.hash(), &[], 21);
    node.handle_message(peer, header_announce(&at_floor), NOW + 131);
    assert_eq!(
        messages_to(&node.drain_actions(), observer),
        vec![header_announce(&at_floor)]
    );
    assert_eq!(
        node.storage().header(at_floor.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );

    // A fork from the block below it, as a header and as a block: not stored, not relayed,
    // and nothing is held against the peer.
    let below = block_on(genesis, &[], 22);
    for message in [
        header_announce(&below),
        Message::BlockAnnounce(below.clone()),
    ] {
        node.handle_message(peer, message, NOW + 131);
        assert_eq!(node.drain_actions(), vec![]);
        assert!(!node.chain().contains(below.hash()));
        assert_eq!(node.storage().header(below.hash()), None);
        assert_eq!(node.score(ip(1), NOW + 131), 0);
    }

    // A node started on what it stored refuses the same header.
    let mut node: TestNode = Node::new(
        node.config().clone(),
        node.into_storage(),
        rules(),
        NOW + 131,
    )
    .unwrap();
    let peer = pool_peer(&mut node, 1);
    node.drain_actions();
    node.handle_message(peer, header_announce(&below), NOW + 131);
    assert_eq!(node.drain_actions(), vec![]);
    assert!(!node.chain().contains(below.hash()));
}

#[test]
fn a_listing_that_hangs_below_the_last_final_block_ends_the_sync_with_no_fault() {
    let (mut node, _, _) = node_with_a_final_block();
    let genesis = node.chain().genesis_hash();
    // A peer that claims more work than the node holds is asked for its headers.
    let asked = connect_with_work(&mut node, 3, true, Work::from(100));
    let source = PeerId(3);
    assert!(
        messages_to(&asked, source)
            .iter()
            .any(|message| matches!(message, Message::GetHeaders(_)))
    );
    assert!(!node.is_synced());

    // A full page from genesis: nothing of it is stored, no further page is asked for, and
    // the peer is not held to the work it claimed.
    let fork_first = block_on(genesis, &[], 31);
    let fork_second = block_on(fork_first.hash(), &[], 32);
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(fork_first.header),
            with_aux_pow(fork_second.header),
        ]),
        NOW + 131,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert!(!node.chain().contains(fork_first.hash()));
    assert_eq!(node.score(ip(3), NOW + 131), 0);
    assert!(node.is_synced());
}

#[test]
fn an_announced_block_whose_listing_the_last_final_block_cuts_costs_a_point() {
    let (mut node, _, _) = node_with_a_final_block();
    let peer = PeerId(1);
    let genesis = node.chain().genesis_hash();
    let fork_first = block_on(genesis, &[], 31);
    let orphan = block_on(fork_first.hash(), &[], 32);
    node.handle_message(peer, Message::BlockAnnounce(orphan.clone()), NOW + 131);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(orphan.hash()),
        })]
    );
    // The node cuts the listing at a header it does not check, so the listing did not reach
    // the announced block: that costs the point it costs when the peer ends it (design §2.5
    // step 2). Nothing of the listing is stored.
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(fork_first.header)]),
        NOW + 131,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert!(!node.chain().contains(fork_first.hash()));
    assert_eq!(node.score(ip(1), NOW + 131), 1);
}

#[test]
fn a_fork_above_the_last_final_block_is_taken_under_a_locked_block_and_after_later_decisions() {
    let mut node = node_with_finality_windows();
    let (peer, observer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.tick(NOW + 120);
    // A fork from genesis with more work than the chain by the window's end: the first
    // block is locked, and the last final block stays genesis.
    announce_empty_fork_at(&mut node, peer, genesis, 11..=13, NOW + 121);
    node.tick(NOW + 130);
    let state = node.finality_state().unwrap();
    assert_eq!(state.last_final, genesis);
    assert_eq!(
        state.first_locked,
        Some(FirstLock {
            block: first.hash(),
            reason: LockReason::RivalWork {
                rival: block_on(genesis, &[], 11).hash()
            }
        })
    );
    node.drain_actions();

    // Weaker forks, from under the locked block and from it: an operator may yet reject
    // the locked block, so both are stored and relayed.
    let under_locked = block_on(genesis, &[], 41);
    let on_locked = block_on(first.hash(), &[], 42);
    for block in [&under_locked, &on_locked] {
        node.handle_message(peer, header_announce(block), NOW + 131);
        assert_eq!(
            messages_to(&node.drain_actions(), observer),
            vec![header_announce(block)]
        );
        assert!(node.chain().contains(block.hash()));
    }

    // The next window decides the second block, locked as every block after a locked one:
    // the last final block does not move, and a fork from genesis is taken still.
    node.tick(NOW + 135);
    node.tick(NOW + 145);
    let state = node.finality_state().unwrap();
    assert_eq!(state.decided, second.hash());
    assert_eq!(state.last_final, genesis);
    node.drain_actions();
    let later = block_on(genesis, &[], 43);
    node.handle_message(peer, header_announce(&later), NOW + 146);
    assert_eq!(
        messages_to(&node.drain_actions(), observer),
        vec![header_announce(&later)]
    );
    assert!(node.chain().contains(later.hash()));
}

#[test]
fn a_node_with_no_finality_windows_takes_a_fork_from_genesis_under_a_long_chain() {
    let mut node = new_node();
    let (peer, observer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    announce_empty_fork(&mut node, peer, genesis, 1..=3);
    node.tick(NOW + 1_000);
    node.drain_actions();
    let side = block_on(genesis, &[], 11);
    node.handle_message(peer, header_announce(&side), NOW + 1_000);
    assert_eq!(
        messages_to(&node.drain_actions(), observer),
        vec![header_announce(&side)]
    );
    assert!(node.chain().contains(side.hash()));
}

/// [`announce_fork_at`] of a fork of empty blocks on `parent`, one per salt. Returns its tip.
fn announce_empty_fork_at(
    node: &mut TestNode,
    peer: PeerId,
    parent: BlockHash,
    salts: impl IntoIterator<Item = u64>,
    now: u64,
) -> BlockHash {
    let mut blocks: Vec<RelayedBlock> = Vec::new();
    for salt in salts {
        let on = blocks.last().map_or(parent, RelayedBlock::hash);
        blocks.push(block_on(on, &[], salt));
    }
    announce_fork_at(node, peer, &blocks, now);
    blocks.last().map_or(parent, RelayedBlock::hash)
}

#[test]
fn a_pin_that_is_due_is_made_before_a_block_can_move_the_node_off_it_with_no_tick_between() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    assert_eq!(node.finality_state().unwrap().decided, genesis);

    // A fork from genesis with more work comes after the pin's time, `NOW` + 120, and before
    // any tick: the first block is pinned as if on time, and the node stays on it.
    let fork_head = announce_empty_fork_at(&mut node, peer, genesis, 11..=13, NOW + 121);
    assert!(node.chain().get(fork_head).unwrap().total_work > node.head().total_work);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    assert_eq!(
        node.storage().finality_state().map(|state| state.decided),
        Some(first.hash())
    );
    assert_eq!(node.head().hash, second.hash());
}

#[test]
fn a_node_started_after_a_pin_was_due_follows_the_chain_of_its_peers_and_finalizes_it() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    assert_eq!(node.storage().finality_state(), None);

    // Stopped before the pin's time and started long after the window would have ended: the
    // start decides nothing, nor does any time that passes with no new block.
    let config = node.config().clone();
    let start = NOW + 1_000;
    let mut node: TestNode = Node::new(config, node.into_storage(), rules(), start).unwrap();
    node.tick(start + 500);
    assert_eq!(
        node.finality_state(),
        Some(&FinalityState::at_genesis(genesis))
    );
    for block in [&first, &second] {
        assert_eq!(
            arrival_of(&node, block.hash()).source,
            ArrivalSource::Synced
        );
        let stored = node.storage().header(block.hash()).unwrap();
        assert_eq!(stored.arrival.source, ArrivalSource::Synced);
    }

    // The network left the node's blocks meanwhile. The node follows it, and the first window
    // since the start ends with the network's block final, not locked.
    let peer = pool_peer(&mut node, 1);
    let fork_head = announce_empty_fork_at(&mut node, peer, genesis, 11..=13, start + 500);
    assert_eq!(node.head().hash, fork_head);
    node.tick(start + 630);
    let state = node.finality_state().unwrap();
    assert_eq!(state.first_locked, None);
    assert_eq!(state.last_final, fork_head);
}

/// `node` stopped and started again at `now` on what it stored, with its peer 1 connected.
fn restarted_with_a_peer(node: TestNode, now: u64) -> (TestNode, PeerId) {
    let config = node.config().clone();
    let mut node: TestNode = Node::new(config, node.into_storage(), rules(), now).unwrap();
    let peer = pool_peer(&mut node, 1);
    (node, peer)
}

#[test]
fn a_block_pinned_before_two_stops_is_final_with_the_first_block_whose_window_ends() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().pending_pins.len(), 1);

    // Each start drops the pending pin, in storage too, and keeps the block decided. The
    // window of the block heard since counts chains from the last final block.
    let mut parent = first;
    let mut node = node;
    for (salt, start) in [(2, NOW + 125), (3, NOW + 1_000)] {
        let peer;
        (node, peer) = restarted_with_a_peer(node, start);
        let dropped = FinalityState {
            decided: parent.hash(),
            ..FinalityState::at_genesis(genesis)
        };
        node.tick(start + 500);
        assert_eq!(node.finality_state(), Some(&dropped));
        assert_eq!(node.storage().finality_state(), Some(dropped));

        let block = block_on(parent.hash(), &[], salt);
        node.handle_message(peer, Message::BlockAnnounce(block.clone()), start + 500);
        node.tick(start + 610);
        assert_eq!(
            node.finality_state().unwrap().pending_pins,
            VecDeque::from([PendingPin {
                root: genesis,
                pinned: block.hash(),
                start_secs: start + 600,
            }])
        );
        parent = block;
    }
    node.tick(NOW + 1_620);
    let state = node.finality_state().unwrap();
    assert_eq!(state.first_locked, None);
    assert_eq!(state.last_final, parent.hash());
}

#[test]
fn a_node_that_pinned_a_block_the_network_left_logs_it_once_and_locks_the_next_block() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.tick(NOW + 120);
    let start = NOW + 1_000;
    let (mut node, peer) = restarted_with_a_peer(node, start);

    // The chain with as much work as the node's own logs nothing. The two blocks after it make
    // it heavier, and log one error.
    let errors = LogCounter::new(Level::ERROR, "finality");
    let fork = with_default(errors.clone(), || {
        let tie = announce_empty_fork_at(&mut node, peer, genesis, [11], start + 10);
        assert_eq!(errors.num_lines(), 0);
        announce_empty_fork_at(&mut node, peer, tie, 12..=13, start + 10)
    });
    assert_eq!(errors.num_lines(), 1);
    assert_eq!(node.head().hash, first.hash());
    assert!(node.chain().get(fork).unwrap().total_work > node.head().total_work);

    // With no live block on it the pinned block stays pending. The window of one that comes
    // counts the chain that leaves the pinned block, and locks.
    node.tick(start + 500);
    assert_eq!(node.finality_state().unwrap().first_locked, None);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), start + 500);
    node.tick(start + 620);
    let state = node.finality_state().unwrap();
    assert_eq!(
        state.first_locked,
        Some(FirstLock {
            block: second.hash(),
            reason: LockReason::RivalWork {
                rival: block_on(genesis, &[], 11).hash()
            },
        })
    );
    assert_eq!(state.last_final, genesis);
}

#[test]
fn a_header_whose_block_never_comes_halts_the_windows_and_the_halt_is_stored() {
    let mut node = node_with_finality_windows();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    // The header of a child of genesis comes at 10; its list is asked for and never comes.
    let withheld = block_on(genesis, &[], 1);
    node.handle_message(peer, header_announce(&withheld), NOW + 10);
    node.tick(NOW + 109);
    assert_eq!(node.finality_state().unwrap().halted_start_secs, None);
    node.tick(NOW + 110);
    let halted = FinalityState {
        halted_start_secs: Some(NOW + 110),
        ..FinalityState::at_genesis(genesis)
    };
    assert_eq!(node.finality_state(), Some(&halted));
    assert_eq!(node.storage().finality_state(), Some(halted.clone()));

    // The block comes after all, from another peer: the node follows it, and pins nothing.
    node.handle_message(other, Message::BlockAnnounce(withheld.clone()), NOW + 200);
    assert_eq!(node.head().hash, withheld.hash());
    node.tick(NOW + 1_000);
    assert_eq!(node.finality_state(), Some(&halted));
}

#[test]
fn a_pin_stops_the_fetching_of_a_chain_that_leaves_the_pinned_block() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.drain_actions();

    // A fork from genesis reaches the chain's work just before the pin. The first two lists
    // come, and the first block waits for a transaction; the third list is asked for.
    let tx = transaction(1, 0, 2, 2, 100);
    let fork_first = block_on(genesis, &[&tx], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    let fork_third = block_on(fork_second.hash(), &[], 13);
    for block in [&fork_first, &fork_second] {
        node.handle_message(forker, header_announce(block), NOW + 119);
    }
    let listed = [fork_first.clone(), fork_second.clone()];
    node.handle_message(forker, tx_hashes_reply(&listed), NOW + 119);
    node.handle_message(forker, header_announce(&fork_third), NOW + 119);
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![
            Message::GetBlockTxHashes(vec![fork_first.hash(), fork_second.hash()]),
            listed_request(&[&tx]),
            Message::GetBlockTxHashes(vec![fork_third.hash()]),
        ]
    );
    assert!(node.pending().contains(fork_first.hash()));
    assert!(node.pending().contains(fork_second.hash()));

    // The pin: the fork's pending blocks are forgotten, and its replies bring nothing more.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    assert!(node.pending().is_empty());
    node.drain_actions();
    node.handle_message(
        forker,
        tx_hashes_reply(std::slice::from_ref(&fork_third)),
        NOW + 120,
    );
    node.handle_message(forker, txs_reply(&[&tx]), NOW + 120);
    node.tick(NOW + 121);
    let actions = node.drain_actions();
    assert_eq!(messages_to(&actions, forker), vec![]);
    assert_eq!(disconnects(&actions), vec![]);
    assert!(node.pending().is_empty());
    for block in [&fork_first, &fork_second, &fork_third] {
        assert_eq!(
            node.chain().get(block.hash()).unwrap().status,
            BlockStatus::HeaderOnly
        );
    }
    assert_eq!(node.head().hash, second.hash());
}

#[test]
fn a_pin_that_drops_a_fork_from_a_queue_drops_the_retry_that_waited_for_its_list() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.drain_actions();

    // Just before the pin the peer lacks the lists of a fork from genesis: a retry waits,
    // with a block on the node's own chain queued behind the fork.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    let third = block_on(second.hash(), &[], 3);
    for block in [&fork_first, &fork_second, &third] {
        node.handle_message(forker, header_announce(block), NOW + 119);
    }
    let lacks_the_fork = BlockTxHashesReply {
        blocks: vec![],
        not_found: vec![fork_first.hash(), fork_second.hash()],
    };
    node.handle_message(forker, Message::BlockTxHashes(lacks_the_fork), NOW + 119);
    assert_eq!(node.peer(forker).unwrap().bad_points, 1);
    node.drain_actions();

    // The pin drops the fork: the block on the node's chain is asked for with no wait.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![third.hash()])]
    );
    assert_eq!(node.peer(forker).unwrap().tx_lists_retry_at, 0);
}

#[test]
fn a_pin_drops_a_paused_listing_of_a_chain_that_leaves_it_with_nothing_queued() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    // A fork from genesis whose header the node holds, with nothing of it queued with the
    // peer whose listing of that fork is paused.
    let fork_first = block_on(genesis, &[], 11);
    node.handle_message(peer, header_announce(&fork_first), NOW + 119);
    let last_listed = *node.chain().get(fork_first.hash()).unwrap();
    let state = node.peers.get_mut(&forker).unwrap();
    state.headers_paused = true;
    state.last_header = Some(last_listed);
    node.drain_actions();

    // The pin leaves the fork behind: the listing is not asked for further.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    assert_eq!(messages_to(&node.drain_actions(), forker), vec![]);
    let state = node.peer(forker).unwrap();
    assert!(!state.headers_paused);
    assert_eq!(state.last_header, None);
}

#[test]
fn a_pin_that_empties_a_queue_leaves_a_paused_listing_of_the_node_s_chain_to_go_on() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.drain_actions();

    // Just before the pin a peer's queue holds only a fork from genesis, whose lists it
    // lacks, and its listing of the node's own chain is paused below the node's head.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    for block in [&fork_first, &fork_second] {
        node.handle_message(forker, header_announce(block), NOW + 119);
    }
    let lacks_the_fork = BlockTxHashesReply {
        blocks: vec![],
        not_found: vec![fork_first.hash(), fork_second.hash()],
    };
    node.handle_message(forker, Message::BlockTxHashes(lacks_the_fork), NOW + 119);
    let last_listed = *node.chain().get(first.hash()).unwrap();
    let state = node.peers.get_mut(&forker).unwrap();
    state.headers_paused = true;
    state.last_header = Some(last_listed);
    node.drain_actions();

    // The pin drops the fork, and the listing is asked for from where it paused.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    let from_the_pause = node.chain().locator_from(first.hash());
    assert_ne!(from_the_pause, node.chain().locator());
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetHeaders(GetHeaders {
            locator: from_the_pause,
            stop_hash: None
        })]
    );
    assert_eq!(node.peer(forker).unwrap().header_queue.len(), 0);
}

#[test]
fn a_pin_stops_the_fetching_of_the_chain_that_leaves_it_in_a_queue_that_holds_another_too() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.drain_actions();

    // One peer's fetches, just before the pin: the lists of two blocks of a fork from genesis
    // are asked for, and behind them wait a third block of the fork and then a block on the
    // node's own chain.
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    let fork_third = block_on(fork_second.hash(), &[], 13);
    let third = block_on(second.hash(), &[], 3);
    for block in [&fork_first, &fork_second, &fork_third, &third] {
        node.handle_message(forker, header_announce(block), NOW + 119);
    }
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![
            fork_first.hash(),
            fork_second.hash()
        ])]
    );

    // The pin. The reply's lists of the fork are not read, the fork's third block is asked
    // for no more, and the block on the node's chain is.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    node.drain_actions();
    let listed = [fork_first.clone(), fork_second.clone()];
    node.handle_message(forker, tx_hashes_reply(&listed), NOW + 120);
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![third.hash()])]
    );
    node.handle_message(
        forker,
        tx_hashes_reply(std::slice::from_ref(&third)),
        NOW + 120,
    );
    assert_eq!(node.head().hash, third.hash());
    for block in [&fork_first, &fork_second, &fork_third] {
        assert_eq!(
            node.chain().get(block.hash()).unwrap().status,
            BlockStatus::HeaderOnly
        );
    }
}

#[test]
fn a_list_missing_after_a_pin_is_asked_for_again_whatever_fork_was_asked_for_with_it() {
    let mut node = node_with_finality_windows();
    let (peer, forker) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 25);
    node.drain_actions();

    // One request, just before the pin, for a block on the node's chain and then three of a
    // fork from genesis with the chain's work: they queued behind an earlier request.
    let third = block_on(second.hash(), &[], 3);
    let fourth = block_on(third.hash(), &[], 4);
    let fork_first = block_on(genesis, &[], 11);
    let fork_second = block_on(fork_first.hash(), &[], 12);
    let fork_third = block_on(fork_second.hash(), &[], 13);
    for block in [&third, &fourth, &fork_first, &fork_second, &fork_third] {
        node.handle_message(forker, header_announce(block), NOW + 119);
    }
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![third.hash()])]
    );
    node.handle_message(
        forker,
        tx_hashes_reply(std::slice::from_ref(&third)),
        NOW + 119,
    );
    let asked = vec![
        fourth.hash(),
        fork_first.hash(),
        fork_second.hash(),
        fork_third.hash(),
    ];
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(asked.clone())]
    );

    // The pin, then a reply that lacks them all: the block on the node's chain is asked for
    // again after the wait, and the fork's are not.
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    node.drain_actions();
    let reply = BlockTxHashesReply {
        blocks: vec![],
        not_found: asked,
    };
    node.handle_message(forker, Message::BlockTxHashes(reply), NOW + 120);
    assert_eq!(messages_to(&node.drain_actions(), forker), vec![]);
    let retry_at = NOW + 120 + TX_LIST_RETRY_WAIT_SECS;
    node.tick(retry_at);
    assert_eq!(
        messages_to(&node.drain_actions(), forker),
        vec![Message::GetBlockTxHashes(vec![fourth.hash()])]
    );
}

#[test]
fn a_node_that_left_its_decided_block_while_finality_was_off_refuses_to_start_with_it_on() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.tick(NOW + 120);
    assert_eq!(node.finality_state().unwrap().decided, first.hash());
    let with_finality = node.config().clone();

    // Without finality the node keeps what it decided and follows the work off it.
    let mut without_finality = with_finality.clone();
    without_finality.finality = None;
    let mut node: TestNode =
        Node::new(without_finality, node.into_storage(), rules(), NOW + 121).unwrap();
    let peer = pool_peer(&mut node, 1);
    let fork_head = announce_empty_fork(&mut node, peer, genesis, 11..=12);
    assert_eq!(node.head().hash, fork_head);
    assert_eq!(
        node.storage().finality_state().map(|state| state.decided),
        Some(first.hash())
    );

    let storage = node.into_storage();
    let refusal =
        Node::<_, FixedTargetRules>::new(with_finality, storage, rules(), NOW + 122).err();
    assert_eq!(
        refusal,
        Some(ChainRecoveryError::LeftDecidedBlock(first.hash()))
    );
}

#[test]
fn a_node_before_its_pin_follows_the_chain_with_more_work() {
    let mut node = node_with_finality_windows();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW + 10);
    node.tick(NOW + 119);
    let fork_head = announce_empty_fork(&mut node, peer, genesis, 11..=12);
    assert_eq!(node.head().hash, fork_head);
    // The fork's blocks came at `NOW`, on a clock that stepped back: the window of genesis
    // opened then, with the earliest child header, and pins the child the node is on.
    // The window of that block opened at `NOW` too and pins as well.
    assert_eq!(node.finality_state().unwrap().decided, genesis);
    node.tick(NOW + 119);
    let pinned: Vec<BlockHash> = node
        .finality_state()
        .unwrap()
        .pending_pins
        .iter()
        .map(|pin| pin.pinned)
        .collect();
    assert_eq!(
        pinned,
        vec![node.chain().main_chain_at(Height(1)).unwrap(), fork_head]
    );
    assert!(!node.chain().is_on_main_chain(first.hash()));
}

#[test]
fn the_headers_of_a_side_branch_are_served_to_a_request_that_names_its_end() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    let third = block_on(second.hash(), &[], 3);
    let main = [first, second, third];
    announce_fork(&mut node, peer, &main);
    assert_eq!(node.head().hash, main[2].hash());
    // A fork of two headers on the chain's first block, with less work than the chain.
    let side_a = block_on(main[0].hash(), &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    announce(&mut node, peer, &side_a);
    announce(&mut node, peer, &side_b);
    node.drain_actions();
    assert_eq!(
        node.chain().get(side_b.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );

    let mut served = |locator: Vec<BlockHash>, stop_hash: Option<BlockHash>| {
        node.handle_message(
            peer,
            Message::GetHeaders(GetHeaders { locator, stop_hash }),
            NOW,
        );
        let [Message::Headers(headers)] = &messages_to(&node.drain_actions(), peer)[..] else {
            panic!("one page of headers");
        };
        headers
            .iter()
            .map(|header| header.header.hash())
            .collect::<Vec<_>>()
    };
    let end = Some(side_b.hash());
    // From below the branch: the chain up to it, then the branch.
    assert_eq!(
        served(vec![genesis], end),
        vec![main[0].hash(), side_a.hash(), side_b.hash()]
    );
    // A chain block past the branch is no ancestor of its end: the next entry is.
    assert_eq!(
        served(vec![main[1].hash(), main[0].hash(), genesis], end),
        vec![side_a.hash(), side_b.hash()]
    );
    // From a header of the branch itself, as the next page of a listing asks.
    assert_eq!(
        served(vec![side_a.hash(), genesis], end),
        vec![side_b.hash()]
    );
    assert_eq!(served(vec![side_b.hash(), genesis], end), vec![]);
    // A request that names no end, or one this node does not hold, gets the current chain.
    for stop_hash in [None, Some(BlockHash::from([7; 32]))] {
        assert_eq!(
            served(vec![side_a.hash(), main[0].hash()], stop_hash),
            vec![main[1].hash(), main[2].hash()]
        );
    }
}

#[test]
fn a_side_branch_listing_is_cut_at_the_page_size() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 2;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    announce_fork(
        &mut node,
        peer,
        &[first.clone(), block_on(first.hash(), &[], 2)],
    );
    let side = block_on(first.hash(), &[], 11);
    // The same work as the chain: the block is fetched and stored, off the chain.
    announce(&mut node, peer, &side);
    assert!(!node.chain().is_on_main_chain(side.hash()));
    // Its child's header is held too: three headers lead from genesis to it, one more than
    // a page.
    let side_child = block_on(side.hash(), &[], 12);
    node.handle_message(peer, header_announce(&side_child), NOW);
    assert!(node.chain().contains(side_child.hash()));
    assert!(!node.chain().is_on_main_chain(side_child.hash()));
    node.drain_actions();
    node.handle_message(
        peer,
        Message::GetHeaders(GetHeaders {
            locator: vec![genesis],
            stop_hash: Some(side_child.hash()),
        }),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::Headers(vec![
            with_aux_pow(first.header),
            with_aux_pow(side.header)
        ])]
    );
    // A locator with no ancestor of the end, not even genesis, is of another network.
    node.handle_message(
        peer,
        Message::GetHeaders(GetHeaders {
            locator: vec![BlockHash::from([7; 32])],
            stop_hash: Some(side.hash()),
        }),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(peer, DisconnectReason::UnknownLocator)]
    );
}

#[test]
fn a_listing_asked_up_to_a_block_is_not_held_to_the_work_the_peer_claimed() {
    let mut node = new_node();
    let genesis = node.head().hash;
    // The peer claims the work of two blocks on genesis, and its listing ends at a header
    // stamped too far ahead: the claim is not checked yet.
    connect_with_work(&mut node, 1, true, Work::from(6));
    let peer = PeerId(1);
    let max_future = node.config().max_future_timestamp_secs;
    let too_new = block_on(genesis, &[], max_future + 1);
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(too_new.header)]),
        NOW,
    );
    assert_eq!(disconnects(&node.drain_actions()), vec![]);

    let side = block_on(genesis, &[], 11);
    let orphan = block_on(side.hash(), &[], 12);
    assert_eq!(
        messages_to(&announce(&mut node, peer, &orphan), peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![genesis],
            stop_hash: Some(orphan.hash())
        })]
    );
    // One block of work, where the peer claimed two: the block may be off the peer's chain.
    node.handle_message(peer, Message::Headers(vec![with_aux_pow(side.header)]), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetBlockTxHashes(vec![side.hash()])]
    );
    assert!(node.peer(peer).unwrap().headers_synced);
    // The listing ended at the peer's head without the announced block: that costs a point.
    assert_eq!(node.score(ip(1), NOW), 1);
}

#[test]
fn an_announced_block_with_an_unknown_parent_is_held_to_the_proof_of_work_it_claims() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let orphan = block_on(BlockHash::from([7; 32]), &[], 1);
    let other = block_on(BlockHash::from([8; 32]), &[], 2);
    let forged = RelayedBlock {
        aux_pow: other.aux_pow,
        ..orphan
    };
    let actions = announce(&mut node, peer, &forged);
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::InvalidProofOfWork)]
    );
    assert_eq!(messages_to(&actions, peer), vec![]);
}

#[test]
fn a_listing_that_does_not_reach_the_announced_block_costs_a_point_and_the_third_disconnects() {
    let mut node = new_node();
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    for points in 1..=3 {
        let orphan = block_on(BlockHash::from([7; 32]), &[], points);
        let actions = announce(&mut node, peer, &orphan);
        // Never relayed before its parent is held.
        assert_eq!(messages_to(&actions, other), vec![]);
        assert_eq!(
            messages_to(&actions, peer),
            vec![Message::GetHeaders(GetHeaders {
                locator: node.chain().locator(),
                stop_hash: Some(orphan.hash()),
            })]
        );
        // A second one while the request is open starts none and costs nothing.
        let second = block_on(BlockHash::from([8; 32]), &[], points);
        assert_eq!(
            messages_to(&announce(&mut node, peer, &second), peer),
            vec![]
        );
        assert_eq!(node.score(ip(1), NOW), u8::try_from(points).unwrap() - 1);

        node.handle_message(peer, Message::Headers(vec![]), NOW);
        assert_eq!(node.score(ip(1), NOW), u8::try_from(points).unwrap());
        assert!(!node.chain().contains(orphan.hash()));
        let disconnected = disconnects(&node.drain_actions());
        if points < 3 {
            assert_eq!(disconnected, vec![]);
        } else {
            assert_eq!(
                disconnected,
                vec![(peer, DisconnectReason::RepeatedMinorFaults)]
            );
        }
    }
}

#[test]
fn a_listing_that_stops_at_a_header_stamped_too_far_ahead_costs_nothing() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let max_future = node.config().max_future_timestamp_secs;
    let parent = block_on(node.head().hash, &[], max_future + 1);
    let child = block_on(parent.hash(), &[], max_future + 2);
    assert_eq!(
        messages_to(&announce(&mut node, peer, &child), peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(child.hash()),
        })]
    );
    node.handle_message(
        peer,
        Message::Headers(vec![
            with_aux_pow(parent.header),
            with_aux_pow(child.header),
        ]),
        NOW,
    );
    assert!(!node.chain().contains(parent.hash()));
    assert_eq!(node.score(ip(1), NOW), 0);
    assert_eq!(node.drain_actions(), vec![]);
}

#[test]
fn a_listing_that_stops_at_a_header_whose_target_the_rule_cannot_say_costs_nothing() {
    // The handshake of a peer of a node on the same genesis.
    let peer_handshake = handshake(&new_node(), true, Work::from(2));
    let mut node = Node::new(
        funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]),
        MemoryStorage::new(),
        KnowsNoTarget(rules()),
        NOW,
    )
    .unwrap();
    let peer = PeerId(1);
    node.peer_connected(
        peer,
        peer_socket_addr(1),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(peer, peer_handshake, NOW);
    node.drain_actions();
    let parent = block_on(node.head().hash, &[], 1);
    let child = block_on(parent.hash(), &[], 2);
    node.handle_message(peer, Message::BlockAnnounce(child.clone()), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(child.hash()),
        })]
    );
    // The parent's own parent is held. The rule says no target, as one that reads an
    // ancestor the node does not hold would.
    node.handle_message(
        peer,
        Message::Headers(vec![
            with_aux_pow(parent.header),
            with_aux_pow(child.header),
        ]),
        NOW,
    );
    assert!(!node.chain().contains(parent.hash()));
    assert_eq!(node.score(ip(1), NOW), 0);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
}

#[test]
fn a_full_page_of_held_headers_ends_a_listing_asked_up_to_a_block_at_a_point() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 1;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    announce(&mut node, peer, &first);
    node.drain_actions();
    assert_eq!(node.head().hash, first.hash());

    // The peer announces a block the node cannot link, and answers the listing with a full
    // page of a header the node holds: no further page is asked for.
    let orphan = block_on(BlockHash::from([7; 32]), &[], 2);
    announce(&mut node, peer, &orphan);
    node.drain_actions();
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(first.header)]),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(messages_to(&actions, peer), vec![]);
    assert!(!node.peer(peer).unwrap().headers_in_flight);
    assert_eq!(node.score(ip(1), NOW), 1);
}

#[test]
fn a_full_page_of_held_headers_that_ends_at_no_more_work_ends_a_listing_of_the_peers_chain() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 1;
    let mut node = node_with(config);
    let source = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    announce(&mut node, source, &first);
    node.drain_actions();
    assert_eq!(node.head().hash, first.hash());
    assert!(node.is_synced());

    // A peer claims more work than the head. The first full page of its chain is a header
    // the node holds: the next is asked for.
    connect_with_work(&mut node, 2, true, Work::from(1_000));
    let replayer = PeerId(2);
    let page = || Message::Headers(vec![with_aux_pow(first.header)]);
    node.handle_message(replayer, page(), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), replayer),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![first.hash(), genesis],
            stop_hash: None,
        })]
    );
    assert!(!node.is_synced());

    // The same page again ends at the work the page before it ended at: the listing ends
    // there, at no cost to the peer.
    node.handle_message(replayer, page(), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(messages_to(&actions, replayer), vec![]);
    assert!(!node.peer(replayer).unwrap().headers_in_flight);
    assert!(node.is_synced());
    assert_eq!(node.score(ip(2), NOW), 0);
}

#[test]
fn a_block_announced_after_a_listing_that_held_headers_ended_starts_a_listing_up_to_it() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 1;
    let mut node = node_with(config);
    let source = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    announce(&mut node, source, &first);
    connect_with_work(&mut node, 2, true, Work::from(1_000));
    let lister = PeerId(2);
    let page = || Message::Headers(vec![with_aux_pow(first.header)]);
    node.handle_message(lister, page(), NOW);
    node.drain_actions();

    // A block the peer announces while its listing is open starts no second one, and the
    // page that ends the listing asks for nothing.
    let announced = block_on(BlockHash::from([7; 32]), &[], 4);
    node.handle_message(lister, header_announce(&announced), NOW);
    node.handle_message(lister, page(), NOW);
    assert_eq!(messages_to(&node.drain_actions(), lister), vec![]);

    // The peer's next block is asked for by a listing up to it, which the block before it is
    // on the way of.
    let next = block_on(announced.hash(), &[], 5);
    node.handle_message(lister, header_announce(&next), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), lister),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![first.hash(), genesis],
            stop_hash: Some(next.hash()),
        })]
    );
    assert_eq!(node.score(ip(2), NOW), 0);
}

#[test]
fn full_pages_of_held_headers_that_each_end_at_more_work_keep_a_listing_of_the_peers_chain_open() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 1;
    let mut node = node_with(config);
    let source = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    let third = block_on(second.hash(), &[], 3);
    announce(&mut node, source, &first);
    announce(&mut node, source, &second);
    node.drain_actions();
    assert_eq!(node.head().hash, second.hash());

    // A second peer, a block ahead, lists the chain the node holds, a header a page: each
    // page ends at more work than the one before, so the next is asked for, up to the header
    // the node lacks.
    connect_with_work(&mut node, 2, true, Work::from(8));
    let lister = PeerId(2);
    for block in [&first, &second, &third] {
        node.handle_message(
            lister,
            Message::Headers(vec![with_aux_pow(block.header)]),
            NOW,
        );
        let next_page = Message::GetHeaders(GetHeaders {
            locator: node.chain().locator_from(block.hash()),
            stop_hash: None,
        });
        let listing_requests: Vec<Message> = messages_to(&node.drain_actions(), lister)
            .into_iter()
            .filter(|message| matches!(message, Message::GetHeaders(_)))
            .collect();
        assert_eq!(listing_requests, vec![next_page]);
    }
    assert_eq!(node.peer(lister).unwrap().best_header_work, Work::from(8));
    assert_eq!(node.score(ip(2), NOW), 0);
}

#[test]
fn a_full_page_that_ends_before_the_announced_block_costs_nothing_and_the_next_is_asked_for() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 1;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let parent = block_on(genesis, &[], 1);
    let child = block_on(parent.hash(), &[], 2);
    announce(&mut node, peer, &child);
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(parent.header)]),
        NOW,
    );
    assert_eq!(node.score(ip(1), NOW), 0);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        messages_to(&actions, peer),
        vec![
            Message::GetHeaders(GetHeaders {
                locator: vec![parent.hash(), genesis],
                stop_hash: Some(child.hash()),
            }),
            Message::GetBlockTxHashes(vec![parent.hash()]),
        ]
    );
}

#[test]
fn a_block_announced_while_a_listing_waits_for_the_backlog_starts_no_second_request() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 2;
    config.max_pending_headers_per_peer = 2;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[], 1);
    let second = block_on(first.hash(), &[], 2);
    connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(first.header),
            with_aux_pow(second.header),
        ]),
        NOW,
    );
    node.drain_actions();
    assert!(node.peer(source).unwrap().headers_paused);

    // A block whose parent the node lacks: the listing that waits is still open.
    let orphan = block_on(BlockHash::from([7; 32]), &[], 3);
    assert_eq!(
        messages_to(&announce(&mut node, source, &orphan), source),
        vec![]
    );
    // The backlog drains: one request, the next page of the listing that waited.
    let listed = [first.clone(), second.clone()];
    node.handle_message(source, tx_hashes_reply(&listed), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![second.hash(), first.hash(), genesis],
            stop_hash: None
        })]
    );
    assert_eq!(node.score(ip(1), NOW), 0);
}

#[test]
fn a_listing_that_reaches_the_announced_block_costs_nothing() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let parent = block_on(node.head().hash, &[], 1);
    let child = block_on(parent.hash(), &[], 2);
    let actions = announce(&mut node, peer, &child);
    assert_eq!(
        messages_to(&actions, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: Some(child.hash()),
        })]
    );
    node.handle_message(
        peer,
        Message::Headers(vec![
            with_aux_pow(parent.header),
            with_aux_pow(child.header),
        ]),
        NOW,
    );
    assert!(node.chain().contains(child.hash()));
    assert_eq!(node.score(ip(1), NOW), 0);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
}

#[test]
fn a_pool_transaction_expires_when_a_block_uses_its_nonce() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (ours, theirs) = (transaction(1, 0, 2, 2, 100), transaction(1, 0, 2, 3, 100));
    deliver(&mut node, peer, &ours);
    let block = block_on(node.head().hash, &[&theirs], 1);
    announce(&mut node, peer, &block);
    node.handle_message(peer, txs_reply(&[&theirs]), NOW);
    assert_eq!(node.head().hash, block.hash());
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(ours.tx_hash(TEST_NETWORK)));
}

#[test]
fn after_a_reorg_returning_transactions_are_placed_again_against_the_new_state() {
    let mut node = node_with(funded(&[(1, FUNDS)]));
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    // Account 1 funds account 4 in block A; account 4 then spends, which is valid only there.
    let funding = transaction(1, 0, 2, 4, FUNDS / 2);
    deliver(&mut node, peer, &funding);
    let block_a = block_with_gas(genesis, &[&funding], 1, gas_creating());
    announce(&mut node, peer, &block_a);
    let spend = transaction(4, 0, 2, 1, 100);
    deliver(&mut node, peer, &spend);
    assert!(node.pool().contains(spend.tx_hash(TEST_NETWORK)));
    let next = transaction(1, 1, 2, 4, 1);
    deliver(&mut node, peer, &next);
    assert!(node.pool().contains(next.tx_hash(TEST_NETWORK)));

    // A heavier empty branch replaces block A.
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    announce(&mut node, peer, &side_a);
    let actions = announce(&mut node, peer, &side_b);
    assert_eq!(node.head().hash, side_b.hash());
    assert_eq!(balance(&node, 4), 0);
    // The funding transaction is live again and returns to the pool, without a second
    // announcement; its successor is ahead of the account's nonce again and is dropped, as is
    // the spend, which has no funds.
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(funding.tx_hash(TEST_NETWORK))
    );
    assert!(!node.storage().has_tx(next.tx_hash(TEST_NETWORK)));
    assert!(!node.pool().contains(spend.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(spend.tx_hash(TEST_NETWORK)));
    assert!(
        !messages_to(&actions, other)
            .contains(&Message::TxAnnounce(vec![funding.tx_hash(TEST_NETWORK)])),
        "a returned transaction is not announced again"
    );
}

#[test]
fn a_transaction_held_with_a_reverted_block_enters_the_pool_when_it_is_announced_again() {
    let mut node = node_with(funded(&[(1, FUNDS), (2, FUNDS)]));
    let (peer, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let genesis = node.head().hash;
    // Two transactions of account 1, in two blocks.
    let first = transaction(1, 0, 2, 2, 100);
    let second = transaction(1, 1, 2, 2, 100);
    deliver(&mut node, peer, &first);
    let block_a = block_on(genesis, &[&first], 1);
    announce(&mut node, peer, &block_a);
    deliver(&mut node, peer, &second);
    let block_b = block_on(block_a.hash(), &[&second], 2);
    announce(&mut node, peer, &block_b);
    assert_eq!(node.head().hash, block_b.hash());
    let num_verified = node.metrics().signatures_verified;

    // A heavier empty branch replaces both blocks. The first transaction returns to the pool.
    // The second is ahead of the account's nonce and is not placed; its data stays with the
    // reverted block.
    let head = announce_empty_fork(&mut node, peer, genesis, 11..=13);
    assert_eq!(node.head().hash, head);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(first.tx_hash(TEST_NETWORK))
    );
    assert!(node.storage().has_tx(second.tx_hash(TEST_NETWORK)));

    // Announced now, it is still a nonce ahead: nothing is fetched, placed or sent.
    node.handle_message(
        other,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(first.tx_hash(TEST_NETWORK))
    );

    // The new chain includes the first transaction, so the second is the account's next one.
    let including_first = block_on(head, &[&first], 14);
    announce(&mut node, peer, &including_first);
    assert_eq!(node.head().hash, including_first.hash());
    assert_eq!(nonce(&node, 1), 1);
    assert!(node.pool().is_empty());

    // A peer announces it again. The node holds its data and verified it already, so it
    // goes to the pool without a fetch or a second verification, and on to the other pool
    // peers. The first peer delivered it once and is told again: the reorg that kept it out of
    // this node's pool can have kept it out of the peer's.
    let newcomer = pool_peer(&mut node, 3);
    node.handle_message(
        other,
        Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(second.tx_hash(TEST_NETWORK))
    );
    assert_eq!(messages_to(&actions, other), vec![]);
    let announcement = vec![Message::TxAnnounce(vec![second.tx_hash(TEST_NETWORK)])];
    assert_eq!(messages_to(&actions, peer), announcement);
    assert_eq!(messages_to(&actions, newcomer), announcement);
    assert_eq!(node.metrics().signatures_verified, num_verified);

    // An included transaction that is announced again stays where it is.
    node.handle_message(
        other,
        Message::TxAnnounce(vec![first.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(second.tx_hash(TEST_NETWORK))
    );
}

#[test]
fn after_a_revert_a_pool_transaction_whose_recipient_lost_its_record_is_checked_again() {
    // Account 2 can pay a transfer to an existing record, to the unit: not one that creates
    // the record. The body's price is 5 per unit of gas.
    let amount = 100;
    let to_nine = transaction(2, 0, 2, 9, amount);
    let covers_existing = amount + gas() * to_nine.body.price.0;
    assert!(covers_existing < amount + gas_creating() * to_nine.body.price.0);
    let mut node = node_with(funded(&[(1, FUNDS), (2, covers_existing)]));
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;

    // Account 9 has no record: the transaction's gas is more than account 2 can pay.
    deliver(&mut node, peer, &to_nine);
    assert!(!node.pool().contains(to_nine.tx_hash(TEST_NETWORK)));

    // Block A creates account 9, and the transaction is admitted at the lower gas.
    let creating = transaction(1, 0, 2, 9, 1);
    deliver(&mut node, peer, &creating);
    let block_a = block_with_gas(genesis, &[&creating], 1, gas_creating());
    announce(&mut node, peer, &block_a);
    assert_eq!(node.head().hash, block_a.hash());
    deliver(&mut node, peer, &to_nine);
    assert!(node.pool().contains(to_nine.tx_hash(TEST_NETWORK)));

    // A heavier empty branch replaces block A: account 9's record is gone, the gas of the
    // transaction is up again, and account 2, which the reorg did not touch, cannot pay it.
    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    announce(&mut node, peer, &side_a);
    announce(&mut node, peer, &side_b);
    assert_eq!(node.head().hash, side_b.hash());
    assert_eq!(node.account(address(9)), AccountRecord::default());
    assert!(!node.pool().contains(to_nine.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(to_nine.tx_hash(TEST_NETWORK)));
    // The transaction of the reverted block is live again.
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(creating.tx_hash(TEST_NETWORK))
    );
    assert_eq!(
        node.storage().num_block_undos(),
        2,
        "one per block of the current chain; block A's is gone"
    );
}

// Header sync (design §3) and serving.

/// Three blocks on genesis: the first and the third hold one transaction each.
pub(super) fn three_blocks(genesis: BlockHash) -> (Vec<RelayedBlock>, Transaction, Transaction) {
    let (first_tx, third_tx) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 3, 50));
    let first = block_on(genesis, &[&first_tx], 1);
    let second = block_on(first.hash(), &[], 2);
    let third = block_on(second.hash(), &[&third_tx], 3);
    (vec![first, second, third], first_tx, third_tx)
}

pub(super) fn tx_hashes_reply(blocks: &[RelayedBlock]) -> Message {
    Message::BlockTxHashes(BlockTxHashesReply {
        blocks: blocks
            .iter()
            .map(|block| BlockTxHashes {
                block_hash: block.hash(),
                tx_list: block.tx_list.clone(),
            })
            .collect(),
        not_found: vec![],
    })
}

#[test]
fn a_new_node_syncs_headers_then_hash_lists_then_transactions() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])));
    // A pool calls: the node builds templates until no call comes for a while.
    node.request_template(NOW);
    let genesis = node.head().hash;
    let (blocks, first_tx, third_tx) = three_blocks(genesis);
    let headers: Vec<HeaderWithAuxPow> = blocks
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(RelayedBlock::hash).collect();

    // A peer with more work: ask for its headers, and stop mining.
    let actions = connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);
    assert_eq!(
        messages_to(&actions, source)[1..],
        [Message::GetHeaders(GetHeaders {
            locator: vec![genesis],
            stop_hash: None
        })]
    );
    assert!(node.template().is_none());
    assert!(!node.is_synced());
    let bystander = pool_peer(&mut node, 2);

    // A full page (three headers): the next page is asked for, and the hash lists of this one.
    node.handle_message(source, Message::Headers(headers), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![
            Message::GetHeaders(GetHeaders {
                locator: vec![hashes[2], genesis],
                stop_hash: None
            }),
            Message::GetBlockTxHashes(hashes.clone()),
        ]
    );
    node.handle_message(source, Message::Headers(vec![]), NOW);
    assert!(node.drain_actions().is_empty());

    // The hash lists: every block is pending, and the transactions are asked for block by block,
    // in chain order, in one request while they fit in one.
    node.handle_message(source, tx_hashes_reply(&blocks), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![listed_request(&[&first_tx, &third_tx])]
    );
    assert_eq!(node.pending().len(), 3);

    node.handle_message(source, txs_reply(&[&first_tx]), NOW);
    assert_eq!(
        node.head().hash,
        hashes[1],
        "the second block needed nothing"
    );
    assert!(!node.is_synced());
    node.handle_message(source, txs_reply(&[&third_tx]), NOW);
    let actions = node.drain_actions();
    assert_eq!(node.head().hash, hashes[2]);
    assert!(node.is_synced());
    assert_eq!(balance(&node, 3), FUNDS + 50);
    assert_eq!(balance(&node, PRODUCER), 3 * REWARD + 4 * gas());
    // Historical blocks are not announced one by one: only the head, once caught up.
    assert_eq!(
        messages_to(&actions, bystander),
        vec![Message::BlockAnnounce(blocks[2].clone())]
    );
    // Mining resumes on the synced head.
    let last = node.template().unwrap();
    assert_eq!(last.parent_hash, hashes[2]);
}

#[test]
fn a_peer_that_claimed_more_work_than_its_headers_hold_is_disconnected() {
    let mut node = new_node();
    let genesis = node.head().hash;
    let block = block_on(genesis, &[], 1);
    connect_with_work(&mut node, 1, true, Work::from(20));
    let source = PeerId(1);
    // A short page ends the header sync: the chain it showed has work 4, not 20.
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(
            source,
            DisconnectReason::WorkClaimUnmet {
                claimed: Work::from(20),
                best: Work::from(4)
            }
        )]
    );
    assert_eq!(node.head().hash, genesis);
}

#[test]
fn synced_headers_are_checked_for_their_target_before_anything_is_fetched() {
    let mut node = new_node();
    connect_with_work(&mut node, 1, true, Work::from(8));
    let mut block = block_on(node.head().hash, &[], 1);
    block.header.difficulty_target = CompactTarget::from_bits(0x1d00_ffff).unwrap();
    node.handle_message(
        PeerId(1),
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(1), DisconnectReason::WrongTarget)]
    );
}

#[test]
fn synced_headers_are_checked_for_a_timestamp_after_their_parents() {
    // One second after the parent passes; the parent's own second does not.
    for (salt, expected) in [
        (6, vec![]),
        (
            5,
            vec![(PeerId(1), DisconnectReason::TimestampNotAfterParent)],
        ),
    ] {
        let mut node = new_node();
        connect_with_work(&mut node, 1, true, Work::from(6));
        let first = block_on(node.head().hash, &[], 5);
        let second = block_on(first.hash(), &[], salt);
        let headers = vec![with_aux_pow(first.header), with_aux_pow(second.header)];
        node.handle_message(PeerId(1), Message::Headers(headers), NOW);
        assert_eq!(disconnects(&node.drain_actions()), expected);
    }
}

#[test]
fn a_block_stamped_too_far_ahead_is_dropped_unpenalized_and_accepted_later() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let max_future = node.config().max_future_timestamp_secs;

    // One second past the bound: nothing is kept of the block and nobody pays for it.
    let block = block_on(genesis, &[], max_future + 1);
    let actions = announce(&mut node, peer, &block);
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(bans(&actions), vec![]);
    assert!(node.pending().is_empty());
    assert_eq!(node.head().hash, genesis);

    // The same block a second later is at the bound, and is taken.
    node.handle_message(peer, Message::BlockAnnounce(block.clone()), NOW + 1);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert_eq!(node.head().hash, block.hash());
}

#[test]
fn a_block_stamped_too_far_ahead_is_still_held_to_the_commitment_rule() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let max_future = node.config().max_future_timestamp_secs;
    let mut block = block_on(node.head().hash, &[], max_future + 1);
    block.tx_list = vec![entry_of_hash(TxHash::from([7; 32]))];
    let actions = announce(&mut node, peer, &block);
    assert_eq!(
        disconnects(&actions),
        vec![(peer, DisconnectReason::CommitmentMismatch)]
    );
}

#[test]
fn a_sync_stops_unpenalized_at_a_header_stamped_too_far_ahead() {
    let mut node = new_node();
    // The peer claims the work of both blocks; the node takes one of them for now.
    connect_with_work(&mut node, 1, true, Work::from(6));
    let max_future = node.config().max_future_timestamp_secs;
    let first = block_on(node.head().hash, &[], 1);
    let too_new = block_on(first.hash(), &[], max_future + 1);
    let headers = vec![with_aux_pow(first.header), with_aux_pow(too_new.header)];
    node.handle_message(PeerId(1), Message::Headers(headers), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    let sent = messages_to(&actions, PeerId(1));
    assert!(sent.contains(&Message::GetBlockTxHashes(vec![first.hash()])));
    assert!(!sent.iter().any(|message| matches!(
        message,
        Message::GetBlockTxHashes(hashes) if hashes.contains(&too_new.hash())
    )));
}

#[test]
fn a_template_on_a_head_stamped_ahead_of_the_clock_is_stamped_after_the_head() {
    let mut node = node_with(with_rebuild_interval(5));
    assert!(node.request_template(NOW).is_some());
    let peer = pool_peer(&mut node, 1);
    let max_future = node.config().max_future_timestamp_secs;
    // A head as far ahead of this node's clock as the bound allows.
    let head = block_on(node.head().hash, &[], max_future);
    announce(&mut node, peer, &head);
    assert_eq!(node.head().hash, head.hash());
    // A block on it would be stamped past the bound: none is built yet.
    assert!(node.template().is_none());

    let stamped = |node: &mut TestNode, now: u64| {
        node.request_template(now)
            .map(|template| template.timestamp)
    };
    // Built at the first request that can, though no rebuild interval passed. Until the clock
    // passes the head the block is stamped a second after the head; from then on it carries
    // the clock.
    assert_eq!(stamped(&mut node, NOW + 1), Some(NOW + max_future + 1));
    assert_eq!(
        stamped(&mut node, NOW + max_future),
        Some(NOW + max_future + 1)
    );
    assert_eq!(
        stamped(&mut node, NOW + max_future + 5),
        Some(NOW + max_future + 5)
    );
}

#[test]
fn headers_that_do_not_chain_disconnect_the_peer() {
    let mut node = new_node();
    connect_with_work(&mut node, 1, true, Work::from(8));
    let stray = block_on(BlockHash::from([9; 32]), &[], 1);
    node.handle_message(
        PeerId(1),
        Message::Headers(vec![with_aux_pow(stray.header)]),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(PeerId(1), DisconnectReason::HeadersNotLinked)]
    );
}

#[test]
fn the_next_page_of_headers_waits_while_a_peers_backlog_is_at_its_cap() {
    let mut config = funded(&[(1, FUNDS)]);
    config.max_headers_per_reply = 2;
    config.max_pending_headers_per_peer = 2;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let mut blocks = Vec::new();
    let mut parent = genesis;
    for nonce in 1..=3u64 {
        let block = block_on(parent, &[], nonce);
        parent = block.hash();
        blocks.push(block);
    }
    connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);
    let headers: Vec<HeaderWithAuxPow> = blocks[..2]
        .iter()
        .map(|block| with_aux_pow(block.header))
        .collect();
    node.handle_message(source, Message::Headers(headers), NOW);
    // A full page, whose headers are stored and fill the backlog: their hash lists are asked
    // for, and the next page waits.
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![Message::GetBlockTxHashes(vec![
            blocks[0].hash(),
            blocks[1].hash()
        ])]
    );
    assert!(node.peer(source).unwrap().headers_paused);
    // Once their blocks are stored, the header sync resumes from the last header.
    node.handle_message(source, tx_hashes_reply(&blocks[..2]), NOW);
    assert_eq!(node.head().hash, blocks[1].hash());
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![Message::GetHeaders(GetHeaders {
            locator: vec![blocks[1].hash(), blocks[0].hash(), genesis],
            stop_hash: None
        })]
    );
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(blocks[2].header)]),
        NOW,
    );
    node.handle_message(source, tx_hashes_reply(&blocks[2..]), NOW);
    assert_eq!(node.head().hash, blocks[2].hash());
    assert!(node.is_synced());
}

#[test]
fn a_list_the_peer_lacks_is_asked_for_again_at_a_bad_point_each_until_the_peer_is_disconnected() {
    let mut node = new_node();
    let genesis = node.head().hash;
    let block = block_on(genesis, &[], 1);
    connect_with_work(&mut node, 1, true, Work::from(4));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    let asks = vec![Message::GetBlockTxHashes(vec![block.hash()])];
    assert_eq!(messages_to(&node.drain_actions(), source), asks);
    let not_found = Message::BlockTxHashes(BlockTxHashesReply {
        blocks: vec![],
        not_found: vec![block.hash()],
    });
    // The first miss falls where a minute of the scores starts, so they are halved at the
    // third: it leaves the peer at two points, and the fourth, a minute and a half after
    // the first, disconnects it. A first miss in the second half of that minute makes it
    // the fifth.
    let mut now = NOW;
    for points in [1, 2, 2] {
        // The peer may be fetching the list itself: it is asked again, and not before the
        // wait ends.
        node.handle_message(source, not_found.clone(), now);
        assert_eq!(node.peer(source).unwrap().bad_points, points);
        node.tick(now + TX_LIST_RETRY_WAIT_SECS - 1);
        assert_eq!(messages_to(&node.drain_actions(), source), vec![]);
        now += TX_LIST_RETRY_WAIT_SECS;
        node.tick(now);
        let actions = node.drain_actions();
        assert_eq!(disconnects(&actions), vec![]);
        assert_eq!(messages_to(&actions, source), asks);
    }
    // One miss more: the peer does not have the lists of the headers it gave.
    node.handle_message(source, not_found, now);
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(source, DisconnectReason::RepeatedMinorFaults)]
    );
}

#[test]
fn headers_hash_lists_and_transactions_are_served_from_the_chain() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let (blocks, first_tx, third_tx) = three_blocks(genesis);
    for block in &blocks {
        announce(&mut node, peer, block);
    }
    node.handle_message(peer, txs_reply(&[&first_tx]), NOW);
    node.handle_message(peer, txs_reply(&[&third_tx]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, blocks[2].hash());

    let asker = pool_peer(&mut node, 2);
    node.handle_message(
        asker,
        Message::GetHeaders(GetHeaders {
            locator: vec![blocks[0].hash(), genesis],
            stop_hash: None,
        }),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), asker),
        vec![Message::Headers(vec![
            with_aux_pow(blocks[1].header),
            with_aux_pow(blocks[2].header)
        ])]
    );
    let unknown = BlockHash::from([9; 32]);
    node.handle_message(
        asker,
        Message::GetBlockTxHashes(vec![blocks[2].hash(), unknown]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), asker),
        vec![Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![BlockTxHashes {
                block_hash: blocks[2].hash(),
                tx_list: vec![TxListEntry::of_transaction(&third_tx, TEST_NETWORK)]
            }],
            not_found: vec![unknown]
        })]
    );
    let missing = TxHash::from([8; 32]);
    node.handle_message(
        asker,
        Message::GetTxs(vec![third_tx.tx_hash(TEST_NETWORK), missing]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), asker),
        vec![Message::Txs(TxsReply {
            txs: vec![third_tx],
            not_found: vec![missing]
        })]
    );
    // A locator with nothing on our chain is another network.
    node.handle_message(
        asker,
        Message::GetHeaders(GetHeaders {
            locator: vec![unknown],
            stop_hash: None,
        }),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(asker, DisconnectReason::UnknownLocator)]
    );
}

// Block production (design §6).

#[test]
fn the_first_block_is_empty_and_its_reward_is_the_first_balance() {
    // An empty genesis state: nobody can pay, so block 1 holds no transaction.
    let reward = 2 * gas_creating() + 400;
    let mut rules = rules();
    rules.reward = Amount(reward);
    let mut node = Node::new(with_producer(config()), MemoryStorage::new(), rules, NOW).unwrap();
    let template = node.request_template(NOW + 1).unwrap().clone();
    assert_eq!(template.height, Height(1));
    assert!(template.tx_list.is_empty());
    assert_eq!(template.header(address(PRODUCER)).gas_used, GasAmount(0));
    assert_eq!(balance(&node, PRODUCER), 0);

    // The candidate that pays the address its call names is the template's block.
    let found = mine_candidate(&mut node, address(PRODUCER), NOW + 1);
    assert_eq!(found.header, template.header(address(PRODUCER)));
    assert_eq!(node.head().hash, found.block_hash);
    assert_eq!(balance(&node, PRODUCER), reward);

    // The producer can spend its reward from the next block on: no waiting period.
    let spend = transaction(PRODUCER, 0, 2, 1, 400);
    assert_eq!(
        node.submit_transaction(spend.clone(), NOW + 2),
        SubmitOutcome::Pool
    );
    let template = node.request_template(NOW + 3).unwrap().clone();
    // Listed with the key of the copy the template executed.
    assert_eq!(
        template.tx_list,
        vec![TxListEntry::of_transaction(&spend, TEST_NETWORK)]
    );
    // The genesis state is empty: the transfer creates account 1's record.
    assert_eq!(
        template.header(address(PRODUCER)).gas_used,
        one_transfer_gas_creating()
    );
    let found = mine_candidate(&mut node, address(PRODUCER), NOW + 3);
    assert_eq!(found.header, template.header(address(PRODUCER)));
    assert_eq!(balance(&node, 1), 400);
    assert_eq!(balance(&node, PRODUCER), 2 * reward - 400);
    assert!(node.pool().is_empty());
}

#[test]
fn a_template_takes_pool_transactions_by_price_and_an_own_block_goes_to_all_peers() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])));
    let (pool, observer) = (pool_peer(&mut node, 1), plain_peer(&mut node, 2));
    let (low, high, at_minimum, cheaper) = (
        transaction(1, 0, 2, 9, 1),
        transaction(2, 0, 5, 9, 1),
        bid(3, 9, 1),
        transaction(2, 0, 4, 9, 2),
    );
    for tx in [&low, &high, &at_minimum, &cheaper] {
        node.submit_transaction((*tx).clone(), NOW);
    }
    let template = node.request_template(NOW + 1).unwrap().clone();
    // All three bids compete, including the minimum. The first creates account 9.
    assert_eq!(
        listed_tx_hashes(&template.tx_list),
        vec![
            high.tx_hash(TEST_NETWORK),
            low.tx_hash(TEST_NETWORK),
            at_minimum.tx_hash(TEST_NETWORK)
        ]
    );
    assert_eq!(
        template.header(address(PRODUCER)).gas_used,
        GasAmount(one_transfer_gas_creating().0 + 2 * one_transfer_gas().0)
    );
    assert_eq!(
        template.header(address(PRODUCER)).tx_list_commitment,
        tx_list_root(&template.tx_list)
    );

    // The candidate that pays the address its call names is the template's block, stamped at the
    // template's time whenever it is asked for.
    let candidate = mine_candidate(&mut node, address(PRODUCER), NOW + 1);
    let (mined, block_hash) = (candidate.header, candidate.block_hash);
    assert_eq!(mined, template.header(address(PRODUCER)));
    let actions = node.drain_actions();
    let announced = Message::BlockAnnounce(relayed(mined, template.tx_list.clone()));
    assert!(messages_to(&actions, pool).contains(&announced));
    assert!(messages_to(&actions, observer).contains(&announced));
    assert_eq!(node.head().hash, block_hash);
    assert_eq!(balance(&node, 9), 102);
    assert_eq!(
        balance(&node, PRODUCER),
        REWARD + 5 * gas_creating() + 3 * gas()
    );
    assert!(node.pool().is_empty());
}

#[test]
fn a_transaction_enters_a_template_only_once_mature() {
    let mut config = with_producer(funded(&[(1, FUNDS)]));
    config.producer.as_mut().unwrap().maturity_secs = 5;
    let mut node = node_with(config);
    let tx = transaction(1, 0, 2, 2, 100);
    node.submit_transaction(tx.clone(), NOW);
    let template = node.request_template(NOW + 4).unwrap();
    assert!(template.tx_list.is_empty());
    let template = node.request_template(NOW + 5).unwrap();
    assert_eq!(
        listed_tx_hashes(&template.tx_list),
        vec![tx.tx_hash(TEST_NETWORK)]
    );
}

#[test]
fn a_node_that_is_not_a_producer_has_no_template() {
    let mut node = new_node();
    assert!(node.template().is_none());
    assert!(node.request_template(NOW + 1).is_none());
}

// Restart (design §5.3 E9).

#[test]
fn test_restart_restores_blocks_and_state_but_drops_local_and_relayed_bids() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let included = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &included);
    let block = block_on(genesis, &[&included], 1);
    announce(&mut node, peer, &block);
    // A block that failed state validation, a pool transaction.
    let bad = transaction(3, 5, 2, 2, 100);
    let invalid = block_on(block.hash(), &[&bad], 2);
    announce(&mut node, peer, &invalid);
    node.handle_message(peer, txs_reply(&[&bad]), NOW);
    let pooled = transaction(2, 0, 2, 3, 10);
    deliver(&mut node, peer, &pooled);
    let local = transaction(3, 0, 2, 2, 10);
    assert_eq!(
        node.submit_transaction(local.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(node.pool().len(), 2);
    let head = node.head();
    let accounts: Vec<AccountRecord> = (1..=3).map(|seed| node.account(address(seed))).collect();

    let mut restarted = Node::new(
        node.config().clone(),
        node.into_storage(),
        rules(),
        NOW + 60,
    )
    .unwrap();
    let actions = restarted.drain_actions();
    assert_eq!(head_changes(&actions), vec![head]);
    assert_eq!(restarted.head(), head);
    // The state is read from the tables, not replayed.
    let reloaded: Vec<AccountRecord> = (1..=3)
        .map(|seed| restarted.account(address(seed)))
        .collect();
    assert_eq!(reloaded, accounts);
    assert_eq!(restarted.metrics().signatures_verified, 0);
    assert!(restarted.pool().is_empty());
    assert!(!restarted.storage().has_tx(pooled.tx_hash(TEST_NETWORK)));
    assert!(!restarted.storage().has_tx(local.tx_hash(TEST_NETWORK)));
    assert!(restarted.chain().is_invalid(invalid.hash()));
    assert!(restarted.chain().is_on_main_chain(block.hash()));
    assert!(restarted.storage().has_tx(included.tx_hash(TEST_NETWORK)));
    assert!(
        restarted.storage().has_tx(bad.tx_hash(TEST_NETWORK)),
        "kept with its stored block"
    );
}

#[test]
fn a_restart_rejects_a_missing_height_before_writing_anything() {
    let config = funded(&[(1, 500)]);
    let node = node_with(config.clone());
    let mut head = node.head();
    head.height = Height(2);
    let mut inner = node.into_storage();
    inner.write(vec![
        WriteOp::ConnectHead { head },
        WriteOp::PutScore {
            ip: ip(1),
            score: 2,
        },
    ]);
    let storage = CountingStorage {
        inner,
        read_only: true,
        ..CountingStorage::default()
    };
    assert_eq!(
        Node::new(config, storage, rules(), NOW).err(),
        Some(ChainRecoveryError::MissingHeight(Height(1)))
    );
}

#[test]
fn a_node_restarts_on_the_upgrades_of_its_chain_and_is_refused_on_others() {
    let mut node = node_with(upgraded(config()));
    let peer = pool_peer(&mut node, 1);
    extend_to(&mut node, peer, SECOND_UPGRADE.height.plus(2));
    let head = node.head();
    let node = Node::new(upgraded(config()), node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(node.head(), head);

    let refusal = Node::new(config(), node.into_storage(), rules(), NOW).err();
    assert_eq!(
        refusal.unwrap().to_string(),
        "the stored block at height 3 follows upgrade 0x01020304, and this release has \
         0xc427aef6 there: read \"Upgrading a network\" in docs/DEVNET.md before deleting any data"
    );
}

#[test]
fn a_side_branch_of_another_upgrade_is_refused_before_anything_is_written() {
    let mut node = node_with(config());
    let peer = pool_peer(&mut node, 1);
    extend_to(&mut node, peer, SECOND_UPGRADE.height.minus(1).unwrap());
    // Stored without fork choice, as by a stop between the two: more work than the head.
    let side_block = block_on(node.head().hash, &[], 77);
    store_unconnected(&mut node.storage, &side_block);
    let storage = CountingStorage {
        inner: node.into_storage(),
        read_only: true,
        ..CountingStorage::default()
    };
    let refusal = Node::new(upgraded(config()), storage, rules(), NOW).err();
    assert_eq!(
        refusal,
        Some(ChainRecoveryError::OtherUpgrade {
            height: SECOND_UPGRADE.height,
            stored_id: Upgrade::LAUNCH.id,
            expected_id: SECOND_UPGRADE.id,
        })
    );
}

#[test]
fn test_new_node_stores_the_genesis_header_of_its_config() {
    let config = funded(&[(1, 500)]);
    let genesis = config.genesis_header(&rules());
    let node = node_with(config);
    assert_eq!(node.head().hash, genesis.hash());
    assert_eq!(node.head().height, Height::GENESIS);
    assert_eq!(
        node.storage()
            .header(genesis.hash())
            .map(|stored| stored.header),
        Some(genesis)
    );
}

#[test]
fn genesis_accounts_are_written_once() {
    let node = node_with(funded(&[(1, 500)]));
    assert_eq!(balance(&node, 1), 500);
    assert_eq!(*node.storage().account(address(1)).balance, 500);
    // A restart reads the accounts without writing them again.
    let storage = CountingStorage {
        inner: node.into_storage(),
        read_only: true,
        ..CountingStorage::default()
    };
    let restarted = Node::new(funded(&[(1, 500)]), storage, rules(), NOW).unwrap();
    assert_eq!(restarted.account(address(1)).balance, Amount(500));
    assert_eq!(restarted.account(address(2)).balance, Amount(0));
}

#[test]
fn a_restart_rejects_another_launch_reward_before_writing_anything() {
    let node = node_with(config());
    let stored = node.head().hash;
    let storage = CountingStorage {
        inner: node.into_storage(),
        read_only: true,
        ..CountingStorage::default()
    };
    let other_rules = FixedTargetRules { reward: Amount(7) };
    let expected = config().genesis_header(&other_rules).hash();
    assert_eq!(
        Node::new(config(), storage, other_rules, NOW).err(),
        Some(ChainRecoveryError::OtherGenesis { stored, expected })
    );
}

#[test]
fn a_replaced_transaction_is_kept_only_until_its_pending_block_expires() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.pool_tx_ttl_secs = 5;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let pooled = transaction(1, 0, 10, 2, 100);
    deliver(&mut node, peer, &pooled);
    let never_arrives = transaction(2, 0, 2, 3, 5);
    let block = block_on(node.head().hash, &[&pooled, &never_arrives], 1);
    announce(&mut node, peer, &block);
    assert!(node.pool().contains(pooled.tx_hash(TEST_NETWORK)));
    assert!(!node.pending().holds(pooled.tx_hash(TEST_NETWORK)));

    // After replacement the pending block alone holds the transaction.
    let replacing = transaction(1, 0, 12, 2, 100);
    deliver(&mut node, peer, &replacing);
    assert_eq!(
        node.pool().of_sender(address(1)),
        Some(replacing.tx_hash(TEST_NETWORK))
    );
    assert!(!node.storage().has_tx(pooled.tx_hash(TEST_NETWORK)));
    assert!(node.pending().holds(pooled.tx_hash(TEST_NETWORK)));
    assert_eq!(
        node.metrics().held_bytes,
        u64::try_from(size_bytes(&pooled)).unwrap()
    );
    // Peers are still served it.
    node.handle_message(
        peer,
        Message::GetTxs(vec![pooled.tx_hash(TEST_NETWORK)]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![txs_reply(&[&pooled])]
    );

    // The replacement expires first. Forgetting the block must leave the sender's slot empty.
    node.tick(NOW + 6);
    assert!(node.pool().of_sender(address(1)).is_none());
    assert!(node.pending().holds(pooled.tx_hash(TEST_NETWORK)));
    let forget = node.config().pending_forget_intervals * node.config().block_interval_secs;
    node.tick(NOW + forget + 1);
    assert!(node.pending().is_empty());
    assert!(!node.pending().holds(pooled.tx_hash(TEST_NETWORK)));
    assert!(node.pool().of_sender(address(1)).is_none());
    assert!(!node.storage().has_tx(pooled.tx_hash(TEST_NETWORK)));
}

#[test]
fn past_the_held_bytes_cap_the_oldest_of_equally_deep_pending_blocks_is_forgotten_first() {
    // Ahead of their accounts' nonces, so the pool refuses them: only the blocks hold them.
    let (older_tx, newer_tx) = (transaction(1, 3, 2, 2, 100), transaction(2, 3, 2, 3, 100));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&older_tx).max(size_bytes(&newer_tx));
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let older = block_on(genesis, &[&older_tx, &transaction(3, 0, 2, 1, 5)], 1);
    let newer = block_on(genesis, &[&newer_tx, &transaction(3, 1, 2, 1, 5)], 2);

    node.handle_message(peer, Message::BlockAnnounce(older.clone()), NOW);
    node.handle_message(peer, txs_reply(&[&older_tx]), NOW);
    assert!(node.pending().holds(older_tx.tx_hash(TEST_NETWORK)));
    node.handle_message(peer, Message::BlockAnnounce(newer.clone()), NOW + 1);
    node.handle_message(peer, txs_reply(&[&newer_tx]), NOW + 1);
    node.drain_actions();

    // Both held would pass the cap. Both parents are stored, so the one that waited longer
    // goes, and its transaction with it.
    assert!(!node.pending().contains(older.hash()));
    assert!(node.pending().contains(newer.hash()));
    assert!(!node.pending().holds(older_tx.tx_hash(TEST_NETWORK)));
    assert!(node.pending().holds(newer_tx.tx_hash(TEST_NETWORK)));
    assert_eq!(
        node.metrics().held_bytes,
        u64::try_from(size_bytes(&newer_tx)).unwrap()
    );
    assert_eq!(node.storage().tx_hashes(), vec![]);
}

#[test]
fn test_restart_discards_transactions_held_only_for_pending_blocks() {
    let config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    let mut node = node_with(config.clone());
    let peer = pool_peer(&mut node, 1);
    let included = transaction(2, 0, 2, 3, 5);
    deliver(&mut node, peer, &included);
    let block = block_on(node.head().hash, &[&included], 1);
    announce(&mut node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    let pooled = transaction(3, 0, 2, 1, 5);
    deliver(&mut node, peer, &pooled);
    // Held for a pending block that never completes.
    let (ahead, missing) = (transaction(1, 3, 2, 2, 100), transaction(1, 0, 2, 2, 100));
    let pending = block_on(block.hash(), &[&ahead, &missing], 2);
    announce(&mut node, peer, &pending);
    node.handle_message(peer, txs_reply(&[&ahead]), NOW);
    node.drain_actions();
    assert!(node.pending().holds(ahead.tx_hash(TEST_NETWORK)));

    let restarted: TestNode = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(
        restarted.storage().tx_hashes(),
        vec![included.tx_hash(TEST_NETWORK)]
    );
    assert!(restarted.pending().is_empty());
    assert_eq!(restarted.metrics().held_bytes, 0);
}

mod held_for_pending_property {
    use proptest::prelude::*;

    use super::*;

    /// Each sender has two competing bids at nonce 0 and one transaction at nonce 1.
    fn universe() -> Vec<Transaction> {
        let mut txs = Vec::new();
        for from in 1..=3_u8 {
            let to = from % 3 + 1;
            txs.push(transaction(from, 0, 10, to, 5));
            txs.push(transaction(from, 0, 12, to, 5));
            txs.push(transaction(from, 1, 10, to, 5));
        }
        txs
    }

    #[derive(Clone, Debug)]
    enum Step {
        /// The peer announces the block at this index.
        AnnounceBlock(usize),
        /// The peer announces the transaction at this index and serves it if asked.
        OfferTx(usize),
        /// The clock moves on this many seconds.
        Tick(u64),
        Restart,
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..4_usize).prop_map(Step::AnnounceBlock),
            (0..9_usize).prop_map(Step::OfferTx),
            (1..40_u64).prop_map(Step::Tick),
            Just(Step::Restart),
        ]
    }

    /// Only stored blocks can leave transaction rows behind.
    fn check(node: &TestNode, universe: &[Transaction]) {
        let mut held_bytes = 0;
        for transaction in universe {
            let tx_hash = transaction.tx_hash(TEST_NETWORK);
            if node.pending().holds(tx_hash) {
                assert!(node.pending().lists(tx_hash), "held but listed by no block");
                assert!(!node.storage().has_tx(tx_hash), "held and stored");
                assert!(!node.pool().contains(tx_hash), "held and pooled");
                held_bytes += size_bytes(transaction);
            }
            if node.storage().has_tx(tx_hash) {
                assert!(
                    !node.storage().blocks_including(tx_hash).is_empty(),
                    "a transaction row without a stored block"
                );
            }
        }
        assert_eq!(node.pending().held_bytes(), held_bytes);
        assert!(held_bytes <= node.config().max_held_bytes);
        assert_eq!(
            node.storage().num_txs(),
            universe
                .iter()
                .filter(|transaction| node.storage().has_tx(transaction.tx_hash(TEST_NETWORK)))
                .count(),
            "a row outside the universe"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn test_only_stored_blocks_persist_transactions(
            listings in proptest::collection::vec(proptest::collection::btree_set(0..9_usize, 1..4), 4),
            steps in proptest::collection::vec(step(), 1..40),
        ) {
            let universe = universe();
            let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
            config.max_held_bytes = 2 * size_bytes(&universe[0]);
            let mut node = node_with(config.clone());
            let peer = pool_peer(&mut node, 1);
            let genesis = node.head().hash;
            let blocks: Vec<RelayedBlock> = listings
                .iter()
                .zip(1_u64..)
                .map(|(listing, nonce)| {
                    let txs: Vec<&Transaction> = listing.iter().map(|index| &universe[*index]).collect();
                    block_on(genesis, &txs, nonce)
                })
                .collect();
            let mut now = NOW;
            for step in steps {
                match step {
                    Step::AnnounceBlock(index) => {
                        node.handle_message(peer, Message::BlockAnnounce(blocks[index].clone()), now);
                    }
                    Step::OfferTx(index) => {
                        let transaction = &universe[index];
                        node.handle_message(peer, Message::TxAnnounce(vec![transaction.tx_hash(TEST_NETWORK)]), now);
                        node.handle_message(peer, txs_reply(&[transaction]), now);
                    }
                    Step::Tick(secs) => {
                        now += secs;
                        node.tick(now);
                    }
                    Step::Restart => {
                        node = Node::new(config.clone(), node.into_storage(), rules(), now).unwrap();
                        pool_peer(&mut node, 1);
                    }
                }
                node.drain_actions();
                check(&node, &universe);
            }
        }
    }
}

#[test]
fn a_pool_transaction_aged_into_held_past_the_cap_is_forgotten_in_the_same_tick() {
    let pooled = transaction(1, 0, 10, 2, 100);
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    // Below one transaction, so holding any passes the cap; the pool drops a transaction
    // before the pending block's own timeout.
    config.max_held_bytes = size_bytes(&pooled) - 1;
    config.pool_tx_ttl_secs = 5;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    deliver(&mut node, peer, &pooled);
    let block = block_on(node.head().hash, &[&pooled, &transaction(2, 0, 2, 3, 5)], 1);
    announce(&mut node, peer, &block);
    assert!(node.pending().contains(block.hash()));
    assert_eq!(node.metrics().held_bytes, 0, "already in the pool");

    // Aging drops it from the pool into `held`, past the cap: the same tick forgets the block.
    node.tick(NOW + 6);
    assert!(!node.pending().contains(block.hash()));
    assert_eq!(node.metrics().held_bytes, 0);
}

#[test]
fn blocks_that_share_their_held_transaction_are_forgotten_until_the_cap_holds() {
    // Ahead of its account's nonce, so only the blocks hold it; each block also waits for a
    // transaction of its own that never arrives, so neither completes.
    let shared = transaction(1, 3, 2, 2, 100);
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&shared) - 1;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[&shared, &transaction(2, 0, 2, 3, 5)], 1);
    let second = block_on(genesis, &[&shared, &transaction(3, 0, 2, 1, 5)], 2);
    node.handle_message(peer, Message::BlockAnnounce(first.clone()), NOW);
    node.handle_message(peer, Message::BlockAnnounce(second.clone()), NOW + 1);
    node.handle_message(peer, txs_reply(&[&shared]), NOW + 1);
    node.drain_actions();

    // Forgetting the first frees nothing while the second lists it too: both go.
    assert!(node.pending().is_empty());
    assert_eq!(node.metrics().held_bytes, 0);
}

#[test]
fn a_header_sync_whose_queued_headers_lost_their_parent_ends_and_keeps_the_peer() {
    // Ahead of its account's nonce, so only the block holds it; the other never arrives.
    let (ahead, never_arrives) = (transaction(1, 3, 2, 2, 5), transaction(2, 0, 2, 3, 5));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&ahead) - 1;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let parent = block_on(genesis, &[&ahead, &never_arrives], 1);
    let child = block_on(parent.hash(), &[], 2);

    // The parent is announced and pending; a header sync queues the child on top of it.
    let announcer = pool_peer(&mut node, 2);
    announce(&mut node, announcer, &parent);
    connect_with_work(&mut node, 1, true, Work::from(6));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(parent.header),
            with_aux_pow(child.header),
        ]),
        NOW,
    );
    let asked = messages_to(&node.drain_actions(), source);
    let Some(Message::GetBlockTxHashes(requested)) = asked
        .iter()
        .find(|message| matches!(message, Message::GetBlockTxHashes(_)))
    else {
        panic!("no hash lists asked for: {asked:?}");
    };
    let lists: Vec<RelayedBlock> = [&parent, &child]
        .into_iter()
        .filter(|block| requested.contains(&block.hash()))
        .cloned()
        .collect();

    // The parent's transaction passes the cap, and the parent is forgotten: an announced
    // block, which no sync is fetching.
    node.handle_message(announcer, txs_reply(&[&ahead]), NOW);
    node.drain_actions();
    assert!(!node.pending().contains(parent.hash()));
    assert_eq!(node.metrics().held_bytes, 0);

    // The child's ID list finds no parent: no fault of the peer's, which stays. The sync ends
    // there, and the node mines again.
    node.handle_message(source, tx_hashes_reply(&lists), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert!(!node.pending().contains(child.hash()));
    assert!(!node.peer(source).unwrap().is_syncing());
    assert!(node.is_synced());
}

#[test]
fn forgetting_a_subtree_asks_for_no_transaction_of_a_block_in_it() {
    let (first_tx, second_tx, third_tx) = (
        transaction(1, 0, 2, 2, 5),
        transaction(2, 0, 2, 3, 5),
        transaction(3, 0, 2, 1, 5),
    );
    let mut node = new_node();
    let genesis = node.head().hash;
    let first = block_on(genesis, &[&first_tx], 1);
    let second = block_on(first.hash(), &[&second_tx], 2);
    let third = block_on(second.hash(), &[&third_tx], 3);
    connect_with_work(&mut node, 1, true, Work::from(8));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(first.header),
            with_aux_pow(second.header),
            with_aux_pow(third.header),
        ]),
        NOW,
    );
    node.handle_message(source, Message::Headers(vec![]), NOW);
    node.drain_actions();
    // A window of two: the first two blocks' transactions are asked for, the third waits.
    node.handle_message(
        source,
        tx_hashes_reply(&[first.clone(), second.clone(), third.clone()]),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), source),
        vec![listed_request(&[&first_tx, &second_tx])]
    );

    // Forgetting the first with its descendants frees the window, but the third is gone too:
    // nothing is asked for it.
    node.drop_pending_subtree(first.hash(), false, NOW);
    assert!(node.pending().is_empty());
    assert_eq!(asked_of(&node.drain_actions(), source), vec![]);
    assert!(!node.in_flight.contains_key(&third_tx.tx_hash(TEST_NETWORK)));
}

#[test]
fn past_the_held_bytes_cap_a_deeper_pending_block_goes_before_an_older_shallow_one() {
    // Ahead of their accounts' nonces, so the pool refuses them: only the blocks hold them.
    let (shallow_tx, deep_tx) = (transaction(1, 3, 2, 2, 100), transaction(2, 3, 2, 3, 100));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&shallow_tx).max(size_bytes(&deep_tx));
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    // The oldest block, on a stored parent, holds a transaction.
    let shallow = block_on(genesis, &[&shallow_tx, &transaction(3, 0, 2, 1, 5)], 1);
    // A pending parent that holds nothing, and its child, which holds a transaction.
    let parent = block_on(genesis, &[&transaction(3, 1, 2, 1, 5)], 2);
    let deep = block_on(parent.hash(), &[&deep_tx], 3);

    node.handle_message(peer, Message::BlockAnnounce(shallow.clone()), NOW);
    node.handle_message(peer, txs_reply(&[&shallow_tx]), NOW);
    node.handle_message(peer, Message::BlockAnnounce(parent.clone()), NOW + 1);
    node.handle_message(peer, Message::BlockAnnounce(deep.clone()), NOW + 2);
    node.handle_message(peer, txs_reply(&[&deep_tx]), NOW + 2);
    node.drain_actions();

    // The child waits on a pending parent, so it goes first, though the shallow block is
    // older: that brings the map within the cap, and the rest stay.
    assert!(!node.pending().contains(deep.hash()));
    assert!(node.pending().contains(shallow.hash()));
    assert!(node.pending().contains(parent.hash()));
    assert_eq!(
        node.metrics().held_bytes,
        u64::try_from(size_bytes(&shallow_tx)).unwrap()
    );
}

#[test]
fn a_header_sync_whose_blocks_age_out_ends_and_the_node_mines_again() {
    let mut config = with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]));
    config.max_headers_per_reply = 4;
    let mut node = node_with(config.clone());
    let genesis = node.head().hash;
    let mut chain = Vec::new();
    for nonce in 0..4 {
        let tx = transaction(1, nonce, 2, 2, 5);
        let parent = chain.last().map_or(genesis, RelayedBlock::hash);
        chain.push(block_on(parent, &[&tx], nonce + 1));
    }
    connect_with_work(&mut node, 1, true, Work::from(10));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(
            chain
                .iter()
                .map(|block| with_aux_pow(block.header))
                .collect(),
        ),
        NOW,
    );
    node.handle_message(source, Message::Headers(vec![]), NOW);
    node.handle_message(source, tx_hashes_reply(&chain), NOW);
    node.drain_actions();
    // Every hash list is in: nothing is queued or asked for but the transactions.
    let state = node.peer(source).unwrap();
    assert!(state.header_queue.is_empty() && state.tx_hashes_in_flight.is_empty());

    // The transactions never come and the blocks are forgotten by age, as an announced block
    // would be. Nothing of the sync is left: it ends, with no disconnect and no new request,
    // and the node builds on its head again for the next mining call.
    let forgotten_at = NOW + config.pending_forget_intervals * config.block_interval_secs + 1;
    node.tick(forgotten_at);
    let actions = node.drain_actions();
    assert!(node.pending().is_empty());
    assert_eq!(disconnects(&actions), vec![]);
    assert!(node.is_synced());
    let head = node.head().hash;
    assert_eq!(
        node.request_template(forgotten_at)
            .unwrap()
            .header(address(PRODUCER))
            .parent_hash,
        head
    );
    assert!(
        !messages_to(&actions, source)
            .iter()
            .any(|message| matches!(message, Message::GetHeaders(_)))
    );
}

#[test]
fn past_the_held_bytes_cap_blocks_holding_nothing_are_kept_while_others_release_bytes() {
    // Ahead of its account's nonce, so only the announced block holds it.
    let ahead = transaction(3, 3, 2, 1, 5);
    let mut config = with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]));
    config.max_held_bytes = size_bytes(&ahead) - 1;
    config.max_headers_per_reply = 4;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let mut chain = Vec::new();
    for nonce in 0..4 {
        let tx = transaction(1, nonce, 2, 2, 5);
        let parent = chain.last().map_or(genesis, RelayedBlock::hash);
        chain.push(block_on(parent, &[&tx], nonce + 1));
    }
    connect_with_work(&mut node, 1, true, Work::from(10));
    let source = PeerId(1);
    node.handle_message(
        source,
        Message::Headers(
            chain
                .iter()
                .map(|block| with_aux_pow(block.header))
                .collect(),
        ),
        NOW,
    );
    node.handle_message(source, Message::Headers(vec![]), NOW);
    node.handle_message(source, tx_hashes_reply(&chain), NOW);
    node.drain_actions();

    // Another peer's block on genesis holds a transaction past the cap. The sync's blocks are
    // deeper but hold nothing: the announced block goes, and they stay.
    let other = pool_peer(&mut node, 2);
    let held = block_on(genesis, &[&ahead, &transaction(2, 0, 2, 3, 5)], 9);
    node.handle_message(other, Message::BlockAnnounce(held.clone()), NOW);
    node.handle_message(other, txs_reply(&[&ahead]), NOW);
    node.drain_actions();
    assert!(!node.pending().contains(held.hash()));
    for block in &chain {
        assert!(node.pending().contains(block.hash()));
    }
    assert_eq!(node.metrics().held_bytes, 0);
    assert!(!node.is_synced());
}

// AuxPoWs (design §6.1).

/// AuxPoWs that are no proof of work of `block`: one of another block, one whose Bitcoin header no
/// longer holds its coinbase, and one that names another slot of the aux tree than the
/// chain's.
fn bad_aux_pows(block: &RelayedBlock) -> Vec<AuxPow> {
    let of_another_block = aux_pow(&header(block.header.parent_hash, 99));
    let mut with_another_merkle_root = (*block.aux_pow).clone();
    with_another_merkle_root.bitcoin_header[40] ^= 1;
    let in_another_slot = AuxPow {
        chain_index: block.aux_pow.chain_index + 1,
        ..(*block.aux_pow).clone()
    };
    assert_eq!(
        in_another_slot.check_commitment(&block.header.hash(), AUX_POW_CHAIN_ID),
        Err(AuxPowError::WrongChainIndex)
    );
    vec![of_another_block, with_another_merkle_root, in_another_slot]
}

#[test]
fn an_announced_block_with_a_bad_aux_pow_disconnects_its_relayer_and_is_accepted_with_a_good_one() {
    let genesis = new_node().head().hash;
    let good = block_on(genesis, &[], 1);
    for bad_aux_pow in bad_aux_pows(&good) {
        let mut node = new_node();
        let liar = pool_peer(&mut node, 1);
        let bad = RelayedBlock {
            aux_pow: Box::new(bad_aux_pow),
            ..good.clone()
        };
        let actions = announce(&mut node, liar, &bad);
        assert_eq!(
            disconnects(&actions),
            vec![(liar, DisconnectReason::InvalidProofOfWork)]
        );
        // The block hash does not cover the AuxPoW: nothing is held against the block.
        assert!(node.pending().is_empty());
        assert_eq!(node.metrics().invalid_blocks, 0);
        assert_eq!(node.head().hash, genesis);

        let honest = pool_peer(&mut node, 2);
        assert_eq!(disconnects(&announce(&mut node, honest, &good)), vec![]);
        assert_eq!(node.head().hash, good.hash());
        assert_eq!(
            node.storage().aux_pow(good.hash()),
            Some((*good.aux_pow).clone())
        );
    }
}

#[test]
fn a_synced_header_with_a_bad_aux_pow_disconnects_its_peer_and_is_accepted_with_a_good_one() {
    let genesis = new_node().head().hash;
    let good = block_on(genesis, &[], 1);
    for bad_aux_pow in bad_aux_pows(&good) {
        let mut node = new_node();
        connect_with_work(&mut node, 1, true, Work::from(4));
        let liar = PeerId(1);
        node.drain_actions();
        node.handle_message(
            liar,
            Message::Headers(vec![HeaderWithAuxPow {
                header: good.header,
                aux_pow: bad_aux_pow,
            }]),
            NOW,
        );
        let actions = node.drain_actions();
        assert_eq!(
            disconnects(&actions),
            vec![(liar, DisconnectReason::InvalidProofOfWork)]
        );
        // The hash list of a header whose AuxPoW fails is never asked for.
        assert_eq!(messages_to(&actions, liar), vec![]);
        assert_eq!(node.metrics().invalid_blocks, 0);

        connect_with_work(&mut node, 2, true, Work::from(4));
        let honest = PeerId(2);
        node.drain_actions();
        node.handle_message(
            honest,
            Message::Headers(vec![with_aux_pow(good.header)]),
            NOW,
        );
        let actions = node.drain_actions();
        assert_eq!(disconnects(&actions), vec![]);
        assert_eq!(
            messages_to(&actions, honest),
            vec![Message::GetBlockTxHashes(vec![good.hash()])]
        );
        node.handle_message(
            honest,
            Message::BlockTxHashes(BlockTxHashesReply {
                blocks: vec![BlockTxHashes {
                    block_hash: good.hash(),
                    tx_list: vec![],
                }],
                not_found: vec![],
            }),
            NOW,
        );
        assert_eq!(disconnects(&node.drain_actions()), vec![]);
        assert_eq!(node.head().hash, good.hash());
        // The block is stored with the AuxPoW its header came with.
        assert_eq!(
            node.storage().aux_pow(good.hash()),
            Some((*good.aux_pow).clone())
        );
    }
}

#[test]
fn another_valid_aux_pow_of_a_held_block_changes_nothing() {
    let mut node = new_node();
    let (first_peer, second_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));

    // A pending block: its transaction is not held.
    let missing = transaction(1, 0, 2, 2, 100);
    let pending = block_on(node.head().hash, &[&missing], 1);
    announce(&mut node, first_peer, &pending);
    assert_eq!(
        node.pending()
            .get(pending.hash())
            .map(|block| &block.aux_pow),
        Some(&pending.aux_pow)
    );
    let other_aux_pow = aux_pow_with_extra_nonce(&pending.header, 1);
    assert_ne!(other_aux_pow, *pending.aux_pow);
    let actions = announce(
        &mut node,
        second_peer,
        &RelayedBlock {
            aux_pow: Box::new(other_aux_pow.clone()),
            ..pending.clone()
        },
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.pending().len(), 1);
    assert_eq!(
        node.pending()
            .get(pending.hash())
            .map(|block| &block.aux_pow),
        Some(&pending.aux_pow)
    );

    // A stored block.
    let stored = block_on(node.head().hash, &[], 2);
    announce(&mut node, first_peer, &stored);
    assert_eq!(node.head().hash, stored.hash());
    let actions = announce(
        &mut node,
        second_peer,
        &RelayedBlock {
            aux_pow: Box::new(aux_pow_with_extra_nonce(&stored.header, 1)),
            ..stored.clone()
        },
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.storage().aux_pow(stored.hash()), Some(*stored.aux_pow));
    assert_eq!(node.metrics().invalid_blocks, 0);
}

#[test]
fn an_own_block_needs_an_aux_pow_of_its_header_with_the_work() {
    let mut node = Node::new(with_producer(config()), MemoryStorage::new(), rules(), NOW).unwrap();
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(PRODUCER), NOW + 1).unwrap();
    assert_eq!(candidate.header.timestamp, NOW + 1);
    assert_eq!(
        candidate.header,
        node.template().unwrap().header(address(PRODUCER))
    );

    let of_another_block = aux_pow(&header(genesis, 99));
    assert_eq!(
        node.submit_aux_proof(
            candidate.block_hash,
            &aux_pow_bytes(&of_another_block),
            NOW + 1
        ),
        Err(AuxProofRefusal::ProofFails(AuxPowError::WrongAuxRoot))
    );
    assert_eq!(node.head().hash, genesis);

    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW + 1),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
    assert_eq!(
        node.storage().aux_pow(candidate.block_hash),
        Some(aux_pow(&candidate.header))
    );
    // Genesis has no AuxPoW.
    assert_eq!(node.storage().aux_pow(genesis), None);
}

#[test]
fn a_stored_block_is_relayed_and_served_with_its_aux_pow() {
    let mut node = new_node();
    let source = pool_peer(&mut node, 1);
    let block = block_on(node.head().hash, &[], 1);
    let genesis = node.head().hash;
    announce(&mut node, source, &block);

    // A peer that connects later is told of the head with the AuxPoW the block came with.
    let asker = pool_peer(&mut node, 2);
    node.drain_actions();
    node.handle_message(
        asker,
        Message::GetHeaders(GetHeaders {
            locator: vec![genesis],
            stop_hash: None,
        }),
        NOW,
    );
    assert_eq!(
        messages_to(&node.drain_actions(), asker),
        vec![Message::Headers(vec![HeaderWithAuxPow {
            header: block.header,
            aux_pow: *block.aux_pow,
        }])]
    );
}

// Block candidates (design §6.5).

#[test]
fn blocks_that_share_their_held_bytes_get_no_shelter_from_the_sweep() {
    // Ahead of their accounts' nonces, so the pool refuses them: only the blocks hold them.
    let (shared, own) = (transaction(1, 3, 2, 2, 5), transaction(2, 3, 2, 3, 5));
    let never = transaction(3, 0, 2, 1, 5);
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&shared).max(size_bytes(&own));
    let mut node = node_with(config);
    let genesis = node.head().hash;
    // One peer's two older blocks share their transaction; another's newer block holds its
    // own. Each also waits for one that never comes.
    let first_sharing = block_on(genesis, &[&shared, &never], 1);
    let second_sharing = block_on(genesis, &[&shared, &never], 2);
    let alone = block_on(genesis, &[&own, &never], 3);
    let sharer = pool_peer(&mut node, 1);
    let honest = pool_peer(&mut node, 2);
    announce(&mut node, sharer, &first_sharing);
    node.handle_message(sharer, txs_reply(&[&shared]), NOW);
    announce(&mut node, sharer, &second_sharing);
    node.handle_message(honest, Message::BlockAnnounce(alone.clone()), NOW + 1);
    node.handle_message(honest, txs_reply(&[&own]), NOW + 1);
    node.drain_actions();

    // Past the cap, the oldest go first, the sharing ones though they release nothing alone:
    // with both gone, the shared bytes go, and the newer block stays.
    assert!(!node.pending().contains(first_sharing.hash()));
    assert!(!node.pending().contains(second_sharing.hash()));
    assert!(node.pending().contains(alone.hash()));
    assert_eq!(
        node.metrics().held_bytes,
        u64::try_from(size_bytes(&own)).unwrap()
    );
}

#[test]
fn a_page_that_arrives_after_queued_headers_lost_their_parent_takes_the_sync_up_from_it() {
    // Ahead of its account's nonce, so only the block holds it; the other never arrives.
    let (ahead, never_arrives) = (transaction(1, 3, 2, 2, 5), transaction(2, 0, 2, 3, 5));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_held_bytes = size_bytes(&ahead) - 1;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let parent = block_on(genesis, &[&ahead, &never_arrives], 1);
    let child = block_on(parent.hash(), &[], 2);
    let grandchild = block_on(child.hash(), &[], 3);
    let next = block_on(grandchild.hash(), &[], 4);
    let announcer = pool_peer(&mut node, 2);
    announce(&mut node, announcer, &parent);
    connect_with_work(&mut node, 1, true, Work::from(10));
    let source = PeerId(1);
    // A full page: the next one is asked for at once.
    node.handle_message(
        source,
        Message::Headers(vec![
            with_aux_pow(parent.header),
            with_aux_pow(child.header),
            with_aux_pow(grandchild.header),
        ]),
        NOW,
    );
    node.drain_actions();
    assert!(node.peer(source).unwrap().headers_in_flight);

    // The cap forgets the announced parent, whose header stays; the hash lists then find no
    // parent being fetched, and the queue is dropped. The page asked for before links to
    // the headers held, and the lists are asked for again from the forgotten block up.
    node.handle_message(announcer, txs_reply(&[&ahead]), NOW);
    node.drain_actions();
    assert!(!node.pending().contains(parent.hash()));
    assert_eq!(
        node.storage().header(parent.hash()).unwrap().status,
        BlockStatus::HeaderOnly
    );
    node.handle_message(
        source,
        tx_hashes_reply(&[child.clone(), grandchild.clone()]),
        NOW,
    );
    assert!(node.peer(source).unwrap().header_queue.is_empty());
    node.handle_message(
        source,
        Message::Headers(vec![with_aux_pow(next.header)]),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        messages_to(&actions, source),
        vec![Message::GetBlockTxHashes(vec![
            parent.hash(),
            child.hash(),
            grandchild.hash(),
            next.hash()
        ])]
    );
}

#[test]
fn forgetting_a_block_over_the_held_cap_cannot_evict_a_pool_transaction() {
    let pooled = transaction(2, 0, 2, 3, 5);
    let ahead = transaction(1, 1, 20, 2, 5);
    let first_nonce = transaction(1, 0, 2, 2, 5);
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    config.max_pool_bytes = size_bytes(&pooled);
    config.max_held_bytes = size_bytes(&ahead) - 1;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let peer = pool_peer(&mut node, 1);
    deliver(&mut node, peer, &pooled);
    let lists_ahead = block_on(genesis, &[&ahead, &transaction(3, 6, 2, 1, 5)], 2);
    let head_candidate = block_on(genesis, &[&first_nonce], 3);
    announce(&mut node, peer, &lists_ahead);
    announce(&mut node, peer, &head_candidate);

    // The first copy arrives too early for the pool. By the time the cap is checked
    // the new head makes it eligible, and its higher bid would evict `pooled`.
    node.handle_message(peer, txs_reply(&[&ahead, &first_nonce]), NOW);
    assert_eq!(node.head().hash, head_candidate.hash());
    assert!(!node.pending().contains(lists_ahead.hash()));
    assert_eq!(node.pending().held_bytes(), 0);
    assert!(node.pool().contains(pooled.tx_hash(TEST_NETWORK)));
}

/// A long chain of pending blocks behind one that waits for a transaction is stored in one go
/// when the transaction arrives, on a stack that does not grow with the chain. When each block
/// was validated from within its parent's validation, a chain of 2,000 overflowed the 2 MiB
/// stack the service runs on; the thread here has an eighth of that, so a shorter chain shows it.
#[test]
fn a_long_chain_of_pending_blocks_is_stored_when_its_first_block_completes() {
    const NUM_BLOCKS_BEHIND: usize = 300;
    const STACK_BYTES: usize = 256 * 1024;
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.max_pending_blocks_per_peer = NUM_BLOCKS_BEHIND + 1;
    // The blocks are stamped a second apart, all at one time of the node's clock.
    config.max_future_timestamp_secs = u64::try_from(NUM_BLOCKS_BEHIND).unwrap() + 1;
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let withheld = transaction(1, 0, 2, 2, 100);
    let first = block_on(node.head().hash, &[&withheld], 1);
    announce(&mut node, peer, &first);
    let mut head_hash = first.hash();
    for block_nonce in (2..).take(NUM_BLOCKS_BEHIND) {
        let block = block_on(head_hash, &[], block_nonce);
        announce(&mut node, peer, &block);
        head_hash = block.hash();
    }
    assert_eq!(node.pending().len(), NUM_BLOCKS_BEHIND + 1);

    let reply = txs_reply(&[&withheld]);
    let node = std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(move || {
            node.handle_message(peer, reply, NOW);
            node
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(node.head().hash, head_hash);
    assert_eq!(
        node.head().height,
        Height(u64::try_from(NUM_BLOCKS_BEHIND).unwrap() + 1)
    );
    assert!(node.pending().is_empty());
}

/// A node whose difficulty rule knows no target, asked for headers by a peer's `Handshake`
/// that claims more work than its chain. Returns the node, the peer and a block on genesis.
fn node_that_knows_no_target_syncing() -> (Node<MemoryStorage, KnowsNoTarget>, PeerId, RelayedBlock)
{
    let config = funded(&[(1, FUNDS)]);
    let mut node = Node::new(
        config.clone(),
        MemoryStorage::new(),
        KnowsNoTarget(rules()),
        NOW,
    )
    .unwrap();
    node.drain_actions();
    let genesis = node.head().hash;
    let peer = PeerId(1);
    node.peer_connected(
        peer,
        peer_socket_addr(1),
        Direction::Outbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(
        peer,
        Message::Handshake(Handshake {
            version: config.protocol_version,
            chain_id: config.chain_id,
            relay_txs: true,
            head: genesis,
            work: Work::from(u128::MAX),
            nonce: PEER_NONCE,
            observed_address: node_address(),
        }),
        NOW,
    );
    node.drain_actions();
    assert!(node.peer(peer).unwrap().headers_in_flight);
    (node, peer, block_on(genesis, &[], 1))
}

/// A page whose first header the difficulty rule cannot tell the target of, though its parent
/// is held: the sync ends with no fault of the peer's. The node used to take the parent's
/// target for the unknown one and disconnect the peer for `WrongTarget`.
#[test]
fn a_page_whose_target_the_rule_cannot_tell_ends_the_sync_without_a_fault() {
    let (mut node, peer, block) = node_that_knows_no_target_syncing();
    node.handle_message(
        peer,
        Message::Headers(vec![with_aux_pow(block.header)]),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(messages_to(&actions, peer), vec![]);
    assert_eq!(node.num_peers(), 1);
    let state = node.peer(peer).unwrap();
    assert!(!state.is_syncing());
    assert_eq!(state.last_header, None);
    assert!(state.header_queue.is_empty());
    assert!(!node.chain().contains(block.hash()));
}

/// A header whose target is unknown is still held to the check that does not need it: the
/// AuxPoW, against the target the header carries. A peer does not get junk past it by sending
/// it where the node cannot judge the target.
#[test]
fn a_header_whose_target_is_unknown_is_still_refused_for_its_aux_pow() {
    let (mut node, peer, block) = node_that_knows_no_target_syncing();
    let other = block_on(block.hash(), &[], 2);
    node.handle_message(
        peer,
        Message::Headers(vec![HeaderWithAuxPow {
            header: block.header,
            aux_pow: with_aux_pow(other.header).aux_pow,
        }]),
        NOW,
    );
    assert_eq!(
        disconnects(&node.drain_actions()),
        vec![(peer, DisconnectReason::InvalidProofOfWork)]
    );
}

/// A difficulty rule that knows no target at all, as one that reads further back than genesis
/// would for the first blocks.
struct KnowsNoTarget(FixedTargetRules);

impl ConsensusRules for KnowsNoTarget {
    fn encode_genesis_rules(&self, out: &mut Vec<u8>) {
        self.0.encode_genesis_rules(out);
    }

    fn next_target(
        &self,
        _genesis: GenesisParams,
        _parent: &StoredHeader,
        _ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Option<CompactTarget> {
        None
    }

    fn block_reward(&self, header: &BlockHeader) -> Amount {
        self.0.block_reward(header)
    }
}

/// A producer whose rule cannot say the target of the head's child has no block to build: it
/// offers no template. It used to panic.
#[test]
fn a_producer_whose_rule_knows_no_target_offers_no_template() {
    let mut node = Node::new(
        with_producer(funded(&[(1, FUNDS)])),
        MemoryStorage::new(),
        KnowsNoTarget(rules()),
        NOW,
    )
    .unwrap();
    assert!(node.is_synced());
    assert!(node.template().is_none());
    assert_eq!(node.request_template(NOW + 1), None);
}

// Where the node holds a transaction (the RPC API's status query).

#[test]
fn only_canonical_inclusion_has_a_position() {
    let mut node = node_with(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]));
    let peer = pool_peer(&mut node, 1);
    let cheap = transaction(1, 0, 10, 2, 100);
    let dear = transaction(1, 0, 12, 2, 100);
    let at_minimum = bid(2, 3, 1);
    let other = transaction(3, 0, 2, 2, 100);
    assert_eq!(node.tx_inclusion(cheap.tx_hash(TEST_NETWORK)), None);

    deliver(&mut node, peer, &cheap);
    assert_eq!(node.tx_inclusion(cheap.tx_hash(TEST_NETWORK)), None);
    // A dearer transaction of the same nonce takes the pool's place; the first is discarded.
    deliver(&mut node, peer, &dear);
    assert_eq!(node.tx_inclusion(cheap.tx_hash(TEST_NETWORK)), None);
    assert_eq!(
        node.submit_transaction(at_minimum.clone(), NOW),
        SubmitOutcome::Pool
    );
    // Its announcement to the peer, which the next delivery does not expect.
    node.drain_actions();
    assert_eq!(node.tx_inclusion(at_minimum.tx_hash(TEST_NETWORK)), None);

    deliver(&mut node, peer, &other);
    let block = block_on(node.head().hash, &[&other, &dear], 1);
    announce(&mut node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        node.tx_inclusion(other.tx_hash(TEST_NETWORK)),
        Some(TxInclusion {
            block_hash: block.hash(),
            height: Height(1),
            position: 0
        })
    );
    assert_eq!(
        node.tx_inclusion(dear.tx_hash(TEST_NETWORK)),
        Some(TxInclusion {
            block_hash: block.hash(),
            height: Height(1),
            position: 1
        })
    );
    assert_eq!(node.tx_inclusion(at_minimum.tx_hash(TEST_NETWORK)), None);
}

#[test]
fn a_transaction_listed_only_off_the_current_chain_is_not_included() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &tx);
    let genesis = node.head().hash;
    let with_tx = block_on(genesis, &[&tx], 1);
    announce(&mut node, peer, &with_tx);
    assert_eq!(node.head().hash, with_tx.hash());

    // A heavier branch without it takes the head: two empty blocks on genesis.
    let empty = block_on(genesis, &[], 2);
    let heavier = block_on(empty.hash(), &[], 3);
    announce(&mut node, peer, &empty);
    announce(&mut node, peer, &heavier);
    assert_eq!(node.head().hash, heavier.hash());

    // The block that lists it is still stored, off the current chain: the transaction is back
    // in the pool, not included.
    assert_eq!(
        node.storage().blocks_including(tx.tx_hash(TEST_NETWORK)),
        vec![(with_tx.hash(), 0)]
    );
    assert_eq!(node.tx_inclusion(tx.tx_hash(TEST_NETWORK)), None);
}

/// The durable state after storing a block but before running fork choice.
fn store_unconnected(storage: &mut MemoryStorage, block: &RelayedBlock) {
    let parent = storage.header(block.header.parent_hash).unwrap();
    storage.write(vec![WriteOp::PutBlock {
        block_hash: block.hash(),
        stored: StoredHeader {
            header: block.header,
            height: parent.height.plus(1),
            total_work: parent
                .total_work
                .plus(block.header.difficulty_target.work()),
            status: BlockStatus::Stored,
            arrival: Arrival::GENESIS,
            validated_secs: Some(0),
        },
        aux_pow: Some(block.aux_pow.clone()),
        transactions: block.tx_list.iter().cloned().map(BlockTx::Stored).collect(),
    }]);
}

#[test]
fn startup_connects_a_stored_block_before_publishing_the_head() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let first_block = block_on(node.head().hash, &[], 1);
    announce(&mut node, peer, &first_block);
    let config = node.config().clone();
    let second_block = block_on(first_block.hash(), &[], 2);
    let mut storage = node.into_storage();
    store_unconnected(&mut storage, &second_block);
    let mut node: TestNode = Node::new(config.clone(), storage, rules(), NOW).unwrap();
    assert_eq!(node.head().hash, second_block.hash());
    assert!(node.head_is_best_stored_block());
    assert_eq!(head_changes(&node.drain_actions()), [node.head()]);
    assert_eq!(node.metrics().blocks_connected, 1);

    let mut restarted_node: TestNode =
        Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(restarted_node.head().hash, second_block.hash());
    assert_eq!(restarted_node.metrics().blocks_connected, 0);
    assert_eq!(
        head_changes(&restarted_node.drain_actions()),
        [restarted_node.head()]
    );
}

#[test]
fn startup_resumes_a_reorg_from_the_last_committed_block() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let genesis = node.head().hash;
    let old_parent = block_on(genesis, &[], 1);
    let old_head = block_on(old_parent.hash(), &[], 2);
    let new_first = block_on(genesis, &[], 3);
    let tx = transaction(1, 0, 2, 2, 100);
    let new_second = block_on(new_first.hash(), &[&tx], 4);
    let new_head = block_on(new_second.hash(), &[], 5);
    // The old head has been disconnected. Its parent is still canonical.
    announce(&mut node, peer, &old_parent);
    let config = node.config().clone();
    let mut storage = node.into_storage();
    storage.write(vec![WriteOp::PutTx {
        tx_hash: tx.tx_hash(TEST_NETWORK),
        transaction: tx,
    }]);
    for block in [&old_head, &new_first, &new_second, &new_head] {
        store_unconnected(&mut storage, block);
    }
    let mut node: TestNode = Node::new(config, storage, rules(), NOW).unwrap();
    assert_eq!(node.head().hash, new_head.hash());
    assert_eq!(node.metrics().blocks_disconnected, 1);
    assert_eq!(node.metrics().blocks_connected, 3);
    assert_eq!(nonce(&node, 1), 1);
    assert_eq!(head_changes(&node.drain_actions()), [node.head()]);
}

#[test]
fn startup_searches_again_after_rejecting_the_heaviest_stored_branch() {
    let node = new_node();
    let valid_block = block_on(node.head().hash, &[], 1);
    let invalid_block = block_with_gas(valid_block.hash(), &[], 2, 1);
    let config = node.config().clone();
    let mut storage = node.into_storage();
    store_unconnected(&mut storage, &valid_block);
    store_unconnected(&mut storage, &invalid_block);
    let mut node: TestNode = Node::new(config, storage, rules(), NOW).unwrap();
    assert!(node.chain().is_invalid(invalid_block.hash()));
    assert_eq!(node.head().hash, valid_block.hash());
    assert_eq!(node.metrics().stored_block_scans, 2);
    assert_eq!(head_changes(&node.drain_actions()), [node.head()]);
}

// Candidates for a reward address (design §6.8).

/// A producer's config that rebuilds its template every `rebuild_interval_secs`.
fn with_rebuild_interval(rebuild_interval_secs: u64) -> NodeConfig {
    let mut config = with_producer(funded(&[(1, FUNDS), (2, FUNDS)]));
    let producer = config.producer.as_mut().expect("a producer's config");
    producer.rebuild_interval_secs = rebuild_interval_secs;
    config
}

/// A producer's config whose book of candidates holds at most `max_candidates`.
fn with_candidate_cap(max_candidates: usize) -> NodeConfig {
    let mut config = with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]));
    let producer = config.producer.as_mut().expect("a producer's config");
    producer.candidate_cap = CandidateCap::new(max_candidates).unwrap();
    config
}

#[test]
fn an_address_is_answered_with_the_same_candidate_while_the_head_and_the_transactions_stand() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let first = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(
        first,
        AddressCandidate {
            block_hash: first.header.hash(),
            header: BlockHeader {
                reward_address: address(50),
                ..node.template().unwrap().header(address(PRODUCER))
            },
            height: Height(1),
            credit: Amount(REWARD),
            forgotten: None,
        }
    );
    assert_eq!(first.header.parent_hash, genesis);
    assert_eq!(first.header.timestamp, NOW);
    // Asking makes no action: nothing is sent to a peer, and the template stands.
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.request_candidate(address(50), NOW), Ok(first));

    // Each request rebuilds the template, but the same transactions keep the candidate.
    for seconds in [1, 60] {
        assert_eq!(
            node.request_candidate(address(50), NOW + seconds),
            Ok(first)
        );
        assert_eq!(node.template().unwrap().timestamp, NOW + seconds);
    }
    assert_eq!(
        node.address_candidate(first.block_hash)
            .map(Candidate::header),
        Some(&first.header)
    );
}

#[test]
fn two_addresses_get_two_candidates_of_one_template_that_differ_in_the_address_alone() {
    let mut node = Node::new(
        with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])),
        CountingStorage::default(),
        rules(),
        NOW,
    )
    .unwrap();
    let peer = pool_peer(&mut node, 1);
    // Both pay one new address: the first in the block creates its record, the second does
    // not, so the gas in the block is not the sum of the gas at the head.
    deliver(&mut node, peer, &transaction(1, 0, 2, 7, 5));
    deliver(&mut node, peer, &transaction(2, 0, 3, 7, 5));
    let template = node.request_template(NOW + 1).unwrap().clone();
    assert_eq!(template.tx_list.len(), 2);
    node.drain_actions();
    let num_tx_reads = node.storage().num_tx_reads.get();

    let first = node.request_candidate(address(50), NOW + 1).unwrap();
    let second = node.request_candidate(address(51), NOW + 1).unwrap();
    let for_the_producer = node.request_candidate(address(PRODUCER), NOW + 1).unwrap();
    // One template: no transaction was read to choose or to execute it again.
    assert_eq!(node.storage().num_tx_reads.get(), num_tx_reads);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        first.header,
        BlockHeader {
            reward_address: address(50),
            ..template.header(address(PRODUCER))
        }
    );
    assert_eq!(
        second,
        AddressCandidate {
            block_hash: second.header.hash(),
            header: BlockHeader {
                reward_address: address(51),
                ..first.header
            },
            ..first
        }
    );
    assert_ne!(second.block_hash, first.block_hash);
    // The candidate for the producer's address is the block of the template the node built.
    assert_eq!(for_the_producer.header, template.header(address(PRODUCER)));

    // The credit is the reward and the fees: the transaction at price 3 goes
    // first and creates the record, the one at price 2 finds it.
    let credit = REWARD + 3 * gas_creating() + 2 * gas();
    assert_eq!(*first.credit, credit);
    assert_eq!(*for_the_producer.credit, credit);
    // It is what applying the block credits: the block of its candidate pays the producer's
    // address exactly that.
    assert_eq!(
        node.submit_aux_proof(
            for_the_producer.block_hash,
            &proof_of(&for_the_producer),
            NOW + 1
        ),
        Ok(for_the_producer.block_hash)
    );
    assert_eq!(*node.account(address(PRODUCER)).balance, credit);
}

#[test]
fn a_new_head_forgets_every_candidate_and_gives_each_address_a_new_one() {
    let mut node = node_with(with_producer(config()));
    let first = node.request_candidate(address(50), NOW).unwrap();
    let other = node.request_candidate(address(51), NOW).unwrap();
    // The block of a third address's candidate becomes the head.
    let mined = mine_candidate(&mut node, address(PRODUCER), NOW);
    assert_eq!(node.head().hash, mined.block_hash);
    assert!(node.address_candidate(first.block_hash).is_none());
    assert!(node.address_candidate(other.block_hash).is_none());
    assert!(node.address_candidate(mined.block_hash).is_none());

    let on_the_new_head = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(on_the_new_head.header.parent_hash, mined.block_hash);
    assert_eq!(on_the_new_head.height, Height(2));
    // One second after its parent, which was stamped at the clock's time.
    assert_eq!(on_the_new_head.header.timestamp, NOW + 1);
    assert_eq!(on_the_new_head.forgotten, None);
    assert_eq!(
        node.address_candidate(on_the_new_head.block_hash)
            .map(Candidate::block_hash),
        Some(on_the_new_head.block_hash)
    );
}

#[test]
fn new_transactions_give_an_address_a_new_candidate_only_at_the_next_template() {
    const REBUILD_SECS: u64 = 5;
    let mut node = node_with(with_rebuild_interval(REBUILD_SECS));
    let peer = pool_peer(&mut node, 1);
    let first = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(first.header.tx_list_commitment, tx_list_root(&[]));
    let tx = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &tx);

    // The last second before the next template: the address's candidate stands.
    assert_eq!(
        node.request_candidate(address(50), NOW + REBUILD_SECS - 1),
        Ok(first)
    );
    // The first second at it: a new candidate, with the transaction, stamped now.
    let second = node
        .request_candidate(address(50), NOW + REBUILD_SECS)
        .unwrap();
    let with_tx = node.template().unwrap();
    assert_eq!(
        listed_tx_hashes(&with_tx.tx_list),
        vec![tx.tx_hash(TEST_NETWORK)]
    );
    assert_eq!(
        second,
        AddressCandidate {
            block_hash: second.header.hash(),
            header: BlockHeader {
                timestamp: NOW + REBUILD_SECS,
                ..with_tx.header(address(50))
            },
            height: Height(1),
            credit: Amount(REWARD + 2 * gas()),
            forgotten: None,
        }
    );
    // The earlier candidate is still remembered: a proof may still come for it.
    assert_eq!(
        node.address_candidate(first.block_hash)
            .map(Candidate::header),
        Some(&first.header)
    );
    // The next template lists the same transaction: the candidate stands.
    let later = NOW + 2 * REBUILD_SECS;
    assert_eq!(node.request_candidate(address(50), later), Ok(second));
    assert_eq!(node.template().unwrap().timestamp, later);
}

#[test]
fn a_candidate_whose_transaction_left_the_pool_is_replaced_at_once() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS)])));
    let peer = pool_peer(&mut node, 1);
    let replaced = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &replaced);
    let first = node.request_candidate(address(50), NOW + 1).unwrap();
    assert_eq!(
        first.header.tx_list_commitment,
        tx_list_root(&[TxListEntry::of_transaction(&replaced, TEST_NETWORK)])
    );
    let other_first = node.request_candidate(address(51), NOW + 1).unwrap();
    node.drain_actions();

    // The sender replaces the transaction within the second: the template is not rebuilt yet.
    let replacement = transaction(1, 0, 5, 2, 100);
    deliver(&mut node, peer, &replacement);
    assert_eq!(
        listed_tx_hashes(&node.template().unwrap().tx_list),
        vec![replaced.tx_hash(TEST_NETWORK)]
    );

    // The next call rebuilds the template and answers with a candidate of it.
    let second = node.request_candidate(address(50), NOW + 1).unwrap();
    assert_eq!(
        second,
        AddressCandidate {
            block_hash: second.header.hash(),
            header: BlockHeader {
                tx_list_commitment: tx_list_root(&[TxListEntry::of_transaction(
                    &replacement,
                    TEST_NETWORK
                )]),
                ..first.header
            },
            height: Height(1),
            credit: Amount(REWARD + 5 * gas()),
            forgotten: None,
        }
    );
    assert_ne!(second.block_hash, first.block_hash);
    assert_eq!(
        listed_tx_hashes(&node.template().unwrap().tx_list),
        vec![replacement.tx_hash(TEST_NETWORK)]
    );
    // The earlier candidate is still remembered, and the new one stands.
    assert_eq!(
        node.address_candidate(first.block_hash)
            .map(Candidate::header),
        Some(&first.header)
    );
    assert_eq!(node.request_candidate(address(50), NOW + 1), Ok(second));

    // Another address's candidate holds the lost transaction too. The template is rebuilt
    // already, and the address still gets a new candidate at its next call.
    let other = node.request_candidate(address(51), NOW + 1).unwrap();
    assert_eq!(
        other.header,
        BlockHeader {
            reward_address: address(51),
            ..second.header
        }
    );
    assert_ne!(other.block_hash, other_first.block_hash);
    assert!(node.address_candidate(other_first.block_hash).is_some());
}

#[test]
fn a_full_book_of_candidates_forgets_the_oldest_says_so_and_still_answers() {
    let mut node = node_with(with_candidate_cap(2));
    let first = node.request_candidate(address(50), NOW).unwrap();
    let second = node.request_candidate(address(51), NOW).unwrap();
    // The last within the cap forgot nothing.
    assert_eq!((first.forgotten, second.forgotten), (None, None));
    // The first past it forgets the oldest, and is answered all the same.
    let third = node.request_candidate(address(52), NOW).unwrap();
    assert_eq!(third.forgotten, Some(first.block_hash));
    assert_eq!(third.header.reward_address, address(52));
    assert!(node.address_candidate(first.block_hash).is_none());
    assert!(node.address_candidate(second.block_hash).is_some());
    assert!(node.address_candidate(third.block_hash).is_some());
    // A standing candidate is answered again without forgetting anything.
    assert_eq!(
        node.request_candidate(address(51), NOW),
        Ok(AddressCandidate {
            forgotten: None,
            ..second
        })
    );
    // The address whose candidate was forgotten gets one made now, which forgets the next
    // oldest.
    let again = node.request_candidate(address(50), NOW + 5).unwrap();
    assert_eq!(again.forgotten, Some(second.block_hash));
    assert_eq!(again.header.timestamp, NOW + 5);
}

#[test]
fn a_node_with_no_template_refuses_a_candidate() {
    // Not a producer.
    let mut node = new_node();
    assert_eq!(
        node.request_candidate(address(50), NOW),
        Err(CandidateRefusal::NoTemplate)
    );
    assert!(node.address_candidate(BlockHash::from([1; 32])).is_none());

    // A producer that syncs: a peer has more work, so block production stops, and the
    // candidates made before are forgotten.
    let mut node = node_with(with_producer(config()));
    let before = node.request_candidate(address(50), NOW).unwrap();
    connect_with_work(&mut node, 1, true, Work::from(200));
    assert!(node.template().is_none());
    assert_eq!(
        node.request_candidate(address(50), NOW + 1),
        Err(CandidateRefusal::NoTemplate)
    );
    assert!(node.address_candidate(before.block_hash).is_none());
}

#[test]
fn a_candidate_whose_income_passes_the_largest_amount_is_refused() {
    let rules = FixedTargetRules {
        reward: Amount(u128::MAX),
    };
    let mut node = Node::new(
        with_producer(funded(&[(1, FUNDS)])),
        MemoryStorage::new(),
        rules,
        NOW,
    )
    .unwrap();
    // The largest credit: the reward alone.
    assert_eq!(
        node.request_candidate(address(50), NOW)
            .map(|candidate| candidate.credit),
        Ok(Amount(u128::MAX))
    );
    // One transaction's fee more passes it.
    let peer = pool_peer(&mut node, 1);
    deliver(&mut node, peer, &transaction(1, 0, 2, 2, 100));
    assert_eq!(node.request_template(NOW + 1).unwrap().tx_list.len(), 1);
    assert_eq!(
        node.request_candidate(address(50), NOW + 1),
        Err(CandidateRefusal::IncomeOverflows)
    );
    // The refusal remembered nothing: the book holds the first candidate alone.
    let refused = Candidate::new(Arc::clone(node.template().unwrap()), address(50));
    assert!(node.address_candidate(refused.block_hash()).is_none());
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 1);
}

#[test]
fn a_candidate_is_refused_while_its_block_would_be_stamped_too_far_ahead_of_the_clock() {
    let mut node = node_with(with_producer(config()));
    let mined = mine_candidate(&mut node, address(PRODUCER), NOW);
    assert_eq!(mined.header.timestamp, NOW);
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 0);
    // The head is stamped NOW, so its child is stamped NOW + 1 at the earliest. A clock that
    // went back by the bound less a second still takes it; a second further back does not.
    let bound = node.config().max_future_timestamp_secs;
    let accepted = node
        .request_candidate(address(50), NOW + 1 - bound)
        .unwrap();
    assert_eq!(accepted.header.timestamp, NOW + 1);
    assert_eq!(
        node.request_candidate(address(51), NOW - bound),
        Err(CandidateRefusal::NoTemplate)
    );
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 1);
    // A candidate that stands is answered whatever the clock says.
    assert_eq!(
        node.request_candidate(address(50), NOW - bound),
        Ok(accepted)
    );
}

// A proof of work for a candidate of a reward address (design §6.8).

/// `aux_pow` in Namecoin's `CAuxPow` serialization, as pool software sends a proof: the parent
/// block's hash as zeros, the coinbase at index 0, and this chain at index 0 of the aux tree.
/// Each branch has fewer than 0xfd hashes.
fn aux_pow_bytes(aux_pow: &AuxPow) -> Vec<u8> {
    fn push_branch(bytes: &mut Vec<u8>, branch: &[Sha256dHash]) {
        bytes.push(u8::try_from(branch.len()).expect("a count under 0xfd"));
        for hash in branch {
            bytes.extend_from_slice(&hash.0);
        }
    }
    let mut bytes = aux_pow.coinbase_tx.as_slice().to_vec();
    bytes.extend_from_slice(&[0; 32]);
    push_branch(&mut bytes, aux_pow.coinbase_branch.as_slice());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    push_branch(&mut bytes, aux_pow.aux_branch.as_slice());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&aux_pow.bitcoin_header);
    bytes
}

/// The proof of work of `candidate`, as pool software sends it.
fn proof_of(candidate: &AddressCandidate) -> Vec<u8> {
    aux_pow_bytes(&aux_pow(&candidate.header))
}

/// Makes the producer's block that pays `reward_address`, in the one way there is: asks for
/// the address's candidate and hands in its proof of work, both at `now`. Returns the
/// candidate, whose block the node stored as its head.
fn mine_candidate(node: &mut TestNode, reward_address: Address, now: u64) -> AddressCandidate {
    let candidate = node
        .request_candidate(reward_address, now)
        .expect("a producer with a template answers with a candidate");
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), now),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
    candidate
}

#[test]
fn a_proof_for_a_candidate_stores_its_block_which_pays_the_address_of_the_call() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS)])));
    let peer = pool_peer(&mut node, 1);
    let payment = transaction(1, 0, 2, 7, 5);
    deliver(&mut node, peer, &payment);
    let first = node.request_candidate(address(50), NOW + 1).unwrap();
    let second = node.request_candidate(address(51), NOW + 1).unwrap();
    node.drain_actions();

    // The proof comes for the second address's candidate.
    assert_eq!(
        node.submit_aux_proof(second.block_hash, &proof_of(&second), NOW + 2),
        Ok(second.block_hash)
    );
    // Its block is the head, stored with the AuxPoW the proof holds and with its transactions.
    assert_eq!(node.head().hash, second.block_hash);
    assert_eq!(node.head().height, second.height);
    assert_eq!(
        node.storage().aux_pow(second.block_hash),
        Some(aux_pow(&second.header))
    );
    // It pays the address of that call what the call said, and nobody else.
    assert_eq!(*second.credit, REWARD + 2 * gas_creating());
    assert_eq!(node.account(address(51)).balance, second.credit);
    assert_eq!(*node.account(address(50)).balance, 0);
    assert_eq!(*node.account(address(PRODUCER)).balance, 0);
    // It is announced to the peer, as any block the node made is.
    let announced = Message::BlockAnnounce(relayed(
        second.header,
        vec![TxListEntry::of_transaction(&payment, TEST_NETWORK)],
    ));
    assert!(messages_to(&node.drain_actions(), peer).contains(&announced));

    // The head changed: every candidate of the old head is dropped, the mined one included.
    assert_eq!(node.address_candidate(first.block_hash), None);
    assert_eq!(node.address_candidate(second.block_hash), None);
    assert_eq!(
        node.submit_aux_proof(first.block_hash, &proof_of(&first), NOW + 2),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(
        node.submit_aux_proof(second.block_hash, &proof_of(&second), NOW + 2),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(node.head().hash, second.block_hash);
    // The address's next candidate is on the new head.
    let next = node.request_candidate(address(50), NOW + 2).unwrap();
    assert_eq!(next.header.parent_hash, second.block_hash);
    assert_eq!(next.height, Height(2));
}

#[test]
fn a_proof_for_a_hash_that_is_of_no_candidate_is_refused_before_it_is_read() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let held = node.request_candidate(address(50), NOW).unwrap();
    // A header of the same template that no call answered with: the one the node built,
    // for the producer's address.
    let of_the_template = node.template().unwrap().header(address(PRODUCER));
    assert_ne!(of_the_template.hash(), held.block_hash);
    assert_eq!(
        node.submit_aux_proof(
            of_the_template.hash(),
            &aux_pow_bytes(&aux_pow(&of_the_template)),
            NOW
        ),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    // The hash is looked up first: bytes that are no proof get the same answer.
    assert_eq!(
        node.submit_aux_proof(BlockHash::from([9; 32]), &[], NOW),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(node.head().hash, genesis);

    // A node that produces no blocks holds no candidate.
    let mut not_a_producer = node_with(config());
    assert_eq!(
        not_a_producer.submit_aux_proof(held.block_hash, &proof_of(&held), NOW),
        Err(AuxProofRefusal::UnknownCandidate)
    );
}

#[test]
fn a_proof_for_a_candidate_forgotten_at_the_cap_is_refused() {
    let mut node = node_with(with_candidate_cap(2));
    let oldest = node.request_candidate(address(50), NOW).unwrap();
    node.request_candidate(address(51), NOW).unwrap();
    let newest = node.request_candidate(address(52), NOW).unwrap();
    assert_eq!(newest.forgotten, Some(oldest.block_hash));
    let genesis = node.head().hash;
    assert_eq!(
        node.submit_aux_proof(oldest.block_hash, &proof_of(&oldest), NOW),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(
        node.submit_aux_proof(newest.block_hash, &proof_of(&newest), NOW),
        Ok(newest.block_hash)
    );
}

#[test]
fn bytes_that_are_no_proof_are_refused_and_the_candidate_stays() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    let proof = proof_of(&candidate);
    node.drain_actions();

    let mut with_a_byte_more = proof.clone();
    with_a_byte_more.push(0);
    for (bytes, error) in [
        (&[][..], SubmittedAuxPowError::Truncated),
        (&proof[..proof.len() - 1], SubmittedAuxPowError::Truncated),
        (&with_a_byte_more[..], SubmittedAuxPowError::TrailingBytes),
    ] {
        assert_eq!(
            node.submit_aux_proof(candidate.block_hash, bytes, NOW),
            Err(AuxProofRefusal::Undecodable(error))
        );
    }
    // Nothing changed, and the proof itself is still taken.
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.request_candidate(address(50), NOW), Ok(candidate));
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof, NOW),
        Ok(candidate.block_hash)
    );
}

#[test]
fn a_proof_of_another_block_fails_the_check_and_the_candidate_stays() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    let other = node.request_candidate(address(51), NOW).unwrap();
    node.drain_actions();

    // A proof that decodes and commits to the other address's candidate.
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&other), NOW),
        Err(AuxProofRefusal::ProofFails(AuxPowError::WrongAuxRoot))
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.storage().aux_pow(candidate.block_hash), None);
    assert_eq!(node.drain_actions(), vec![]);
    // A failed proof says nothing about the candidate: its own proof still completes it.
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW),
        Ok(candidate.block_hash)
    );
    assert_eq!(*node.account(address(50)).balance, REWARD);
}

#[test]
fn a_proof_whose_transaction_is_no_coinbase_fails_and_the_candidate_stays() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    node.drain_actions();

    // The proof of the candidate with a transaction that spends an output: offset 5 is the
    // first byte of the previous transaction's hash.
    let proof = proof_of(&candidate);
    let mut spends_an_output = proof.clone();
    spends_an_output[5] = 1;
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &spends_an_output, NOW),
        Err(AuxProofRefusal::ProofFails(AuxPowError::NotACoinbase(
            CoinbaseError::PreviousOutputNotNull
        )))
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.storage().aux_pow(candidate.block_hash), None);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof, NOW),
        Ok(candidate.block_hash)
    );
}

#[test]
fn a_proof_is_stored_as_the_one_encoding_of_its_aux_pow_whatever_was_handed_in() {
    let mut node = node_with(with_producer(config()));
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    let aux_pow = aux_pow(&candidate.header);
    let canonical = aux_pow.encode();

    // As handed in: zeros for the parent block hash, and the coinbase with a witness of one
    // item of 32 bytes (BIP 144: a marker and a flag after the version, the witness before
    // the lock time).
    let coinbase_tx = aux_pow.coinbase_tx.as_slice();
    let (before_lock_time, lock_time) = coinbase_tx.split_at(coinbase_tx.len() - 4);
    let mut handed_in = before_lock_time[..4].to_vec();
    handed_in.extend_from_slice(&[0, 1]);
    handed_in.extend_from_slice(&before_lock_time[4..]);
    handed_in.extend_from_slice(&[1, 32]);
    handed_in.extend_from_slice(&[0xee; 32]);
    handed_in.extend_from_slice(lock_time);
    handed_in.extend_from_slice(&[0; 32]);
    handed_in.extend_from_slice(&canonical[coinbase_tx.len() + 32..]);
    assert_eq!(handed_in.len(), canonical.len() + 2 + 34);
    assert_eq!(
        decode_exact::<AuxPow>(&handed_in),
        Err(DecodeError::Invalid {
            type_name: "AuxPow",
            reason: "the coinbase transaction is serialized with a witness",
        })
    );

    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &handed_in, NOW),
        Ok(candidate.block_hash)
    );
    let stored = node.storage().aux_pow(candidate.block_hash).unwrap();
    assert_eq!(stored, aux_pow);
    assert_eq!(stored.encode(), canonical);
    // The parent block hash of what is stored is the hash of the parent header.
    assert_eq!(
        canonical[coinbase_tx.len()..coinbase_tx.len() + 32],
        Sha256dHash::of(&aux_pow.bitcoin_header).0
    );
}

#[test]
fn a_proof_handed_in_as_the_encoding_of_its_aux_pow_is_stored_byte_for_byte() {
    let mut node = node_with(with_producer(config()));
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    let handed_in = aux_pow(&candidate.header).encode();
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &handed_in, NOW),
        Ok(candidate.block_hash)
    );
    assert_eq!(
        node.storage()
            .aux_pow(candidate.block_hash)
            .map(|stored| stored.encode()),
        Some(handed_in)
    );
}

#[test]
fn a_proof_that_names_another_slot_fails_the_check_and_the_candidate_stays() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    node.drain_actions();

    // The proof of the candidate, alone in its tree, whose only slot is 0, naming slot 1:
    // the four bytes before the header.
    let proof = proof_of(&candidate);
    let chain_index_offset = proof.len() - BITCOIN_HEADER_BYTES - 4;
    assert_eq!(proof[chain_index_offset..chain_index_offset + 4], [0; 4]);
    let mut other_slot = proof.clone();
    other_slot[chain_index_offset] = 1;
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &other_slot, NOW),
        Err(AuxProofRefusal::ProofFails(AuxPowError::WrongChainIndex))
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.storage().aux_pow(candidate.block_hash), None);
    assert_eq!(node.drain_actions(), vec![]);
    // With the slot it has, the same proof completes the candidate.
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof, NOW),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
}

#[test]
fn a_proof_whose_header_lacks_the_work_fails_the_check() {
    let mut config = with_producer(config());
    config.genesis.difficulty_target = CompactTarget::HARDEST;
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(candidate.header.difficulty_target, CompactTarget::HARDEST);
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW),
        Err(AuxProofRefusal::ProofFails(AuxPowError::WorkNotMet))
    );
    assert_eq!(node.head().hash, genesis);
    assert!(node.address_candidate(candidate.block_hash).is_some());
}

#[test]
fn a_proof_for_an_earlier_candidate_is_taken_while_its_transactions_are_held() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])));
    node.drain_actions();
    let (cheap, dear) = (transaction(1, 0, 10, 2, 5), transaction(1, 0, 12, 2, 5));
    node.submit_transaction(cheap.clone(), NOW);
    let earlier = node.request_candidate(address(50), NOW + 1).unwrap();

    // A dearer transaction of the same nonce replaces the candidate's in the pool, and the
    // address gets a new candidate; the earlier one still has its transaction.
    node.submit_transaction(dear.clone(), NOW + 1);
    let later = node.request_candidate(address(50), NOW + 1).unwrap();
    assert_eq!(
        later.header.tx_list_commitment,
        tx_list_root(&[TxListEntry::of_transaction(&dear, TEST_NETWORK)])
    );
    assert!(!node.storage().has_tx(cheap.tx_hash(TEST_NETWORK)));

    // The pool's miners were still on the earlier candidate: its proof makes its block.
    assert_eq!(
        node.submit_aux_proof(earlier.block_hash, &proof_of(&earlier), NOW + 2),
        Ok(earlier.block_hash)
    );
    assert_eq!(node.head().hash, earlier.block_hash);
    assert_eq!(node.storage().tx(cheap.tx_hash(TEST_NETWORK)), Some(cheap));
    assert_eq!(node.account(address(50)).balance, earlier.credit);
}

#[test]
fn test_a_candidate_requires_its_listed_keys_even_when_the_body_is_stored() {
    let mut node = node_with_two_owner_keys(1);
    let first_copy = transaction(1, 0, 10, 2, 5);
    let tx_hash = first_copy.tx_hash(TEST_NETWORK);
    let other_copy = signed_by(2, first_copy.body.clone());
    assert_eq!(
        node.submit_transaction(first_copy, NOW),
        SubmitOutcome::Pool
    );
    let candidate = node.request_candidate(address(50), NOW + 1).unwrap();
    // Leave only the entry signed by the other owner.
    node.pool.remove(tx_hash).unwrap();
    node.storage.write(vec![WriteOp::PutTx {
        tx_hash,
        transaction: other_copy,
    }]);
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW + 2),
        Err(AuxProofRefusal::TransactionGone)
    );
    assert_eq!(node.storage().header(candidate.block_hash), None);
}

#[test]
fn a_winning_candidate_restores_its_signers_after_a_different_copy_is_resubmitted() {
    let mut node = node_with_two_owner_keys(1);
    let original = transaction(1, 0, 10, 2, 5);
    let hash = original.tx_hash(TEST_NETWORK);
    let other = signed_by(2, original.body.clone());
    node.submit_transaction(original.clone(), NOW);
    let candidate = node.request_candidate(address(50), NOW + 1).unwrap();

    // The replacement expires, then the sender resubmits the same body under another key.
    let replacement = transaction(1, 0, 12, 2, 5);
    assert_eq!(
        node.submit_transaction(replacement, NOW + 1),
        SubmitOutcome::Pool
    );
    let later = NOW + 2 + node.config().pool_tx_ttl_secs;
    // The pool keeps calling, so the node keeps its candidates on the same head.
    node.request_template(later - 1);
    node.tick(later);
    assert_eq!(
        node.submit_transaction(other.clone(), later),
        SubmitOutcome::Pool
    );
    assert_eq!(node.pool().transaction(hash), Some(&other));

    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), later),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.storage().tx(hash), Some(original));
}

#[test]
fn a_proof_for_an_outstanding_candidate_survives_pool_expiry() {
    let mut config = with_producer(funded(&[(1, 10 * gas_creating() + 5)]));
    config.pool_tx_ttl_secs = 5;
    let mut node = node_with(config);
    let cheap = transaction(1, 0, 10, 2, 5);
    assert_eq!(
        node.submit_transaction(cheap.clone(), NOW),
        SubmitOutcome::Pool
    );
    let earlier = node.request_candidate(address(50), NOW + 1).unwrap();
    node.tick(NOW + 10);
    let hash = cheap.tx_hash(TEST_NETWORK);
    assert!(!node.pool().contains(hash));
    assert!(!node.storage().has_tx(hash));
    assert_eq!(
        node.submit_aux_proof(earlier.block_hash, &proof_of(&earlier), NOW + 10),
        Ok(earlier.block_hash)
    );
    assert_eq!(node.storage().tx(hash), Some(cheap));
}

/// `peer` announces a block on a parent the node does not hold, which starts a header sync
/// with it.
fn start_header_sync(node: &mut TestNode, peer: PeerId) {
    let orphan = block_on(BlockHash::from([9; 32]), &[], 1);
    announce(node, peer, &orphan);
    assert!(!node.is_synced());
}

#[test]
fn candidates_and_proofs_are_refused_from_the_moment_the_first_sync_starts() {
    let mut node = node_with(with_producer(config()));
    let genesis = node.head().hash;
    // With no peer the node produces, and has caught up with no one yet.
    node.tick(NOW);
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    connect_with_work(&mut node, 1, true, Work::from(8));
    assert!(!node.is_synced());
    assert_eq!(
        node.request_candidate(address(50), NOW),
        Err(CandidateRefusal::NoTemplate)
    );
    assert_eq!(
        node.request_candidate(address(51), NOW),
        Err(CandidateRefusal::NoTemplate)
    );
    assert!(node.address_candidate(candidate.block_hash).is_none());
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW),
        Err(AuxProofRefusal::Syncing)
    );
    assert_eq!(node.head().hash, genesis);
    assert_eq!(node.storage().aux_pow(candidate.block_hash), None);
}

/// The greatest age, in seconds, of a head a node of [`config`] takes for recent (design §3.7).
fn recent_head_secs() -> u64 {
    RECENT_HEAD_INTERVALS * config().block_interval_secs
}

/// A producer whose head, the genesis block, is stamped `head_age_secs` before [`NOW`].
fn producer_on_head_aged(head_age_secs: u64) -> TestNode {
    let mut config = with_producer(config());
    config.genesis.timestamp = NOW - head_age_secs;
    node_with(config)
}

/// Has `node`, a producer with no peer, complete its first sync, with a peer it returns, on a
/// head too old to end the wait of production by itself.
fn complete_first_sync(node: &mut TestNode) -> PeerId {
    let peer = PeerId(1);
    let mut block = block_on(node.head().hash, &[], 1);
    block.header.timestamp = config().genesis.timestamp + 1;
    let block = mined_again(block);
    connect_with_work(node, peer.0, true, Work::from(4));
    announce(node, peer, &block);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        node.request_candidate(address(50), NOW),
        Err(CandidateRefusal::NoTemplate)
    );
    // The peer has no header past the head, which holds the work it claimed.
    node.handle_message(peer, Message::Headers(vec![]), NOW);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
    assert!(node.is_synced());
    peer
}

#[test]
fn production_starts_when_the_first_sync_ends_and_goes_on_during_the_next() {
    let mut node = node_with(with_producer(config()));
    let peer = complete_first_sync(&mut node);
    assert!(node.template().is_some());
    let candidate = node.request_candidate(address(50), NOW).unwrap();

    start_header_sync(&mut node, peer);
    assert_eq!(node.request_candidate(address(50), NOW), Ok(candidate));
    node.request_candidate(address(51), NOW).unwrap();
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
    assert!(!node.is_synced());
}

#[test]
fn a_first_sync_completed_before_its_only_peer_went_ends_the_wait() {
    for is_faulted in [false, true] {
        let mut node = node_with(with_producer(config()));
        let peer = complete_first_sync(&mut node);
        if is_faulted {
            node.peer_faulted(peer, DisconnectReason::DuplicateHandshake, NOW);
        } else {
            node.peer_disconnected(peer, NOW);
        }
        connect_with_work(&mut node, 2, true, Work::from(8));
        assert!(!node.is_synced());
        assert!(
            node.request_template(NOW).is_some(),
            "faulted: {is_faulted}"
        );
    }
}

#[test]
fn a_first_sync_that_ends_with_its_peer_ends_the_wait_if_another_peer_is_connected() {
    let mut node = node_with(with_producer(config()));
    connect_with_work(&mut node, 1, true, Work::from(8));
    let other_peer = pool_peer(&mut node, 2);
    assert!(node.request_template(NOW).is_none());

    node.peer_disconnected(PeerId(1), NOW);
    start_header_sync(&mut node, other_peer);
    assert!(node.request_template(NOW).is_some());
}

#[test]
fn a_recent_head_seen_with_no_peer_ends_the_wait_even_if_it_is_old_when_one_connects() {
    let mut node = producer_on_head_aged(recent_head_secs() + 1);
    node.tick(NOW - 1);
    connect_with_work(&mut node, 1, true, Work::from(8));
    assert!(!node.is_synced());
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(candidate.header.parent_hash, node.head().hash);
}

#[test]
fn a_node_that_caught_up_before_its_first_mining_call_answers_it_during_a_sync() {
    let mut node = node_with(with_producer(config()));
    let peer = pool_peer(&mut node, 1);
    start_header_sync(&mut node, peer);
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    assert_eq!(candidate.header.parent_hash, node.head().hash);
}

#[test]
fn the_first_sync_pauses_production_only_on_a_head_older_than_the_recent_bound() {
    for (head_age_secs, produces) in [(recent_head_secs(), true), (recent_head_secs() + 1, false)] {
        let mut node = producer_on_head_aged(head_age_secs);
        connect_with_work(&mut node, 1, true, Work::from(8));
        assert!(!node.is_synced());
        assert_eq!(
            node.request_template(NOW).is_some(),
            produces,
            "a head stamped {head_age_secs} seconds ago"
        );
    }
}

#[test]
fn a_mining_call_during_the_first_sync_resumes_production_once_the_head_is_recent() {
    for is_proof in [false, true] {
        let mut node = producer_on_head_aged(recent_head_secs() + 1);
        node.request_template(NOW);
        connect_with_work(&mut node, 1, true, Work::from(u128::MAX));
        let other_peer = pool_peer(&mut node, 2);
        assert!(node.template().is_none());

        let block = block_on(node.head().hash, &[], 1);
        let head_timestamp = block.header.timestamp;
        let head = announce_as_head(&mut node, other_peer, block);
        if is_proof {
            assert_eq!(
                node.submit_aux_proof(head, &[], head_timestamp),
                Err(AuxProofRefusal::UnknownCandidate)
            );
        } else {
            node.request_template(head_timestamp);
        }
        assert_eq!(node.template().unwrap().parent_hash, head);
        assert!(!node.is_synced());
    }
}

#[test]
fn a_first_peer_with_more_work_leaves_the_candidates_on_a_recent_head() {
    let mut node = producer_on_head_aged(recent_head_secs());
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    connect_with_work(&mut node, 1, true, Work::from(8));
    assert!(!node.is_synced());
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW),
        Ok(candidate.block_hash)
    );
}

#[test]
fn a_head_that_became_recent_since_the_last_event_keeps_its_candidates_when_a_sync_starts() {
    let mut node = producer_on_head_aged(recent_head_secs() + 1);
    let first_candidate = node.request_candidate(address(50), NOW).unwrap();
    // The node stores its own block, with no tick before a peer with more work connects.
    node.submit_aux_proof(first_candidate.block_hash, &proof_of(&first_candidate), NOW)
        .unwrap();
    let template = node.template().cloned();
    assert!(template.is_some());
    connect_with_work(&mut node, 1, true, Work::from(u128::MAX));
    assert!(!node.is_synced());
    assert_eq!(node.template(), template.as_ref());
}

#[test]
fn a_proof_for_a_candidate_on_an_earlier_head_is_refused_as_unknown_during_a_sync() {
    let mut node = node_with(with_producer(config()));
    let (syncing_peer, other_peer) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    start_header_sync(&mut node, syncing_peer);
    let block = block_on(node.head().hash, &[], 2);
    let head = announce_as_head(&mut node, other_peer, block);
    assert!(!node.is_synced());

    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW + 2),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(node.head().hash, head);
    let next_candidate = node.request_candidate(address(50), NOW + 2).unwrap();
    assert_eq!(next_candidate.header.parent_hash, head);
}

/// How long after its last mining call a node of [`config`] stops producing.
fn idle_production_secs(node: &TestNode) -> u64 {
    IDLE_PRODUCTION_INTERVALS * node.config().block_interval_secs
}

#[test]
fn a_node_nobody_calls_builds_no_template_and_the_first_call_gets_one() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let peer = pool_peer(&mut node, 1);
    node.tick(NOW);
    assert!(node.template().is_none());
    // A new head is no reason to build either.
    let block = block_on(node.head().hash, &[], 1);
    let head = announce_as_head(&mut node, peer, block);
    node.tick(NOW + 1);
    assert!(node.template().is_none());

    // The first call is answered at once, on the head.
    let now = NOW + 2;
    let template = node.request_template(now).unwrap().clone();
    assert_eq!(template.parent_hash, head);
    assert_eq!(node.template(), Some(&template));
    // And so is the first candidate a pool asks for.
    let mut fresh = node_with(with_producer(funded(&[(1, FUNDS)])));
    let candidate = fresh.request_candidate(address(50), NOW).unwrap();
    assert_eq!(candidate.header.parent_hash, fresh.head().hash);
}

#[test]
fn production_stops_at_the_idle_bound_after_the_last_call_and_starts_on_the_next() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let peer = pool_peer(&mut node, 1);
    let idle_secs = idle_production_secs(&node);
    let candidate = node.request_candidate(address(50), NOW).unwrap();

    // Within the bound the node goes on producing: a new head gets a template of its own.
    node.tick(NOW + idle_secs - 1);
    let block = block_on(node.head().hash, &[], 1);
    let head = announce_as_head(&mut node, peer, block);
    assert_eq!(node.template().unwrap().parent_hash, head);

    // At the bound it stops: no template, no candidate, and a new head builds nothing.
    node.tick(NOW + idle_secs);
    assert!(node.template().is_none());
    assert!(node.address_candidate(candidate.block_hash).is_none());
    let block = block_on(head, &[], 2);
    let head = announce_as_head(&mut node, peer, block);
    assert!(node.template().is_none());

    // The next call starts it again, on the head.
    let later = NOW + idle_secs + 1;
    let candidate = node.request_candidate(address(50), later).unwrap();
    assert_eq!(candidate.header.parent_hash, head);
    assert!(node.template().is_some());
}

#[test]
fn a_block_stored_from_a_proof_handed_in_is_the_node_s_own() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    assert!(!node.is_own_block(candidate.block_hash));
    // A refused proof makes nothing its own.
    assert!(
        node.submit_aux_proof(candidate.block_hash, &[0; 3], NOW)
            .is_err()
    );
    assert!(!node.is_own_block(candidate.block_hash));
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), NOW + 1),
        Ok(candidate.block_hash)
    );
    assert!(node.is_own_block(candidate.block_hash));
    // A block from a peer is not.
    let peer = pool_peer(&mut node, 1);
    let block = block_on(node.head().hash, &[], 1);
    let peer_block = announce_as_head(&mut node, peer, block);
    assert!(!node.is_own_block(peer_block));
}

#[test]
fn a_proof_handed_in_is_a_mining_call_even_when_refused() {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS)])));
    let idle_secs = idle_production_secs(&node);
    let candidate = node.request_candidate(address(50), NOW).unwrap();
    let handed_in_at = NOW + idle_secs - 1;
    assert!(matches!(
        node.submit_aux_proof(candidate.block_hash, &[0; 3], handed_in_at),
        Err(AuxProofRefusal::Undecodable(_))
    ));
    node.tick(NOW + idle_secs);
    assert!(node.template().is_some());
    node.tick(handed_in_at + idle_secs);
    assert!(node.template().is_none());
}

/// A node a pool has called at [`NOW`], which therefore builds templates.
fn producing_node() -> TestNode {
    let mut node = node_with(with_producer(funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)])));
    node.request_template(NOW);
    node.drain_actions();
    node
}

#[test]
fn a_node_on_a_broken_state_logs_that_it_builds_no_block_and_that_a_received_one_fails() {
    let mut node = producing_node();
    let peer = pool_peer(&mut node, 1);
    // A due transfer whose sender has no policy row: no block is valid on such a state.
    let key = DelayedTransferKey {
        release_time: 0,
        sequence_number: 0,
    };
    let due_transfer = DelayedTransfer::new(
        TxHash::from([7; 32]),
        address(1),
        0,
        CancelCount(0),
        Amount(0),
        0,
        transfers(&[(address(2), 5)]),
    )
    .unwrap();
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::DelayedTransfer(
            key,
            Some(due_transfer),
        ))]);
    let errors = LogCounter::new(Level::ERROR, "producer::chain");
    with_default(errors.clone(), || {
        assert!(node.request_template(NOW + 1).is_none());
        assert_eq!(errors.num_lines(), 1);

        let block = block_on(node.head().hash, &[], 1);
        announce(&mut node, peer, &block);
        assert_eq!(
            node.storage().header(block.hash()).unwrap().status,
            BlockStatus::StateInvalid
        );
        assert_eq!(errors.num_lines(), 2);
    });
}

#[test]
fn test_a_later_transaction_signed_by_a_key_that_is_not_the_accounts_is_refused_by_the_rule() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let first = transaction(1, 0, 2, 2, 100);
    deliver(&mut node, peer, &first);
    let block = block_on(node.head().hash, &[&first], 1);
    announce(&mut node, peer, &block);
    assert_eq!(nonce(&node, 1), 1);
    let num_verified = node.metrics().signatures_verified;

    // Account 1's next transaction under key 77's signature: its body names no key, so only
    // the state says that the key is not the account's. That is a refusal by a rule of
    // execution, before any signature is verified, and no fault of whoever offers it.
    let wrong_key = signed_by(77, body(1, 1, 2, 2, 100));
    let refusal = Refusal::RuleNotMet(TxFailure::Preparation(PreparationError::Signers(
        SignerError::UnauthorizedKey(SignaturePosition::Sender(0)),
    )));
    assert_eq!(
        node.submit_transaction(wrong_key.clone(), NOW),
        SubmitOutcome::Refused(refusal)
    );
    let actions = deliver(&mut node, peer, &wrong_key);
    assert!(disconnects(&actions).is_empty());
    assert!(bans(&actions).is_empty());
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(wrong_key.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().signatures_verified, num_verified);
    assert_eq!(node.metrics().invalid_signatures, 0);
    // Under the account's key the same body is admitted.
    let rightly_signed = signed_by(1, body(1, 1, 2, 2, 100));
    assert_eq!(
        node.submit_transaction(rightly_signed, NOW),
        SubmitOutcome::Pool
    );
}

#[test]
fn a_template_fills_the_room_of_a_failed_transaction_and_drops_it_from_the_pool() {
    let mut node = producing_node();
    node.config.block_gas_limit = GasAmount(2 * one_transfer_gas().0);
    // It pays most, and its nonce is ahead. Admission refuses it, so model a stale entry.
    let failing = transaction(4, 4, 5, 2, 100);
    node.pool.insert(
        failing.tx_hash(TEST_NETWORK),
        PoolEntry {
            size_bytes: size_bytes(&failing),
            transaction: failing.clone(),
            first_seen: NOW,
            checked_bid: None,
        },
    );
    let [first, second, misfit] = [(1, 4, 2), (2, 3, 3), (3, 2, 1)]
        .map(|(sender, price, recipient)| transaction(sender, 0, price, recipient, 100));
    for tx in [&first, &second, &misfit] {
        assert_eq!(
            node.submit_transaction(tx.clone(), NOW),
            SubmitOutcome::Pool
        );
    }
    let template = node.request_template(NOW + 1).unwrap();
    assert_eq!(
        template.tx_list,
        [&first, &second].map(|tx| TxListEntry::of_transaction(tx, TEST_NETWORK))
    );
    assert!(!node.pool().contains(failing.tx_hash(TEST_NETWORK)));
    assert!(node.pool().contains(misfit.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
}

#[test]
fn a_due_policy_sets_replacement_priority_despite_a_shared_watcher_deadline() {
    let short_rule = Triplet::INITIAL;
    let long_rule = Triplet::new(false, 1, Delay::TenMinutes).unwrap();
    let proposal = AccountPolicy::new(
        BoundedVec::new(vec![
            LogicalKey::new(signing_key(1).public_key().clone(), None).unwrap(),
        ])
        .unwrap(),
        BoundedVec::new(vec![long_rule, short_rule]).unwrap(),
        BoundedVec::new(vec![short_rule]).unwrap(),
        None,
        BoundedVec::new(vec![address(5)]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    let mut node = node_with(funded(&[(1, FUNDS)]));
    let now = node.chain.head_timestamp();
    // The stored policy has just one six-hour rule. The proposal takes effect at this head.
    let prior_policy = configured(policy(&[1], Delay::SixHours, vec![]));
    let policy_state = AccountPolicyState::request(
        Some(&prior_policy),
        proposal,
        first_row(),
        true,
        now - Delay::SixHours.seconds(),
        |_| unreachable!(),
    )
    .unwrap();
    let in_force = |time| policy_state.in_force(time, |_| unreachable!());
    assert_eq!(in_force(now - 1).pending.unwrap().1, now);
    assert_eq!(in_force(now).pending, None);
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, now).unwrap();
    node.storage.write(vec![
        WriteOp::PutStateRow(StateRow::AccountPolicyState(address(1), Some(policy_state))),
        WriteOp::PutStateRow(StateRow::Watcher(address(5), watcher)),
    ]);
    let expensive_transfer = transaction(1, 0, 2, 2, 100);
    let mut cheaper_body = body(1, 0, 1, 2, 100);
    let TxAction::Transfer { triplet_index, .. } = &mut cheaper_body.action else {
        unreachable!()
    };
    *triplet_index = TripletIndex::new(1).unwrap();
    let cheaper_transfer = signed_by(1, cheaper_body);
    for (tx, rule) in [
        (&expensive_transfer, long_rule),
        (&cheaper_transfer, short_rule),
    ] {
        let outcome = node.check_state(tx).unwrap();
        assert_eq!(outcome.base_delay, rule.delay());
        assert_eq!(outcome.release_time, Some(now + Delay::TwoHours.seconds()));
    }
    let pool_tx_hash = cheaper_transfer.tx_hash(TEST_NETWORK);
    assert_eq!(
        node.submit_transaction(expensive_transfer.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.submit_transaction(cheaper_transfer, NOW),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.submit_transaction(expensive_transfer, NOW),
        SubmitOutcome::Refused(Refusal::ReplacementNotAllowed { pool_tx_hash })
    );
    assert!(node.pool().contains(pool_tx_hash));
}

#[test]
fn test_delayed_transfer_survives_restart_and_releases_in_a_later_block() {
    // An account of key 1 whose transfers wait ten minutes, the shortest delay of the test
    // network.
    const DELAY_SECS: u64 = Delay::TenMinutes.seconds();
    const AMOUNT: u128 = 1_000;
    let policy = policy(&[1], Delay::TenMinutes, vec![]);
    let sender = address(1);
    let mut config = with_producer(funded(&[]));
    config.genesis_accounts = vec![(sender, Amount(FUNDS))];
    let mut node = node_with_policy(config, 1, policy);
    let peer = pool_peer(&mut node, 1);
    let delayed = signed_by(
        1,
        TxBody {
            sender,
            ..body(1, 0, 2, 9, AMOUNT)
        },
    );
    deliver(&mut node, peer, &delayed);
    assert!(node.pool().contains(delayed.tx_hash(TEST_NETWORK)));

    // The block that holds the request: nothing is due, so it commits to no outcome, and the
    // recipient is not paid.
    let request_block = requested_block(&mut node, NOW + 1);
    assert_eq!(
        listed_tx_hashes(&request_block.tx_list),
        vec![delayed.tx_hash(TEST_NETWORK)]
    );
    assert_eq!(
        request_block.header.release_commitment,
        release_commitment(&[])
    );
    let requested_at = request_block.header.timestamp;
    let request_block_hash = announce_as_head(&mut node, peer, request_block);
    assert_eq!(balance(&node, 9), 0);
    assert_eq!(node.metrics().state_invalid_blocks, 0);

    let mut node = Node::new(
        node.config().clone(),
        node.into_storage(),
        rules(),
        requested_at,
    )
    .unwrap();
    let peer = pool_peer(&mut node, 1);
    assert!(node.pool().is_empty());
    let due_time = requested_at + DELAY_SECS;
    // A block a second before it releases nothing.
    let early = node.request_template(due_time - 1).unwrap();
    assert_eq!(early.timestamp, due_time - 1);
    assert_eq!(
        early.header(address(PRODUCER)).release_commitment,
        release_commitment(&[])
    );

    // At the due time the node's template commits to the release.
    let release_block = requested_block(&mut node, due_time);
    assert_eq!(release_block.header.timestamp, due_time);
    assert_eq!(listed_tx_hashes(&release_block.tx_list), vec![]);
    let released = release_commitment(&[FinalRelease {
        tx_hash: delayed.tx_hash(TEST_NETWORK),
        outcome: ReleaseOutcome::Released,
    }]);
    assert_eq!(release_block.header.release_commitment, released);

    // A block at that time that commits to no outcome is invalid; the template's is applied,
    // and pays the recipient.
    let silent = relayed(
        BlockHeader {
            release_commitment: release_commitment(&[]),
            ..release_block.header
        },
        vec![],
    );
    node.handle_message(peer, Message::BlockAnnounce(silent), due_time);
    node.drain_actions();
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(node.head().hash, request_block_hash);
    announce_as_head(&mut node, peer, release_block);
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(balance(&node, 9), AMOUNT);
}

fn requested_block(node: &mut TestNode, now: u64) -> RelayedBlock {
    let template = node.request_template(now).unwrap();
    relayed(template.header(address(PRODUCER)), template.tx_list.clone())
}

/// Announce the block at its timestamp and check that the node adopts it.
fn announce_as_head(node: &mut TestNode, peer: PeerId, block: RelayedBlock) -> BlockHash {
    let block_hash = block.hash();
    let timestamp = block.header.timestamp;
    node.handle_message(peer, Message::BlockAnnounce(block), timestamp);
    node.drain_actions();
    assert_eq!(node.head().hash, block_hash);
    block_hash
}

/// The delay of the account of [`node_with_a_waiting_transfer`].
const WAITING_TRANSFER_DELAY_SECS: u64 = Delay::TenMinutes.seconds();
/// The amount of the transfer of [`node_with_a_waiting_transfer`].
const WAITING_TRANSFER_AMOUNT: u128 = 6_000_000;
/// The price of the transfer of [`node_with_a_waiting_transfer`]. A next transfer of its
/// account at this price has a fee the account covers before the release and not after.
const WAITING_TRANSFER_PRICE: u128 = 2;

/// The fee of a transfer of the account of [`node_with_a_waiting_transfer`], which waits, at
/// `price`. `transfer_gas` is the gas of a
/// transfer that pays in its block: [`gas_creating`] before the release, which creates the
/// recipient's record, and [`gas`] after it.
fn waiting_transfer_fee(price: u128, transfer_gas: u128) -> u128 {
    // Queuing adds one request (50,000) and one recipient (35,000).
    price * (transfer_gas + 50_000 + 35_000)
}

/// What the release of the transfer of [`node_with_a_waiting_transfer`] leaves its account: a
/// unit short of the fee of a transfer at [`WAITING_TRANSFER_PRICE`], which covers the fee
/// of one at a lower price.
fn balance_left_by_the_release() -> u128 {
    waiting_transfer_fee(WAITING_TRANSFER_PRICE, gas()) - 1
}

/// A producer whose head holds the request of a transfer of [`WAITING_TRANSFER_AMOUNT`] from an
/// account of key 1 whose transfers wait [`WAITING_TRANSFER_DELAY_SECS`]. Returns the
/// node, the pool peer the transfer came from, the transfer, and the time it is due.
fn node_with_a_waiting_transfer() -> (TestNode, PeerId, Transaction, u64) {
    node_with_a_waiting_transfer_and_candidate_cap(CandidateCap::DEFAULT)
}

/// [`node_with_a_waiting_transfer`], whose book of candidates holds at most `candidate_cap`.
fn node_with_a_waiting_transfer_and_candidate_cap(
    candidate_cap: CandidateCap,
) -> (TestNode, PeerId, Transaction, u64) {
    let policy = policy(&[1], Delay::TenMinutes, vec![]);
    let sender = address(1);
    let mut config = with_producer(funded(&[]));
    // The request takes its fee and the release its amount.
    let funds = waiting_transfer_fee(WAITING_TRANSFER_PRICE, gas_creating())
        + WAITING_TRANSFER_AMOUNT
        + balance_left_by_the_release();
    config.genesis_accounts = vec![(sender, Amount(funds))];
    config
        .producer
        .as_mut()
        .expect("a producer's config")
        .candidate_cap = candidate_cap;
    let mut node = node_with_policy(config, 1, policy);
    let peer = pool_peer(&mut node, 1);
    let first = signed_by(
        1,
        TxBody {
            sender,
            ..body(1, 0, WAITING_TRANSFER_PRICE, 9, WAITING_TRANSFER_AMOUNT)
        },
    );
    deliver(&mut node, peer, &first);
    let request_block = requested_block(&mut node, NOW + 1);
    let requested_at = request_block.header.timestamp;
    announce_as_head(&mut node, peer, request_block);
    assert_eq!(
        *node.account(sender).balance,
        WAITING_TRANSFER_AMOUNT + balance_left_by_the_release()
    );
    let due_time = requested_at + WAITING_TRANSFER_DELAY_SECS;
    (node, peer, first, due_time)
}

/// The next transfer of the account of [`node_with_a_waiting_transfer`], with `price` and
/// of [`WAITING_TRANSFER_AMOUNT`] again. It waits too, so it is valid where the balance covers
/// its fee ([`waiting_transfer_fee`]), whatever its amount.
fn next_transfer(first: &Transaction, price: u128) -> Transaction {
    signed_by(
        1,
        TxBody {
            sender: first.body.sender,
            ..body(1, 1, price, 9, WAITING_TRANSFER_AMOUNT)
        },
    )
}

#[test]
fn admission_keeps_the_transaction_until_the_producer_checks_releases() {
    let (mut node, _, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    let hash = second.tx_hash(TEST_NETWORK);
    // The pool keeps calling, so the node is still producing when the release is due.
    node.request_template(due_time - 1);

    assert_eq!(
        node.submit_transaction(second, due_time),
        SubmitOutcome::Pool
    );
    assert_eq!(node.pool().of_sender(first.body.sender), Some(hash));

    let before_tick = node.template().cloned();
    node.tick(due_time);
    assert_eq!(node.pool().of_sender(first.body.sender), Some(hash));
    assert_eq!(node.template(), before_tick.as_ref());

    let template = node.request_template(due_time).unwrap();
    assert_eq!(template.timestamp, due_time);
    assert!(!node.pool().contains(hash));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
}

#[test]
fn test_admission_reads_the_head_alone_and_a_transaction_that_fails_in_a_template_is_dropped() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();

    // The fee of the account's next transfer is covered on the head's state, where the first
    // has not been released: it is admitted, and a block stamped before the release holds it.
    // Its amount is covered nowhere, with the first one's promised, and is not looked at.
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
    let before_release = node.request_template(due_time - 1).unwrap();
    assert_eq!(before_release.timestamp, due_time - 1);
    assert_eq!(
        listed_tx_hashes(&before_release.tx_list),
        vec![second.tx_hash(TEST_NETWORK)]
    );
    assert!(node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 0);

    // The recipient of the first transfer is paid by the next block's release phase, which
    // admission does not run, whatever the clock says: its own transfer is not covered on
    // the head's state and is refused.
    let by_recipient = transaction(9, 0, 2, 2, 1_000);
    assert_eq!(
        node.submit_transaction(by_recipient.clone(), due_time),
        SubmitOutcome::Refused(Refusal::InsufficientFunds)
    );

    // The release leaves the second transaction's fee uncovered. It fails simulation
    // and leaves the pool.
    let release_block = requested_block(&mut node, due_time);
    assert_eq!(release_block.header.timestamp, due_time);
    assert_eq!(listed_tx_hashes(&release_block.tx_list), vec![]);
    assert_eq!(
        release_block.header.release_commitment,
        release_commitment(&[FinalRelease {
            tx_hash: first.tx_hash(TEST_NETWORK),
            outcome: ReleaseOutcome::Released,
        }])
    );
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
    // The next template has nothing to drop.
    node.request_template(due_time + 1).unwrap();
    node.drain_actions();
    assert_eq!(node.metrics().txs_dropped_in_template, 1);

    // Once a block has released the transfer, the recipient's transaction is covered.
    announce_as_head(&mut node, peer, release_block);
    assert_eq!(balance(&node, 9), WAITING_TRANSFER_AMOUNT);
    assert_eq!(
        node.submit_transaction(by_recipient, due_time),
        SubmitOutcome::Pool
    );
}

#[test]
fn test_a_candidate_that_lists_a_transaction_a_later_template_dropped_is_still_mined() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    let before_release = node.request_template(due_time - 1).unwrap();
    assert_eq!(
        listed_tx_hashes(&before_release.tx_list),
        vec![second.tx_hash(TEST_NETWORK)]
    );
    // A call for the producer's address gets the template's header for that address.
    let header = before_release.header(address(PRODUCER));
    let candidate = node
        .request_candidate(address(PRODUCER), due_time - 1)
        .unwrap();
    assert_eq!(candidate.header, header);
    // The template that releases the first transfer drops the second, which it leaves
    // uncovered.
    node.request_template(due_time).unwrap();
    node.drain_actions();
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);

    // The candidate stamped before the release is still a valid block, and a proof of work
    // for it stores it with the dropped transaction.
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), due_time),
        Ok(candidate.block_hash)
    );
    node.drain_actions();
    assert_eq!(node.head().hash, candidate.block_hash);
    assert_eq!(
        node.storage().tx(second.tx_hash(TEST_NETWORK)),
        Some(second.clone())
    );
    assert_eq!(
        *node.account(first.body.sender).nonce,
        2,
        "the block holds the second transfer"
    );
    // The new head forgot every candidate of the old one, and their transactions.
    let producer = node.producer.as_ref().unwrap();
    assert_eq!(producer.candidates.len(), 0);
    assert_eq!(producer.candidate_txs.len(), 0);
}

#[test]
fn test_a_proof_for_a_candidate_many_templates_old_stores_its_block_with_a_dropped_transaction() {
    /// How many templates follow the one that drops the transaction. The body is kept for
    /// the candidate however many they are.
    const NUM_LATER_TEMPLATES: u64 = 17;
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    let candidate = node.request_candidate(address(50), due_time - 1).unwrap();
    assert_eq!(
        candidate.header.tx_list_commitment,
        tx_list_root(&[TxListEntry::of_transaction(&second, TEST_NETWORK)])
    );
    node.drain_actions();

    // Only the first request drops the transaction. Each one returns an empty template.
    for now in due_time..=due_time + NUM_LATER_TEMPLATES {
        let template = node.request_template(now).unwrap();
        assert_eq!(template.timestamp, now);
        assert_eq!(template.tx_list, vec![]);
    }
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);

    // The book still holds the candidate, so the node still holds the transaction's body:
    // the proof stores the block whole, and is not refused as
    // `AuxProofRefusal::TransactionGone`.
    let now = due_time + NUM_LATER_TEMPLATES;
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), now),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
    assert_eq!(
        node.storage().tx(second.tx_hash(TEST_NETWORK)),
        Some(second.clone())
    );
    assert_eq!(
        *node.account(first.body.sender).nonce,
        2,
        "the block holds the second transfer"
    );
    assert_eq!(node.account(address(50)).balance, candidate.credit);
}

/// The transactions a producer keeps for its candidates after a template dropped them from
/// the pool, by hash.
fn kept_candidate_txs(node: &TestNode) -> Vec<(TxHash, Transaction)> {
    let mut kept: Vec<(TxHash, Transaction)> = node
        .producer
        .as_ref()
        .expect("a producer")
        .candidate_txs
        .iter()
        .map(|(entry, transaction)| (entry.tx_hash, transaction.clone()))
        .collect();
    kept.sort_by_key(|(tx_hash, _)| *tx_hash);
    kept
}

#[test]
fn test_a_dropped_transaction_is_kept_until_the_book_forgets_the_last_candidate_listing_it() {
    let (mut node, peer, first, due_time) =
        node_with_a_waiting_transfer_and_candidate_cap(CandidateCap::new(2).unwrap());
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    // A full book: both candidates list the second transfer.
    let listing = [50, 51].map(|seed| node.request_candidate(address(seed), due_time - 1).unwrap());
    for candidate in &listing {
        assert_eq!(
            candidate.header.tx_list_commitment,
            tx_list_root(&[TxListEntry::of_transaction(&second, TEST_NETWORK)])
        );
        assert_eq!(candidate.forgotten, None);
    }
    // Nothing is kept of a transaction the pool holds.
    assert_eq!(kept_candidate_txs(&node), vec![]);

    // The template that releases the first transfer drops the second: its body is kept.
    node.request_template(due_time).unwrap();
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    let kept = vec![(second.tx_hash(TEST_NETWORK), second.clone())];
    assert_eq!(kept_candidate_txs(&node), kept);

    // A candidate of the new template, which does not list it, takes the place of the oldest
    // at the cap. The other that lists it is still held, and so is the body.
    let third = node.request_candidate(address(52), due_time).unwrap();
    assert_eq!(third.forgotten, Some(listing[0].block_hash));
    assert_eq!(third.header.tx_list_commitment, tx_list_root(&[]));
    assert_eq!(kept_candidate_txs(&node), kept);
    // A later template changes nothing of that.
    node.request_template(due_time + 1).unwrap();
    assert_eq!(kept_candidate_txs(&node), kept);

    // The next one forgets the last candidate that lists it, and the body goes with it.
    let fourth = node.request_candidate(address(53), due_time + 1).unwrap();
    assert_eq!(fourth.forgotten, Some(listing[1].block_hash));
    assert_eq!(kept_candidate_txs(&node), vec![]);
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 2);
    // A proof for the forgotten candidate finds none.
    assert_eq!(
        node.submit_aux_proof(listing[1].block_hash, &proof_of(&listing[1]), due_time + 1),
        Err(AuxProofRefusal::UnknownCandidate)
    );
}

#[test]
fn test_a_failed_switch_to_a_fork_keeps_the_candidates_of_the_head_and_their_transactions() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    let candidate = node.request_candidate(address(50), due_time - 1).unwrap();
    node.request_template(due_time).unwrap();
    node.drain_actions();
    let kept = vec![(second.tx_hash(TEST_NETWORK), second.clone())];
    assert_eq!(kept_candidate_txs(&node), kept);
    let head = node.head().hash;
    assert_eq!(node.head().height, Height(1), "the block of the request");

    // A branch from genesis with more work than the head, whose second block holds a
    // transaction of an account that does not exist: the node reverts the head, applies the
    // first block, fails on the second and comes back.
    let genesis_hash = node.storage().header(head).unwrap().header.parent_hash;
    let bad = transaction(3, 7, 2, 2, 100);
    let side_a = block_on(genesis_hash, &[], 11);
    let side_b = block_on(side_a.hash(), &[&bad], 12);
    announce(&mut node, peer, &side_a);
    assert_eq!(node.head().hash, head, "a tie stays");
    announce(&mut node, peer, &side_b);
    node.handle_message(peer, txs_reply(&[&bad]), NOW);
    node.drain_actions();
    assert!(node.chain().is_invalid(side_b.hash()));
    assert_eq!(node.metrics().state_invalid_blocks, 1);
    assert_eq!(node.head().hash, head);

    // The head is the one the candidate was made on, with the state it had: the candidate is
    // still a block on it, and its proof stores it with the transaction kept for it.
    assert_eq!(
        node.address_candidate(candidate.block_hash)
            .map(Candidate::block_hash),
        Some(candidate.block_hash)
    );
    assert_eq!(kept_candidate_txs(&node), kept);
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), due_time),
        Ok(candidate.block_hash)
    );
    assert_eq!(node.head().hash, candidate.block_hash);
    assert_eq!(
        node.storage().tx(second.tx_hash(TEST_NETWORK)),
        Some(second)
    );
    assert_eq!(kept_candidate_txs(&node), vec![]);
}

#[test]
fn test_a_dropped_transaction_that_no_candidate_lists_is_not_kept() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    // A template lists the second transfer, and no candidate is made of it.
    let before_release = node.request_template(due_time - 1).unwrap();
    assert_eq!(
        listed_tx_hashes(&before_release.tx_list),
        vec![second.tx_hash(TEST_NETWORK)]
    );
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 0);

    // The template that releases the first transfer drops the second: its body is kept for
    // no candidate, so it is held nowhere.
    node.request_template(due_time).unwrap();
    node.drain_actions();
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(second.tx_hash(TEST_NETWORK)));
    assert_eq!(kept_candidate_txs(&node), vec![]);

    // Nor is it kept for a candidate made after it was dropped, which does not list it.
    let later = node.request_candidate(address(50), due_time).unwrap();
    assert_eq!(later.header.tx_list_commitment, tx_list_root(&[]));
    assert_eq!(kept_candidate_txs(&node), vec![]);
}

#[test]
fn test_a_head_change_forgets_every_transaction_kept_for_a_candidate() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    deliver(&mut node, peer, &second);
    let candidate = node.request_candidate(address(50), due_time - 1).unwrap();
    node.drain_actions();
    let release_block = requested_block(&mut node, due_time);
    assert_eq!(listed_tx_hashes(&release_block.tx_list), vec![]);
    assert_eq!(
        kept_candidate_txs(&node),
        vec![(second.tx_hash(TEST_NETWORK), second.clone())]
    );

    // Another producer's block becomes the head: the candidates of the old head are forgotten,
    // and the bodies kept for them with them.
    announce_as_head(&mut node, peer, release_block);
    assert_eq!(node.address_candidate(candidate.block_hash), None);
    assert_eq!(node.producer.as_ref().unwrap().candidates.len(), 0);
    assert_eq!(kept_candidate_txs(&node), vec![]);
    assert_eq!(
        node.submit_aux_proof(candidate.block_hash, &proof_of(&candidate), due_time),
        Err(AuxProofRefusal::UnknownCandidate)
    );
}

#[test]
fn a_displaced_payment_does_not_return_when_its_replacement_fails() {
    let (mut node, _, first, due_time) = node_with_a_waiting_transfer();
    // After the release the sender can afford only the original fee.
    let covered = next_transfer(&first, WAITING_TRANSFER_PRICE - 1);
    let uncovered = next_transfer(&first, WAITING_TRANSFER_PRICE);
    for transaction in [&covered, &uncovered] {
        assert_eq!(
            node.submit_transaction(transaction.clone(), due_time - 1),
            SubmitOutcome::Pool
        );
    }
    assert!(node.pool().contains(uncovered.tx_hash(TEST_NETWORK)));
    assert!(!node.storage().has_tx(covered.tx_hash(TEST_NETWORK)));
    node.request_template(due_time).unwrap();
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
    assert_eq!(node.pool().of_sender(covered.sender()), None);
    assert_eq!(
        node.submit_transaction(covered, due_time),
        SubmitOutcome::Pool
    );
}

#[test]
fn test_admission_judges_a_transaction_at_the_heads_timestamp_and_not_at_the_clocks() {
    // An account of key 1 whose policy changes wait ten minutes. Its first transaction requests the trivial change.
    const DELAY_SECS: u64 = Delay::TenMinutes.seconds();
    let policy = policy(&[1], Delay::TenMinutes, vec![]);
    let sender = address(1);
    let mut config = with_producer(funded(&[]));
    config.genesis_accounts = vec![(sender, Amount(FUNDS))];
    let mut node = node_with_policy(config, 1, policy);
    let peer = pool_peer(&mut node, 1);
    let change = signed_by(
        1,
        TxBody {
            sender,
            action: TxAction::ChangePolicy {
                triplet_index: first_row(),
                stop_actions: true,
                proposed_policy: AccountPolicy::single_key(signing_key(1).public_key().clone()),
            },
            ..body(1, 0, 2, 9, 1)
        },
    );
    deliver(&mut node, peer, &change);
    let request_block = requested_block(&mut node, NOW + 1);
    assert_eq!(
        listed_tx_hashes(&request_block.tx_list),
        vec![change.tx_hash(TEST_NETWORK)]
    );
    let requested_at = request_block.header.timestamp;
    announce_as_head(&mut node, peer, request_block);
    let due_time = requested_at + DELAY_SECS;

    // The clock has passed the time the change is due, and the head has not: on the head the
    // change is pending, and a transfer of the account is refused by that rule, although
    // the next block would take it.
    let transfer = signed_by(
        1,
        TxBody {
            sender,
            ..body(1, 1, 2, 9, 1_000)
        },
    );
    assert_eq!(
        node.submit_transaction(transfer.clone(), due_time + 30),
        SubmitOutcome::Refused(Refusal::RuleNotMet(TxFailure::Preparation(
            PreparationError::PendingChange
        )))
    );
    assert!(node.pool().is_empty());

    // A block stamped at the due time joins the chain: offered again, the transfer is
    // admitted.
    let due_block = requested_block(&mut node, due_time);
    assert_eq!(due_block.header.timestamp, due_time);
    announce_as_head(&mut node, peer, due_block);
    assert_eq!(
        node.submit_transaction(transfer.clone(), due_time),
        SubmitOutcome::Pool
    );
    assert!(node.pool().contains(transfer.tx_hash(TEST_NETWORK)));
}

#[test]
fn test_a_fake_guarded_accounts_co_signed_transfer_waits_and_is_released() {
    // The shortest transfer delay of the test network, and two hours for the owner's changes.
    const DELAY_SECS: u64 = Delay::TenMinutes.seconds();
    let mut generator = FakeTxGenerator::with_scheme(7, TEST_SCHEME);
    let guardian = generator.account();
    let watchtower = generator.account();
    let owner = generator.account();
    let row = Triplet::new(true, 1, Delay::TenMinutes).unwrap();
    let policy = AccountPolicy::new(
        BoundedVec::new(owner.policy().keys().to_vec()).unwrap(),
        BoundedVec::new(vec![row]).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, Delay::TwoHours).unwrap()]).unwrap(),
        Some(guardian.address()),
        BoundedVec::new(vec![watchtower.address()]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    let owner = owner.with_policy(policy);
    let (owner_address, guardian_address) = (owner.address(), guardian.address());
    let mut config = with_producer(funded(&[]));
    config.chain_id = FAKE_NETWORK;
    config.genesis_accounts = vec![
        (owner_address, Amount(FUNDS)),
        (guardian_address, Amount(FUNDS)),
    ];
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    node.storage
        .write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
            owner_address,
            Some(configured(owner.policy().clone())),
        ))]);
    let priced = |body: TxBody| TxBody {
        price: GasPrice(1),
        ..body
    };

    // The guardian spends once before co-signing.
    let guardian_transfers = generator.transfers();
    let guardian_first = guardian.sign_action(priced(generator.tx_body_with(
        &guardian,
        Nonce(0),
        TxAction::Transfer {
            triplet_index: first_row(),
            token_id: TokenId::Strk,
            transfers: guardian_transfers,
        },
    )));
    deliver(&mut node, peer, &guardian_first);
    let guardian_block = requested_block(&mut node, NOW + 1);
    assert_eq!(
        listed_tx_hashes(&guardian_block.tx_list),
        vec![guardian_first.tx_hash(FAKE_NETWORK)]
    );
    announce_as_head(&mut node, peer, guardian_block);

    // The guarded account's first transaction: a transfer, which the guardian co-signs and
    // which waits.
    let transfers = generator.transfers();
    let delayed = owner.co_sign_action(
        priced(generator.tx_body_with(
            &owner,
            Nonce(0),
            TxAction::Transfer {
                triplet_index: first_row(),
                token_id: TokenId::Strk,
                transfers: transfers.clone(),
            },
        )),
        &guardian,
    );
    deliver(&mut node, peer, &delayed);
    assert!(node.pool().contains(delayed.tx_hash(FAKE_NETWORK)));
    let request_block = requested_block(&mut node, NOW + 2);
    assert_eq!(
        listed_tx_hashes(&request_block.tx_list),
        vec![delayed.tx_hash(FAKE_NETWORK)]
    );
    let requested_at = request_block.header.timestamp;
    announce_as_head(&mut node, peer, request_block);
    assert_eq!(node.metrics().state_invalid_blocks, 0);
    let owner_balance = *node.account(owner_address).balance;
    for transfer in transfers.as_slice() {
        assert_eq!(*node.account(transfer.recipient).balance, 0);
    }

    // Released by the first block at the due time, which commits to it, and not before.
    let due_time = requested_at + DELAY_SECS;
    let early = node.request_template(due_time - 1).unwrap();
    assert_eq!(
        early.header(address(PRODUCER)).release_commitment,
        release_commitment(&[])
    );
    let release_block = requested_block(&mut node, due_time);
    assert_eq!(
        release_block.header.release_commitment,
        release_commitment(&[FinalRelease {
            tx_hash: delayed.tx_hash(FAKE_NETWORK),
            outcome: ReleaseOutcome::Released,
        }])
    );
    announce_as_head(&mut node, peer, release_block);
    assert_eq!(node.metrics().state_invalid_blocks, 0);
    let total: u128 = transfers
        .as_slice()
        .iter()
        .map(|transfer| *transfer.amount)
        .sum();
    for transfer in transfers.as_slice() {
        assert_eq!(node.account(transfer.recipient).balance, transfer.amount);
    }
    assert_eq!(*node.account(owner_address).balance, owner_balance - total);
}

#[test]
fn test_a_release_is_counted_with_its_block_and_stays_counted_when_the_block_leaves() {
    let (mut node, peer, _, due_time) = node_with_a_waiting_transfer();
    let request_block = node.head().hash;
    let releases = |node: &TestNode| {
        let metrics = node.metrics();
        (
            metrics.releases_released,
            metrics.releases_rescheduled,
            metrics.releases_dropped_canceled,
            metrics.releases_dropped_insufficient_funds,
        )
    };
    // The block at the due time releases the transfer: the outcome is counted.
    release_at(&mut node, peer, due_time);
    assert_eq!(releases(&node), (1, 0, 0, 0));
    assert_eq!(balance(&node, 9), WAITING_TRANSFER_AMOUNT);

    // A heavier branch of two blocks stamped before the due time takes the release off the
    // chain: the count stays, as `blocks_connected` does.
    let request_time = node.chain().get(request_block).unwrap().header.timestamp;
    let first = block_on(request_block, &[], request_time + 1 - NOW);
    let second = block_on(first.hash(), &[], request_time + 2 - NOW);
    assert!(second.header.timestamp < due_time);
    announce(&mut node, peer, &first);
    announce(&mut node, peer, &second);
    assert_eq!(node.head().hash, second.hash());
    assert_eq!(node.metrics().blocks_disconnected, 1);
    assert_eq!(releases(&node), (1, 0, 0, 0));
    assert_eq!(balance(&node, 9), 0);

    // The transfer is still due: a block on the new head at the due time releases it again,
    // counted once more.
    let release_again = release_at(&mut node, peer, due_time);
    assert_eq!(
        node.chain().get(release_again).unwrap().header.parent_hash,
        second.hash()
    );
    assert_eq!(releases(&node), (2, 0, 0, 0));
    assert_eq!(balance(&node, 9), WAITING_TRANSFER_AMOUNT);
}

#[test]
fn test_a_blocks_list_of_releases_is_stored_with_it_and_deleted_when_it_leaves_the_chain() {
    let (mut node, peer, transfer, due_time) = node_with_a_waiting_transfer();
    let request_block = node.head().hash;
    // Genesis has no row. The block that requested the transfer has one: its release phase
    // examined no row of the queue.
    let genesis = node.storage().main_chain_at(Height(0)).expect("genesis");
    assert_eq!(node.storage().block_releases(genesis), None);
    assert_eq!(
        node.storage().block_releases(request_block),
        Some(Vec::new())
    );

    // The block at the due time records the payment by transaction hash.
    let release_block = release_at(&mut node, peer, due_time);
    let released = ReleaseListEntry {
        tx_hash: transfer.tx_hash(TEST_NETWORK),
        effect: ReleaseEffect::Released,
    };
    assert_eq!(
        node.storage().block_releases(release_block),
        Some(vec![released])
    );

    // A heavier branch stamped before the due time takes the release off the chain: its row
    // is deleted with it, and the blocks of the branch have rows of their own.
    let request_time = node.chain().get(request_block).unwrap().header.timestamp;
    let first = block_on(request_block, &[], request_time + 1 - NOW);
    let second = block_on(first.hash(), &[], request_time + 2 - NOW);
    announce(&mut node, peer, &first);
    announce(&mut node, peer, &second);
    assert_eq!(node.head().hash, second.hash());
    assert_eq!(node.storage().block_releases(release_block), None);
    for branch_block in [first.hash(), second.hash()] {
        assert_eq!(
            node.storage().block_releases(branch_block),
            Some(Vec::new())
        );
    }

    // A block on the new head at the due time releases the transfer again, in a row of its own.
    let release_again = release_at(&mut node, peer, due_time);
    assert_eq!(
        node.storage().block_releases(release_again),
        Some(vec![released])
    );
}

#[test]
fn test_a_transfers_entries_in_the_status_index_and_its_status_come_and_go_with_their_blocks() {
    let (mut node, peer, transfer, due_time) = node_with_a_waiting_transfer();
    let status = |node: &TestNode| -> HashMap<BlockHash, TransferStatusEntry> {
        node.storage()
            .transfer_status(transfer.tx_hash(TEST_NETWORK))
            .into_iter()
            .collect()
    };
    let delayed = |state| {
        Ok(Some(DelayedStatus {
            state,
            release_time: due_time,
        }))
    };
    // The request records the initial release time.
    let request_block = node.head().hash;
    let request = (
        request_block,
        TransferStatusEntry::Requested {
            release_time: due_time,
        },
    );
    assert_eq!(status(&node), HashMap::from([request]));
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        delayed(DelayedState::Waiting)
    );

    // The block at the due time adds the release.
    let released = TransferStatusEntry::Examined(ReleaseEffect::Released);
    let release_block = release_at(&mut node, peer, due_time);
    assert_eq!(
        status(&node),
        HashMap::from([request, (release_block, released)])
    );
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        delayed(DelayedState::Released {
            block_hash: release_block,
            height: node.head().height,
        })
    );

    // A heavier branch stamped before the due time takes the release off the chain, and its
    // entry with it; the request stays, and the transfer waits again.
    let request_time = node.chain().get(request_block).unwrap().header.timestamp;
    let first = block_on(request_block, &[], request_time + 1 - NOW);
    let second = block_on(first.hash(), &[], request_time + 2 - NOW);
    announce(&mut node, peer, &first);
    announce(&mut node, peer, &second);
    assert_eq!(node.head().hash, second.hash());
    assert_eq!(status(&node), HashMap::from([request]));
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        delayed(DelayedState::Waiting)
    );

    // A block on the new head at the due time releases it again, under its own hash.
    let release_again = release_at(&mut node, peer, due_time);
    assert_eq!(
        status(&node),
        HashMap::from([request, (release_again, released)])
    );
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        delayed(DelayedState::Released {
            block_hash: release_again,
            height: node.head().height,
        })
    );

    // A heavier branch from genesis takes the request off the chain too: no entry is left,
    // and no transfer waits.
    let genesis = node.storage().main_chain_at(Height(0)).expect("genesis");
    let parent = announce_empty_fork(&mut node, peer, genesis, 1..=5);
    assert_eq!(node.head().hash, parent);
    assert_eq!(status(&node), HashMap::new());
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        Ok(None)
    );
}

#[test]
fn test_a_transfer_is_queued_by_the_block_that_holds_its_request_and_paid_by_any_other() {
    let (node, _, transfer, _) = node_with_a_waiting_transfer();
    assert_eq!(
        node.storage()
            .block_bodies(&[transfer.tx_hash(TEST_NETWORK)], Some(node.head().hash))[0]
            .as_ref()
            .unwrap()
            .effect,
        Some(TransferEffect::Delayed)
    );

    // A transfer of an account that waits for nothing: the block paid it.
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let (block, _) = node_past_account_1s_first_transaction(&mut node, peer);
    let paid = transaction(1, 0, 2, 2, 100);
    assert_eq!(node.head().hash, block.hash());
    assert_eq!(
        node.storage()
            .block_bodies(&[paid.tx_hash(TEST_NETWORK)], Some(block.hash()))[0]
            .as_ref()
            .unwrap()
            .effect,
        Some(TransferEffect::Paid)
    );
}

#[test]
fn test_cancellation_is_reported_only_while_the_drop_block_is_canonical() {
    let (mut node, peer, transfer, due_time) = node_with_a_waiting_transfer();
    let canceled = |block_hash, height| {
        Ok(Some(DelayedStatus {
            state: DelayedState::Dropped {
                reason: DropReason::Canceled,
                block_hash,
                height,
            },
            release_time: due_time,
        }))
    };
    // A block before the due time includes a policy change of the sender, which raises its
    // cancel count: the transfer is canceled, though no block has dropped it yet.
    let change = signed_by(
        1,
        TxBody {
            sender: transfer.sender(),
            action: TxAction::ChangePolicy {
                triplet_index: first_row(),
                stop_actions: true,
                proposed_policy: AccountPolicy::single_key(signing_key(1).public_key().clone()),
            },
            ..body(1, 1, 2, 9, 1)
        },
    );
    deliver(&mut node, peer, &change);
    let change_time = node.chain().get(node.head().hash).unwrap().header.timestamp + 1;
    assert!(change_time < due_time);
    let change_block = requested_block(&mut node, change_time);
    assert_eq!(
        listed_tx_hashes(&change_block.tx_list),
        vec![change.tx_hash(TEST_NETWORK)]
    );
    let change_block_hash = announce_as_head(&mut node, peer, change_block);
    let waiting = Ok(Some(DelayedStatus {
        state: DelayedState::Waiting,
        release_time: due_time,
    }));
    assert_eq!(node.delayed_status(transfer.tx_hash(TEST_NETWORK)), waiting);

    // The block at the due time examines its row and drops it.
    let drop_block = release_at(&mut node, peer, due_time);
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        canceled(drop_block, node.head().height)
    );

    // Replace only the drop block. The policy change still prevents payment.
    let first = block_on(change_block_hash, &[], change_time + 1 - NOW);
    let second = block_on(first.hash(), &[], change_time + 2 - NOW);
    announce(&mut node, peer, &first);
    announce(&mut node, peer, &second);
    assert_eq!(node.head().hash, second.hash());
    assert_eq!(node.delayed_status(transfer.tx_hash(TEST_NETWORK)), waiting);
    let next_drop = release_at(&mut node, peer, due_time);
    assert_eq!(
        node.delayed_status(transfer.tx_hash(TEST_NETWORK)),
        canceled(next_drop, node.head().height)
    );
    // The change requested no transfer that waits.
    assert_eq!(node.delayed_status(change.tx_hash(TEST_NETWORK)), Ok(None));
}

/// The requests among `actions` to `peer`: the transaction requests it is sent, in order.
fn asked_of(actions: &[Action], peer: PeerId) -> Vec<Message> {
    messages_to(actions, peer)
        .into_iter()
        .filter(|message| matches!(message, Message::GetTxs(_) | Message::GetListedTxs(_)))
        .collect()
}

/// Takes `node` past account 1's first transaction, then stores a block, from `peer`, that lists
/// the account's next transaction signed by account 9's key, which is not the account's: the
/// block fails its state validation and keeps its listed entry. Returns
/// the account's own copy of the transaction.
fn node_holding_an_unauthorized_copy(node: &mut TestNode, peer: PeerId) -> Transaction {
    let (block, second) = node_past_account_1s_first_transaction(node, peer);
    let impostor = signed_by(9, body(1, 1, 2, 2, 100));
    let next = block_on(block.hash(), &[&impostor], 2);
    announce(node, peer, &next);
    node.handle_message(peer, txs_reply(&[&impostor]), NOW);
    node.drain_actions();
    assert_eq!(
        node.storage().header(next.hash()).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert_eq!(
        node.storage().tx(second.tx_hash(TEST_NETWORK)),
        Some(impostor)
    );
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    second
}

/// Connects a block from `peer` holding account 1's first transaction, and returns that block
/// with the account's second transaction, unsent. A body names no key, so only the state says
/// whose keys may sign it.
fn node_past_account_1s_first_transaction(
    node: &mut TestNode,
    peer: PeerId,
) -> (RelayedBlock, Transaction) {
    let first = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&first], 1);
    announce(node, peer, &block);
    node.handle_message(peer, txs_reply(&[&first]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, block.hash());
    (block, transaction(1, 1, 2, 2, 100))
}

/// A reply to a `GetTxs` that holds `transactions` and not `missing`.
fn txs_and_not_found(transactions: &[&Transaction], missing: &Transaction) -> Message {
    Message::Txs(TxsReply {
        txs: transactions.iter().map(|tx| (*tx).clone()).collect(),
        not_found: vec![missing.tx_hash(TEST_NETWORK)],
    })
}

/// Two blocks on `parent` that list `second`'s transaction: the first `second` itself, the
/// other the copy signed by account 9's key. Returns them, with that copy. Neither is sent.
fn two_blocks_listing_one_transaction(
    node: &mut TestNode,
    parent: RelayedBlock,
    second: &Transaction,
) -> (RelayedBlock, RelayedBlock, Transaction) {
    assert_eq!(node.head().hash, parent.hash());
    let impostor = signed_by(9, second.body.clone());
    let own = block_on(parent.hash(), &[second], 2);
    let other = block_on(parent.hash(), &[&impostor], 3);
    (own, other, impostor)
}

/// `first_peer` announces `own`, and is asked for `own_copy`, the copy it lists, then
/// `other`; `second_peer` announces `other`, and becomes the request's fallback.
fn announce_both(
    node: &mut TestNode,
    (first_peer, second_peer): (PeerId, PeerId),
    (own, own_copy): (&RelayedBlock, &Transaction),
    other: &RelayedBlock,
) {
    let actions = announce(node, first_peer, own);
    assert_eq!(
        asked_of(&actions, first_peer),
        vec![listed_request(&[own_copy])]
    );
    assert_eq!(
        asked_of(&announce(node, first_peer, other), first_peer),
        vec![]
    );
    assert_eq!(
        asked_of(&announce(node, second_peer, other), second_peer),
        vec![]
    );
}

/// Announces the block that releases transfers due at `due_time` and returns its hash.
fn release_at(node: &mut TestNode, peer: PeerId, due_time: u64) -> BlockHash {
    let release_block = requested_block(node, due_time);
    announce_as_head(node, peer, release_block)
}

#[test]
fn test_a_header_is_stamped_after_its_parent_and_at_most_the_last_block_timestamp() {
    let node = new_node();
    let parent = *node.chain().get(node.head().hash).unwrap();
    let stamped = |timestamp| BlockHeader {
        timestamp,
        ..parent.header
    };
    assert_eq!(
        check_timestamp(&stamped(parent.header.timestamp), &parent),
        Err(HeaderRefusal::Violation(
            DisconnectReason::TimestampNotAfterParent
        ))
    );
    assert_eq!(
        check_timestamp(&stamped(parent.header.timestamp + 1), &parent),
        Ok(())
    );
    // The last timestamp a block may carry passes, and the next second does not.
    assert_eq!(
        check_timestamp(&stamped(MAX_BLOCK_TIMESTAMP), &parent),
        Ok(())
    );
    assert_eq!(
        check_timestamp(&stamped(MAX_BLOCK_TIMESTAMP + 1), &parent),
        Err(HeaderRefusal::Violation(
            DisconnectReason::TimestampPastBound
        ))
    );
}

const INBOUND_WAIT_SECS: u64 = 10;

/// A node that makes a new inbound peer wait.
fn node_with_inbound_wait() -> TestNode {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.inbound_tx_wait_secs = INBOUND_WAIT_SECS;
    node_with(config)
}

#[test]
fn a_new_inbound_peer_is_asked_for_what_it_announced_once_its_wait_ends() {
    let mut node = node_with_inbound_wait();
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx_hash = synthetic_tx_hash(0);
    node.handle_message(inbound, Message::TxAnnounce(vec![tx_hash]), NOW);
    assert_eq!(node.drain_actions(), vec![]);
    let last_waiting_second = NOW + INBOUND_WAIT_SECS;
    node.tick(last_waiting_second);
    assert_eq!(node.drain_actions(), vec![]);

    node.tick(last_waiting_second + 1);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    node.delayed_tx_requests_due(0, last_waiting_second + 1);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(vec![tx_hash])
        }]
    );
}

#[test]
fn a_new_peer_s_announcement_does_not_put_off_another_announcer() {
    let mut node = node_with_inbound_wait();
    let new = inbound_pool_peer(&mut node, 1);
    let established = pool_peer(&mut node, 2);
    let tx_hash = synthetic_tx_hash(0);
    node.handle_message(new, Message::TxAnnounce(vec![tx_hash]), NOW);
    node.handle_message(established, Message::TxAnnounce(vec![tx_hash]), NOW);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: established,
            message: Message::GetTxs(vec![tx_hash])
        }]
    );
}

#[test]
fn a_transaction_a_new_peer_announced_is_not_announced_back_to_it() {
    let mut node = node_with_inbound_wait();
    let new = inbound_pool_peer(&mut node, 1);
    let established = pool_peer(&mut node, 2);
    let other = pool_peer(&mut node, 3);
    let tx = transaction(1, 0, 2, 2, 100);
    let announcement = Message::TxAnnounce(vec![tx.tx_hash(TEST_NETWORK)]);
    node.handle_message(new, announcement.clone(), NOW);
    let actions = deliver(&mut node, established, &tx);
    assert_eq!(messages_to(&actions, other), vec![announcement]);
    assert_eq!(messages_to(&actions, new), vec![]);
}

#[test]
fn a_new_inbound_peer_is_asked_at_once_for_the_transactions_of_a_block_it_announced() {
    let mut node = node_with_inbound_wait();
    pool_peer(&mut node, 1);
    let inbound = inbound_pool_peer(&mut node, 2);
    let tx = transaction(1, 0, 2, 2, 100);
    let block = block_on(node.head().hash, &[&tx], 1);
    let actions = announce(&mut node, inbound, &block);
    assert_eq!(messages_to(&actions, inbound), vec![listed_request(&[&tx])]);
}

#[test]
fn a_new_inbound_peer_that_claims_more_work_is_synced_from_at_once() {
    let mut node = node_with_inbound_wait();
    let inbound = PeerId(1);
    node.peer_connected(
        inbound,
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.drain_actions();
    let more_work = Work::from(1_000);
    assert!(more_work > node.head().total_work);
    node.handle_message(inbound, handshake(&node, true, more_work), NOW);
    let locator = node.chain.locator();
    assert_eq!(
        messages_to(&node.drain_actions(), inbound),
        vec![Message::GetHeaders(GetHeaders {
            locator,
            stop_hash: None,
        })]
    );
}

#[test]
fn a_new_peer_s_announcements_past_the_tracked_limit_are_dropped() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.inbound_tx_wait_secs = INBOUND_WAIT_SECS;
    config.max_tx_announces_tracked_per_peer = 3;
    let mut node = node_with(config);
    let inbound = inbound_pool_peer(&mut node, 1);
    let tx_hashes: Vec<TxHash> = (0..4).map(synthetic_tx_hash).collect();
    // The limit is on what is held, not on one message.
    for announced in tx_hashes.chunks(2) {
        node.handle_message(inbound, Message::TxAnnounce(announced.to_vec()), NOW);
    }
    assert_eq!(node.peers[&inbound].held_announces, tx_hashes[..3]);
    let wait_ended = NOW + INBOUND_WAIT_SECS + 1;
    node.tick(wait_ended);
    assert_eq!(node.drain_actions(), vec![delay_of(0)]);
    node.delayed_tx_requests_due(0, wait_ended);
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: inbound,
            message: Message::GetTxs(tx_hashes[..3].to_vec())
        }]
    );
}

#[test]
fn what_a_peer_announced_while_new_is_dropped_when_it_disconnects() {
    let mut node = node_with_inbound_wait();
    let inbound = inbound_pool_peer(&mut node, 1);
    node.handle_message(
        inbound,
        Message::TxAnnounce(vec![synthetic_tx_hash(0)]),
        NOW,
    );
    node.peer_disconnected(inbound, NOW);
    // The same address again, under the new ID its new connection gets.
    let reconnected = PeerId(2);
    node.peer_connected(
        reconnected,
        peer_socket_addr(1),
        Direction::Inbound,
        OUR_NONCE,
        NOW,
    );
    node.handle_message(reconnected, handshake(&node, true, Work::from(2)), NOW);
    node.drain_actions();
    node.tick(NOW + INBOUND_WAIT_SECS + 1);
    assert_eq!(node.drain_actions(), vec![]);
}

fn tx_announcements(actions: &[Action], peer: PeerId) -> Vec<Message> {
    messages_to(actions, peer)
        .into_iter()
        .filter(|message| matches!(message, Message::TxAnnounce(_)))
        .collect()
}

#[test]
fn a_submitted_payment_is_announced_once_more_at_the_next_head() {
    let mut node = new_node();
    let source = plain_peer(&mut node, 1);
    let peer = pool_peer(&mut node, 2);
    let payment = transaction(1, 0, 2, 2, 100);
    let announcement = Message::TxAnnounce(vec![payment.tx_hash(TEST_NETWORK)]);
    node.submit_transaction(payment.clone(), NOW);
    assert_eq!(
        messages_to(&node.drain_actions(), peer),
        vec![announcement.clone()]
    );
    // One sent to a single peer, twice here, is not announced to the others at the next head.
    let chosen_peer = pool_peer(&mut node, 3);
    let one_peer_payment = transaction(2, 0, 2, 1, 100);
    for _ in 0..2 {
        assert_eq!(
            node.submit_transaction_to(one_peer_payment.clone(), chosen_peer, NOW),
            SubmitOutcome::Pool
        );
    }
    let announcements_at_block = |node: &mut TestNode, salt| {
        let block = block_on(node.head().hash, &[], salt);
        let actions = announce(node, source, &block);
        assert_eq!(node.head().hash, block.hash());
        assert!(node.is_synced());
        tx_announcements(&actions, peer)
    };
    assert_eq!(
        announcements_at_block(&mut node, 1),
        vec![announcement.clone()]
    );
    assert_eq!(announcements_at_block(&mut node, 2), vec![]);
    // The same bytes handed in twice more are announced once, and not before the next head.
    for _ in 0..2 {
        assert_eq!(
            node.submit_transaction(payment.clone(), NOW),
            SubmitOutcome::Pool
        );
    }
    assert_eq!(messages_to(&node.drain_actions(), peer), vec![]);
    assert_eq!(announcements_at_block(&mut node, 3), vec![announcement]);
    assert_eq!(announcements_at_block(&mut node, 4), vec![]);
}

#[test]
fn a_submitted_payment_is_announced_once_more_at_a_head_that_a_sync_connects() {
    let mut node = new_node();
    let peer = pool_peer(&mut node, 1);
    let payment = transaction(1, 0, 2, 2, 100);
    node.submit_transaction(payment.clone(), NOW);

    let next = block_on(node.head().hash, &[], 1);
    let source = PeerId(2);
    connect_with_work(&mut node, source.0, true, Work::from(4));
    let headers = vec![with_aux_pow(next.header)];
    node.handle_message(source, Message::Headers(headers), NOW);
    node.handle_message(source, Message::Headers(vec![]), NOW);
    assert!(!node.is_synced());
    node.drain_actions();
    node.handle_message(source, tx_hashes_reply(std::slice::from_ref(&next)), NOW);
    assert_eq!(node.head().hash, next.hash());
    assert_eq!(
        tx_announcements(&node.drain_actions(), peer),
        vec![Message::TxAnnounce(vec![payment.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn a_submitted_payment_a_reorg_returns_to_the_pool_is_not_announced_again() {
    let mut node = new_node();
    let source = plain_peer(&mut node, 1);
    let peer = pool_peer(&mut node, 2);
    let genesis = node.head().hash;
    let payment = transaction(1, 0, 2, 2, 100);
    node.submit_transaction(payment.clone(), NOW);
    announce(&mut node, source, &block_on(genesis, &[&payment], 1));
    assert!(node.pool().is_empty());

    let side_a = block_on(genesis, &[], 11);
    let side_b = block_on(side_a.hash(), &[], 12);
    announce(&mut node, source, &side_a);
    let actions = announce(&mut node, source, &side_b);
    assert_eq!(node.head().hash, side_b.hash());
    assert!(node.pool().contains(payment.tx_hash(TEST_NETWORK)));
    assert_eq!(tx_announcements(&actions, peer), vec![]);
}

#[test]
fn a_payment_a_peer_sent_is_not_announced_again_at_the_next_head() {
    let mut node = new_node();
    let (sender, other) = (pool_peer(&mut node, 1), pool_peer(&mut node, 2));
    let payment = transaction(1, 0, 2, 2, 100);
    let announcement = vec![Message::TxAnnounce(vec![payment.tx_hash(TEST_NETWORK)])];
    let actions = deliver(&mut node, sender, &payment);
    assert_eq!(tx_announcements(&actions, other), announcement);

    let next = block_on(node.head().hash, &[], 1);
    let actions = announce(&mut node, sender, &next);
    assert_eq!(node.head().hash, next.hash());
    assert!(node.is_synced());
    assert!(node.pool().contains(payment.tx_hash(TEST_NETWORK)));
    assert_eq!(tx_announcements(&actions, sender), vec![]);
    assert_eq!(tx_announcements(&actions, other), vec![]);
}

#[test]
fn a_submitted_payment_keeps_its_second_announcement_when_a_failed_switch_included_it() {
    let mut node = new_node();
    let source = plain_peer(&mut node, 1);
    let peer = pool_peer(&mut node, 2);
    let genesis = node.head().hash;
    let head = block_on(genesis, &[], 1);
    announce(&mut node, source, &head);
    let payment = transaction(1, 0, 2, 2, 100);
    node.submit_transaction(payment.clone(), NOW);
    node.drain_actions();

    // A branch with more work: its first block includes the payment, its second is invalid.
    let bad = transaction(3, 7, 2, 2, 100);
    let side_a = block_on(genesis, &[&payment], 11);
    let side_b = block_on(side_a.hash(), &[&bad], 12);
    announce(&mut node, source, &side_a);
    announce(&mut node, source, &side_b);
    node.handle_message(source, txs_reply(&[&bad]), NOW);
    assert!(node.chain().is_invalid(side_b.hash()));
    assert_eq!(node.head().hash, head.hash());
    assert!(node.pool().contains(payment.tx_hash(TEST_NETWORK)));
    assert_eq!(tx_announcements(&node.drain_actions(), peer), vec![]);

    let next = block_on(head.hash(), &[], 2);
    assert_eq!(
        tx_announcements(&announce(&mut node, source, &next), peer),
        vec![Message::TxAnnounce(vec![payment.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn a_submitted_payment_that_a_failed_switch_returns_to_the_pool_is_announced_at_the_next_head() {
    let mut node = new_node();
    let source = plain_peer(&mut node, 1);
    let peer = pool_peer(&mut node, 2);
    let genesis = node.head().hash;
    let head = block_on(genesis, &[], 1);
    announce(&mut node, source, &head);

    // A branch with more work waits for the payment, and its second block is invalid.
    let payment = transaction(1, 0, 2, 2, 100);
    let bad = transaction(3, 7, 2, 2, 100);
    let side_a = block_on(genesis, &[&payment], 11);
    let side_b = block_on(side_a.hash(), &[&bad], 12);
    announce(&mut node, source, &side_a);
    announce(&mut node, source, &side_b);
    node.handle_message(source, txs_reply(&[&bad]), NOW);
    assert!(!node.chain().is_invalid(side_b.hash()));
    assert_eq!(
        node.submit_transaction(payment.clone(), NOW),
        SubmitOutcome::Pool
    );
    assert!(node.chain().is_invalid(side_b.hash()));
    assert_eq!(node.head().hash, head.hash());
    assert_eq!(tx_announcements(&node.drain_actions(), peer), vec![]);

    let next = block_on(head.hash(), &[], 2);
    assert_eq!(
        tx_announcements(&announce(&mut node, source, &next), peer),
        vec![Message::TxAnnounce(vec![payment.tx_hash(TEST_NETWORK)])]
    );
}

#[test]
fn a_submitted_payment_that_leaves_the_pool_no_longer_waits_for_the_next_head() {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    // Room for one.
    config.max_pool_bytes = size_bytes(&transaction(1, 0, 2, 2, 100));
    let mut node = node_with(config);
    // The second replaces the first, and the third evicts the second.
    for payment in [
        transaction(1, 0, 2, 2, 100),
        transaction(1, 0, 5, 2, 100),
        transaction(2, 0, 9, 1, 100),
    ] {
        let tx_hash = payment.tx_hash(TEST_NETWORK);
        assert_eq!(node.submit_transaction(payment, NOW), SubmitOutcome::Pool);
        assert_eq!(node.submitted_since_head_change, BTreeSet::from([tx_hash]));
    }
    node.tick(NOW + node.config().pool_tx_ttl_secs + 1);
    assert!(node.pool().is_empty());
    assert_eq!(node.submitted_since_head_change, BTreeSet::new());
}

#[test]
fn a_submitted_payment_the_new_template_drops_is_not_announced_at_the_next_head() {
    let (mut node, peer, first, due_time) = node_with_a_waiting_transfer();
    let next_block = requested_block(&mut node, due_time - 1);
    let second = next_transfer(&first, WAITING_TRANSFER_PRICE);
    assert_eq!(
        node.submit_transaction(second.clone(), due_time),
        SubmitOutcome::Pool
    );
    node.drain_actions();

    // The payment is valid on the new head. The template on it releases the first transfer,
    // which leaves the payment's fee uncovered.
    node.handle_message(peer, Message::BlockAnnounce(next_block.clone()), due_time);
    let actions = node.drain_actions();
    assert_eq!(node.head().hash, next_block.hash());
    assert!(node.is_synced());
    assert!(!node.pool().contains(second.tx_hash(TEST_NETWORK)));
    assert_eq!(node.metrics().txs_dropped_in_template, 1);
    assert_eq!(tx_announcements(&actions, peer), vec![]);
}

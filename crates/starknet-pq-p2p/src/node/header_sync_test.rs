//! Header sync from peers that pruned the blocks the node lacks.

use tracing::Level;
use tracing::subscriber::with_default;

use crate::block::RelayedBlock;
use crate::block::test_support::with_aux_pow;
use crate::finality::FinalityParams;
use crate::hash::{BlockHash, Digest};
use crate::message::{BlockTxHashesReply, GetHeaders, Message};
use crate::node::Action;
use crate::node::depth_pruning::depth_pruning_test::tick_proven;
use crate::node::fast_sync::fast_sync_test::HashingVerifier;
use crate::node::header_sync::TX_LIST_RETRY_WAIT_SECS;
use crate::node::node_test::{
    FUNDS, LogCounter, NOW, TestNode, announce, block_on, connect_with_work, disconnects, funded,
    header_announce, messages_to, node_with, pool_peer, tx_hashes_reply, txs_reply,
};
use crate::proven_ranges_reply::ProvenRangesReply;
use crate::retention::Retention;
use crate::storage::{Storage, StoredHeader};
use crate::transaction::test_support::transaction;
use crate::units::PeerId;
use starknet_pq_pow::work::Work;

/// The windows of [`syncing_node`], and the time finality takes with them: `D + 2L`.
const FINALITY_DELAY_SECS: u64 = 100;
const FINALITY_HALF_WINDOW_SECS: u64 = 10;
const SECS_TO_FINAL: u64 = 120;
/// A clock by which every block of the tests is old enough to be pruned.
const LONG_AFTER: u64 = NOW + 10 * SECS_TO_FINAL;

fn syncing_node() -> TestNode {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.finality =
        Some(FinalityParams::new(FINALITY_DELAY_SECS, FINALITY_HALF_WINDOW_SECS).unwrap());
    node_with(config)
}

/// Empty blocks at heights 1 to `num_blocks`, stamped a second apart from `NOW + 1`.
fn chain_of(node: &TestNode, num_blocks: u64) -> Vec<RelayedBlock> {
    let mut parent = node.head().hash;
    (1..=num_blocks)
        .map(|salt| {
            let block = block_on(parent, &[], salt);
            parent = block.hash();
            block
        })
        .collect()
}

fn hashes_of(blocks: &[RelayedBlock]) -> Vec<BlockHash> {
    blocks.iter().map(RelayedBlock::hash).collect()
}

fn headers_of(blocks: &[RelayedBlock]) -> Message {
    let headers = blocks.iter().map(|block| with_aux_pow(block.header));
    Message::Headers(headers.collect())
}

fn lists_not_found(blocks: &[RelayedBlock]) -> Message {
    Message::BlockTxHashes(BlockTxHashesReply {
        blocks: vec![],
        not_found: hashes_of(blocks),
    })
}

/// What `node` sent `peer` since its actions were last taken; no peer was disconnected.
fn sent_to(node: &mut TestNode, peer: PeerId) -> Vec<Message> {
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    messages_to(&actions, peer)
}

/// A node that syncs from whole nodes in memory, which number it [`Self::SYNCER`].
struct Network {
    syncer: TestNode,
    /// The peers, the one at index `i` being the syncing node's peer `i + 1`, each with the
    /// number of times it was asked for lists.
    peers: Vec<(TestNode, usize)>,
}

impl Network {
    const SYNCER: PeerId = PeerId(100);

    /// Connects a node of `retention` that holds `blocks`, all of them proven, and pruned
    /// what it does not keep, and hands on messages until none is left.
    fn join(&mut self, retention: Retention, blocks: &[RelayedBlock], now: u64) {
        let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
        config.retention = retention;
        let mut peer = node_with(config);
        let source = pool_peer(&mut peer, 1);
        for block in blocks {
            announce(&mut peer, source, block);
        }
        tick_proven(&mut peer, NOW);
        pool_peer(&mut peer, Self::SYNCER.0);
        let work = peer.head().total_work;
        self.peers.push((peer, 0));
        let id = u64::try_from(self.peers.len()).unwrap();
        let first = connect_with_work(&mut self.syncer, id, true, work);
        self.hand_on(first, now);
    }

    fn tick(&mut self, now: u64) {
        self.syncer.tick(now);
        let actions = self.syncer.drain_actions();
        self.hand_on(actions, now);
    }

    /// Hands the messages of the syncing node's `actions` to its peers, and their replies back,
    /// until it sends none.
    fn hand_on(&mut self, mut actions: Vec<Action>, now: u64) {
        while !actions.is_empty() {
            assert_eq!(disconnects(&actions), vec![]);
            for (id, (peer, num_list_requests)) in (1..).zip(&mut self.peers) {
                for message in messages_to(&actions, PeerId(id)) {
                    if matches!(message, Message::Handshake(_)) {
                        continue;
                    }
                    if matches!(message, Message::GetBlockTxHashes(_)) {
                        *num_list_requests += 1;
                    }
                    peer.handle_message(Self::SYNCER, message, now);
                    for reply in messages_to(&peer.drain_actions(), Self::SYNCER) {
                        self.syncer.handle_message(PeerId(id), reply, now);
                    }
                }
            }
            actions = self.syncer.drain_actions();
        }
    }

    fn num_list_requests(&self) -> Vec<usize> {
        self.peers.iter().map(|(_, requests)| *requests).collect()
    }

    /// Asserts that every peer is connected with no bad point, on it or on its address.
    fn assert_no_bad_points(&self, now: u64) {
        for id in (1..).take(self.peers.len()) {
            let state = self.syncer.peer(PeerId(id)).expect("still connected");
            assert_eq!(state.bad_points, 0);
            assert_eq!(self.syncer.score(state.ip, now), 0);
        }
    }
}

#[test]
fn a_node_waits_for_a_block_all_its_peers_pruned_and_syncs_once_an_archive_connects() {
    let mut network = Network {
        syncer: syncing_node(),
        peers: Vec::new(),
    };
    let genesis = network.syncer.head();
    // More than two pages of headers, and more than a peer's queue holds.
    let blocks = chain_of(&network.syncer, 12);
    let mut now = LONG_AFTER;
    let warnings = LogCounter::new(Level::WARN, "producer::peers");
    with_default(warnings.clone(), || {
        for _ in 0..3 {
            network.join(Retention::pruned(2), &blocks, now);
        }
        assert_eq!(
            network.peers[0].0.storage().block_txs(blocks[9].hash()),
            None
        );
        assert_eq!(warnings.num_lines(), 0);
        // Longer than it took to disconnect a peer for lists it lacks.
        for _ in 0..10 * TX_LIST_RETRY_WAIT_SECS {
            now += 1;
            network.tick(now);
        }
        assert_eq!(warnings.num_lines(), 1);
    });
    assert_eq!(network.syncer.head(), genesis);
    assert_eq!(network.num_list_requests(), [1, 1, 1]);
    network.assert_no_bad_points(now);
    // The node is behind, and no peer it has moves it: it neither takes itself for synced,
    // nor keeps the check for a stale tip or the closing of a peer waiting.
    assert!(!network.syncer.is_synced());
    assert!(!network.syncer.has_header_backed_sync());
    assert!(!network.syncer.is_syncing_with(PeerId(1)));

    network.join(Retention::full_archive(), &blocks, now);
    for _ in 0..5 {
        now += 1;
        network.tick(now);
    }
    assert_eq!(network.syncer.head().hash, blocks[11].hash());
    assert!(network.syncer.is_synced());
    network.assert_no_bad_points(now);
}

#[test]
fn a_block_a_pruned_node_still_keeps_costs_a_bad_point_and_an_older_one_none() {
    for (age, points) in [(SECS_TO_FINAL - 1, 1), (SECS_TO_FINAL, 0)] {
        let mut node = syncing_node();
        let blocks = chain_of(&node, 1);
        let peer = PeerId(1);
        connect_with_work(&mut node, peer.0, true, Work::from(4));
        let now = blocks[0].header.timestamp + age;
        node.handle_message(peer, headers_of(&blocks), now);
        node.handle_message(peer, lists_not_found(&blocks), now);
        assert_eq!(node.peer(peer).unwrap().bad_points, points, "age {age}");
        let asks_again = points == 1;
        node.drain_actions();
        node.tick(now + TX_LIST_RETRY_WAIT_SECS);
        assert_eq!(
            sent_to(&mut node, peer),
            if asks_again {
                vec![Message::GetBlockTxHashes(hashes_of(&blocks))]
            } else {
                vec![]
            }
        );
    }
}

#[test]
fn a_peer_is_asked_for_the_blocks_above_those_it_pruned_once_another_gave_them() {
    let mut node = syncing_node();
    let blocks = chain_of(&node, 3);
    let pruned = PeerId(1);
    connect_with_work(&mut node, pruned.0, true, Work::from(8));
    node.handle_message(pruned, headers_of(&blocks), LONG_AFTER);
    // It lacks two of the three: the list it gave with them is of no use without them.
    let Message::BlockTxHashes(mut reply) = tx_hashes_reply(&blocks[2..]) else {
        unreachable!("the reply with the lists");
    };
    reply.not_found = hashes_of(&blocks[..2]);
    node.handle_message(pruned, Message::BlockTxHashes(reply), LONG_AFTER);
    assert_eq!(
        node.peer(pruned).unwrap().pruned_through_timestamp,
        Some(blocks[1].header.timestamp)
    );

    let other = pool_peer(&mut node, 2);
    node.handle_message(other, Message::BlockAnnounce(blocks[0].clone()), LONG_AFTER);
    node.tick(LONG_AFTER);
    assert_eq!(sent_to(&mut node, pruned), vec![]);
    node.handle_message(other, Message::BlockAnnounce(blocks[1].clone()), LONG_AFTER);
    node.tick(LONG_AFTER);
    assert_eq!(
        sent_to(&mut node, pruned),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks[2..]))]
    );
    node.handle_message(pruned, tx_hashes_reply(&blocks[2..]), LONG_AFTER);
    assert_eq!(node.head().hash, blocks[2].hash());
}

#[test]
fn an_old_block_a_peer_did_not_list_as_its_own_has_its_chain_asked_for_to_tell() {
    let mut node = syncing_node();
    let blocks = chain_of(&node, 2);
    let peer = pool_peer(&mut node, 1);
    let asks_for_its_chain = |node: &TestNode| {
        Message::GetHeaders(GetHeaders {
            locator: node.chain().locator(),
            stop_hash: None,
        })
    };
    // It relayed the header and may be fetching the block: nothing says it ever held it.
    node.handle_message(peer, header_announce(&blocks[0]), LONG_AFTER);
    node.drain_actions();
    node.handle_message(peer, lists_not_found(&blocks[..1]), LONG_AFTER);
    let asked = asks_for_its_chain(&node);
    assert_eq!(sent_to(&mut node, peer), vec![asked]);

    // Its chain does not hold the block: it is not asked for it until it announces more.
    node.handle_message(peer, Message::Headers(vec![]), LONG_AFTER);
    node.tick(LONG_AFTER + TX_LIST_RETRY_WAIT_SECS);
    assert_eq!(sent_to(&mut node, peer), vec![]);
    assert_eq!(node.peer(peer).unwrap().pruned_through_timestamp, None);
    node.handle_message(peer, header_announce(&blocks[1]), LONG_AFTER);
    assert_eq!(
        sent_to(&mut node, peer),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks))]
    );

    // Its chain now holds both, so what it lacks it pruned.
    node.handle_message(peer, lists_not_found(&blocks), LONG_AFTER);
    let asked = asks_for_its_chain(&node);
    assert_eq!(sent_to(&mut node, peer), vec![asked]);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    assert_eq!(
        sent_to(&mut node, peer),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks))]
    );
    node.handle_message(peer, lists_not_found(&blocks), LONG_AFTER);
    node.tick(LONG_AFTER + TX_LIST_RETRY_WAIT_SECS);
    assert_eq!(sent_to(&mut node, peer), vec![]);
    assert_eq!(
        node.peer(peer).unwrap().pruned_through_timestamp,
        Some(blocks[1].header.timestamp)
    );
    assert_eq!(node.peer(peer).unwrap().bad_points, 0);
}

#[test]
fn an_interval_is_asked_for_while_a_sync_waits_for_a_pruned_block() {
    let mut node = syncing_node();
    node.set_proof_verifier(Box::new(HashingVerifier));
    let blocks = chain_of(&node, 2);
    let genesis = node.head().hash;
    let (pruned, lister) = (PeerId(1), PeerId(2));
    let lists_nothing = Message::ProvenRanges(ProvenRangesReply::Nothing);
    connect_with_work(&mut node, pruned.0, true, Work::from(6));
    node.handle_message(pruned, lists_nothing.clone(), LONG_AFTER);
    node.handle_message(pruned, headers_of(&blocks), LONG_AFTER);
    let Message::BlockTxHashes(mut reply) = tx_hashes_reply(&blocks[1..]) else {
        unreachable!("the reply with the lists");
    };
    reply.not_found = hashes_of(&blocks[..1]);
    node.handle_message(pruned, Message::BlockTxHashes(reply), LONG_AFTER);

    let actions = connect_with_work(&mut node, lister.0, true, Work::from(6));
    assert!(messages_to(&actions, lister).contains(&Message::GetProvenRanges(genesis)));
    // While the interval is asked for the pruned peer stays unasked, though its next block is
    // the one the node needs.
    node.handle_message(
        lister,
        Message::BlockAnnounce(blocks[0].clone()),
        LONG_AFTER,
    );
    node.tick(NOW);
    assert_eq!(sent_to(&mut node, pruned), vec![]);
    node.handle_message(lister, lists_nothing, LONG_AFTER);
    node.tick(NOW);
    assert_eq!(
        sent_to(&mut node, pruned),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks[1..]))]
    );
}

#[test]
fn an_archive_with_no_proven_range_is_synced_from_while_pruned_peers_wait() {
    let mut node = syncing_node();
    node.set_proof_verifier(Box::new(HashingVerifier));
    let blocks = chain_of(&node, 2);
    let (first, second, archive) = (PeerId(1), PeerId(2), PeerId(3));
    let lists_nothing = Message::ProvenRanges(ProvenRangesReply::Nothing);
    connect_with_work(&mut node, first.0, true, Work::from(6));
    node.handle_message(first, lists_nothing.clone(), LONG_AFTER);
    // The second connects while the first is synced from, so it is asked for no interval.
    connect_with_work(&mut node, second.0, true, Work::from(6));
    for pruned in [first, second] {
        node.handle_message(pruned, headers_of(&blocks), LONG_AFTER);
        node.handle_message(pruned, lists_not_found(&blocks), LONG_AFTER);
        assert!(node.peer(pruned).unwrap().waits_for_a_pruned_block());
    }

    connect_with_work(&mut node, archive.0, true, Work::from(6));
    node.handle_message(archive, lists_nothing, LONG_AFTER);
    let locator = node.chain().locator();
    assert_eq!(
        sent_to(&mut node, archive),
        vec![Message::GetHeaders(GetHeaders {
            locator,
            stop_hash: None,
        })]
    );
}

#[test]
fn a_peer_that_pruned_a_block_waits_until_the_node_holds_it_and_not_only_fetches_it() {
    let mut node = syncing_node();
    let payment = transaction(1, 0, 1, 2, 10);
    let first = block_on(node.head().hash, &[&payment], 1);
    let blocks = [first.clone(), block_on(first.hash(), &[], 2)];
    let pruned = PeerId(1);
    connect_with_work(&mut node, pruned.0, true, Work::from(6));
    node.handle_message(pruned, headers_of(&blocks), LONG_AFTER);
    let Message::BlockTxHashes(mut reply) = tx_hashes_reply(&blocks[1..]) else {
        unreachable!("the reply with the lists");
    };
    reply.not_found = hashes_of(&blocks[..1]);
    node.handle_message(pruned, Message::BlockTxHashes(reply), LONG_AFTER);

    // Another peer gives the list of the block, whose transaction is still to come.
    let other = pool_peer(&mut node, 2);
    node.handle_message(other, Message::BlockAnnounce(first.clone()), LONG_AFTER);
    assert!(node.pending().contains(first.hash()));
    node.tick(LONG_AFTER);
    assert_eq!(sent_to(&mut node, pruned), vec![]);

    node.handle_message(other, txs_reply(&[&payment]), LONG_AFTER);
    assert_eq!(node.head().hash, first.hash());
    node.tick(LONG_AFTER);
    assert_eq!(
        sent_to(&mut node, pruned),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks[1..]))]
    );
}

#[test]
fn a_fork_the_peer_did_not_list_does_not_hold_back_the_blocks_it_kept() {
    let mut node = syncing_node();
    let genesis = node.head().hash;
    let blocks = chain_of(&node, 3);
    let fork = [block_on(genesis, &[], 2)];
    let peer = pool_peer(&mut node, 1);
    // The fork's list is asked for, and the peer's chain is listed meanwhile.
    node.handle_message(peer, header_announce(&fork[0]), LONG_AFTER);
    node.request_headers(peer, None, LONG_AFTER);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    node.drain_actions();
    // It is asked for the chain and the fork together, and lacks the first block of each.
    let state = node.peers.get_mut(&peer).unwrap();
    let chain_headers: Vec<StoredHeader> = state.header_queue.drain(..).collect();
    state.tx_hashes_in_flight.extend(chain_headers);
    node.handle_message(peer, lists_not_found(&fork), LONG_AFTER);

    // The fork is dropped, and the peer's own chain waits, though its next page of headers is
    // still to come.
    assert!(node.peer(peer).unwrap().headers_in_flight);
    assert_eq!(sent_to(&mut node, peer), vec![]);
    assert_eq!(
        node.peer(peer).unwrap().pruned_through_timestamp,
        Some(blocks[2].header.timestamp)
    );
    assert_eq!(
        node.peer(peer).unwrap().first_queued(),
        Some(blocks[0].hash())
    );
    // The fork announced again is not queued with a peer that pruned blocks as old.
    let num_queued = node.peer(peer).unwrap().header_queue.len();
    let fork_second = block_on(fork[0].hash(), &[], 3);
    node.handle_message(peer, header_announce(&fork_second), LONG_AFTER);
    assert_eq!(node.peer(peer).unwrap().header_queue.len(), num_queued);
}

#[test]
fn a_new_fork_from_below_the_blocks_a_peer_pruned_is_asked_for() {
    let mut node = syncing_node();
    let genesis = node.head().hash;
    let blocks = chain_of(&node, 2);
    let peer = pool_peer(&mut node, 1);
    node.request_headers(peer, None, LONG_AFTER);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    node.handle_message(peer, lists_not_found(&blocks), LONG_AFTER);
    assert!(node.peer(peer).unwrap().waits_for_a_pruned_block());
    node.drain_actions();

    // It has the heights of the pruned blocks, and is stamped after them. The queue goes on
    // waiting for those; another peer gives the first two.
    let fork_first = block_on(genesis, &[], 10);
    let fork = [fork_first.clone(), block_on(fork_first.hash(), &[], 11)];
    for block in &fork {
        node.handle_message(peer, header_announce(block), LONG_AFTER);
    }
    let other = pool_peer(&mut node, 2);
    for block in &blocks {
        announce(&mut node, other, block);
    }
    node.tick(LONG_AFTER);
    // The fork has the work of the chain the node is on.
    assert_eq!(
        sent_to(&mut node, peer)
            .into_iter()
            .filter(|message| matches!(message, Message::GetBlockTxHashes(_)))
            .collect::<Vec<_>>(),
        vec![Message::GetBlockTxHashes(hashes_of(&fork))]
    );
}

#[test]
fn a_request_for_lists_stops_before_a_block_the_peer_pruned() {
    let mut node = syncing_node();
    let blocks = chain_of(&node, 3);
    let peer = pool_peer(&mut node, 1);
    node.request_headers(peer, None, LONG_AFTER);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    node.drain_actions();
    // Two chains in one queue: a newer block, and behind it one the peer pruned.
    let state = node.peers.get_mut(&peer).unwrap();
    let mut headers = std::mem::take(&mut state.tx_hashes_in_flight);
    state.header_queue.clear();
    headers.rotate_right(1);
    state.header_queue = headers;
    state.pruned_through_timestamp = Some(blocks[1].header.timestamp);
    node.advance_sync(peer, LONG_AFTER);
    let requests: Vec<Message> = sent_to(&mut node, peer)
        .into_iter()
        .filter(|message| matches!(message, Message::GetBlockTxHashes(_)))
        .collect();
    assert_eq!(
        requests,
        vec![Message::GetBlockTxHashes(hashes_of(&blocks[2..]))]
    );
}

#[test]
fn a_sync_that_waits_for_a_pruned_block_is_backed_by_no_header_while_headers_are_in_flight() {
    let mut node = syncing_node();
    let blocks = chain_of(&node, 2);
    let peer = pool_peer(&mut node, 1);
    node.request_headers(peer, None, LONG_AFTER);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    assert!(node.has_header_backed_sync());
    node.handle_message(peer, lists_not_found(&blocks), LONG_AFTER);
    node.request_headers(peer, None, LONG_AFTER);
    assert!(node.peer(peer).unwrap().headers_in_flight);
    assert!(!node.has_header_backed_sync());
    // The peer still owes a reply, so a sync with it is under way.
    assert!(node.is_syncing_with(peer));
}

#[test]
fn an_unlisted_old_block_is_asked_for_again_when_a_listing_under_way_ends_without_it() {
    let mut node = syncing_node();
    let blocks = chain_of(&node, 1);
    let peer = pool_peer(&mut node, 1);
    node.handle_message(peer, header_announce(&blocks[0]), LONG_AFTER);
    // A listing up to an announced block: it says nothing of the peer's own chain.
    node.request_headers(peer, Some(BlockHash(Digest([7; 32]))), LONG_AFTER);
    node.drain_actions();
    node.handle_message(peer, lists_not_found(&blocks), LONG_AFTER);
    node.handle_message(peer, headers_of(&blocks), LONG_AFTER);
    assert_eq!(sent_to(&mut node, peer), vec![]);

    let retry_at = LONG_AFTER + TX_LIST_RETRY_WAIT_SECS;
    node.tick(retry_at);
    assert_eq!(
        sent_to(&mut node, peer),
        vec![Message::GetBlockTxHashes(hashes_of(&blocks))]
    );
    node.handle_message(peer, lists_not_found(&blocks), retry_at);
    let locator = node.chain().locator();
    assert_eq!(
        sent_to(&mut node, peer),
        vec![Message::GetHeaders(GetHeaders {
            locator,
            stop_hash: None,
        })]
    );
}

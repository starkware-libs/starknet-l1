//! A node that prunes: what it deletes and keeps, and that it goes on working on a pruned
//! storage (a restart, a reorg above the cut-off, a peer that asks for what is gone).

use crate::block::{HeaderWithAuxPow, RelayedBlock};
use crate::config::NodeConfig;
use crate::hash::{BlockHash, TxHash};
use crate::message::{
    BlockTxHashes, BlockTxHashesReply, BodiesReply, GetHeaders, Message, TxsReply,
};
use crate::node::node_test::{
    FUNDS, NOW, TestNode, announce, announce_fork, balance, block_on, disconnects, funded,
    messages_to, node_with, pool_peer, txs_reply,
};
use crate::node::{Node, Refusal, SubmitOutcome};
use crate::pruning::test_support::keeping_every_body;
use crate::pruning::{PruneBatchTxs, PruneMetrics};
use crate::retention::Retention;
use crate::rules::test_support::rules;
use crate::storage::{PruneFloors, PruneLeftover, Storage};
use crate::transaction::test_support::{TEST_NETWORK, transaction};
use crate::transaction::{Nonce, Transaction};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};

fn floors(undo: u64, bodies: u64) -> PruneFloors {
    PruneFloors {
        undo: Height(undo),
        bodies: Height(bodies),
    }
}

/// The counts of `metrics`, and how many durations it counted: batches, blocks, transactions,
/// lag, durations. The durations themselves are the clock's.
fn counts(metrics: &PruneMetrics) -> (u64, u64, u64, u64, u64) {
    (
        metrics.num_batches,
        metrics.num_blocks,
        metrics.num_txs,
        metrics.lag_blocks,
        metrics.batch_durations.count(),
    )
}

/// A config that funds accounts 1 and 2, of a node that keeps `retention`.
fn pruning_config(retention: Retention) -> NodeConfig {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS)]);
    config.retention = retention;
    config
}

/// A block fed to a node, with the payment it holds, if it holds one.
struct FedBlock {
    block: RelayedBlock,
    payment: Option<Transaction>,
}

impl FedBlock {
    fn height(&self) -> u64 {
        self.block.header.height.0
    }

    fn payment_hash(&self) -> Option<TxHash> {
        self.payment
            .as_ref()
            .map(|payment| payment.tx_hash(TEST_NETWORK))
    }
}

/// A chain of blocks on `parent`, one for each entry of `pays`, that holds a payment of
/// account 1 to account 2 where the entry is true; the payments take the nonces from
/// `first_nonce`, and the blocks the salts from `first_salt`.
fn blocks_on(parent: BlockHash, first_salt: u64, first_nonce: u64, pays: &[bool]) -> Vec<FedBlock> {
    let mut blocks = Vec::new();
    let mut parent = parent;
    let mut nonce = first_nonce;
    for (salt, holds_payment) in (first_salt..).zip(pays) {
        let payment = holds_payment.then(|| {
            nonce += 1;
            transaction(1, nonce - 1, 2, 2, 100)
        });
        let listed: Vec<&Transaction> = payment.iter().collect();
        let block = block_on(parent, &listed, salt);
        parent = block.hash();
        blocks.push(FedBlock { block, payment });
    }
    blocks
}

/// Gives `node` the payments of `blocks` and has `peer` announce the blocks, each of which
/// becomes the head.
fn feed(node: &mut TestNode, peer: PeerId, blocks: &[FedBlock]) {
    for fed in blocks {
        if let Some(payment) = &fed.payment {
            assert_eq!(
                node.submit_transaction(payment.clone(), NOW),
                SubmitOutcome::Pool
            );
        }
        announce(node, peer, &fed.block);
        assert_eq!(
            node.head().hash,
            fed.block.hash(),
            "height {}",
            fed.height()
        );
    }
}

/// The heights of the blocks of a chain of which a node's storage holds each kind of data.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    headers: Vec<u64>,
    aux_pows: Vec<u64>,
    undo: Vec<u64>,
    lists: Vec<u64>,
    /// The blocks whose payment has a row.
    payment_rows: Vec<u64>,
    /// The blocks whose payment the node finds on its chain, in that block.
    payments_included: Vec<u64>,
}

fn held(node: &TestNode, blocks: &[FedBlock]) -> Held {
    let storage = node.storage();
    let heights_where = |holds: &dyn Fn(&FedBlock) -> bool| -> Vec<u64> {
        blocks
            .iter()
            .filter(|fed| holds(fed))
            .map(FedBlock::height)
            .collect()
    };
    Held {
        headers: heights_where(&|fed| storage.header(fed.block.hash()).is_some()),
        aux_pows: heights_where(&|fed| storage.aux_pow(fed.block.hash()).is_some()),
        undo: heights_where(&|fed| storage.block_undo(fed.block.hash()).is_some()),
        lists: heights_where(&|fed| storage.block_txs(fed.block.hash()).is_some()),
        payment_rows: heights_where(&|fed| {
            fed.payment_hash()
                .is_some_and(|tx_hash| storage.has_tx(tx_hash))
        }),
        payments_included: heights_where(&|fed| {
            fed.payment_hash().is_some_and(|tx_hash| {
                node.tx_inclusion(tx_hash)
                    .is_some_and(|inclusion| inclusion.block_hash == fed.block.hash())
            })
        }),
    }
}

/// Which of six blocks hold a payment: two that a node keeping two blocks prunes, and one it
/// keeps.
const SIX_BLOCKS: [bool; 6] = [true, true, false, false, true, false];

/// What a node that keeps two blocks holds of [`SIX_BLOCKS`] once it pruned under the sixth.
fn held_of_six_blocks_pruned() -> Held {
    Held {
        headers: vec![1, 2, 3, 4, 5, 6],
        aux_pows: vec![1, 2, 3, 4, 5, 6],
        undo: vec![5, 6],
        lists: vec![5, 6],
        payment_rows: vec![5],
        payments_included: vec![5],
    }
}

/// A node that keeps two blocks, fed [`SIX_BLOCKS`] by peer 1.
fn node_with_six_blocks() -> (TestNode, PeerId, Vec<FedBlock>) {
    let mut node = node_with(pruning_config(Retention::pruned(2)));
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut node, peer, &blocks);
    (node, peer, blocks)
}

#[test]
fn a_node_deletes_on_a_tick_exactly_what_is_below_its_cut_off() {
    let (mut node, _, blocks) = node_with_six_blocks();
    // Nothing goes with the blocks.
    assert_eq!(
        held(&node, &blocks),
        Held {
            headers: vec![1, 2, 3, 4, 5, 6],
            aux_pows: vec![1, 2, 3, 4, 5, 6],
            undo: vec![1, 2, 3, 4, 5, 6],
            lists: vec![1, 2, 3, 4, 5, 6],
            payment_rows: vec![1, 2, 5],
            payments_included: vec![1, 2, 5],
        }
    );
    assert_eq!(node.storage().prune_floors(), floors(1, 1));
    assert_eq!(node.metrics().prune, PruneMetrics::default());

    node.tick(NOW);
    assert_eq!(held(&node, &blocks), held_of_six_blocks_pruned());
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert_eq!(node.storage().num_block_undos(), 2);
    assert_eq!(counts(&node.metrics().prune), (1, 4, 2, 0, 1));
    // The chain and its state are what they were.
    assert_eq!(node.head().hash, blocks[5].block.hash());
    assert_eq!(
        node.chain().main_chain_at(Height(1)),
        Some(blocks[0].block.hash())
    );
    assert_eq!(balance(&node, 2), FUNDS + 300);

    // A tick with nothing to prune counts no batch.
    node.tick(NOW);
    assert_eq!(counts(&node.metrics().prune), (1, 4, 2, 0, 1));
    assert_eq!(node.metrics().tick_durations.count(), 2);
    assert_eq!(node.metrics().block_connect_durations.count(), 6);
}

#[test]
fn a_node_that_keeps_everything_deletes_nothing_on_a_tick() {
    for retention in [Retention::unpruned(), Retention::full_archive()] {
        let mut node = node_with(pruning_config(retention));
        let peer = pool_peer(&mut node, 1);
        let blocks = blocks_on(node.head().hash, 1, 0, &SIX_BLOCKS);
        feed(&mut node, peer, &blocks);
        node.tick(NOW);
        assert_eq!(node.storage().prune_floors(), floors(1, 1));
        assert_eq!(held(&node, &blocks).undo, [1, 2, 3, 4, 5, 6]);
        assert_eq!(held(&node, &blocks).lists, [1, 2, 3, 4, 5, 6]);
        assert_eq!(node.metrics().prune, PruneMetrics::default());
    }
}

#[test]
fn a_node_that_keeps_every_body_deletes_undo_records_alone() {
    let mut node = node_with(pruning_config(keeping_every_body(2)));
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut node, peer, &blocks);
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 1));
    assert_eq!(
        held(&node, &blocks),
        Held {
            headers: vec![1, 2, 3, 4, 5, 6],
            aux_pows: vec![1, 2, 3, 4, 5, 6],
            undo: vec![5, 6],
            lists: vec![1, 2, 3, 4, 5, 6],
            payment_rows: vec![1, 2, 5],
            payments_included: vec![1, 2, 5],
        }
    );
    assert_eq!(counts(&node.metrics().prune), (1, 4, 0, 0, 1));
}

#[test]
fn a_node_restarted_on_a_pruned_storage_goes_on_from_its_head_and_keeps_pruning() {
    let (mut node, _, mut blocks) = node_with_six_blocks();
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    let head = node.head();

    let config = node.config().clone();
    let mut node = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    node.drain_actions();
    assert_eq!(node.head(), head);
    assert!(node.head_is_best_stored_block());
    assert_eq!(held(&node, &blocks), held_of_six_blocks_pruned());

    // Two more blocks, the first with a payment: the cut-off moves up by two.
    let peer = pool_peer(&mut node, 1);
    let more_blocks = blocks_on(head.hash, 7, 3, &[true, false]);
    feed(&mut node, peer, &more_blocks);
    node.tick(NOW);
    blocks.extend(more_blocks);
    assert_eq!(node.storage().prune_floors(), floors(7, 7));
    assert_eq!(
        held(&node, &blocks),
        Held {
            headers: vec![1, 2, 3, 4, 5, 6, 7, 8],
            aux_pows: vec![1, 2, 3, 4, 5, 6, 7, 8],
            undo: vec![7, 8],
            lists: vec![7, 8],
            payment_rows: vec![7],
            payments_included: vec![7],
        }
    );
    assert_eq!(balance(&node, 2), FUNDS + 400);
}

/// A node that keeps two blocks and prunes two transactions a tick, fed a block of three
/// payments to account 4, each of another account, and two empty ones: under its head the
/// first block may go.
fn node_with_a_block_of_three_payments() -> (TestNode, PeerId, RelayedBlock, [Transaction; 3]) {
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, FUNDS)]);
    config.retention = Retention::pruned(2);
    config.prune_batch_txs =
        PruneBatchTxs::new(2, config.max_txs_per_block, config.block_interval_secs).unwrap();
    let mut node = node_with(config);
    let peer = pool_peer(&mut node, 1);
    let payments = [1, 2, 3].map(|sender| transaction(sender, 0, 2, 4, 100));
    for payment in &payments {
        assert_eq!(
            node.submit_transaction(payment.clone(), NOW),
            SubmitOutcome::Pool
        );
    }
    let block = block_on(node.head().hash, &payments.each_ref(), 1);
    announce(&mut node, peer, &block);
    feed(
        &mut node,
        peer,
        &blocks_on(block.hash(), 2, 0, &[false, false]),
    );
    assert_eq!(node.head().height, Height(3));
    (node, peer, block, payments)
}

#[test]
fn a_node_prunes_a_block_over_as_many_ticks_as_its_batch_needs() {
    let (mut node, peer, block, payments) = node_with_a_block_of_three_payments();
    let tx_hashes = payments
        .each_ref()
        .map(|payment| payment.tx_hash(TEST_NETWORK));

    // The first tick takes the block's list and undo record with two of its transactions,
    // and stores which is left.
    node.tick(NOW);
    node.drain_actions();
    assert_eq!(node.storage().prune_floors(), floors(2, 2));
    assert_eq!(
        node.storage().prune_leftover(),
        Some(PruneLeftover {
            block_hash: block.hash(),
            first_position: 2,
            listed: vec![TxListEntry::of_transaction(&payments[2], TEST_NETWORK)],
        })
    );
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false, false, true]
    );
    assert_eq!(counts(&node.metrics().prune), (1, 1, 2, 1, 1));

    // From then on the block is pruned to whoever asks for it: the node's own reads, and a
    // peer.
    assert_eq!(node.storage().block_txs(block.hash()), None);
    assert_eq!(node.storage().block_undo(block.hash()), None);
    assert_eq!(node.block_transactions(block.hash()), None);
    node.handle_message(peer, Message::GetBlockTxHashes(vec![block.hash()]), NOW);
    let actions = node.drain_actions();
    assert!(disconnects(&actions).is_empty());
    assert_eq!(
        messages_to(&actions, peer),
        [Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![],
            not_found: vec![block.hash()],
        })]
    );

    // The second tick takes the rest, and the lag is back at 0.
    node.tick(NOW);
    assert_eq!(node.storage().prune_leftover(), None);
    assert_eq!(node.storage().prune_floors(), floors(2, 2));
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false; 3]
    );
    assert_eq!(
        tx_hashes.map(|tx_hash| node.tx_inclusion(tx_hash).is_some()),
        [false; 3]
    );
    assert_eq!(counts(&node.metrics().prune), (2, 1, 3, 0, 2));
    // The state is what it was.
    assert_eq!(balance(&node, 4), FUNDS + 300);

    node.tick(NOW);
    assert_eq!(counts(&node.metrics().prune), (2, 1, 3, 0, 2));
}

#[test]
fn a_node_stopped_inside_a_block_goes_on_from_what_it_left() {
    let (mut node, _, _, payments) = node_with_a_block_of_three_payments();
    let tx_hashes = payments
        .each_ref()
        .map(|payment| payment.tx_hash(TEST_NETWORK));
    node.tick(NOW);
    assert_eq!(
        node.storage()
            .prune_leftover()
            .map(|leftover| leftover.listed),
        Some(vec![TxListEntry::of_transaction(
            &payments[2],
            TEST_NETWORK
        )])
    );
    let head = node.head();

    // A second run on the storage: it starts on the same head, and its first tick takes
    // what the first run left, and no row twice.
    let config = node.config().clone();
    let mut node = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    node.drain_actions();
    assert_eq!(node.head(), head);
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false, false, true]
    );
    node.tick(NOW);
    assert_eq!(node.storage().prune_leftover(), None);
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false; 3]
    );
    assert_eq!(counts(&node.metrics().prune), (1, 0, 1, 0, 1));

    // It holds what a node holds that pruned the block in one batch.
    let (at_once, _, _, _) = node_with_a_block_of_three_payments();
    let mut config = at_once.config().clone();
    config.prune_batch_txs = PruneBatchTxs::DEFAULT;
    let mut at_once = Node::new(config, at_once.into_storage(), rules(), NOW).unwrap();
    at_once.tick(NOW);
    assert_eq!(counts(&at_once.metrics().prune), (1, 1, 3, 0, 1));
    assert_eq!(node.into_storage(), at_once.into_storage());
}

#[test]
fn a_node_that_starts_to_prune_a_chain_it_kept_whole_catches_up() {
    let mut unpruned = node_with(pruning_config(Retention::unpruned()));
    let peer = pool_peer(&mut unpruned, 1);
    let blocks = blocks_on(unpruned.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut unpruned, peer, &blocks);
    let unpruned_storage = unpruned.into_storage();

    // At its first tick: six blocks are far under the bound of a batch.
    let config = pruning_config(Retention::pruned(2));
    let mut on_ticks = Node::new(config, unpruned_storage, rules(), NOW).unwrap();
    assert_eq!(on_ticks.storage().prune_floors(), floors(1, 1));
    on_ticks.tick(NOW);
    assert_eq!(held(&on_ticks, &blocks), held_of_six_blocks_pruned());
    assert_eq!(on_ticks.storage().prune_floors(), floors(5, 5));
}

#[test]
fn a_reorg_above_the_cut_off_works_on_a_pruned_node() {
    // Three blocks kept: under a head at 6, heights 1 to 3 are pruned.
    let mut node = node_with(pruning_config(Retention::pruned(3)));
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(
        node.head().hash,
        1,
        0,
        &[true, false, false, false, true, false],
    );
    feed(&mut node, peer, &blocks);
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(4, 4));

    // A branch from height 4 that leaves the blocks at heights 5 and 6 behind.
    let branch = blocks_on(blocks[3].block.hash(), 15, 1, &[false, false, false]);
    let announced: Vec<RelayedBlock> = branch.iter().map(|fed| fed.block.clone()).collect();
    announce_fork(&mut node, peer, &announced);
    assert_eq!(node.head().hash, branch[2].block.hash());
    assert_eq!(node.head().height, Height(7));
    assert_eq!(node.metrics().reorgs, 1);
    assert_eq!(node.metrics().blocks_disconnected, 2);
    // The payment of the block that left the chain is back in the pool, read from its
    // row, and its effect is undone.
    let returned = blocks[4].payment_hash().unwrap();
    assert!(node.pool().contains(returned));
    assert_eq!(balance(&node, 2), FUNDS + 100);

    // The pass goes on under the new head, over the block the two chains share.
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert_eq!(node.storage().block_txs(blocks[3].block.hash()), None);
    assert_eq!(held(&node, &branch).lists, [5, 6, 7]);
    assert_eq!(held(&node, &branch).undo, [5, 6, 7]);
}

#[test]
fn a_pruned_node_answers_for_a_pruned_block_as_for_one_it_does_not_hold() {
    let (mut node, peer, blocks) = node_with_six_blocks();
    node.tick(NOW);
    node.drain_actions();
    let (pruned, kept) = (&blocks[0], &blocks[4]);
    let (pruned_payment, kept_payment) = (
        pruned.payment.clone().unwrap(),
        kept.payment.clone().unwrap(),
    );
    let (pruned_tx_hash, kept_tx_hash) =
        (pruned.payment_hash().unwrap(), kept.payment_hash().unwrap());
    let reply_to = |node: &mut TestNode, request: Message| {
        node.handle_message(peer, request, NOW);
        let actions = node.drain_actions();
        assert!(disconnects(&actions).is_empty());
        messages_to(&actions, peer)
    };

    // Its headers, with their proofs of work, are all there: a page of them from genesis.
    let genesis = node.chain().genesis_hash();
    let first_page: Vec<HeaderWithAuxPow> = blocks[..3]
        .iter()
        .map(|fed| HeaderWithAuxPow {
            header: fed.block.header,
            aux_pow: (*fed.block.aux_pow).clone(),
        })
        .collect();
    assert_eq!(
        reply_to(
            &mut node,
            Message::GetHeaders(GetHeaders {
                locator: vec![genesis],
                stop_hash: None,
            })
        ),
        [Message::Headers(first_page)]
    );

    // The list of a pruned block is not found, as that of a block the node never had.
    assert_eq!(
        reply_to(
            &mut node,
            Message::GetBlockTxHashes(vec![pruned.block.hash(), kept.block.hash()])
        ),
        [Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![BlockTxHashes {
                block_hash: kept.block.hash(),
                tx_list: kept.block.tx_list.clone(),
            }],
            not_found: vec![pruned.block.hash()],
        })]
    );

    // Nor are its transactions, by hash, as the copy a block lists, or as a body.
    let found = [Message::Txs(TxsReply {
        txs: vec![kept_payment.clone()],
        not_found: vec![pruned_tx_hash],
    })];
    assert_eq!(
        reply_to(
            &mut node,
            Message::GetTxs(vec![pruned_tx_hash, kept_tx_hash])
        ),
        found
    );
    assert_eq!(
        reply_to(
            &mut node,
            Message::GetListedTxs(vec![
                TxListEntry::of_transaction(&pruned_payment, TEST_NETWORK),
                TxListEntry::of_transaction(&kept_payment, TEST_NETWORK),
            ])
        ),
        found
    );
    assert_eq!(
        reply_to(
            &mut node,
            Message::GetBodies(vec![pruned_tx_hash, kept_tx_hash])
        ),
        [Message::Bodies(BodiesReply {
            bodies: vec![kept_payment.body.clone()],
            not_found: vec![pruned_tx_hash],
        })]
    );

    // The node's own reads say the same.
    assert_eq!(node.block_transactions(pruned.block.hash()), None);
    assert_eq!(
        node.block_transactions(kept.block.hash()),
        Some(vec![kept_payment])
    );
    assert_eq!(node.tx_inclusion(pruned_tx_hash), None);

    // The node no longer knows a pruned transaction is on its chain. Offered again, it is
    // refused for its nonce, which the state holds: by a wallet, and from a peer, at no cost
    // to the peer.
    assert_eq!(
        node.submit_transaction(pruned_payment.clone(), NOW),
        SubmitOutcome::Refused(Refusal::NonceTooLow {
            expected_nonce: Nonce(3)
        })
    );
    assert_eq!(
        reply_to(&mut node, Message::TxAnnounce(vec![pruned_tx_hash])),
        [Message::GetTxs(vec![pruned_tx_hash])]
    );
    assert!(reply_to(&mut node, txs_reply(&[&pruned_payment])).is_empty());
    assert!(node.pool().is_empty());
    assert!(!node.storage().has_tx(pruned_tx_hash));
}

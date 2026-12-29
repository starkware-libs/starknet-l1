//! A node that prunes: what it deletes and keeps, and that it goes on working on a pruned
//! storage (a restart, a reorg above the cut-off, a peer that asks for what is gone, a branch
//! on a pruned side block).

use crate::block::test_support::with_aux_pow;
use crate::block::{HeaderWithAuxPow, RelayedBlock};
use crate::config::NodeConfig;
use crate::finality::FinalityParams;
use crate::hash::{BlockHash, TxHash};
use crate::message::{
    BlockTxHashes, BlockTxHashesReply, BodiesReply, GetHeaders, Message, TxsReply,
};
use crate::node::node_test::{
    FUNDS, NOW, TestNode, announce, announce_empty_fork, announce_fork, balance, block_on,
    connect_with_work, disconnects, funded, header_announce, messages_to, node_with, pool_peer,
    tx_hashes_reply, txs_reply,
};
use crate::node::{Node, Refusal, SubmitOutcome};
use crate::pruning::test_support::{keeping_every_body, put_proven_range};
use crate::pruning::{PruneBatchTxs, PruneMetrics, prune_plan};
use crate::retention::{BlocksKept, Retention};
use crate::rules::test_support::rules;
use crate::storage::{BlockStatus, PruneFloors, PruneLeftover, Storage, WriteOp};
use crate::transaction::test_support::{TEST_NETWORK, transaction};
use crate::transaction::{Nonce, Transaction};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_pow::work::Work;

fn floors(undo: u64, bodies: u64) -> PruneFloors {
    PruneFloors {
        undo: Height(undo),
        bodies: Height(bodies),
        bodies_end: Height(bodies),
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

/// Writes a range of the proven chain for each block of `node`'s current chain past its proven
/// chain's end, then ticks `node` at `now`.
pub(crate) fn tick_proven(node: &mut TestNode, now: u64) {
    prove_through(node, node.head().height);
    node.tick(now);
}

/// Writes a range of the proven chain for each block of `node`'s current chain past its proven
/// chain's end, through the one at `last`.
fn prove_through(node: &mut TestNode, last: Height) {
    for height in node.proven_head().end_height.0..last.0 {
        let range = put_proven_range(node.storage(), Height(height), Height(height + 1));
        node.storage.write(vec![range]);
    }
    node.proven_chain_cut_back();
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

    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
    assert_eq!(counts(&node.metrics().prune), (1, 4, 2, 0, 1));
    assert_eq!(node.metrics().tick_durations.count(), 2);
    assert_eq!(node.metrics().block_connect_durations.count(), 6);
}

#[test]
fn a_node_keeps_the_bodies_and_the_signatures_no_proof_covers() {
    let (mut node, _, blocks) = node_with_six_blocks();
    node.tick(NOW);
    let unproven = Held {
        headers: vec![1, 2, 3, 4, 5, 6],
        aux_pows: vec![1, 2, 3, 4, 5, 6],
        undo: vec![5, 6],
        lists: vec![1, 2, 3, 4, 5, 6],
        payment_rows: vec![1, 2, 5],
        payments_included: vec![1, 2, 5],
    };
    assert_eq!(held(&node, &blocks), unproven);
    let second_payment = blocks[1].payment_hash().unwrap();
    assert_eq!(node.storage().tx(second_payment), blocks[1].payment);

    prove_through(&mut node, Height(1));
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 2));
    assert_eq!(
        held(&node, &blocks),
        Held {
            lists: vec![2, 3, 4, 5, 6],
            payment_rows: vec![2, 5],
            payments_included: vec![2, 5],
            ..unproven
        }
    );
    assert_eq!(node.storage().tx(second_payment), blocks[1].payment);

    tick_proven(&mut node, NOW);
    assert_eq!(held(&node, &blocks), held_of_six_blocks_pruned());
}

#[test]
fn a_node_that_keeps_everything_deletes_nothing_on_a_tick() {
    let mut node = node_with(pruning_config(Retention::full_archive()));
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut node, peer, &blocks);
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(1, 1));
    assert_eq!(held(&node, &blocks).undo, [1, 2, 3, 4, 5, 6]);
    assert_eq!(held(&node, &blocks).lists, [1, 2, 3, 4, 5, 6]);
    assert_eq!(node.metrics().prune, PruneMetrics::default());
}

#[test]
fn a_node_that_keeps_every_body_deletes_undo_records_alone() {
    let mut node = node_with(pruning_config(keeping_every_body(2)));
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut node, peer, &blocks);
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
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

    tick_proven(&mut node, NOW);
    assert_eq!(counts(&node.metrics().prune), (2, 1, 3, 0, 2));
}

#[test]
fn a_node_stopped_inside_a_block_goes_on_from_what_it_left() {
    let (mut node, _, _, payments) = node_with_a_block_of_three_payments();
    let tx_hashes = payments
        .each_ref()
        .map(|payment| payment.tx_hash(TEST_NETWORK));
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut at_once, NOW);
    assert_eq!(counts(&at_once.metrics().prune), (1, 1, 3, 0, 1));
    assert_eq!(node.into_storage(), at_once.into_storage());
}

#[test]
fn a_node_that_starts_to_prune_a_chain_it_kept_whole_catches_up() {
    let mut full_archive = node_with(pruning_config(Retention::full_archive()));
    let peer = pool_peer(&mut full_archive, 1);
    let blocks = blocks_on(full_archive.head().hash, 1, 0, &SIX_BLOCKS);
    feed(&mut full_archive, peer, &blocks);
    let whole_storage = full_archive.into_storage();

    // At its first tick: six blocks are far under the bound of a batch.
    let config = pruning_config(Retention::pruned(2));
    let mut on_ticks = Node::new(config, whole_storage, rules(), NOW).unwrap();
    assert_eq!(on_ticks.storage().prune_floors(), floors(1, 1));
    tick_proven(&mut on_ticks, NOW);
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
    tick_proven(&mut node, NOW);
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
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert_eq!(node.storage().block_txs(blocks[3].block.hash()), None);
    assert_eq!(held(&node, &branch).lists, [5, 6, 7]);
    assert_eq!(held(&node, &branch).undo, [5, 6, 7]);
}

#[test]
fn a_pruned_node_answers_for_a_pruned_block_as_for_one_it_does_not_hold() {
    let (mut node, peer, blocks) = node_with_six_blocks();
    tick_proven(&mut node, NOW);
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

/// A config as [`pruning_config`]'s of a node with finality windows of `D` = 100 and `L` = 10,
/// which keeps two blocks: a block whose header arrived at `t` is decided at `t` + 110.
fn finality_config() -> NodeConfig {
    let mut config = pruning_config(Retention::pruned(2));
    config.finality = Some(FinalityParams::new(100, 10).unwrap());
    config
}

/// Has `peer` announce the empty `blocks` to `node` at `now`.
fn announce_at(node: &mut TestNode, peer: PeerId, blocks: &[FedBlock], now: u64) {
    for fed in blocks {
        node.handle_message(peer, Message::BlockAnnounce(fed.block.clone()), now);
        assert_eq!(node.head().hash, fed.block.hash());
    }
    node.drain_actions();
}

#[test]
fn blocks_the_finality_windows_have_not_decided_stay_however_many_they_are() {
    let mut node = node_with(finality_config());
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &[false; 6]);
    announce_at(&mut node, peer, &blocks[..3], NOW);
    announce_at(&mut node, peer, &blocks[3..], NOW + 50);

    // Under a head at 6 the retention keeps heights 5 and 6 alone, but none is decided.
    tick_proven(&mut node, NOW + 109);
    assert_eq!(node.storage().prune_floors(), floors(1, 1));
    assert_eq!(held(&node, &blocks).undo, [1, 2, 3, 4, 5, 6]);
    assert_eq!(held(&node, &blocks).lists, [1, 2, 3, 4, 5, 6]);

    // Heights 1 to 3 are decided: everything from height 4 up stays.
    tick_proven(&mut node, NOW + 110);
    assert_eq!(
        node.finality_state().unwrap().decided,
        blocks[2].block.hash()
    );
    assert_eq!(node.storage().prune_floors(), floors(4, 4));
    assert_eq!(held(&node, &blocks).undo, [4, 5, 6]);
    assert_eq!(held(&node, &blocks).lists, [4, 5, 6]);

    // All are decided: the retention alone says what stays.
    tick_proven(&mut node, NOW + 160);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
}

#[test]
fn a_synced_stretch_is_pruned_by_the_count_before_anything_is_decided() {
    let mut node = node_with(finality_config());
    let genesis = node.head().hash;
    let peer = PeerId(1);
    connect_with_work(&mut node, 1, true, Work::from(100));
    let blocks = blocks_on(genesis, 1, 0, &[false; 6]);
    let relayed: Vec<RelayedBlock> = blocks.iter().map(|fed| fed.block.clone()).collect();
    node.handle_message(
        peer,
        Message::Headers(
            blocks
                .iter()
                .map(|fed| with_aux_pow(fed.block.header))
                .collect(),
        ),
        NOW,
    );
    node.handle_message(peer, tx_hashes_reply(&relayed), NOW);
    assert_eq!(node.head().hash, blocks[5].block.hash());
    tick_proven(&mut node, NOW);
    assert_eq!(node.finality_state().unwrap().decided, genesis);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));

    // Live blocks on top of it: the synced ones under them go on by the count, and no live one
    // goes.
    let live_blocks = blocks_on(blocks[5].block.hash(), 7, 0, &[false; 4]);
    announce_at(&mut node, peer, &live_blocks, NOW + 1);
    tick_proven(&mut node, NOW + 1);
    assert_eq!(node.finality_state().unwrap().decided, genesis);
    assert_eq!(node.storage().prune_floors(), floors(7, 7));
    assert_eq!(held(&node, &live_blocks).undo, [7, 8, 9, 10]);
}

/// Asserts that `node` stands on `head` having reverted nothing, and that a node started on
/// its storage at `now` stands there too. Returns that node.
fn assert_unmoved_over_a_restart(node: TestNode, head: BlockHash, now: u64) -> TestNode {
    assert_eq!(node.head().hash, head);
    assert_eq!(node.metrics().blocks_disconnected, 0);
    let node: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), now).unwrap();
    assert_eq!(node.head().hash, head);
    assert!(node.head_is_best_stored_block());
    node
}

#[test]
fn a_heavier_branch_from_below_what_was_pruned_is_refused_and_logged_once() {
    let (mut node, peer, blocks) = node_with_six_blocks();
    let head = node.head().hash;
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    node.drain_actions();

    // From height 3, whose child on the current chain the node can no longer revert: its
    // headers are stored, and its lists are not asked for.
    let fork = blocks_on(blocks[2].block.hash(), 21, 0, &[false; 5]);
    for fed in &fork {
        node.handle_message(peer, Message::BlockAnnounce(fed.block.clone()), NOW);
        assert_eq!(messages_to(&node.drain_actions(), peer), []);
        assert_eq!(
            node.chain().get(fed.block.hash()).unwrap().status,
            BlockStatus::HeaderOnly
        );
        // Only from height 7 on has it more work than the chain. Logged at height 7, and not
        // again at height 8.
        assert_eq!(node.refused_branches.len(), usize::from(fed.height() > 6));
    }
    assert!(node.refused_branches.contains(&fork[0].block.hash()));
    assert!(node.chain().get(fork[4].block.hash()).unwrap().total_work > node.head().total_work);
    // Another branch is logged on its own.
    announce_empty_fork(&mut node, peer, blocks[1].block.hash(), 31..36);
    assert_eq!(node.refused_branches.len(), 2);

    // A node restarted on the storage refuses it too, and takes one from height 4, the
    // highest block it can no longer revert.
    let mut node = assert_unmoved_over_a_restart(node, head, NOW);
    // It logs at the start the one with the most work.
    assert_eq!(node.refused_branches.len(), 1);
    assert!(node.refused_branches.contains(&fork[0].block.hash()));
    let peer = pool_peer(&mut node, 1);
    node.drain_actions();
    let next = block_on(fork[4].block.hash(), &[], 41);
    node.handle_message(peer, header_announce(&next), NOW);
    assert_eq!(messages_to(&node.drain_actions(), peer), []);
    assert_eq!(node.head().hash, head);
    let tip = announce_empty_fork(&mut node, peer, blocks[3].block.hash(), 51..54);
    assert_eq!(node.head().hash, tip);
    assert_eq!(node.metrics().blocks_disconnected, 2);
}

#[test]
fn a_heavier_branch_from_below_the_decided_block_is_refused_as_finality_s_decision() {
    let mut node = node_with(finality_config());
    let peer = pool_peer(&mut node, 1);
    let blocks = blocks_on(node.head().hash, 1, 0, &[false; 6]);
    announce_at(&mut node, peer, &blocks, NOW);
    tick_proven(&mut node, NOW + 110);
    let head = blocks[5].block.hash();
    assert_eq!(node.finality_state().unwrap().decided, head);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));

    // One from above what was pruned, and one from below it.
    for (parent, salts) in [(&blocks[4], 21..24), (&blocks[1], 31..37)] {
        let tip = announce_empty_fork(&mut node, peer, parent.block.hash(), salts);
        assert!(node.chain().get(tip).unwrap().total_work > node.head().total_work);
    }
    // What was pruned is not the reason.
    assert!(node.refused_branches.is_empty());
    let node = assert_unmoved_over_a_restart(node, head, NOW + 110);
    assert!(node.refused_branches.is_empty());
}

#[test]
fn a_branch_whose_fork_is_pruned_is_no_longer_fetched() {
    let (mut node, peer, blocks) = node_with_six_blocks();
    // A branch from height 3 as heavy as the chain, whose first block waits for a payment.
    let payment = transaction(2, 0, 2, 1, 100);
    let first = block_on(blocks[2].block.hash(), &[&payment], 21);
    let mut fork = vec![first.clone()];
    fork.extend(
        blocks_on(first.hash(), 22, 0, &[false; 2])
            .into_iter()
            .map(|fed| fed.block),
    );
    announce_fork(&mut node, peer, &fork);
    assert_eq!(node.pending().len(), 3);

    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert!(node.pending().is_empty());
    // The branch is no heavier than the chain, so nothing is logged.
    assert!(node.refused_branches.is_empty());
    // The payment comes too late to matter.
    node.handle_message(peer, txs_reply(&[&payment]), NOW);
    assert_eq!(node.head().hash, blocks[5].block.hash());
    assert_eq!(node.metrics().blocks_disconnected, 0);
}

#[test]
fn a_heavier_branch_being_fetched_when_its_fork_is_pruned_is_logged() {
    // Its blocks wait for a payment of the first.
    let (mut node, peer, blocks) = node_with_six_blocks();
    let payment = transaction(2, 0, 2, 1, 100);
    let first = block_on(blocks[2].block.hash(), &[&payment], 21);
    let mut fork = vec![first.clone()];
    fork.extend(
        blocks_on(first.hash(), 22, 0, &[false; 4])
            .into_iter()
            .map(|fed| fed.block),
    );
    announce_fork(&mut node, peer, &fork);
    assert_eq!(node.pending().len(), 5);
    assert!(node.refused_branches.is_empty());
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert!(node.pending().is_empty());
    assert_eq!(node.refused_branches.len(), 1);
    assert!(node.refused_branches.contains(&first.hash()));

    // Its headers are held, and the lists of its blocks asked for.
    let (mut node, _, blocks) = node_with_six_blocks();
    let fork = blocks_on(blocks[2].block.hash(), 31, 0, &[false; 5]);
    let peer = PeerId(2);
    connect_with_work(&mut node, 2, true, Work::from(1_000_000));
    node.handle_message(
        peer,
        Message::Headers(
            fork.iter()
                .map(|fed| with_aux_pow(fed.block.header))
                .collect(),
        ),
        NOW,
    );
    assert!(node.pending().is_empty());
    assert!(node.refused_branches.is_empty());
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(5, 5));
    assert_eq!(node.refused_branches.len(), 1);
    assert!(node.refused_branches.contains(&fork[0].block.hash()));
}

/// A node with `retention`, fed by peer 1 a block of the payments of `lost` and then a branch
/// from genesis whose first block holds those of `won` and that goes on to height 5 with empty
/// blocks. Returns the block that lost, and the branch.
fn node_after_a_lost_fork(
    config: NodeConfig,
    lost: &[&Transaction],
    won: &[&Transaction],
) -> (TestNode, PeerId, RelayedBlock, Vec<RelayedBlock>) {
    let mut node = node_with(config);
    let genesis = node.head().hash;
    let peer = pool_peer(&mut node, 1);
    for payment in lost {
        assert_eq!(
            node.submit_transaction((*payment).clone(), NOW),
            SubmitOutcome::Pool
        );
    }
    let lost_block = block_on(genesis, lost, 11);
    announce(&mut node, peer, &lost_block);
    assert_eq!(node.head().hash, lost_block.hash());

    let first = block_on(genesis, won, 1);
    let mut branch = vec![first.clone()];
    branch.extend(
        blocks_on(first.hash(), 2, 0, &[false; 4])
            .into_iter()
            .map(|fed| fed.block),
    );
    for block in &branch {
        announce(&mut node, peer, block);
    }
    assert_eq!(node.head().hash, branch[4].hash());
    assert_eq!(node.metrics().blocks_disconnected, 1);
    node.drain_actions();
    (node, peer, lost_block, branch)
}

/// Starts a node with `config` on the storage of `node`.
fn restarted(node: TestNode, config: NodeConfig) -> TestNode {
    let mut node = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    node.drain_actions();
    node
}

#[test]
fn a_lost_block_goes_with_the_payment_it_shares_with_the_winner() {
    let (shared, alone) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 1, 100));
    let (mut node, _, lost_block, branch) = node_after_a_lost_fork(
        pruning_config(Retention::pruned(2)),
        &[&shared, &alone],
        &[&shared],
    );
    let hashes = [&shared, &alone].map(|payment| payment.tx_hash(TEST_NETWORK));
    assert_eq!(
        hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [true; 2]
    );
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(4, 4));
    for block in [&lost_block, &branch[0]] {
        assert_eq!(node.storage().block_txs(block.hash()), None);
        assert!(node.storage().header(block.hash()).is_some());
    }
    for tx_hash in hashes {
        assert!(!node.storage().has_tx(tx_hash));
        assert_eq!(node.storage().blocks_including(tx_hash), []);
    }
    // Three blocks of the chain and the one that lost, with a body each at most.
    assert_eq!(counts(&node.metrics().prune), (1, 4, 2, 0, 1));

    // A node started again finds the block pruned already, and writes nothing.
    let config = node.config().clone();
    let mut node = restarted(node, config);
    assert_eq!(node.chain().unpruned_side_blocks().count(), 1);
    tick_proven(&mut node, NOW);
    assert_eq!(node.chain().unpruned_side_blocks().count(), 0);
    assert_eq!(counts(&node.metrics().prune), (0, 0, 0, 0, 0));
}

#[test]
fn a_lost_block_stays_until_the_undo_floor_passes_it() {
    let payment = transaction(1, 0, 2, 2, 100);
    let (mut node, peer, lost_block, branch) =
        node_after_a_lost_fork(pruning_config(Retention::pruned(5)), &[&payment], &[]);
    let listed = Some(vec![TxListEntry::of_transaction(&payment, TEST_NETWORK)]);
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(1, 1));
    assert_eq!(node.storage().block_txs(lost_block.hash()), listed);

    announce(&mut node, peer, &block_on(branch[4].hash(), &[], 6));
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_floors(), floors(2, 2));
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);
    assert!(!node.storage().has_tx(payment.tx_hash(TEST_NETWORK)));
}

#[test]
fn a_node_that_keeps_every_body_deletes_a_lost_block_once_the_undo_floor_passes_it() {
    let payment = transaction(1, 0, 2, 2, 100);
    let (mut node, peer, lost_block, branch) =
        node_after_a_lost_fork(pruning_config(keeping_every_body(5)), &[&payment], &[]);
    let entry = TxListEntry::of_transaction(&payment, TEST_NETWORK);
    // The lost block is at height 1, where the floor is.
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(1, 1));
    assert_eq!(
        node.storage().block_txs(lost_block.hash()),
        Some(vec![entry.clone()])
    );
    assert_eq!(node.storage().listed_tx(&entry), Some(payment.clone()));

    // One more block moves the floor past it. No proof covers any block.
    announce(&mut node, peer, &block_on(branch[4].hash(), &[], 6));
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(2, 1));
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);
    assert!(!node.storage().has_tx(payment.tx_hash(TEST_NETWORK)));
    assert!(node.storage().header(lost_block.hash()).is_some());
    for block in &branch {
        assert_eq!(node.storage().block_txs(block.hash()), Some(vec![]));
    }
    assert_eq!(counts(&node.metrics().prune), (1, 2, 1, 0, 1));
}

#[test]
fn a_payment_a_deleted_lost_block_shares_with_the_winner_stays_signed() {
    let (shared, alone) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 1, 100));
    let (mut node, _, lost_block, branch) = node_after_a_lost_fork(
        pruning_config(keeping_every_body(2)),
        &[&shared, &alone],
        &[&shared],
    );
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(4, 1));
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);

    let shared_entry = TxListEntry::of_transaction(&shared, TEST_NETWORK);
    assert_eq!(
        node.storage().block_txs(branch[0].hash()),
        Some(vec![shared_entry.clone()])
    );
    assert_eq!(
        node.storage().blocks_including(shared_entry.tx_hash),
        [(branch[0].hash(), 0)]
    );
    assert_eq!(node.storage().listed_tx(&shared_entry), Some(shared));
    let alone_hash = alone.tx_hash(TEST_NETWORK);
    assert_eq!(node.storage().blocks_including(alone_hash), []);
    assert!(!node.storage().has_tx(alone_hash));
    // Three undo records of the chain and the block that lost, with one body.
    assert_eq!(counts(&node.metrics().prune), (1, 4, 1, 0, 1));
}

#[test]
fn a_node_that_keeps_every_undo_record_keeps_a_lost_block() {
    let every_undo_record =
        Retention::new(BlocksKept::Newest(2), BlocksKept::All, BlocksKept::All, 2).unwrap();
    for retention in [Retention::full_archive(), every_undo_record] {
        let payment = transaction(1, 0, 2, 2, 100);
        let (mut node, _, lost_block, _) =
            node_after_a_lost_fork(pruning_config(retention), &[&payment], &[]);
        tick_proven(&mut node, NOW);
        assert_eq!(node.storage().prune_floors(), floors(1, 1));
        let entry = TxListEntry::of_transaction(&payment, TEST_NETWORK);
        assert_eq!(
            node.storage().block_txs(lost_block.hash()),
            Some(vec![entry.clone()])
        );
        assert_eq!(node.storage().listed_tx(&entry), Some(payment));
    }
}

#[test]
fn a_node_restarted_with_its_undo_floor_past_a_lost_block_deletes_the_block() {
    let payment = transaction(1, 0, 2, 2, 100);
    let config = pruning_config(keeping_every_body(2));
    let (mut node, _, lost_block, _) = node_after_a_lost_fork(config.clone(), &[&payment], &[]);
    // A pass that was over the undo records and over no block off the chain.
    let plan = prune_plan(
        node.storage(),
        &config.retention,
        node.head().height,
        None,
        [],
        usize::MAX,
    );
    node.storage.write(plan.ops);
    assert_eq!(node.storage().prune_floors(), floors(4, 1));
    assert!(node.storage().block_txs(lost_block.hash()).is_some());

    let mut node = restarted(node, config);
    node.tick(NOW);
    assert_eq!(node.storage().prune_floors(), floors(4, 1));
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);
    assert!(!node.storage().has_tx(payment.tx_hash(TEST_NETWORK)));
    assert_eq!(node.chain().unpruned_side_blocks().count(), 0);
    assert_eq!(counts(&node.metrics().prune), (1, 1, 1, 0, 1));
}

#[test]
fn a_node_that_starts_to_prune_deletes_the_side_blocks_it_kept() {
    let payment = transaction(1, 0, 2, 2, 100);
    let (mut node, _, lost_block, _) =
        node_after_a_lost_fork(pruning_config(Retention::full_archive()), &[&payment], &[]);
    tick_proven(&mut node, NOW);
    assert!(node.storage().block_txs(lost_block.hash()).is_some());

    let mut node = restarted(node, pruning_config(Retention::pruned(2)));
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);
    assert!(!node.storage().has_tx(payment.tx_hash(TEST_NETWORK)));
    assert_eq!(counts(&node.metrics().prune), (1, 4, 1, 0, 1));
}

#[test]
fn a_node_stopped_inside_a_side_block_goes_on_from_what_it_left() {
    let payments = [1, 2, 3].map(|sender| transaction(sender, 0, 2, 4, 100));
    let mut config = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, FUNDS)]);
    config.retention = Retention::pruned(2);
    config.prune_batch_txs =
        PruneBatchTxs::new(4, config.max_txs_per_block, config.block_interval_secs).unwrap();
    let (mut node, _, lost_block, _) =
        node_after_a_lost_fork(config.clone(), &payments.each_ref(), &[]);
    let tx_hashes = payments
        .each_ref()
        .map(|payment| payment.tx_hash(TEST_NETWORK));

    // Three empty blocks of the chain, and one payment of the block that lost.
    tick_proven(&mut node, NOW);
    assert_eq!(
        node.storage().prune_leftover(),
        Some(PruneLeftover {
            block_hash: lost_block.hash(),
            first_position: 1,
            listed: payments[1..]
                .iter()
                .map(|payment| TxListEntry::of_transaction(payment, TEST_NETWORK))
                .collect(),
        })
    );
    assert_eq!(counts(&node.metrics().prune), (1, 4, 1, 1, 1));

    let mut node = restarted(node, config);
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false, true, true]
    );
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().prune_leftover(), None);
    assert_eq!(
        tx_hashes.map(|tx_hash| node.storage().has_tx(tx_hash)),
        [false; 3]
    );
    assert_eq!(counts(&node.metrics().prune), (1, 0, 2, 0, 1));
}

#[test]
fn a_branch_on_a_pruned_side_block_is_refused() {
    let payment = transaction(1, 0, 2, 2, 100);
    let (mut node, peer, lost_block, branch) =
        node_after_a_lost_fork(pruning_config(Retention::pruned(2)), &[&payment], &[]);
    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);

    let on_lost = blocks_on(
        lost_block.hash(),
        21,
        1,
        &[true, false, false, false, false],
    );
    for fed in &on_lost {
        node.handle_message(peer, Message::BlockAnnounce(fed.block.clone()), NOW);
        assert_eq!(messages_to(&node.drain_actions(), peer), []);
    }
    let tip = on_lost[4].block.hash();
    assert!(node.chain().get(tip).unwrap().total_work > node.head().total_work);
    assert!(node.pending().is_empty());
    assert_eq!(node.head().hash, branch[4].hash());
    // The fork that made the node's chain is the only one it reverted a block for.
    assert_eq!(node.metrics().blocks_disconnected, 1);
    let config = node.config().clone();
    let mut node = restarted(node, config);
    assert_eq!(node.head().hash, branch[4].hash());
    tick_proven(&mut node, NOW);
    assert_eq!(node.metrics().blocks_disconnected, 0);
}

#[test]
fn a_pending_block_keeps_a_payment_that_only_a_pruned_side_block_held() {
    let (stored, awaited) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 1, 100));
    let (node, _, lost_block, branch) =
        node_after_a_lost_fork(pruning_config(Retention::pruned(2)), &[&stored], &[]);
    // Started again, the node has the payment in the block that lost alone.
    let config = node.config().clone();
    let mut node = restarted(node, config);
    assert!(node.pool().is_empty());
    let peer = pool_peer(&mut node, 1);
    let next = block_on(branch[4].hash(), &[&stored, &awaited], 6);
    node.handle_message(peer, Message::BlockAnnounce(next.clone()), NOW);
    let entry = TxListEntry::of_transaction(&stored, TEST_NETWORK);
    assert!(!node.pending().awaits(&entry));
    assert_eq!(node.pending().held_copy(&entry), None);

    tick_proven(&mut node, NOW);
    assert_eq!(node.storage().block_txs(lost_block.hash()), None);
    assert!(!node.storage().has_entry(&entry));
    assert_eq!(node.pending().held_copy(&entry), Some(&stored));

    // The block becomes the head once the other payment arrives, and stores both.
    node.handle_message(peer, txs_reply(&[&awaited]), NOW);
    assert_eq!(node.head().hash, next.hash());
    assert_eq!(node.storage().listed_tx(&entry), Some(stored));
    assert_eq!(node.pending().held_bytes(), 0);
}

#[test]
fn a_pending_block_is_forgotten_and_fetched_again_when_its_proven_entry_is_pruned() {
    let (proven, awaited) = (transaction(1, 0, 2, 2, 100), transaction(2, 0, 2, 1, 100));
    let (mut node, _, lost_block, branch) =
        node_after_a_lost_fork(pruning_config(Retention::pruned(2)), &[&proven], &[]);
    // The storage of a node that replaced proven signatures and now prunes: the payment is in
    // the block that lost alone, with no signature.
    let entry = TxListEntry::of_transaction(&proven, TEST_NETWORK);
    node.storage.write(vec![WriteOp::MarkProven {
        entry: entry.clone(),
        after: lost_block.header.parent_hash,
    }]);
    let config = node.config().clone();
    let mut node = restarted(node, config);
    let peer = pool_peer(&mut node, 1);
    let next = block_on(branch[4].hash(), &[&proven, &awaited], 6);
    node.handle_message(peer, Message::BlockAnnounce(next.clone()), NOW);
    assert!(node.pending().contains(next.hash()));
    assert!(!node.pending().awaits(&entry));

    tick_proven(&mut node, NOW);
    assert!(!node.storage().has_entry(&entry));
    assert!(node.pending().is_empty());

    // Announced again, the block misses both payments and is stored once they arrive.
    node.handle_message(peer, Message::BlockAnnounce(next.clone()), NOW);
    assert!(node.pending().awaits(&entry));
    node.handle_message(peer, txs_reply(&[&proven, &awaited]), NOW);
    assert_eq!(node.head().hash, next.hash());
    assert_eq!(node.storage().listed_tx(&entry), Some(proven));
}

#[test]
fn a_window_decides_the_same_whether_or_not_its_side_blocks_were_pruned() {
    let run = |retention| {
        let mut config = finality_config();
        config.retention = retention;
        let mut node = node_with(config);
        let genesis = node.head().hash;
        let peer = PeerId(1);
        connect_with_work(&mut node, 1, true, Work::from(100));
        let synced = blocks_on(genesis, 1, 0, &[false; 6]);
        let relayed: Vec<RelayedBlock> = synced.iter().map(|fed| fed.block.clone()).collect();
        let headers = synced
            .iter()
            .map(|fed| with_aux_pow(fed.block.header))
            .collect();
        node.handle_message(peer, Message::Headers(headers), NOW);
        node.handle_message(peer, tx_hashes_reply(&relayed), NOW);
        assert_eq!(node.head().hash, synced[5].block.hash());
        // A live branch from height 3, stored before the pass reaches it, that never wins.
        let fork: Vec<RelayedBlock> = blocks_on(synced[2].block.hash(), 21, 0, &[false; 3])
            .into_iter()
            .map(|fed| fed.block)
            .collect();
        announce_fork(&mut node, peer, &fork);
        for block in &fork {
            assert_eq!(
                node.chain().get(block.hash()).unwrap().status,
                BlockStatus::Stored
            );
        }
        let live = blocks_on(synced[5].block.hash(), 7, 0, &[false; 4]);
        announce_at(&mut node, peer, &live, NOW + 1);
        let outcomes: Vec<_> = (NOW + 1..NOW + 130)
            .step_by(8)
            .map(|now| {
                tick_proven(&mut node, now);
                (node.head(), node.finality_state().unwrap().clone())
            })
            .collect();
        assert_eq!(outcomes[0].1.decided, genesis);
        assert_eq!(outcomes[outcomes.len() - 1].1.decided, live[3].block.hash());
        let lists = fork
            .iter()
            .map(|block| node.storage().block_txs(block.hash()).is_some())
            .collect::<Vec<bool>>();
        (outcomes, lists)
    };
    let (pruned_outcomes, pruned_lists) = run(Retention::pruned(2));
    let (outcomes, lists) = run(Retention::full_archive());
    assert_eq!(pruned_lists, [false; 3]);
    assert_eq!(lists, [true; 3]);
    assert_eq!(pruned_outcomes, outcomes);
}

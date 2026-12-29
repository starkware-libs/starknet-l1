use std::collections::BTreeSet;
use std::ops::Range;

use proptest::prelude::*;

use starknet_pq_ledger_core::MAX_TXS_PER_BLOCK;

use super::test_support::{StoredChain, keeping_every_body, tx_hash_at};
use super::*;
use crate::duration_counts::DurationCounts;
use crate::hash::TxHash;
use crate::storage::BlockTx;
use crate::transaction::test_support::transaction;
use crate::tx_list_entry::test_support::entry_of_hash;

/// A retention that keeps the undo records of `undo` blocks and the bodies of `bodies`, each
/// signature for as long as its body.
fn keeping(undo: u64, bodies: u64) -> Retention {
    let bodies = BlocksKept::Newest(bodies);
    Retention::new(bodies, BlocksKept::Newest(undo), bodies, 0).unwrap()
}

/// The writes that prune the block of `chain` at `height` in one batch: of its undo record if
/// `undo`, and of its list if `list`, with the entry and the body of each of `txs`.
fn prune_block(
    chain: &StoredChain,
    height: usize,
    undo: bool,
    list: bool,
    txs: Vec<TxHash>,
) -> Vec<WriteOp> {
    let mut ops = vec![WriteOp::PruneBlock {
        block_hash: chain.blocks[height],
        undo,
        list,
    }];
    if list && !chain.txs[height].is_empty() {
        ops.push(prune_txs(chain, height, 0..chain.txs[height].len(), txs));
    }
    ops
}

/// The write that prunes the block of `chain` at `height` of the entries of its list at
/// `positions`, with the entry and the body of each of `txs`.
fn prune_txs(
    chain: &StoredChain,
    height: usize,
    positions: Range<usize>,
    txs: Vec<TxHash>,
) -> WriteOp {
    WriteOp::PruneTxs {
        block_hash: chain.blocks[height],
        first_position: u32::try_from(positions.start).unwrap(),
        listed: chain.txs[height][positions].to_vec(),
        entries: txs.iter().copied().map(entry_of_hash).collect(),
        bodies: txs,
    }
}

/// The write of what a batch leaves of the block of `chain` at `height`: the entries of its
/// list from `first_position` on, or nothing with `None`.
fn set_leftover(chain: &StoredChain, height: usize, first_position: Option<usize>) -> WriteOp {
    WriteOp::SetPruneLeftover {
        leftover: first_position.map(|first_position| PruneLeftover {
            block_hash: chain.blocks[height],
            first_position: u32::try_from(first_position).unwrap(),
            listed: entries_of(&chain.txs[height][first_position..]),
        }),
    }
}

/// The entries a block of a [`StoredChain`] lists `tx_hashes` with.
fn entries_of(tx_hashes: &[TxHash]) -> Vec<TxListEntry> {
    tx_hashes.iter().copied().map(entry_of_hash).collect()
}

fn set_floors(undo: u64, bodies: u64) -> WriteOp {
    WriteOp::SetPruneFloors {
        floors: floors(undo, bodies),
    }
}

/// The floors of a pass that is in no range.
fn floors(undo: u64, bodies: u64) -> PruneFloors {
    PruneFloors {
        undo: Height(undo),
        bodies: Height(bodies),
        bodies_end: Height(bodies),
    }
}

/// A bound no batch reaches: the batch takes everything that may go.
const UNBOUNDED: usize = usize::MAX;

/// Plans one batch for the head of `chain`, given no side block, and writes it.
fn prune(chain: &mut StoredChain, retention: &Retention, max_txs: usize) -> PrunePlan {
    prune_with(chain, &mut Vec::new(), retention, max_txs)
}

/// Plans one batch for the head of `chain`, given `side_blocks`, and writes it. The side blocks
/// it was over leave `side_blocks`.
fn prune_with(
    chain: &mut StoredChain,
    side_blocks: &mut Vec<(Height, BlockHash)>,
    retention: &Retention,
    max_txs: usize,
) -> PrunePlan {
    let plan = prune_plan(
        &chain.storage,
        retention,
        chain.head_height(),
        None,
        side_blocks.iter().copied(),
        max_txs,
    );
    chain.storage.write(plan.ops.clone());
    side_blocks.drain(..plan.num_side_blocks);
    plan
}

#[test]
fn nothing_is_planned_while_only_genesis_is_below_the_blocks_kept() {
    // Three blocks kept under a head at 3 are heights 1 to 3.
    let chain = StoredChain::new(&[1, 1, 1]);
    assert_eq!(
        prune_plan(
            &chain.storage,
            &Retention::pruned(3),
            Height(3),
            None,
            [],
            UNBOUNDED
        ),
        PrunePlan::default()
    );
    let genesis_alone = StoredChain::new(&[]);
    assert_eq!(
        prune_plan(
            &genesis_alone.storage,
            &keeping(0, 0),
            Height(0),
            None,
            [],
            UNBOUNDED
        ),
        PrunePlan::default()
    );
}

#[test]
fn exactly_the_blocks_below_the_cut_off_are_planned_and_deleted() {
    let mut chain = StoredChain::new(&[2, 1, 2, 1, 2, 1]);
    // Under a head at 6, three blocks kept are heights 4 to 6.
    let plan = prune(&mut chain, &Retention::pruned(3), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, true, true, chain.txs[1].clone()),
                prune_block(&chain, 2, true, true, chain.txs[2].clone()),
                prune_block(&chain, 3, true, true, chain.txs[3].clone()),
                vec![set_floors(4, 4)],
            ]
            .concat(),
            num_blocks: 3,
            num_txs: 5,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );

    assert_eq!(chain.heights_with_undo(), [4, 5, 6]);
    assert_eq!(chain.heights_with_list(), [4, 5, 6]);
    assert_eq!(chain.txs_with_row(), chain.txs_at(4..=6));
    assert_eq!(chain.txs_indexed_in_their_block(), chain.txs_at(4..=6));
    assert_eq!(chain.storage.prune_floors(), floors(4, 4));
    // Every header stays, and the current chain with it, genesis and its empty list included.
    for (height, block_hash) in (0u64..).zip(&chain.blocks) {
        assert_eq!(
            chain
                .storage
                .header(*block_hash)
                .map(|stored| stored.height),
            Some(Height(height))
        );
        assert_eq!(
            chain.storage.main_chain_at(Height(height)),
            Some(*block_hash)
        );
    }
    assert_eq!(chain.storage.block_txs(chain.blocks[0]), Some(vec![]));
}

#[test]
fn nothing_goes_from_the_first_undecided_block_up() {
    let mut chain = StoredChain::new(&[1; 6]);
    // Under a head at 6, two blocks kept are heights 5 and 6, and the finality windows have
    // decided no block above height 2.
    let mut prune_undecided = |first_undecided| {
        let plan = prune_plan(
            &chain.storage,
            &Retention::pruned(2),
            Height(6),
            Some(Height(first_undecided)),
            [],
            UNBOUNDED,
        );
        chain.storage.write(plan.ops);
        assert_eq!(plan.lag_blocks, 0);
        (
            chain.storage.prune_floors(),
            chain.heights_with_undo(),
            chain.heights_with_list(),
        )
    };
    assert_eq!(
        prune_undecided(3),
        (floors(3, 3), vec![3, 4, 5, 6], vec![3, 4, 5, 6])
    );
    // A block below the floors is not one to go back for.
    assert_eq!(
        prune_undecided(1),
        (floors(3, 3), vec![3, 4, 5, 6], vec![3, 4, 5, 6])
    );
    // Past the cut-off of the retention it changes nothing.
    assert_eq!(prune_undecided(6), (floors(5, 5), vec![5, 6], vec![5, 6]));
}

#[test]
fn undo_records_and_bodies_each_go_below_their_own_cut_off() {
    let mut chain = StoredChain::new(&[1; 8]);
    // Under a head at 8: undo records kept from height 7, bodies from height 4.
    let plan = prune(&mut chain, &keeping(2, 5), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, true, true, chain.txs[1].clone()),
                prune_block(&chain, 2, true, true, chain.txs[2].clone()),
                prune_block(&chain, 3, true, true, chain.txs[3].clone()),
                prune_block(&chain, 4, true, false, vec![]),
                prune_block(&chain, 5, true, false, vec![]),
                prune_block(&chain, 6, true, false, vec![]),
                vec![set_floors(7, 4)],
            ]
            .concat(),
            num_blocks: 6,
            num_txs: 3,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
    assert_eq!(chain.heights_with_undo(), [7, 8]);
    assert_eq!(chain.heights_with_list(), [4, 5, 6, 7, 8]);
    assert_eq!(chain.txs_with_row(), chain.txs_at(4..=8));
    assert_eq!(chain.txs_indexed_in_their_block(), chain.txs_at(4..=8));
}

#[test]
fn a_retention_that_keeps_every_body_deletes_undo_records_alone() {
    let mut chain = StoredChain::new(&[1; 5]);
    let plan = prune(&mut chain, &keeping_every_body(2), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, true, false, vec![]),
                prune_block(&chain, 2, true, false, vec![]),
                prune_block(&chain, 3, true, false, vec![]),
                vec![set_floors(4, 1)],
            ]
            .concat(),
            num_blocks: 3,
            num_txs: 0,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
    assert_eq!(chain.heights_with_undo(), [4, 5]);
    assert_eq!(chain.heights_with_list(), [1, 2, 3, 4, 5]);
    assert_eq!(chain.txs_with_row(), chain.txs_at(1..=5));
}

#[test]
fn a_floor_at_its_end_is_left_and_the_lag_counts_only_the_blocks_left_to_prune() {
    let mut chain = StoredChain::new(&[1; 8]);
    // The node kept every body first: its undo records are gone below height 7, no body is.
    prune(&mut chain, &keeping_every_body(2), UNBOUNDED);
    assert_eq!(chain.storage.prune_floors(), floors(7, 1));

    // It now keeps four blocks of each kind: bodies go below height 5, and the undo records
    // below it are gone already, far past where the bodies' floor is.
    let plan = prune(&mut chain, &keeping(4, 4), 1);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, false, true, chain.txs[1].clone()),
                vec![set_floors(7, 2)],
            ]
            .concat(),
            num_blocks: 1,
            num_txs: 1,
            // Heights 2, 3 and 4: not the heights up to the undo records' floor.
            lag_blocks: 3,
            num_side_blocks: 0,
        }
    );
    let lags: Vec<u64> = (0..3)
        .map(|_| prune(&mut chain, &keeping(4, 4), 1).lag_blocks)
        .collect();
    assert_eq!(lags, [2, 1, 0]);
    assert_eq!(chain.storage.prune_floors(), floors(7, 5));
    assert_eq!(chain.heights_with_list(), [5, 6, 7, 8]);
    assert_eq!(prune(&mut chain, &keeping(4, 4), 1), PrunePlan::default());
}

#[test]
fn a_batch_steps_over_the_heights_between_its_two_stretches() {
    // A head a quintillion blocks up, whose undo records are gone up to the two blocks kept,
    // on a node that deleted no body yet and now keeps those of all blocks but two.
    const HEAD: u64 = 1_000_000_000_000_000_000;
    let mut chain = StoredChain::new(&[1; 3]);
    chain.storage.write(vec![set_floors(HEAD - 1, 1)]);

    // The batch has budget left after heights 1 and 2. One that went on height by height to
    // the undo records' floor would not return.
    let plan = prune_plan(
        &chain.storage,
        &keeping(2, HEAD - 2),
        Height(HEAD),
        None,
        [],
        UNBOUNDED,
    );
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, false, true, chain.txs[1].clone()),
                prune_block(&chain, 2, false, true, chain.txs[2].clone()),
                vec![set_floors(HEAD - 1, 3)],
            ]
            .concat(),
            num_blocks: 2,
            num_txs: 2,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
}

#[test]
fn a_batch_goes_on_at_the_later_stretch_after_the_heights_between_the_two() {
    let mut chain = StoredChain::new(&[1; 8]);
    // The node kept every body first: its undo records are gone below height 7, no body is.
    prune(&mut chain, &keeping_every_body(2), UNBOUNDED);
    assert_eq!(chain.storage.prune_floors(), floors(7, 1));

    // It now keeps the undo record of the head alone and four bodies: the bodies of heights 1
    // to 4 go, nothing at heights 5 and 6, and the undo record of height 7.
    let plan = prune(&mut chain, &keeping(1, 4), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, false, true, chain.txs[1].clone()),
                prune_block(&chain, 2, false, true, chain.txs[2].clone()),
                prune_block(&chain, 3, false, true, chain.txs[3].clone()),
                prune_block(&chain, 4, false, true, chain.txs[4].clone()),
                prune_block(&chain, 7, true, false, Vec::new()),
                vec![set_floors(8, 5)],
            ]
            .concat(),
            num_blocks: 5,
            num_txs: 4,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
}

#[test]
fn bodies_wait_for_a_proof_and_undo_records_do_not() {
    // Under a head at 6, two blocks kept are heights 5 and 6. A side block goes with the undo
    // records, and leaves the row it shares.
    let mut chain = StoredChain::unproven(&[1; 6]);
    let side_block = chain.put_side_block(&[tx_hash_at(1, 0)], 0);
    let mut side_blocks = vec![(Height(1), side_block)];
    let retention = Retention::pruned(2);
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, UNBOUNDED);
    assert_eq!((plan.num_blocks, plan.num_txs, plan.lag_blocks), (5, 0, 0));
    assert_eq!(chain.storage.prune_floors(), floors(5, 1));
    assert_eq!(chain.heights_with_undo(), [5, 6]);
    assert_eq!(chain.heights_with_list(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(chain.txs_with_row(), chain.txs_at(1..=6));
    assert_eq!(chain.storage.block_txs(side_block), None);
    assert_eq!(side_blocks, []);

    // Blocks 1 to 3 are proven: their bodies go, and block 4's stays.
    chain.prove([1, 3]);
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, UNBOUNDED);
    assert_eq!((plan.num_blocks, plan.num_txs, plan.lag_blocks), (3, 3, 0));
    assert_eq!(chain.storage.prune_floors(), floors(5, 4));
    assert_eq!(chain.heights_with_list(), [4, 5, 6]);
    assert_eq!(chain.txs_with_row(), chain.txs_at(4..=6));
}

#[test]
fn the_bodies_of_a_range_go_once_its_last_block_may() {
    // Ranges over heights 1 and 2, and 3 to 5.
    let mut chain = StoredChain::unproven(&[1; 8]);
    chain.prove([2, 5]);
    // Four blocks kept are heights 5 to 8: the second range's last block stays, so all of the
    // range does.
    let plan = prune(&mut chain, &Retention::pruned(4), UNBOUNDED);
    assert_eq!(plan.lag_blocks, 0);
    assert_eq!(chain.storage.prune_floors(), floors(5, 3));
    assert_eq!(chain.heights_with_list(), [3, 4, 5, 6, 7, 8]);
    // So it does where the finality windows have not decided its last block.
    let undecided = prune_plan(
        &chain.storage,
        &Retention::pruned(3),
        Height(8),
        Some(Height(5)),
        [],
        UNBOUNDED,
    );
    assert_eq!(undecided, PrunePlan::default());

    let plan = prune(&mut chain, &Retention::pruned(3), UNBOUNDED);
    assert_eq!(plan.lag_blocks, 0);
    assert_eq!(chain.storage.prune_floors(), floors(6, 6));
    assert_eq!(chain.heights_with_list(), [6, 7, 8]);
}

#[test]
fn a_pass_stopped_inside_a_range_goes_through_it_whatever_the_node_keeps_by_then() {
    // Ranges over heights 1 to 3, 4 and 5; under a head at 7, heights 1 to 5 may go.
    let mut chain = StoredChain::unproven(&[1; 7]);
    chain.prove([3, 4, 5]);
    let in_a_range = |bodies| PruneFloors {
        bodies: Height(bodies),
        ..floors(6, 4)
    };
    let plan = prune(&mut chain, &keeping_every_body(2), UNBOUNDED);
    assert_eq!((plan.num_blocks, plan.lag_blocks), (5, 0));
    // The batch looks at the first range alone, which is enough for it.
    let plan = prune(&mut chain, &Retention::pruned(2), 1);
    assert_eq!((plan.num_blocks, plan.lag_blocks), (1, 4));
    assert_eq!(chain.storage.prune_floors(), in_a_range(2));

    // The node now keeps more blocks: the range it is in still goes, and no other.
    let plan = prune(&mut chain, &Retention::pruned(6), 1);
    assert_eq!((plan.num_blocks, plan.lag_blocks), (1, 1));
    assert_eq!(chain.storage.prune_floors(), in_a_range(3));
    let plan = prune(&mut chain, &Retention::pruned(6), UNBOUNDED);
    assert_eq!((plan.num_blocks, plan.lag_blocks), (1, 0));
    assert_eq!(chain.storage.prune_floors(), floors(6, 4));
    assert_eq!(chain.heights_with_list(), [4, 5, 6, 7]);
}

#[test]
fn a_batch_that_its_range_or_undo_records_fill_starts_no_other_range() {
    // Ranges over heights 1 and 2, 3, and 4, each block with three transactions; under a head
    // at 6, heights 1 to 4 may go. A batch of one block's transactions goes over one block.
    let mut chain = StoredChain::unproven(&[3; 6]);
    chain.prove([2, 3, 4]);
    for (bodies, bodies_end) in [(2, 3), (3, 3), (4, 4), (5, 5)] {
        prune(&mut chain, &Retention::pruned(2), 3);
        assert_eq!(
            chain.storage.prune_floors(),
            PruneFloors {
                bodies_end: Height(bodies_end),
                ..floors(bodies, bodies)
            }
        );
    }

    // Nor does one that undo records below the next range fill.
    let mut chain = StoredChain::unproven(&[3; 6]);
    chain.prove([1, 2]);
    chain.storage.write(vec![set_floors(1, 2)]);
    prune(&mut chain, &Retention::pruned(2), 1);
    assert_eq!(chain.storage.prune_floors(), floors(2, 2));
}

#[test]
fn a_batch_takes_no_more_transactions_than_its_bound_and_may_stop_inside_a_block() {
    // Heights 1 to 8 may go, each with two transactions. What one batch of `max_txs` plans:
    // blocks, transactions, lag, floors, and how many transactions it left of its last block.
    let batch = |max_txs| {
        let mut chain = StoredChain::new(&[2; 10]);
        let plan = prune(&mut chain, &Retention::pruned(2), max_txs);
        (
            plan.num_blocks,
            plan.num_txs,
            plan.lag_blocks,
            chain.storage.prune_floors(),
            chain
                .storage
                .prune_leftover()
                .map_or(0, |leftover| leftover.listed.len()),
        )
    };
    // The block a batch stops inside is behind the floor, and counts in the lag.
    assert_eq!(batch(1), (1, 1, 8, floors(2, 2), 1));
    assert_eq!(batch(2), (1, 2, 7, floors(2, 2), 0));
    assert_eq!(batch(3), (2, 3, 7, floors(3, 3), 1));
    assert_eq!(batch(16), (8, 16, 0, floors(9, 9), 0));
    assert_eq!(batch(17), (8, 16, 0, floors(9, 9), 0));
    assert_eq!(batch(0), (0, 0, 8, floors(1, 1), 0));
}

#[test]
fn a_block_without_transactions_counts_for_one_in_a_batch() {
    // Heights 1 to 8 may go: their undo records, and lists that are empty.
    let mut chain = StoredChain::new(&[0; 10]);
    let plan = prune(&mut chain, &Retention::pruned(2), 3);
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                prune_block(&chain, 1, true, true, vec![]),
                prune_block(&chain, 2, true, true, vec![]),
                prune_block(&chain, 3, true, true, vec![]),
                vec![set_floors(4, 4)],
            ]
            .concat(),
            num_blocks: 3,
            num_txs: 0,
            lag_blocks: 5,
            num_side_blocks: 0,
        }
    );
    // And so does one that only loses its undo record.
    let mut chain = StoredChain::new(&[4; 10]);
    let plan = prune(&mut chain, &keeping_every_body(2), 3);
    assert_eq!((plan.num_blocks, plan.num_txs, plan.lag_blocks), (3, 0, 5));
    assert_eq!(chain.storage.prune_floors(), floors(4, 1));
}

#[test]
fn the_batches_of_one_block_go_through_its_list_in_order_and_end_where_one_batch_does() {
    // Heights 1 and 2 may go: five transactions, the fourth of which a side block lists, and
    // one.
    let stored_chain = || {
        let mut chain = StoredChain::new(&[5, 1, 1]);
        chain.put_side_block(&[tx_hash_at(1, 3)], 0);
        chain
    };
    let mut chain = stored_chain();
    let retention = Retention::pruned(1);
    let own = chain.txs[1].clone();

    // The first batch takes the block's list and undo record with its first two transactions.
    let expected = PrunePlan {
        ops: vec![
            WriteOp::PruneBlock {
                block_hash: chain.blocks[1],
                undo: true,
                list: true,
            },
            prune_txs(&chain, 1, 0..2, own[0..2].to_vec()),
            set_floors(2, 2),
            set_leftover(&chain, 1, Some(2)),
        ],
        num_blocks: 1,
        num_txs: 2,
        // The block at height 2, and the one the batch stopped inside.
        lag_blocks: 2,
        num_side_blocks: 0,
    };
    assert_eq!(prune(&mut chain, &retention, 2), expected);
    // The block reads as pruned, and what the batch left is whole: each transaction has its
    // row and its place in the block.
    assert_eq!(chain.heights_with_list(), [2, 3]);
    assert_eq!(chain.heights_with_undo(), [2, 3]);
    assert_eq!(
        chain.txs_with_row(),
        [own[2..5].to_vec(), chain.txs_at(2..=3)].concat()
    );
    assert_eq!(
        chain.txs_indexed_in_their_block(),
        [own[2..5].to_vec(), chain.txs_at(2..=3)].concat()
    );

    // The second goes on from the third transaction, and keeps the row the side block reads.
    let expected = PrunePlan {
        ops: vec![
            prune_txs(&chain, 1, 2..4, own[2..3].to_vec()),
            set_leftover(&chain, 1, Some(4)),
        ],
        num_blocks: 0,
        num_txs: 1,
        lag_blocks: 2,
        num_side_blocks: 0,
    };
    assert_eq!(prune(&mut chain, &retention, 2), expected);
    assert_eq!(chain.storage.prune_floors(), floors(2, 2));

    // The third ends the block and, with what its bound still allows, takes the next whole.
    let expected = PrunePlan {
        ops: [
            vec![prune_txs(&chain, 1, 4..5, own[4..5].to_vec())],
            prune_block(&chain, 2, true, true, chain.txs[2].clone()),
            vec![set_floors(3, 3), set_leftover(&chain, 1, None)],
        ]
        .concat(),
        num_blocks: 1,
        num_txs: 2,
        lag_blocks: 0,
        num_side_blocks: 0,
    };
    assert_eq!(prune(&mut chain, &retention, 2), expected);
    assert_eq!(prune(&mut chain, &retention, 2), PrunePlan::default());

    let mut at_once = stored_chain();
    prune(&mut at_once, &retention, UNBOUNDED);
    assert_eq!(chain, at_once);
    assert_eq!(
        chain.txs_with_row(),
        [own[3..4].to_vec(), chain.txs_at(3..=3)].concat()
    );
}

#[test]
fn what_a_batch_left_of_a_block_goes_whatever_the_node_keeps_by_then() {
    let mut chain = StoredChain::new(&[3, 1]);
    prune(&mut chain, &Retention::pruned(1), 1);
    assert_eq!(
        chain
            .storage
            .prune_leftover()
            .map(|leftover| leftover.listed),
        Some(entries_of(&chain.txs[1][1..]))
    );

    // The node now keeps everything: the block's list is gone, so the rest of it goes too.
    let plan = prune(&mut chain, &Retention::full_archive(), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: vec![
                prune_txs(&chain, 1, 1..3, chain.txs[1][1..].to_vec()),
                set_leftover(&chain, 1, None),
            ],
            num_blocks: 0,
            num_txs: 2,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
    assert_eq!(chain.txs_with_row(), chain.txs_at(2..=2));
    assert_eq!(
        prune(&mut chain, &Retention::full_archive(), UNBOUNDED),
        PrunePlan::default()
    );
}

#[test]
fn writing_a_plan_twice_changes_nothing_more() {
    let mut once = StoredChain::new(&[2, 1, 2, 1]);
    let mut twice = StoredChain::new(&[2, 1, 2, 1]);
    let plan = prune(&mut once, &Retention::pruned(2), UNBOUNDED);
    assert_eq!(plan.num_blocks, 2);
    twice.storage.write(plan.ops.clone());
    twice.storage.write(plan.ops);
    assert_eq!(once, twice);
    // And the pass has nothing left to plan.
    assert_eq!(
        prune(&mut once, &Retention::pruned(2), UNBOUNDED),
        PrunePlan::default()
    );
}

#[test]
fn a_transaction_another_block_lists_keeps_its_rows_and_loses_its_index_entry() {
    let mut chain = StoredChain::new(&[2, 1, 1, 1]);
    let (alone, shared) = (tx_hash_at(1, 0), tx_hash_at(1, 1));
    let side_block = chain.put_side_block(&[shared], 0);
    let mut in_both = chain.storage.blocks_including(shared);
    in_both.sort();
    let mut expected = vec![(chain.blocks[1], 1), (side_block, 0)];
    expected.sort();
    assert_eq!(in_both, expected);

    let plan = prune(&mut chain, &Retention::pruned(1), UNBOUNDED);
    assert_eq!(
        plan.ops[..2],
        prune_block(&chain, 1, true, true, vec![alone]),
        "the block's list names both, and only the rows no other block lists go"
    );
    assert_eq!(plan.num_txs, 3);
    assert!(!chain.storage.has_tx(alone));
    assert!(!chain.storage.has_entry(&entry_of_hash(alone)));
    assert!(chain.storage.has_tx(shared));
    assert!(chain.storage.has_entry(&entry_of_hash(shared)));
    assert_eq!(chain.storage.blocks_including(shared), [(side_block, 0)]);
    assert_eq!(chain.storage.blocks_including(alone), []);
    assert_eq!(chain.storage.block_txs(chain.blocks[1]), None);
    // The batch was given no side block: it leaves this one whole.
    assert_eq!(
        chain.storage.block_txs(side_block),
        Some(vec![entry_of_hash(shared)])
    );
}

/// Two blocks list one transaction with other keys when each holds its own signed copy. The
/// pruned block's entry goes, and the body stays for the copy of the block that is left.
#[test]
fn a_transaction_another_block_lists_with_other_keys_loses_its_entry_and_keeps_its_body() {
    let mut chain = StoredChain::new(&[2, 1]);
    let (alone, copied) = (tx_hash_at(1, 0), tx_hash_at(1, 1));
    let other_copy = transaction(1, 0, 5, 2, 10);
    let side_block = chain.put_side_block_of(
        Height(1),
        vec![BlockTx::Signed {
            tx_hash: copied,
            transaction: other_copy.clone(),
        }],
        0,
    );
    let [other_entry] = chain
        .storage
        .block_txs(side_block)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(other_entry.tx_hash, copied);
    assert_eq!(other_entry.keys, other_copy.authorization.signers());
    let body = chain.storage.tx_body(copied).unwrap();

    let plan = prune(&mut chain, &Retention::pruned(1), UNBOUNDED);
    assert_eq!(
        plan,
        PrunePlan {
            ops: vec![
                WriteOp::PruneBlock {
                    block_hash: chain.blocks[1],
                    undo: true,
                    list: true,
                },
                WriteOp::PruneTxs {
                    block_hash: chain.blocks[1],
                    first_position: 0,
                    listed: vec![alone, copied],
                    entries: entries_of(&[alone, copied]),
                    bodies: vec![alone],
                },
                set_floors(2, 2),
            ],
            num_blocks: 1,
            num_txs: 1,
            lag_blocks: 0,
            num_side_blocks: 0,
        }
    );
    assert!(!chain.storage.has_entry(&entry_of_hash(copied)));
    assert!(chain.storage.has_entry(&other_entry));
    assert_eq!(chain.storage.tx_body(copied), Some(body.clone()));
    // The chain's transactions have the body of this copy.
    assert_eq!(body, other_copy.body);
    assert_eq!(chain.storage.listed_tx(&other_entry), Some(other_copy));
    assert_eq!(chain.storage.blocks_including(copied), [(side_block, 0)]);
}

/// A block that lost a fork lists what the block that won at its height does: the planner
/// reads its list once for the batch, and every row both list stays.
#[test]
fn a_side_block_of_many_shared_transactions_keeps_them_all() {
    let mut chain = StoredChain::new(&[4, 1]);
    let shared = chain.txs[1][1..].to_vec();
    let side_block = chain.put_side_block(&shared, 0);

    let plan = prune(&mut chain, &Retention::pruned(1), UNBOUNDED);
    assert_eq!(
        plan.ops[..2],
        prune_block(&chain, 1, true, true, vec![tx_hash_at(1, 0)])
    );
    assert_eq!(plan.num_txs, 1);
    assert_eq!(
        chain.storage.block_txs(side_block),
        Some(entries_of(&shared))
    );
    for (position, tx_hash) in (0u32..).zip(&shared) {
        assert!(chain.storage.has_entry(&entry_of_hash(*tx_hash)));
        assert!(chain.storage.tx_body(*tx_hash).is_some());
        assert_eq!(
            chain.storage.blocks_including(*tx_hash),
            [(side_block, position)]
        );
    }
}

#[test]
#[should_panic(expected = "another stored block that lists a pruned transaction has its list")]
fn another_block_that_lists_a_pruned_transaction_without_its_list_panics() {
    let mut chain = StoredChain::new(&[1, 1]);
    let side_block = chain.put_side_block(&[tx_hash_at(1, 0)], 0);
    // The side block's list goes and its index entry stays: no write of the pass does that.
    chain.storage.write(vec![WriteOp::PruneBlock {
        block_hash: side_block,
        undo: false,
        list: true,
    }]);
    prune_plan(
        &chain.storage,
        &Retention::pruned(1),
        Height(2),
        None,
        [],
        UNBOUNDED,
    );
}

/// The write that takes from `block_hash` all of `listed`, of which the rows of `gone` go.
fn prune_side_txs(block_hash: BlockHash, listed: &[TxHash], gone: &[TxHash]) -> WriteOp {
    WriteOp::PruneTxs {
        block_hash,
        first_position: 0,
        listed: listed.to_vec(),
        entries: entries_of(gone),
        bodies: gone.to_vec(),
    }
}

#[test]
fn a_side_block_below_both_floors_goes_with_the_rows_it_shares() {
    // Heights 1 and 2 may go. The first side block lists a transaction of each, and one of
    // height 3, which stays; the second shares its own with the first.
    let mut chain = StoredChain::new(&[1, 1, 1]);
    let [low, middle, kept] = [1, 2, 3].map(|height| tx_hash_at(height, 0));
    let first_side = chain.put_side_block(&[low, middle, kept], 0);
    let second_side = chain.put_side_block(&[middle], 1);
    let mut side_blocks = vec![(Height(1), first_side), (Height(1), second_side)];

    let plan = prune_with(
        &mut chain,
        &mut side_blocks,
        &Retention::pruned(1),
        UNBOUNDED,
    );
    let prune_list = |block_hash| WriteOp::PruneBlock {
        block_hash,
        undo: false,
        list: true,
    };
    assert_eq!(
        plan,
        PrunePlan {
            ops: [
                // Each row goes with the last block of the batch that lists it.
                prune_block(&chain, 1, true, true, vec![]),
                prune_block(&chain, 2, true, true, vec![]),
                vec![
                    set_floors(3, 3),
                    prune_list(first_side),
                    prune_side_txs(first_side, &[low, middle, kept], &[low]),
                    prune_list(second_side),
                    prune_side_txs(second_side, &[middle], &[middle]),
                ],
            ]
            .concat(),
            num_blocks: 4,
            num_txs: 2,
            lag_blocks: 0,
            num_side_blocks: 2,
        }
    );
    assert_eq!(chain.txs_with_row(), [kept]);
    for side_block in [first_side, second_side] {
        assert_eq!(chain.storage.block_txs(side_block), None);
        assert!(chain.storage.header(side_block).is_some());
    }
    assert_eq!(chain.storage.blocks_including(low), []);
    assert_eq!(chain.storage.blocks_including(middle), []);
    assert_eq!(chain.storage.blocks_including(kept), [(chain.blocks[3], 0)]);
}

#[test]
fn a_side_block_below_the_undo_floor_goes_while_the_bodies_of_the_chain_stay() {
    // Every undo record below the head goes, and no body: the row the side block shares stays.
    for retention in [keeping(1, 3), keeping_every_body(1)] {
        let mut chain = StoredChain::new(&[1, 1, 1]);
        let shared = tx_hash_at(1, 0);
        let side_block = chain.put_side_block(&[shared], 0);
        let mut side_blocks = vec![(Height(1), side_block)];
        let plan = prune_with(&mut chain, &mut side_blocks, &retention, UNBOUNDED);
        assert_eq!(
            (plan.num_blocks, plan.num_txs, plan.num_side_blocks),
            (3, 0, 1)
        );
        assert_eq!(plan.lag_blocks, 0);
        assert_eq!(chain.storage.prune_floors(), floors(3, 1));
        assert_eq!(side_blocks, []);
        assert_eq!(chain.storage.block_txs(side_block), None);
        assert_eq!(chain.heights_with_list(), [1, 2, 3]);
        assert_eq!(chain.txs_with_row(), chain.txs_at(1..=3));
        assert_eq!(
            chain.storage.blocks_including(shared),
            [(chain.blocks[1], 0)]
        );
    }
}

#[test]
fn a_side_block_at_the_undo_floor_stays() {
    // Three undo records kept under a head at 3 are heights 1 to 3.
    let mut chain = StoredChain::new(&[1, 1, 1]);
    let side_block = chain.put_side_block(&[tx_hash_at(1, 0)], 0);
    let mut side_blocks = vec![(Height(1), side_block)];
    let plan = prune_with(
        &mut chain,
        &mut side_blocks,
        &keeping_every_body(3),
        UNBOUNDED,
    );
    assert_eq!(plan, PrunePlan::default());
    assert_eq!(side_blocks, [(Height(1), side_block)]);
    assert_eq!(
        chain.storage.block_txs(side_block),
        Some(entries_of(&[tx_hash_at(1, 0)]))
    );
}

#[test]
fn a_side_block_a_batch_leaves_below_the_undo_floor_is_in_the_lag_until_the_next() {
    let mut chain = StoredChain::new(&[1, 1, 1]);
    let side_block = chain.put_side_block(&[tx_hash_at(1, 0)], 0);
    let mut side_blocks = vec![(Height(1), side_block)];
    let retention = keeping_every_body(1);
    // The undo records of heights 1 and 2 take the whole batch.
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, 2);
    assert_eq!((plan.num_side_blocks, plan.lag_blocks), (0, 1));
    assert_eq!(chain.storage.prune_floors(), floors(3, 1));

    // The next deletes the side block alone and moves no floor.
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, 2);
    assert_eq!(
        plan,
        PrunePlan {
            ops: vec![
                WriteOp::PruneBlock {
                    block_hash: side_block,
                    undo: false,
                    list: true,
                },
                prune_side_txs(side_block, &[tx_hash_at(1, 0)], &[]),
            ],
            num_blocks: 1,
            num_txs: 0,
            lag_blocks: 0,
            num_side_blocks: 1,
        }
    );
}

#[test]
fn a_side_block_the_undo_floor_has_yet_to_pass_is_in_the_lag_when_it_may_go() {
    // The undo records of heights 1 and 2 may go, and so may the side block at height 2. The one
    // at height 3 stays with the head.
    let mut chain = StoredChain::new(&[1, 1, 1]);
    let side_block = chain.put_side_block_at(Height(2), &[tx_hash_at(2, 0)], 0);
    let kept_side_block = chain.put_side_block_at(Height(3), &[tx_hash_at(3, 0)], 1);
    let mut side_blocks = vec![(Height(2), side_block), (Height(3), kept_side_block)];
    for (expected_undo_floor, expected_side_blocks, expected_lag) in
        [(2, 0, 2), (3, 0, 1), (3, 1, 0)]
    {
        let plan = prune_with(&mut chain, &mut side_blocks, &keeping_every_body(1), 1);
        assert_eq!(chain.storage.prune_floors(), floors(expected_undo_floor, 1));
        assert_eq!(
            (plan.num_blocks, plan.num_side_blocks, plan.lag_blocks),
            (1, expected_side_blocks, expected_lag)
        );
    }
    assert_eq!(chain.storage.block_txs(side_block), None);
    assert_eq!(side_blocks, [(Height(3), kept_side_block)]);
    assert_eq!(
        chain.storage.block_txs(kept_side_block),
        Some(entries_of(&[tx_hash_at(3, 0)]))
    );
}

#[test]
fn a_side_block_stays_above_the_undo_floor_where_the_bodies_floor_is_past_it() {
    // A batch stops inside the range of blocks 2 to 4, and the node then keeps more blocks: the
    // bodies go through the end of the range, and the undo records stay where they are.
    let mut chain = StoredChain::unproven(&[1; 7]);
    chain.prove([1, 4]);
    let gone_side_block = chain.put_side_block_at(Height(2), &[], 0);
    let kept_side_block = chain.put_side_block_at(Height(3), &[tx_hash_at(3, 0)], 1);
    let mut side_blocks = vec![(Height(2), gone_side_block), (Height(3), kept_side_block)];
    prune_with(&mut chain, &mut side_blocks, &Retention::pruned(2), 2);
    let plan = prune_with(
        &mut chain,
        &mut side_blocks,
        &Retention::pruned(6),
        UNBOUNDED,
    );
    assert_eq!(chain.storage.prune_floors(), floors(3, 5));
    assert_eq!((plan.num_side_blocks, plan.lag_blocks), (1, 0));
    assert_eq!(chain.storage.block_txs(gone_side_block), None);
    assert_eq!(side_blocks, [(Height(3), kept_side_block)]);
    assert_eq!(
        chain.storage.block_txs(kept_side_block),
        Some(entries_of(&[tx_hash_at(3, 0)]))
    );
}

#[test]
fn a_batch_may_stop_inside_a_side_block_and_takes_one_pruned_already_for_one() {
    let mut chain = StoredChain::new(&[2, 1]);
    let shared = chain.txs[1].clone();
    let side_block = chain.put_side_block(&shared, 0);
    let mut side_blocks = vec![(Height(1), side_block)];
    let retention = Retention::pruned(1);

    // The first batch takes the block of the chain, and the first transaction of the side block.
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, 3);
    assert_eq!((plan.num_blocks, plan.num_txs, plan.lag_blocks), (2, 1, 1));
    assert_eq!(side_blocks, []);
    assert_eq!(
        chain.storage.prune_leftover(),
        Some(PruneLeftover {
            block_hash: side_block,
            first_position: 1,
            listed: entries_of(&shared[1..]),
        })
    );
    assert!(!chain.storage.has_tx(shared[0]));
    assert!(chain.storage.has_tx(shared[1]));

    // The next, of a node started again, which knows the side block but not that it was over
    // it: the leftover goes, and the side block without its list takes the rest of the batch.
    let empty_side_block = chain.put_side_block(&[], 1);
    side_blocks = vec![(Height(1), side_block), (Height(1), empty_side_block)];
    let plan = prune_with(&mut chain, &mut side_blocks, &retention, 2);
    assert_eq!(
        plan,
        PrunePlan {
            ops: vec![
                WriteOp::PruneTxs {
                    block_hash: side_block,
                    first_position: 1,
                    listed: vec![shared[1]],
                    entries: entries_of(&shared[1..]),
                    bodies: vec![shared[1]],
                },
                WriteOp::SetPruneLeftover { leftover: None },
            ],
            num_blocks: 0,
            num_txs: 1,
            lag_blocks: 1,
            num_side_blocks: 1,
        }
    );
    assert_eq!(side_blocks, [(Height(1), empty_side_block)]);
}

#[test]
fn the_floors_never_go_back() {
    let mut chain = StoredChain::new(&[1; 8]);
    prune(&mut chain, &Retention::pruned(2), UNBOUNDED);
    assert_eq!(chain.storage.prune_floors(), floors(7, 7));

    // A shorter chain, as after a reorg, and a retention that keeps more: both cut-offs are
    // below the floors.
    assert_eq!(
        prune_plan(
            &chain.storage,
            &Retention::pruned(2),
            Height(5),
            None,
            [],
            UNBOUNDED
        ),
        PrunePlan::default()
    );
    assert_eq!(
        prune_plan(
            &chain.storage,
            &Retention::pruned(6),
            Height(8),
            None,
            [],
            UNBOUNDED
        ),
        PrunePlan::default()
    );
    // One more block moves them on by one.
    assert_eq!(
        prune_plan(
            &chain.storage,
            &Retention::pruned(2),
            Height(9),
            None,
            [],
            1
        )
        .ops,
        [
            prune_block(&chain, 7, true, true, chain.txs[7].clone()),
            vec![set_floors(8, 8)],
        ]
        .concat()
    );
}

#[test]
fn the_head_and_genesis_stay_when_no_block_is_kept() {
    let mut chain = StoredChain::new(&[1; 4]);
    let plan = prune(&mut chain, &keeping(0, 0), UNBOUNDED);
    assert_eq!(plan.num_blocks, 3);
    assert_eq!(chain.storage.prune_floors(), floors(4, 4));
    assert_eq!(chain.heights_with_undo(), [4]);
    assert_eq!(chain.heights_with_list(), [4]);
    assert_eq!(chain.txs_with_row(), [tx_hash_at(4, 0)]);
    assert_eq!(chain.storage.block_txs(chain.blocks[0]), Some(vec![]));
    assert!(chain.storage.header(chain.blocks[0]).is_some());
    assert_eq!(
        prune(&mut chain, &keeping(0, 0), UNBOUNDED),
        PrunePlan::default()
    );
}

#[test]
#[should_panic(expected = "at or above the bodies' floor has its list")]
fn a_block_above_the_bodies_floor_without_its_list_panics() {
    let mut chain = StoredChain::new(&[1; 3]);
    // The list goes and the floor stays: no write of the pass does that.
    let ops = prune_block(&chain, 1, false, true, vec![]);
    chain.storage.write(ops);
    prune_plan(
        &chain.storage,
        &Retention::pruned(1),
        Height(3),
        None,
        [],
        UNBOUNDED,
    );
}

/// A retention that keeps few blocks: undo records for up to five, and bodies for up to
/// three more or for ever.
fn small_retention() -> impl Strategy<Value = Retention> {
    (0u64..6, prop::option::of(0u64..4)).prop_map(|(undo, more_bodies)| match more_bodies {
        Some(more_bodies) => keeping(undo, undo + more_bodies),
        None => Retention::new(
            BlocksKept::Newest(undo),
            BlocksKept::Newest(undo),
            BlocksKept::All,
            0,
        )
        .unwrap(),
    })
}

proptest! {
    /// Bounded batches, run until none is left under an earlier head and then under the
    /// head, leave the storage one unbounded batch under the head leaves, whether or not
    /// they stop inside blocks, on the current chain or off it. On the way no batch takes more than its bound, the floors
    /// only move forward, and the lag a batch reports is the number of blocks the batches
    /// after it start, with the one it stopped inside; or more, where a range has several blocks.
    /// The bodies go through the end of a range.
    #[test]
    fn bounded_batches_end_in_the_storage_of_one_unbounded_batch(
        blocks in prop::collection::vec((0usize..6, any::<bool>()), 0..12),
        one_block_ranges in any::<bool>(),
        retention in small_retention(),
        max_txs in 1usize..8,
        earlier_head in any::<prop::sample::Index>(),
        side_block_specs in prop::collection::vec(
            (
                any::<prop::sample::Index>(),
                prop::collection::vec(any::<prop::sample::Index>(), 0..4),
            ),
            0..3,
        ),
    ) {
        // Each block's number of transactions, and the heights ranges end at.
        let num_txs: Vec<usize> = blocks.iter().map(|(num_txs, _)| *num_txs).collect();
        let range_ends: Vec<u64> = (1u64..)
            .zip(&blocks)
            .filter(|(_, (_, ends_range))| one_block_ranges || *ends_range)
            .map(|(height, _)| height)
            .collect();
        let stored_chain = || {
            let mut chain = StoredChain::unproven(&num_txs);
            chain.prove(range_ends.iter().copied());
            let txs: Vec<TxHash> = chain.txs.iter().flatten().copied().collect();
            let mut side_blocks = Vec::new();
            for (salt, (height, shared_txs)) in (0u64..).zip(&side_block_specs) {
                let height = Height(u64::try_from(height.index(num_txs.len().max(1)) + 1).unwrap());
                let shared_txs: BTreeSet<usize> = shared_txs
                    .iter()
                    .filter(|_| !txs.is_empty())
                    .map(|shared_tx| shared_tx.index(txs.len()))
                    .collect();
                let shared_txs: Vec<TxHash> =
                    shared_txs.into_iter().map(|index| txs[index]).collect();
                side_blocks.push((height, chain.put_side_block_at(height, &shared_txs, salt)));
            }
            // The lowest first, as the node gives them.
            side_blocks.sort_by_key(|(height, _)| *height);
            (chain, side_blocks)
        };
        let (mut at_once, mut side_blocks) = stored_chain();
        let plan = prune_with(&mut at_once, &mut side_blocks, &retention, UNBOUNDED);
        prop_assert_eq!(plan.lag_blocks, 0);
        let pruned_floors = at_once.storage.prune_floors();
        prop_assert_eq!(pruned_floors.bodies, pruned_floors.bodies_end);
        let last_pruned = pruned_floors.bodies.0 - 1;
        prop_assert!(last_pruned == 0 || range_ends.contains(&last_pruned));
        // The side blocks go when, and only when, the undo record of the chain's block at their
        // height does.
        let (_, mut kept_side_blocks) = stored_chain();
        kept_side_blocks.retain(|(height, _)| *height >= pruned_floors.undo);
        prop_assert_eq!(&side_blocks, &kept_side_blocks);
        // No row is left but those of the chain's blocks whose bodies stay and of the side
        // blocks that stay.
        let mut kept_txs: BTreeSet<TxHash> = at_once
            .txs
            .iter()
            .skip(usize::try_from(pruned_floors.bodies.0).unwrap())
            .flatten()
            .copied()
            .collect();
        for (_, block_hash) in &kept_side_blocks {
            let listed = at_once.storage.block_txs(*block_hash).unwrap();
            kept_txs.extend(listed.iter().map(|entry| entry.tx_hash));
        }
        let txs_with_row: BTreeSet<TxHash> = at_once.txs_with_row().into_iter().collect();
        prop_assert_eq!(txs_with_row, kept_txs);
        prop_assert_eq!(at_once.storage.prune_leftover(), None);

        let (mut in_batches, mut side_blocks) = stored_chain();
        let head_height = in_batches.head_height();
        let earlier_head_height =
            Height(u64::try_from(earlier_head.index(num_txs.len() + 1)).unwrap());
        // Every batch but the last of a head takes a block or a transaction, so there are no
        // more than this many.
        let num_side_txs: usize =
            side_block_specs.iter().map(|(_, shared_txs)| shared_txs.len()).sum();
        let mut num_batches_left = 2 * (num_txs.iter().sum::<usize>()
            + num_txs.len()
            + num_side_txs
            + side_block_specs.len()
            + 1);
        for head_height in [earlier_head_height, head_height] {
            let mut lag_before: Option<u64> = None;
            loop {
                let floors_before = in_batches.storage.prune_floors();
                let had_leftover = in_batches.storage.prune_leftover().is_some();
                let plan = prune_plan(
                    &in_batches.storage,
                    &retention,
                    head_height,
                    None,
                    side_blocks.iter().copied(),
                    max_txs,
                );
                side_blocks.drain(..plan.num_side_blocks);
                let num_listed: usize = plan
                    .ops
                    .iter()
                    .map(|op| match op {
                        WriteOp::PruneTxs { listed, .. } => listed.len(),
                        _ => 0,
                    })
                    .sum();
                prop_assert!(num_listed <= max_txs);
                prop_assert!(plan.num_txs <= u64::try_from(num_listed).unwrap());
                if plan.ops.is_empty() {
                    prop_assert_eq!(plan, PrunePlan::default());
                    break;
                }
                prop_assert!(num_batches_left > 0, "the batches do not end");
                num_batches_left -= 1;
                in_batches.storage.write(plan.ops);
                // The block a batch stops inside stays in the lag until its last piece.
                let has_leftover = in_batches.storage.prune_leftover().is_some();
                if let Some(lag_before) = lag_before {
                    let lag = plan.num_blocks + plan.lag_blocks + u64::from(had_leftover);
                    let expected_lag = lag_before + u64::from(has_leftover);
                    if one_block_ranges {
                        prop_assert_eq!(lag, expected_lag);
                    } else {
                        prop_assert!(lag <= expected_lag);
                    }
                }
                lag_before = Some(plan.lag_blocks);
                let floors_after = in_batches.storage.prune_floors();
                prop_assert!(floors_after.undo >= floors_before.undo);
                prop_assert!(floors_after.bodies >= floors_before.bodies);
                prop_assert!(floors_after.undo <= head_height.max(Height(1)));
                prop_assert!(floors_after.bodies <= head_height.max(Height(1)));
            }
        }
        prop_assert_eq!(
            in_batches.storage.block_txs(in_batches.blocks[0]),
            Some(vec![])
        );
        prop_assert_eq!(in_batches, at_once);
    }
}

/// A plan of the counts given that writes something, or nothing.
fn plan_of(writes: bool, num_blocks: u64, num_txs: u64, lag_blocks: u64) -> PrunePlan {
    PrunePlan {
        ops: if writes {
            vec![WriteOp::SetPruneLeftover { leftover: None }]
        } else {
            vec![]
        },
        num_blocks,
        num_txs,
        lag_blocks,
        num_side_blocks: 0,
    }
}

#[test]
fn a_batch_that_wrote_nothing_sets_the_lag_and_counts_nothing_else() {
    let mut metrics = PruneMetrics::default();
    metrics.record(&plan_of(false, 0, 0, 9));
    assert_eq!(
        metrics,
        PruneMetrics {
            lag_blocks: 9,
            ..PruneMetrics::default()
        }
    );
}

#[test]
fn each_batch_that_wrote_adds_to_the_counts_and_replaces_the_lag() {
    let mut metrics = PruneMetrics::default();
    metrics.record(&plan_of(true, 2, 5, 7));
    // A batch that only goes on with a block an earlier one started.
    metrics.record(&plan_of(true, 0, 3, 6));
    metrics.record(&plan_of(false, 0, 0, 4));

    assert_eq!(
        metrics,
        PruneMetrics {
            num_batches: 2,
            num_blocks: 2,
            num_txs: 8,
            lag_blocks: 4,
            // The node times its batches, around their write.
            batch_durations: DurationCounts::default(),
        }
    );
}

#[test]
fn a_full_block_goes_in_as_many_batches_as_the_default_bound_needs_and_none_is_larger() {
    // Under a head at 2 that keeps one block, the full block at height 1 may go.
    let stored_chain = || StoredChain::new(&[MAX_TXS_PER_BLOCK, 0]);
    let mut chain = stored_chain();
    let retention = Retention::pruned(1);
    let mut plans = Vec::new();
    loop {
        let plan = prune(&mut chain, &retention, PruneBatchTxs::DEFAULT.get());
        if plan.ops.is_empty() {
            break;
        }
        plans.push(plan);
    }

    assert_eq!(plans.len(), MAX_TXS_PER_BLOCK.div_ceil(PRUNE_TXS_PER_BATCH));
    let bound = u64::try_from(PRUNE_TXS_PER_BATCH).unwrap();
    assert!(plans.iter().all(|plan| plan.num_txs <= bound));
    assert_eq!(
        plans.iter().map(|plan| plan.num_txs).sum::<u64>(),
        u64::try_from(MAX_TXS_PER_BLOCK).unwrap()
    );
    // The block counts once, and is in the lag until its last batch.
    assert_eq!(plans.iter().map(|plan| plan.num_blocks).sum::<u64>(), 1);
    let (last, earlier) = plans.split_last().unwrap();
    assert!(earlier.iter().all(|plan| plan.lag_blocks == 1));
    assert_eq!(last.lag_blocks, 0);

    let mut at_once = stored_chain();
    prune(&mut at_once, &retention, UNBOUNDED);
    assert_eq!(chain, at_once);
    assert_eq!(chain.txs_with_row(), Vec::<TxHash>::new());
}

#[test]
fn the_fewest_transactions_of_a_batch_are_what_full_blocks_add_a_second_rounded_up() {
    assert_eq!(min_prune_batch_txs(4_096, 20), 205);
    assert_eq!(min_prune_batch_txs(4_096, 1), 4_096);
    assert_eq!(min_prune_batch_txs(4_000, 20), 200);
    assert_eq!(min_prune_batch_txs(8, 10), 1);
    assert_eq!(min_prune_batch_txs(8, u64::MAX), 1);
    // A batch takes a transaction at least.
    assert_eq!(min_prune_batch_txs(0, 10), 1);
}

#[test]
fn the_bound_of_a_node_given_none_is_the_default_or_what_full_blocks_add_if_more() {
    assert_eq!(
        PruneBatchTxs::default_for(4_096, 20),
        PruneBatchTxs::DEFAULT
    );
    assert_eq!(PruneBatchTxs::default_for(384, 1), PruneBatchTxs::DEFAULT);
    assert_eq!(PruneBatchTxs::default_for(385, 1).get(), 385);
    assert_eq!(PruneBatchTxs::default_for(4_096, 1).get(), 4_096);
}

#[test]
fn a_batch_bound_below_what_the_chain_adds_a_second_is_refused() {
    assert_eq!(
        PruneBatchTxs::new(205, 4_096, 20).map(PruneBatchTxs::get),
        Ok(205)
    );
    assert_eq!(
        PruneBatchTxs::new(204, 4_096, 20),
        Err(PruneBatchError {
            num_txs: 204,
            min: 205
        })
    );
    assert_eq!(PruneBatchTxs::new(1, 8, 10).map(PruneBatchTxs::get), Ok(1));
    assert_eq!(
        PruneBatchTxs::new(0, 8, 10),
        Err(PruneBatchError { num_txs: 0, min: 1 })
    );
    assert_eq!(
        PruneBatchTxs::new(usize::MAX, 4_096, 20).map(PruneBatchTxs::get),
        Ok(usize::MAX)
    );
    assert_eq!(PruneBatchTxs::DEFAULT.get(), PRUNE_TXS_PER_BATCH);
    assert_eq!(
        PruneBatchError {
            num_txs: 204,
            min: 205
        }
        .to_string(),
        "a pruning batch of 204 transactions is below the 205 that this chain's full blocks \
         add each second"
    );
}

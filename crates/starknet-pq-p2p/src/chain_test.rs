use super::test_support::extend;
use super::*;
use crate::block::test_support::header;
use crate::storage::{MemoryStorage, WriteOp};
use starknet_pq_pow::work::Work;

fn genesis() -> BlockHeader {
    BlockHeader {
        height: Height::GENESIS,
        ..header(BlockHash::default(), 0)
    }
}

fn chain_of(length: u64) -> ChainIndex {
    let mut index = ChainIndex::new(genesis());
    let genesis_hash = index.genesis_hash();
    extend(&mut index, genesis_hash, length, 1, 1, true);
    index
}

#[test]
fn new_index_holds_genesis_as_head() {
    let index = ChainIndex::new(genesis());
    let hash = genesis().hash();
    assert_eq!(index.genesis_hash(), hash);
    assert_eq!(
        index.head(),
        ChainHead {
            hash,
            height: Height::GENESIS,
            total_work: Work::from(2)
        }
    );
    assert!(index.is_on_main_chain(hash));
    assert_eq!(index.locator(), vec![hash]);
    assert_eq!(index.main_chain_at(Height(1)), None);
}

#[test]
fn the_pass_is_given_each_block_off_the_chain_whose_list_was_stored() {
    let mut index = chain_of(2);
    let genesis_hash = index.genesis_hash();
    let given = |index: &ChainIndex| index.unpruned_side_blocks().collect::<Vec<_>>();
    assert_eq!(given(&index), []);

    // Two blocks of a side branch, the lower of which is then marked invalid.
    let [low, high] = extend(&mut index, genesis_hash, 2, 100, 1, false)
        .try_into()
        .unwrap();
    assert_eq!(given(&index), [(Height(1), low), (Height(2), high)]);
    let stored = *index.get(low).unwrap();
    index.insert(
        low,
        StoredHeader {
            status: BlockStatus::StateInvalid,
            ..stored
        },
    );
    assert_eq!(given(&index), [(Height(1), low), (Height(2), high)]);

    // A block that leaves the chain is added, and one that joins it goes.
    let head = index.disconnect_head();
    assert_eq!(given(&index).len(), 3);
    index.connect(head);
    assert_eq!(given(&index), [(Height(1), low), (Height(2), high)]);

    index.side_blocks_pruned(1);
    assert_eq!(given(&index), [(Height(2), high)]);

    // A header whose block never passed the stateless validation has no list.
    let header_only = StoredHeader {
        header: header(genesis_hash, 200),
        status: BlockStatus::HeaderOnly,
        validated_secs: None,
        ..stored
    };
    index.insert(header_only.header.hash(), header_only);
    assert_eq!(given(&index), [(Height(2), high)]);
}

#[test]
fn locator_matches_the_design_example_at_height_100() {
    let index = chain_of(100);
    let expected_heights = [
        100, 99, 98, 97, 96, 95, 94, 93, 92, 91, 89, 85, 77, 61, 29, 0,
    ];
    let expected: Vec<BlockHash> = expected_heights
        .iter()
        .map(|height| index.main_chain_at(Height(*height)).unwrap())
        .collect();
    assert_eq!(index.locator(), expected);
}

#[test]
fn locator_of_short_chain_lists_every_block_then_genesis_once() {
    let index = chain_of(3);
    let expected: Vec<BlockHash> = [3, 2, 1, 0]
        .iter()
        .map(|height| index.main_chain_at(Height(*height)).unwrap())
        .collect();
    assert_eq!(index.locator(), expected);
}

#[test]
fn locator_from_puts_the_last_received_hash_first_without_duplicates() {
    let index = chain_of(3);
    let foreign = BlockHash::from([9; 32]);
    let mut expected = vec![foreign];
    expected.extend(index.locator());
    assert_eq!(index.locator_from(foreign), expected);
    assert_eq!(index.locator_from(index.head().hash), index.locator());
}

#[test]
fn fork_point_and_headers_after() {
    let index = chain_of(10);
    let at = |height: u64| index.main_chain_at(Height(height)).unwrap();
    let unknown = BlockHash::from([9; 32]);
    assert_eq!(index.fork_point(&[unknown, at(7), at(3)]), Some(Height(7)));
    assert_eq!(index.fork_point(&[unknown]), None);
    assert_eq!(index.fork_point(&[]), None);
    assert_eq!(
        index.main_chain_after(Height(7), None, 100),
        vec![at(8), at(9), at(10)]
    );
    assert_eq!(
        index.main_chain_after(Height(7), None, 2),
        vec![at(8), at(9)]
    );
    assert_eq!(
        index.main_chain_after(Height(7), Some(at(9)), 100),
        vec![at(8), at(9)]
    );
    assert_eq!(index.main_chain_after(Height(10), None, 100), vec![]);
}

#[test]
fn a_side_branch_is_listed_by_a_walk_of_one_page_at_most() {
    let mut index = chain_of(3);
    let genesis_hash = index.genesis_hash();
    let fork_parent = index.main_chain_at(Height(1)).unwrap();
    let branch = extend(&mut index, fork_parent, 5, 100, 1, false);
    let target = branch[4];
    // A locator that meets the current chain: the branch is listed when a page holds it.
    assert_eq!(
        index.side_branch_after(&[genesis_hash], target, 5),
        Some([vec![fork_parent], branch.clone()].concat()[..5].to_vec())
    );
    // The walk down stops after a page: the current chain is not met, and nothing is listed.
    assert_eq!(
        index.side_branch_after(&[genesis_hash], target, 4),
        Some(vec![])
    );
    // A locator entry on the branch is met within the page: what is after it is listed.
    assert_eq!(
        index.side_branch_after(&[branch[1], genesis_hash], target, 4),
        Some(branch[2..].to_vec())
    );
    assert_eq!(
        index.side_branch_after(&[target, genesis_hash], target, 4),
        Some(vec![])
    );
    // No locator entry is held.
    assert_eq!(
        index.side_branch_after(&[BlockHash::from([9; 32])], target, 5),
        None
    );
}

#[test]
fn side_chain_blocks_are_known_but_not_on_main_chain() {
    let mut index = chain_of(5);
    let fork_parent = index.main_chain_at(Height(3)).unwrap();
    let side = extend(&mut index, fork_parent, 1, 100, 1, false);
    assert!(index.contains(side[0]));
    assert!(!index.is_on_main_chain(side[0]));
    assert_eq!(index.fork_point(&[side[0], fork_parent]), Some(Height(3)));
}

#[test]
fn best_block_requires_strictly_more_work_to_leave_the_head() {
    let mut index = chain_of(5);
    let head = index.head().hash;
    let fork_parent = index.main_chain_at(Height(3)).unwrap();
    // Side chain of 2 blocks with the same total work as the main chain: a tie stays.
    let side = extend(&mut index, fork_parent, 2, 100, 1, false);
    assert!(!index.beats_head(side[1]));
    assert!(!index.beats_head(head));
    assert!(!index.beats_head(BlockHash::from([9; 32])));
    // Fork choice that begins on the head names the head as the block it prefers.
    assert_eq!(index.best_block(None), head);
    assert_eq!(index.best_block(Some(head)), head);
    // One more side block: more work, so it is the best.
    let more = extend(&mut index, side[1], 1, 200, 1, false);
    assert_eq!(index.best_block(None), more[0]);
    assert!(index.beats_head(more[0]));
    let reorg = index.path_to(more[0]).unwrap();
    assert_eq!(
        reorg.disconnect,
        vec![
            index.main_chain_at(Height(5)).unwrap(),
            index.main_chain_at(Height(4)).unwrap()
        ]
    );
    assert_eq!(reorg.connect, vec![side[0], side[1], more[0]]);
    assert_eq!(index.path_to(BlockHash::from([9; 32])), None);
    assert_eq!(index.path_to(index.head().hash), None);
}

#[test]
fn a_heavier_short_chain_beats_a_longer_light_one() {
    let mut index = chain_of(5);
    let genesis_hash = index.genesis_hash();
    let heavy = extend(&mut index, genesis_hash, 1, 100, 10, false);
    assert_eq!(index.best_block(None), heavy[0]);
    let reorg = index.path_to(heavy[0]).unwrap();
    assert_eq!(reorg.disconnect.len(), 5);
    assert_eq!(reorg.connect, heavy);
}

#[test]
fn path_to_an_ancestor_only_disconnects() {
    let index = chain_of(3);
    let ancestor = index.main_chain_at(Height(1)).unwrap();
    let reorg = index.path_to(ancestor).unwrap();
    assert_eq!(
        reorg.disconnect,
        vec![
            index.main_chain_at(Height(3)).unwrap(),
            index.main_chain_at(Height(2)).unwrap()
        ]
    );
    assert!(reorg.connect.is_empty());
}

#[test]
#[should_panic(expected = "a header is held on top of its parent")]
fn path_to_a_header_whose_parent_is_not_held_panics() {
    let mut index = chain_of(3);
    let fork_parent = index.main_chain_at(Height(1)).unwrap();
    let side = extend(&mut index, fork_parent, 2, 100, 1, false);
    // The index never drops a header. One is removed here, as in an index that broke its rule.
    index.blocks.remove(&side[0]);
    index.path_to(side[1]);
}

#[test]
fn invalid_blocks_and_their_descendants_leave_fork_choice() {
    let mut index = chain_of(2);
    let head = index.head().hash;
    let genesis_hash = index.genesis_hash();
    // A heavier branch a–b–c and a lighter one d, both from genesis.
    let heavy = extend(&mut index, genesis_hash, 3, 100, 2, false);
    let light = extend(&mut index, genesis_hash, 1, 200, 4, false);
    assert_eq!(index.best_block(None), heavy[2]);
    // b fails: b and c are marked, a stays valid.
    assert!(index.beats_head(heavy[2]));
    assert_eq!(index.mark_invalid(heavy[1]), vec![heavy[1], heavy[2]]);
    assert!(!index.beats_head(heavy[2]), "marked invalid");
    assert!(index.is_invalid(heavy[2]));
    assert!(!index.is_invalid(heavy[0]));
    assert_eq!(index.mark_invalid(heavy[1]), vec![]);
    // Now the best is the lighter branch (work 5) over the head (3) and a (3).
    assert_eq!(index.best_block(None), light[0]);
    index.mark_invalid(light[0]);
    // The head and a tie at work 3: the head wins over a block that is not preferred, and the
    // preferred one wins over the head, wherever the node stands.
    assert_eq!(index.best_block(None), head);
    assert_eq!(index.best_block(Some(heavy[0])), heavy[0]);
    // A switch that failed part of the way leaves the node on the other block: the block it
    // stood on before is the preferred one and wins the tie; with no preference the head does.
    index.disconnect_head();
    index.disconnect_head();
    index.connect(heavy[0]);
    assert_eq!(index.best_block(Some(head)), head);
    assert_eq!(index.best_block(None), heavy[0]);
    index.disconnect_head();
    assert_eq!(index.best_block(Some(head)), head);
    assert!(!index.is_invalid(BlockHash::from([9; 32])));
}

#[test]
#[should_panic(expected = "on the current chain")]
fn a_block_of_the_current_chain_cannot_be_marked_invalid() {
    let mut index = chain_of(2);
    let head = index.head().hash;
    index.mark_invalid(head);
}

#[test]
fn connect_and_disconnect_move_the_head() {
    let mut index = chain_of(2);
    let head_before = index.head();
    let child = extend(&mut index, head_before.hash, 1, 50, 1, false);
    index.connect(child[0]);
    assert_eq!(index.head().hash, child[0]);
    assert_eq!(index.head().height, Height(3));
    assert_eq!(index.head().total_work, Work::from(5));
    assert_eq!(index.disconnect_head(), child[0]);
    assert_eq!(index.head(), head_before);
    assert!(index.contains(child[0]));
    assert!(!index.is_on_main_chain(child[0]));
}

#[test]
fn extending_the_head_plans_a_pure_connect() {
    let mut index = chain_of(2);
    let head_hash = index.head().hash;
    let child = extend(&mut index, head_hash, 1, 50, 1, false);
    assert_eq!(
        index.path_to(child[0]),
        Some(Reorg {
            disconnect: vec![],
            connect: child
        })
    );
}

#[test]
fn forks_follow_height_window_and_switches_including_taller_branches() {
    let mut index = chain_of(21);
    let genesis = index.genesis_hash();
    let side = extend(&mut index, genesis, 22, 100, 1, false);
    let old_head = index.head();
    let forks = index.forks(None);
    assert_eq!(forks.head, old_head);
    assert_eq!(forks.blocks.len(), 21);
    assert_eq!(
        forks.blocks[0],
        ForkBlock {
            height: Height(2),
            hash: side[1],
            parent_hash: side[0]
        }
    );
    assert_eq!(forks.blocks.last().unwrap().hash, side[21]);
    assert!(!forks.truncated);

    let path = index.path_to(side[21]).unwrap();
    for hash in &path.disconnect {
        assert_eq!(index.disconnect_head(), *hash);
    }
    for hash in path.connect {
        index.connect(hash);
    }
    let forks = index.forks(None);
    assert_eq!(forks.head.hash, side[21]);
    let expected: Vec<_> = path.disconnect.into_iter().rev().skip(2).collect();
    assert_eq!(
        forks
            .blocks
            .iter()
            .map(|block| block.hash)
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn fork_ranges_are_inclusive_and_seek_across_empty_heights() {
    let mut index = chain_of(30);
    let genesis = index.genesis_hash();
    let first = extend(&mut index, genesis, 2, 100, 1, false);
    let parent = index.main_chain_at(Height(27)).unwrap();
    let last = extend(&mut index, parent, 4, 200, 1, false);
    let page = |start, end| index.forks(Some(ForkRange::new(Height(start), Height(end)).unwrap()));
    let gap = page(3, 27);
    assert_eq!(gap.blocks, vec![]);
    assert_eq!(gap.current.len(), 25);
    assert_eq!(
        gap.current[0].parent_hash,
        index.main_chain_at(Height(2)).unwrap()
    );
    assert_eq!(gap.current[24].hash, parent);
    assert_eq!(gap.older_height, Some(Height(2)));
    assert_eq!(gap.newer_height, Some(Height(28)));
    let both = page(2, 28);
    assert_eq!(
        both.blocks
            .iter()
            .map(|block| block.hash)
            .collect::<Vec<_>>(),
        [first[1], last[0]]
    );
    assert_eq!(both.older_height, Some(Height(1)));
    assert_eq!(both.newer_height, Some(Height(29)));
    let above = page(31, 31);
    assert_eq!(above.current, vec![]);
    assert_eq!(above.blocks[0].hash, last[3]);
    assert_eq!(above.newer_height, None);
    let max = page(u64::MAX, u64::MAX);
    assert_eq!(max.older_height, Some(Height(31)));
    assert_eq!(max.current, vec![]);
    assert_eq!(max.blocks, vec![]);
    assert_eq!(index.forks(None).older_height, Some(Height(2)));
    assert_eq!(index.forks(None).newer_height, None);
    index.mark_invalid(last[0]);
    assert_eq!(
        index
            .forks(ForkRange::new(Height(3), Height(27)))
            .newer_height,
        None
    );
}

#[test]
fn forks_cap_is_exact_and_equal_heights_are_sorted_by_hash() {
    let mut index = chain_of(1);
    let genesis = index.genesis_hash();
    let mut siblings = Vec::new();
    for nonce in 100..=164 {
        siblings.extend(extend(&mut index, genesis, 1, nonce, 1, false));
        siblings.sort();
        let forks = index.forks(None);
        assert_eq!(forks.truncated, siblings.len() > 64);
        assert_eq!(
            forks
                .blocks
                .iter()
                .map(|block| block.hash)
                .collect::<Vec<_>>(),
            &siblings[..siblings.len().min(64)]
        );
    }
}

#[test]
fn from_storage_rebuilds_blocks_and_main_chain() {
    let mut index = chain_of(3);
    let fork_parent = index.main_chain_at(Height(1)).unwrap();
    let [side_hash]: [_; 1] = extend(&mut index, fork_parent, 1, 100, 1, false)
        .try_into()
        .unwrap();
    let failed = extend(&mut index, side_hash, 2, 105, 1, false);
    index.mark_invalid(failed[0]);
    let mut store = MemoryStorage::new();
    assert!(ChainIndex::from_storage(&store).unwrap().is_none());
    let mut ops = Vec::new();
    for (hash, stored) in &index.blocks {
        ops.push(WriteOp::PutBlock {
            block_hash: *hash,
            stored: *stored,
            aux_pow: None,
            transactions: vec![],
        });
    }
    store.write(ops);
    assert_eq!(
        ChainIndex::from_storage(&store).unwrap_err(),
        ChainRecoveryError::MissingHead
    );
    let mut ops = Vec::new();
    for (height, hash) in index.main_chain.iter().enumerate() {
        ops.push(WriteOp::ConnectHead {
            head: ChainHead {
                hash: *hash,
                height: Height(u64::try_from(height).unwrap()),
                total_work: index.blocks[hash].total_work,
            },
        });
    }
    store.write(ops);
    let rebuilt = ChainIndex::from_storage(&store).unwrap().unwrap();
    assert_eq!(rebuilt.head(), index.head());
    assert_eq!(rebuilt.main_chain, index.main_chain);
    assert_eq!(rebuilt.blocks, index.blocks);
    assert_eq!(rebuilt.forks(None), index.forks(None));
    // The blocks marked invalid were stored with their lists too.
    let [failed_low, failed_high] = failed[..] else {
        panic!("two blocks failed");
    };
    assert_eq!(
        rebuilt.unpruned_side_blocks().collect::<Vec<_>>(),
        [
            (Height(2), side_hash),
            (Height(3), failed_low),
            (Height(4), failed_high),
        ]
    );
    assert_eq!(
        rebuilt.forks(None).blocks,
        vec![ForkBlock {
            height: Height(2),
            hash: side_hash,
            parent_hash: fork_parent
        }]
    );
    assert!(rebuilt.contains(side_hash));
    assert!(!rebuilt.is_on_main_chain(side_hash));

    // The index knows from the start which blocks the store no longer lets it revert.
    let prune_up_to = |store: &mut MemoryStorage, undo| {
        store.write(vec![WriteOp::SetPruneFloors {
            floors: PruneFloors {
                undo: Height(undo),
                ..PruneFloors::default()
            },
        }]);
    };
    prune_up_to(&mut store, 2);
    let pruned = ChainIndex::from_storage(&store).unwrap().unwrap();
    assert!(pruned.passes_follow_floor(side_hash));
    prune_up_to(&mut store, 3);
    let pruned = ChainIndex::from_storage(&store).unwrap().unwrap();
    assert!(!pruned.passes_follow_floor(side_hash));
    // A head below what is pruned is a store no node wrote.
    let past_head = index.head().height.plus(1);
    prune_up_to(&mut store, past_head.0 + 1);
    assert_eq!(
        ChainIndex::from_storage(&store).unwrap_err(),
        ChainRecoveryError::MissingHeight(past_head)
    );
    prune_up_to(&mut store, 1);

    // Point the head at a sibling without changing the height mapping.
    let side_head = ChainHead {
        hash: side_hash,
        height: Height(2),
        total_work: index.blocks[&side_hash].total_work,
    };
    store.write(vec![WriteOp::DisconnectHead {
        new_head: side_head,
    }]);
    assert_eq!(
        ChainIndex::from_storage(&store).unwrap_err(),
        ChainRecoveryError::HeadMismatch(Height(2))
    );

    // The original tip cannot follow the sibling at height two.
    store.write(vec![
        WriteOp::ConnectHead { head: side_head },
        WriteOp::ConnectHead { head: index.head() },
    ]);
    assert_eq!(
        ChainIndex::from_storage(&store).unwrap_err(),
        ChainRecoveryError::InvalidHeader(Height(3))
    );
}

#[test]
fn the_children_of_a_header_are_those_held_on_it_each_once() {
    let mut index = chain_of(2);
    let genesis_hash = index.genesis_hash();
    let first = index.main_chain_at(Height(1)).unwrap();
    let second = index.main_chain_at(Height(2)).unwrap();
    let [side] = extend(&mut index, genesis_hash, 1, 100, 1, false)[..] else {
        panic!("one block");
    };
    let mut children = index.children(genesis_hash).to_vec();
    children.sort();
    let mut expected = vec![first, side];
    expected.sort();
    assert_eq!(children, expected);
    assert_eq!(index.children(first), [second]);
    assert_eq!(index.children(second), []);
    // A header stored again, as when its block's transactions arrive, is still one child.
    let stored = *index.get(side).unwrap();
    index.insert(side, stored);
    assert_eq!(index.children(genesis_hash).len(), 2);
}

#[test]
fn fork_choice_takes_no_block_whose_chain_leaves_the_floor() {
    let mut index = chain_of(3);
    let genesis_hash = index.genesis_hash();
    let first = index.main_chain_at(Height(1)).unwrap();
    let second = index.main_chain_at(Height(2)).unwrap();
    let head = index.head().hash;
    // Two forks with more work than the chain: one from genesis, one from the second block.
    let [low_fork] = extend(&mut index, genesis_hash, 1, 100, 10, false)[..] else {
        panic!("one block");
    };
    let [high_fork] = extend(&mut index, second, 1, 200, 5, false)[..] else {
        panic!("one block");
    };
    assert!(index.beats_head(low_fork));
    assert_eq!(index.best_block(None), low_fork);

    index.set_decided_floor(second);
    assert!(index.passes_follow_floor(second));
    assert!(index.passes_follow_floor(head));
    assert!(index.passes_follow_floor(high_fork));
    // Below the floor, on the chain or off it, and a hash the index does not hold.
    assert!(!index.passes_follow_floor(first));
    assert!(!index.passes_follow_floor(low_fork));
    assert!(!index.passes_follow_floor(BlockHash::from([9; 32])));
    assert!(!index.beats_head(low_fork));
    assert!(index.beats_head(high_fork));
    assert_eq!(index.best_block(None), high_fork);
    // Blocks further up each fork: the search goes up every branch above the floor and none
    // below it.
    let [_, on_low_fork] = extend(&mut index, low_fork, 2, 300, 10, false)[..] else {
        panic!("two blocks");
    };
    let [_, on_high_fork] = extend(&mut index, high_fork, 2, 400, 1, false)[..] else {
        panic!("two blocks");
    };
    assert!(!index.passes_follow_floor(on_low_fork));
    assert_eq!(index.best_block(None), on_high_fork);
}

#[test]
fn fork_choice_takes_no_block_whose_chain_leaves_a_block_that_can_no_longer_be_reverted() {
    // The pass is inside a range that ends below `bodies_end`, whose first block it pruned.
    let floors = |undo, bodies_end| PruneFloors {
        undo: Height(undo),
        bodies: Height(bodies_end).min(Height(2)),
        bodies_end: Height(bodies_end),
    };
    let mut index = chain_of(3);
    let genesis_hash = index.genesis_hash();
    let first = index.main_chain_at(Height(1)).unwrap();
    let second = index.main_chain_at(Height(2)).unwrap();
    // Two forks with more work than the chain: one from genesis, one from the second block.
    let [_, low_fork] = extend(&mut index, genesis_hash, 2, 100, 10, false)[..] else {
        panic!("two blocks");
    };
    let [high_fork] = extend(&mut index, second, 1, 200, 5, false)[..] else {
        panic!("one block");
    };
    // Nothing is pruned: genesis itself is never reverted.
    assert!(!index.set_prune_floors(floors(1, 1)));
    assert!(index.passes_follow_floor(low_fork));

    // Heights 1 and 2 are pruned, of either kind, or are to be with the rest of a range: a chain passes through the block at height 2,
    // and the fork from genesis is cut off, which is told once.
    for pruned in [floors(3, 1), floors(1, 3)] {
        assert!(!index.set_prune_floors(floors(1, 1)));
        assert!(index.set_prune_floors(pruned));
        assert!(!index.set_prune_floors(pruned));
        assert!(index.passes_follow_floor(second));
        assert!(index.passes_follow_floor(high_fork));
        assert!(!index.passes_follow_floor(first));
        assert!(!index.passes_follow_floor(low_fork));
        // The finality windows decided nothing: they would let the node follow it.
        assert!(index.passes_decided_floor(low_fork));
        assert!(!index.beats_head(low_fork));
        assert_eq!(index.best_block(None), high_fork);
    }

    // The higher of the two floors holds, and a floor that cuts off no chain says so.
    index.set_decided_floor(second);
    assert!(!index.set_prune_floors(floors(2, 2)));
    assert!(!index.passes_follow_floor(first));
    assert!(index.passes_follow_floor(high_fork));
    assert!(index.set_prune_floors(floors(4, 1)));
    assert!(!index.passes_follow_floor(high_fork));
}

#[test]
fn the_start_of_a_branch_is_its_first_header_off_the_current_chain() {
    let mut index = chain_of(2);
    let first = index.main_chain_at(Height(1)).unwrap();
    let fork = extend(&mut index, first, 3, 100, 1, false);
    for block_hash in &fork {
        assert_eq!(index.branch_start(*block_hash), Some(fork[0]));
    }
    assert_eq!(index.branch_start(first), None);
    assert_eq!(index.branch_start(index.head().hash), None);
    assert_eq!(index.branch_start(BlockHash::from([9; 32])), None);
}

#[test]
fn a_header_passes_the_header_floor_if_its_chain_meets_the_current_one_at_the_floor_or_above() {
    let mut index = chain_of(3);
    let genesis_hash = index.genesis_hash();
    let first = index.main_chain_at(Height(1)).unwrap();
    let second = index.main_chain_at(Height(2)).unwrap();
    let head = index.head().hash;
    let [low_fork] = extend(&mut index, genesis_hash, 1, 100, 1, false)[..] else {
        panic!("one block");
    };
    let [high_fork] = extend(&mut index, second, 1, 200, 1, false)[..] else {
        panic!("one block");
    };
    // With the floor at genesis, a header on any header held passes.
    for parent in [genesis_hash, first, low_fork, high_fork, head] {
        assert!(index.passes_header_floor(parent));
    }
    assert!(!index.passes_header_floor(BlockHash::from([9; 32])));

    index.set_header_floor(second);
    // On the floor's block, on the chain above it, and on a fork from it.
    assert!(index.passes_header_floor(second));
    assert!(index.passes_header_floor(head));
    assert!(index.passes_header_floor(high_fork));
    // On the block below the floor's, on a fork from under it, and on a header not held.
    assert!(!index.passes_header_floor(first));
    assert!(!index.passes_header_floor(genesis_hash));
    assert!(!index.passes_header_floor(low_fork));
    assert!(!index.passes_header_floor(BlockHash::from([9; 32])));

    // The two floors are apart: the decided one, higher, leaves this one where it is.
    index.set_decided_floor(head);
    assert!(!index.passes_follow_floor(high_fork));
    assert!(index.passes_header_floor(high_fork));
    assert!(index.passes_header_floor(second));
    assert!(!index.passes_follow_floor(low_fork));
    assert!(!index.passes_header_floor(low_fork));
}

#[test]
#[should_panic(expected = "set_header_floor: the block is not on the current chain")]
fn a_header_floor_off_the_current_chain_is_a_broken_invariant() {
    let mut index = chain_of(1);
    let genesis_hash = index.genesis_hash();
    let [side] = extend(&mut index, genesis_hash, 1, 100, 1, false)[..] else {
        panic!("one block");
    };
    index.set_header_floor(side);
}

#[test]
#[should_panic(expected = "set_decided_floor: the block is not on the current chain")]
fn a_floor_off_the_current_chain_is_a_broken_invariant() {
    let mut index = chain_of(1);
    let genesis_hash = index.genesis_hash();
    let [side] = extend(&mut index, genesis_hash, 1, 100, 1, false)[..] else {
        panic!("one block");
    };
    index.set_decided_floor(side);
}

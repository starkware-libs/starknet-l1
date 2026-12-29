use std::collections::VecDeque;

use starknet_pq_pow::work::Work;

use super::*;
use crate::block::BlockHeader;
use crate::block::test_support::header;
use crate::storage::{Arrival, BlockStatus, StoredHeader};

/// `D` and `L` of the tests: a child that arrives at 10 gives `s` = 110, `m` = 120, `e` = 130.
const DELAY_SECS: u64 = 100;
const HALF_WINDOW_SECS: u64 = 10;
const BLOCK_WORK: u128 = 10;

fn params() -> FinalityParams {
    FinalityParams::new(DELAY_SECS, HALF_WINDOW_SECS).unwrap()
}

fn new_chain() -> ChainIndex {
    ChainIndex::new(header(BlockHash::from([0; 32]), 0))
}

/// Adds a header on `parent` that arrived at `time_secs` from `source`, with `work` more work
/// than its parent, as a block validated when it arrived; `connect` makes it the head, which
/// `parent` must be.
fn add(
    chain: &mut ChainIndex,
    parent: BlockHash,
    salt: u64,
    work: u128,
    (time_secs, source): (u64, ArrivalSource),
    connect: bool,
) -> BlockHash {
    let parent_stored = *chain.get(parent).unwrap();
    let block = BlockHeader {
        height: parent_stored.height + 1,
        ..header(parent, salt)
    };
    let block_hash = block.hash();
    chain.insert(
        block_hash,
        StoredHeader {
            header: block,
            height: parent_stored.height + 1,
            total_work: parent_stored.total_work.plus(Work::from(work)),
            status: BlockStatus::Stored,
            arrival: Arrival { time_secs, source },
            validated_secs: Some(time_secs),
        },
    );
    if connect {
        chain.connect(block_hash);
    }
    block_hash
}

fn live(time_secs: u64) -> (u64, ArrivalSource) {
    (time_secs, ArrivalSource::Live)
}

fn synced(time_secs: u64) -> (u64, ArrivalSource) {
    (time_secs, ArrivalSource::Synced)
}

fn locked(block: BlockHash, reason: LockReason) -> Option<FirstLock> {
    Some(FirstLock { block, reason })
}

fn finality(chain: &ChainIndex) -> Finality {
    Finality::new(
        params(),
        FinalityState::at_genesis(chain.genesis_hash()),
        chain,
    )
}

#[test]
fn window_lengths_are_held_to_their_bounds() {
    assert_eq!(
        FinalityParams::new(0, 0),
        Err(FinalityParamsError::ZeroHalfWindow)
    );
    assert!(FinalityParams::new(0, 1).is_ok());
    assert!(FinalityParams::new(MAX_WINDOW_SECS, MAX_WINDOW_SECS).is_ok());
    assert_eq!(
        FinalityParams::new(MAX_WINDOW_SECS + 1, 1),
        Err(FinalityParamsError::TooLong)
    );
    assert_eq!(
        FinalityParams::new(0, MAX_WINDOW_SECS + 1),
        Err(FinalityParamsError::TooLong)
    );
}

#[test]
fn a_block_is_pinned_at_m_and_final_at_e_when_nothing_competes() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // No child: no window, whatever the time.
    assert!(!windows.advance(&chain, 1_000_000));

    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    windows.header_stored(&chain, first);
    let second = add(&mut chain, first, 2, BLOCK_WORK, live(25), true);
    windows.header_stored(&chain, second);

    assert!(!windows.advance(&chain, 119));
    assert_eq!(windows.state(), &FinalityState::at_genesis(genesis));

    assert!(windows.advance(&chain, 120));
    let pin = PendingPin {
        root: genesis,
        pinned: first,
        start_secs: 110,
    };
    assert_eq!(
        windows.state(),
        &FinalityState {
            decided: first,
            last_final: genesis,
            first_locked: None,
            pending_pins: VecDeque::from([pin]),
            halted_start_secs: None,
        }
    );

    assert!(!windows.advance(&chain, 129));
    assert!(windows.advance(&chain, 130));
    assert_eq!(
        windows.state(),
        &FinalityState {
            decided: first,
            last_final: first,
            first_locked: None,
            pending_pins: VecDeque::new(),
            halted_start_secs: None,
        }
    );
    // The window of the next block: its child arrived at 25, so it pins at 135.
    assert!(!windows.advance(&chain, 134));
    assert!(windows.advance(&chain, 135));
    assert_eq!(windows.state().decided, second);
}

/// A chain of genesis and two live blocks, the first with a sibling of the same work that
/// arrived at 15, off the current chain. Returns the chain, the first block and the sibling.
fn chain_with_a_sibling() -> (ChainIndex, BlockHash, BlockHash) {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    add(&mut chain, first, 2, BLOCK_WORK, live(20), true);
    let sibling = add(&mut chain, genesis, 11, BLOCK_WORK - 1, live(15), false);
    (chain, first, sibling)
}

#[test]
fn a_block_is_locked_when_another_chain_has_the_candidates_work_by_the_end_of_the_window() {
    // At the start, 110, the candidate has two blocks of work on it: `W` = genesis + 20.
    // (blocks on the sibling by the end, their work, whether the pinned block is final)
    for (work_on_sibling, arrives_secs, is_final) in [
        // One short of `W` at the end.
        (BLOCK_WORK, 130, true),
        // `W` itself, at the last second of the window.
        (BLOCK_WORK + 1, 130, false),
        // The same, a second after the window: it does not count.
        (BLOCK_WORK + 1, 131, true),
        (BLOCK_WORK + 5, 111, false),
    ] {
        let (mut chain, first, sibling) = chain_with_a_sibling();
        let genesis = chain.genesis_hash();
        add(
            &mut chain,
            sibling,
            12,
            work_on_sibling,
            live(arrives_secs),
            false,
        );
        let mut windows = finality(&chain);
        // Decided long after the window ended, from the times the headers arrived.
        assert!(windows.advance(&chain, 500));
        let state = windows.state();
        if is_final {
            assert_eq!(state.last_final, state.decided);
            assert_eq!(state.first_locked, None);
        } else {
            assert_eq!(state.last_final, genesis);
            assert_eq!(
                state.first_locked,
                locked(first, LockReason::RivalWork { rival: sibling })
            );
        }
        assert!(state.pending_pins.is_empty());
    }
}

#[test]
fn a_block_is_locked_when_the_candidate_at_the_start_was_another_child() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    // More work at the start, on a chain the node is not on.
    let candidate = add(&mut chain, genesis, 11, BLOCK_WORK + 1, live(15), false);
    // The node's chain is ahead again by the pin.
    add(&mut chain, first, 2, BLOCK_WORK, live(115), true);
    let mut windows = finality(&chain);
    assert!(windows.advance(&chain, 130));
    assert_eq!(windows.state().decided, first);
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::PinnedIsNotCandidate { candidate })
    );
    assert_eq!(windows.state().last_final, genesis);
}

#[test]
fn no_block_is_final_above_a_locked_one() {
    let (mut chain, first, sibling) = chain_with_a_sibling();
    let genesis = chain.genesis_hash();
    add(&mut chain, sibling, 12, BLOCK_WORK + 5, live(111), false);
    let second = chain.head().hash;
    let mut windows = finality(&chain);
    // The windows of the first and of the second block both ended: nothing competes with the
    // second, and it is locked for standing on a locked block.
    assert!(windows.advance(&chain, 140));
    assert_eq!(
        windows.state(),
        &FinalityState {
            decided: second,
            last_final: genesis,
            first_locked: locked(first, LockReason::RivalWork { rival: sibling }),
            pending_pins: VecDeque::new(),
            halted_start_secs: None,
        }
    );
    let third = add(&mut chain, second, 3, BLOCK_WORK, live(200), true);
    windows.header_stored(&chain, third);
    assert!(windows.advance(&chain, 1_000));
    assert_eq!(windows.state().decided, third);
    assert_eq!(windows.state().last_final, genesis);
    // The reason stays that of the first lock.
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::RivalWork { rival: sibling })
    );
}

#[test]
fn the_window_over_synced_blocks_pins_the_first_live_block_and_counts_a_synced_branch() {
    // (work of the synced side branch, whether the pinned block is final). The candidate has
    // `W` = genesis + 30: two synced blocks and itself.
    for (side_work, is_final) in [(3 * BLOCK_WORK - 1, true), (3 * BLOCK_WORK, false)] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let synced_a = add(&mut chain, genesis, 1, BLOCK_WORK, synced(5), true);
        let synced_b = add(&mut chain, synced_a, 2, BLOCK_WORK, synced(5), true);
        add(&mut chain, genesis, 11, side_work, synced(6), false);
        let mut windows = finality(&chain);
        // Synced headers open no window.
        assert!(!windows.advance(&chain, 1_000));
        let first_live = add(&mut chain, synced_b, 3, BLOCK_WORK, live(10), true);
        windows.header_stored(&chain, first_live);

        assert!(windows.advance(&chain, 120));
        assert_eq!(
            windows.state().pending_pins,
            VecDeque::from([PendingPin {
                root: genesis,
                pinned: first_live,
                start_secs: 110
            }])
        );
        assert!(windows.advance(&chain, 130));
        assert_eq!(windows.state().decided, first_live);
        assert_eq!(
            windows.state().last_final,
            if is_final { first_live } else { genesis }
        );
        assert_eq!(
            windows.state().first_locked,
            if is_final {
                None
            } else {
                locked(first_live, LockReason::SyncedRivalWork)
            }
        );
    }
}

#[test]
fn only_a_live_header_on_synced_ones_down_to_the_decided_block_opens_the_window() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let synced_block = add(&mut chain, genesis, 1, BLOCK_WORK, synced(5), true);
    windows.header_stored(&chain, synced_block);
    assert!(!windows.advance(&chain, 1_000));

    let child = add(&mut chain, synced_block, 2, BLOCK_WORK, live(900), true);
    windows.header_stored(&chain, child);
    // A live header on a live one is no child of `F`, and comes too late to be the first.
    let grandchild = add(&mut chain, child, 3, BLOCK_WORK, live(905), true);
    windows.header_stored(&chain, grandchild);
    assert!(!windows.advance(&chain, 1_009));
    assert!(windows.advance(&chain, 1_010));
    assert_eq!(windows.state().decided, child);
}

#[test]
fn a_pin_waits_until_the_current_chain_holds_a_live_block_above_the_decided_one() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // A child the node holds off its chain: the window opens and has nothing to pin.
    let side = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
    windows.header_stored(&chain, side);
    assert!(!windows.advance(&chain, 200));
    assert_eq!(windows.state(), &FinalityState::at_genesis(genesis));

    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(210), true);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 211));
    // Pinned late, with the window's own times: it started at 110 and has ended. The
    // candidate at the start was the other child.
    assert_eq!(windows.state().decided, first);
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::PinnedIsNotCandidate { candidate: side })
    );
    assert!(windows.state().pending_pins.is_empty());
}

#[test]
fn every_window_that_is_due_is_handled_in_one_call() {
    let mut chain = new_chain();
    let mut parent = chain.genesis_hash();
    let mut blocks = Vec::new();
    for salt in 1..=5 {
        parent = add(&mut chain, parent, salt, BLOCK_WORK, live(10 * salt), true);
        blocks.push(parent);
    }
    let mut windows = finality(&chain);
    // Each block's window pinned its child and ended. The fifth has no child: no window.
    assert!(windows.advance(&chain, 10_000));
    assert_eq!(
        windows.state(),
        &FinalityState {
            decided: blocks[4],
            last_final: blocks[4],
            first_locked: None,
            pending_pins: VecDeque::new(),
            halted_start_secs: None,
        }
    );
    assert!(!windows.advance(&chain, 20_000));
}

#[test]
fn every_pin_that_is_due_is_made_at_once_and_the_decisions_past_the_most_wait_for_the_next_call() {
    let mut chain = new_chain();
    let mut parent = chain.genesis_hash();
    let mut blocks = Vec::new();
    let num_blocks = MAX_DECISIONS_PER_ADVANCE + 8;
    for salt in 1..=u64::try_from(num_blocks).unwrap() {
        parent = add(&mut chain, parent, salt, BLOCK_WORK, live(10 * salt), true);
        blocks.push(parent);
    }
    let mut windows = finality(&chain);

    // Every block is pinned by the window of the one under it; the first windows are decided.
    assert!(windows.advance(&chain, 100_000));
    assert_eq!(windows.state().decided, blocks[num_blocks - 1]);
    assert_eq!(
        windows.state().last_final,
        blocks[MAX_DECISIONS_PER_ADVANCE - 1]
    );
    assert_eq!(windows.state().pending_pins.len(), 8);

    // The rest are decided by the next call, as they would have been by the first.
    assert!(windows.advance(&chain, 100_000));
    assert_eq!(
        windows.state(),
        &FinalityState {
            decided: blocks[num_blocks - 1],
            last_final: blocks[num_blocks - 1],
            first_locked: None,
            pending_pins: VecDeque::new(),
            halted_start_secs: None,
        }
    );
    assert!(!windows.advance(&chain, 100_000));
}

#[test]
fn a_pin_that_waits_over_synced_blocks_finds_the_live_block_the_chain_comes_to_hold() {
    for reorged in [false, true] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let mut windows = finality(&chain);
        // The window opens with a child off the chain, which runs on synced blocks alone.
        let side = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
        windows.header_stored(&chain, side);
        let synced_first = add(&mut chain, genesis, 1, BLOCK_WORK, synced(20), true);
        add(&mut chain, synced_first, 2, BLOCK_WORK, synced(20), true);
        assert!(!windows.advance(&chain, 200));
        assert!(!windows.advance(&chain, 201));

        let expected = if reorged {
            // The chain leaves the synced blocks for the live child: the pin looks again
            // from the decided block.
            chain.disconnect_head();
            chain.disconnect_head();
            chain.connect(side);
            side
        } else {
            // A live block on top of the synced ones.
            let head = chain.head().hash;
            let live_block = add(&mut chain, head, 3, BLOCK_WORK, live(210), true);
            windows.header_stored(&chain, live_block);
            live_block
        };
        assert!(windows.advance(&chain, 211));
        assert_eq!(windows.state().decided, expected, "reorged: {reorged}");
    }
}

#[test]
fn the_first_block_pinned_after_a_start_decides_the_blocks_whose_pins_the_start_dropped() {
    // A rival of the pinned blocks the node hears of after the start. As much work as was
    // validated on them before the stop does not lock them. As much as the chain has once the
    // window of the block heard since starts does.
    for (rival_work, is_final) in [(2 * BLOCK_WORK, true), (3 * BLOCK_WORK, false)] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
        let second = add(&mut chain, first, 2, BLOCK_WORK, live(12), true);
        let mut windows = finality(&chain);
        assert!(windows.advance(&chain, 125));
        let mut stored = windows.state().clone();
        assert_eq!(stored.decided, second);
        assert_eq!(stored.pending_pins.len(), 2);

        // Stopped before the first window's end at 130, and started at 1,000.
        stored.pending_pins.clear();
        assert_eq!(chain.make_synced_above(genesis), vec![first, second]);
        let mut resumed = Finality::new(params(), stored.clone(), &chain);
        let rival = add(&mut chain, genesis, 11, rival_work, synced(1_010), false);
        resumed.header_stored(&chain, rival);
        assert!(!resumed.advance(&chain, 5_000));
        assert_eq!(resumed.state(), &stored);

        let third = add(&mut chain, second, 3, BLOCK_WORK, live(5_000), true);
        resumed.header_stored(&chain, third);
        assert!(resumed.advance(&chain, 5_110));
        let pin = PendingPin {
            root: genesis,
            pinned: third,
            start_secs: 5_100,
        };
        assert_eq!(resumed.state().pending_pins, VecDeque::from([pin]));
        assert!(resumed.advance(&chain, 5_120));
        assert_eq!(
            resumed.state(),
            &FinalityState {
                decided: third,
                last_final: if is_final { third } else { genesis },
                first_locked: if is_final {
                    None
                } else {
                    locked(third, LockReason::SyncedRivalWork)
                },
                pending_pins: VecDeque::new(),
                halted_start_secs: None,
            }
        );
    }
}

/// Makes the stored block `block_hash` a header held alone, as before its transactions came.
fn forget_validation(chain: &mut ChainIndex, block_hash: BlockHash) {
    let stored = *chain.get(block_hash).unwrap();
    chain.insert(
        block_hash,
        StoredHeader {
            status: BlockStatus::HeaderOnly,
            validated_secs: None,
            ..stored
        },
    );
}

/// Sets when the node validated the stored block `block_hash`.
fn validated_at(chain: &mut ChainIndex, block_hash: BlockHash, validated_secs: u64) {
    let stored = *chain.get(block_hash).unwrap();
    chain.insert(
        block_hash,
        StoredHeader {
            validated_secs: Some(validated_secs),
            ..stored
        },
    );
}

#[test]
fn a_window_that_starts_with_no_validated_child_halts_the_windows() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // A header that arrived at 10 and whose block the node does not hold.
    let withheld = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
    forget_validation(&mut chain, withheld);
    windows.header_stored(&chain, withheld);
    assert!(!windows.advance(&chain, 109));
    assert_eq!(windows.state().halted_start_secs, None);
    // The window starts at 110 with no valid block on the decided one.
    assert!(windows.advance(&chain, 110));
    let halted = FinalityState {
        halted_start_secs: Some(110),
        ..FinalityState::at_genesis(genesis)
    };
    assert_eq!(windows.state(), &halted);

    // A valid child that comes later is not pinned, nor after a start on the stored state.
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(1_000), true);
    windows.header_stored(&chain, first);
    assert!(!windows.advance(&chain, 2_000));
    let mut restarted = Finality::new(params(), halted.clone(), &chain);
    assert!(!restarted.advance(&chain, 2_000));
    assert_eq!(restarted.state(), &halted);
}

#[test]
fn a_window_starts_on_a_validated_child_whatever_header_opened_it() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // The first header's block is not held; another child's is, before the start at 110.
    let withheld = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
    forget_validation(&mut chain, withheld);
    windows.header_stored(&chain, withheld);
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(110), true);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 120));
    assert_eq!(windows.state().halted_start_secs, None);
    assert_eq!(windows.state().decided, first);
}

#[test]
fn a_halt_leaves_the_windows_that_pinned_before_it_to_be_decided() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    windows.header_stored(&chain, first);
    // The header of the next block came at 15, and its block never did.
    let withheld = add(&mut chain, first, 2, BLOCK_WORK, live(15), false);
    forget_validation(&mut chain, withheld);
    windows.header_stored(&chain, withheld);

    // At 120 the first window pins, and the next, which started at 115, halts.
    assert!(windows.advance(&chain, 120));
    assert_eq!(windows.state().decided, first);
    assert_eq!(windows.state().halted_start_secs, Some(115));
    assert_eq!(windows.state().pending_pins.len(), 1);
    assert!(windows.advance(&chain, 130));
    assert_eq!(windows.state().last_final, first);
    assert_eq!(windows.state().first_locked, None);
    assert!(windows.state().pending_pins.is_empty());
}

#[test]
fn a_header_on_the_candidate_whose_block_is_not_held_does_not_raise_its_work() {
    // On the candidate: one validated block, then a header that arrived before the start.
    // Against it: a chain that arrives after the pin with more work than the validated block
    // and less than the header.
    for (validated_on_top, is_final) in [(false, false), (true, true)] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let mut windows = finality(&chain);
        let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
        windows.header_stored(&chain, first);
        let on_top = add(&mut chain, first, 2, 2 * BLOCK_WORK, live(20), false);
        if !validated_on_top {
            forget_validation(&mut chain, on_top);
        }
        assert!(windows.advance(&chain, 120));
        assert_eq!(windows.state().decided, first);

        add(&mut chain, genesis, 11, 2 * BLOCK_WORK, live(125), false);
        assert!(windows.advance(&chain, 130));
        assert_eq!(
            windows.state().last_final == first,
            is_final,
            "{validated_on_top}"
        );
    }
}

#[test]
fn the_candidate_is_the_child_with_the_most_validated_work_whatever_the_headers_say() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // The one child validated by the start: the candidate.
    let side = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
    windows.header_stored(&chain, side);
    // A child with more work by its header at the start: its transactions came after the
    // start and before the pin, so the node pinned it, and it is not the candidate.
    let first = add(&mut chain, genesis, 1, BLOCK_WORK + 1, live(20), true);
    validated_at(&mut chain, first, 111);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 130));
    assert_eq!(windows.state().decided, first);
    assert_eq!(windows.state().last_final, genesis);
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::PinnedIsNotCandidate { candidate: side })
    );
}

#[test]
fn a_header_with_the_candidates_validated_work_locks_it_though_its_block_is_not_held() {
    // On another child: a header alone, with one less work than the candidate's validated
    // block, then with as much.
    for (rival_work, is_final) in [(BLOCK_WORK - 1, true), (BLOCK_WORK, false)] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let mut windows = finality(&chain);
        let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
        windows.header_stored(&chain, first);
        let rival = add(&mut chain, genesis, 11, rival_work, live(15), false);
        forget_validation(&mut chain, rival);
        windows.header_stored(&chain, rival);
        assert!(windows.advance(&chain, 130));
        assert_eq!(windows.state().decided, first);
        assert_eq!(
            windows.state().first_locked,
            if is_final {
                None
            } else {
                locked(first, LockReason::RivalWork { rival })
            }
        );
    }
}

#[test]
fn a_window_whose_validated_children_were_found_invalid_since_has_no_candidate() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // The window starts on this child, validated by then.
    let bad = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
    windows.header_stored(&chain, bad);
    // The node's block was validated after the start, and is pinned.
    let first = add(&mut chain, genesis, 1, BLOCK_WORK + 1, live(20), true);
    validated_at(&mut chain, first, 111);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 120));
    assert_eq!(windows.state().decided, first);
    assert_eq!(windows.state().halted_start_secs, None);

    chain.mark_invalid(bad);
    assert!(windows.advance(&chain, 130));
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::NoValidatedCandidate)
    );
}

#[test]
fn of_two_rivals_with_the_work_the_reason_names_the_one_with_more() {
    let (mut chain, first, sibling) = chain_with_a_sibling();
    let genesis = chain.genesis_hash();
    // `W` is 20. The sibling's chain comes to 20 and the other one to 25.
    add(&mut chain, sibling, 12, BLOCK_WORK + 1, live(125), false);
    let heavier = add(&mut chain, genesis, 21, BLOCK_WORK, live(124), false);
    add(&mut chain, heavier, 22, BLOCK_WORK + 5, live(125), false);
    let mut windows = finality(&chain);
    assert!(windows.advance(&chain, 130));
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::RivalWork { rival: heavier })
    );
}

#[test]
fn a_child_found_invalid_since_the_start_is_not_the_candidate_though_it_had_the_most_work() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    // Two children validated by the start: the one with more work is found invalid later.
    let bad = add(&mut chain, genesis, 11, BLOCK_WORK + 5, live(10), false);
    windows.header_stored(&chain, bad);
    let side = add(&mut chain, genesis, 12, BLOCK_WORK, live(10), false);
    windows.header_stored(&chain, side);
    // The node's block was validated after the start, and is pinned.
    let first = add(&mut chain, genesis, 1, BLOCK_WORK + 1, live(20), true);
    validated_at(&mut chain, first, 111);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 120));
    assert_eq!(windows.state().decided, first);

    chain.mark_invalid(bad);
    assert!(windows.advance(&chain, 130));
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::PinnedIsNotCandidate { candidate: side })
    );
}

#[test]
fn of_children_with_the_same_validated_work_the_candidate_is_the_one_with_the_least_hash() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let first = add(&mut chain, genesis, 2, BLOCK_WORK, live(10), true);
    windows.header_stored(&chain, first);
    // Four more children with the pinned block's work, validated by the start as it was.
    let siblings = [11, 12, 13, 14].map(|salt| {
        let sibling = add(&mut chain, genesis, salt, BLOCK_WORK, live(10), false);
        windows.header_stored(&chain, sibling);
        sibling
    });
    let least_sibling = siblings.into_iter().min().unwrap();
    // The fixture's salts give a sibling a lesser hash than the pinned block's.
    assert!(least_sibling < first);
    assert!(windows.advance(&chain, 130));
    assert_eq!(windows.state().decided, first);
    assert_eq!(
        windows.state().first_locked,
        locked(
            first,
            LockReason::PinnedIsNotCandidate {
                candidate: least_sibling
            }
        )
    );
}

#[test]
fn of_rivals_with_the_same_work_the_reason_names_the_one_with_the_least_hash() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    windows.header_stored(&chain, first);
    // Four headers with the candidate's work whose blocks the node does not hold.
    let rivals = [11, 12, 13, 14].map(|salt| {
        let rival = add(&mut chain, genesis, salt, BLOCK_WORK, live(15), false);
        forget_validation(&mut chain, rival);
        windows.header_stored(&chain, rival);
        rival
    });
    let least_rival = rivals.into_iter().min().unwrap();
    assert!(windows.advance(&chain, 130));
    assert_eq!(windows.state().decided, first);
    assert_eq!(
        windows.state().first_locked,
        locked(first, LockReason::RivalWork { rival: least_rival })
    );
}

#[test]
fn a_block_validated_after_the_start_of_its_window_does_not_start_it() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(10), true);
    // The transactions came after the start, at 110, and before the pin.
    validated_at(&mut chain, first, 111);
    windows.header_stored(&chain, first);
    assert!(windows.advance(&chain, 120));
    assert_eq!(windows.state().decided, genesis);
    assert_eq!(windows.state().halted_start_secs, Some(110));
}

#[test]
fn the_window_opens_at_the_least_arrival_time_of_a_child_as_a_restart_finds_it() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut windows = finality(&chain);
    let first = add(&mut chain, genesis, 1, BLOCK_WORK, live(50), true);
    windows.header_stored(&chain, first);
    // The clock stepped back: a child that arrives later has an earlier time.
    let earlier = add(&mut chain, genesis, 11, BLOCK_WORK, live(45), false);
    windows.header_stored(&chain, earlier);
    // One more, after both, changes nothing.
    let later = add(&mut chain, genesis, 12, BLOCK_WORK, live(60), false);
    windows.header_stored(&chain, later);

    // Started at 145 and pinned at 155, by the node that ran through and by one that starts
    // on the same headers.
    for mut windows in [windows, finality(&chain)] {
        assert!(!windows.advance(&chain, 154));
        assert!(windows.advance(&chain, 155));
        assert_eq!(
            windows.state().pending_pins,
            VecDeque::from([PendingPin {
                root: genesis,
                pinned: first,
                start_secs: 145
            }])
        );
    }
}

#[test]
fn a_child_marked_invalid_opens_the_window_and_counts_against_the_candidate() {
    // The work held on the invalid child by the window's end: one short of the candidate's,
    // then as much.
    for ties in [false, true] {
        let mut chain = new_chain();
        let genesis = chain.genesis_hash();
        let mut windows = finality(&chain);
        let bad = add(&mut chain, genesis, 11, BLOCK_WORK, live(10), false);
        windows.header_stored(&chain, bad);
        if ties {
            let on_bad = add(&mut chain, bad, 12, 1, live(125), false);
            windows.header_stored(&chain, on_bad);
        }
        chain.mark_invalid(bad);

        let first = add(&mut chain, genesis, 1, BLOCK_WORK + 1, live(20), true);
        windows.header_stored(&chain, first);
        // The window runs from the invalid block's arrival.
        assert!(!windows.advance(&chain, 119));
        assert!(windows.advance(&chain, 120));
        assert_eq!(windows.state().decided, first);
        // The work of invalid headers counts against the candidate: a tie locks.
        assert!(windows.advance(&chain, 130));
        let (last_final, first_locked) = if ties {
            (genesis, locked(first, LockReason::RivalWork { rival: bad }))
        } else {
            (first, None)
        };
        assert_eq!(windows.state().last_final, last_final, "ties: {ties}");
        assert_eq!(windows.state().first_locked, first_locked, "ties: {ties}");
    }
}

#[test]
fn the_first_live_block_above_the_decided_one_is_found_past_synced_blocks_and_after_a_reorg() {
    let mut chain = new_chain();
    let genesis = chain.genesis_hash();
    let mut finality = finality(&chain);
    assert_eq!(finality.first_live_block_above_decided(&chain), None);
    let first_synced = add(&mut chain, genesis, 1, 1, synced(1), true);
    let second_synced = add(&mut chain, first_synced, 2, 1, synced(2), true);
    assert_eq!(finality.first_live_block_above_decided(&chain), None);
    let first_live = add(&mut chain, second_synced, 3, 1, live(3), true);
    add(&mut chain, first_live, 4, 1, live(4), true);
    // It stays the answer, looked for above the synced blocks alone.
    for _ in 0..2 {
        assert_eq!(
            finality.first_live_block_above_decided(&chain),
            Some(first_live)
        );
        assert_eq!(
            finality.no_live_block_through,
            Some((Height(2), second_synced))
        );
    }

    // The chain leaves the second synced block for a live one: the look starts over.
    for _ in 0..3 {
        chain.disconnect_head();
    }
    let live_sibling = add(&mut chain, first_synced, 5, 9, live(5), true);
    assert_eq!(
        finality.first_live_block_above_decided(&chain),
        Some(live_sibling)
    );
}

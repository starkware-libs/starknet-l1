use starknet_pq_authorization_proof::ProofBytes;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::units::Height;

use crate::chain_proof_window::{ChainProofWindow, HeldChainProof};

/// The block of the test chain at `height`, or of a branch with `branch` other than 0.
fn block(height: u64, branch: u8) -> BlockHash {
    let mut bytes = [branch; 32];
    bytes[..8].copy_from_slice(&height.to_be_bytes());
    BlockHash::from(bytes)
}

fn proof_at(height: u64, branch: u8) -> HeldChainProof {
    HeldChainProof {
        last: block(height, branch),
        last_height: Height(height),
        proof_bytes: ProofBytes::new(vec![branch; 4]).unwrap(),
        output: {
            let mut output = [0; 32];
            output[..8].copy_from_slice(&height.to_be_bytes());
            output
        },
    }
}

fn window_at(heights: &[u64]) -> ChainProofWindow {
    let mut window = ChainProofWindow::default();
    for height in heights {
        window.push(proof_at(*height, 0));
    }
    window
}

fn heights(window: &ChainProofWindow) -> Vec<u64> {
    window.heights().map(|height| height.0).collect()
}

#[test]
fn test_the_window_keeps_the_range_ends_of_the_last_blocks_and_the_last_one_before_them() {
    // A head at height 500 and a depth of 100: a fork can be at height 400 or above.
    let mut window = window_at(&[40, 300, 399, 400, 401, 450, 500]);
    window.forget_below(Height(500), 100);
    // The range end at 400 is the one before a fork at 400, the deepest: those below go.
    assert_eq!(heights(&window), vec![400, 401, 450, 500]);

    // A range longer than the depth: its start is far below the deepest fork, and stays.
    let mut window = window_at(&[40, 120, 480]);
    window.forget_below(Height(500), 100);
    assert_eq!(heights(&window), vec![120, 480]);

    // Nothing at or before the deepest fork but the first: it stays.
    let mut window = window_at(&[450, 470]);
    window.forget_below(Height(500), 100);
    assert_eq!(heights(&window), vec![450, 470]);

    // A chain shorter than the depth forgets nothing.
    let mut window = window_at(&[3, 7, 9]);
    window.forget_below(Height(50), 100);
    assert_eq!(heights(&window), vec![3, 7, 9]);
}

#[test]
fn test_going_back_drops_the_proofs_of_reverted_ranges_and_says_if_the_end_s_proof_is_held() {
    let mut window = window_at(&[10, 20, 30, 40]);
    // The proven chain went back to the range end at 20: the proof there is the latest.
    assert!(window.go_back_to(block(20, 0), Height(20)));
    assert_eq!(window.heights().count(), 2);
    assert_eq!(window.latest(), Some(&proof_at(20, 0)));
    // It can then go forward on the new branch.
    window.push(proof_at(25, 7));
    assert_eq!(window.latest(), Some(&proof_at(25, 7)));

    // An end the window has no proof at: between two range ends, or at a height held on
    // another block. The proofs above go; what is left ends below.
    let mut window = window_at(&[10, 20, 30]);
    assert!(!window.go_back_to(block(25, 0), Height(25)));
    assert_eq!(window.latest(), Some(&proof_at(20, 0)));
    let mut window = window_at(&[10, 20, 30]);
    assert!(!window.go_back_to(block(20, 7), Height(20)));
    assert_eq!(window.latest(), Some(&proof_at(10, 0)));

    // Back to genesis, where there is no proof to hold.
    let mut window = window_at(&[10, 20]);
    assert!(!window.go_back_to(block(0, 0), Height(0)));
    assert_eq!(heights(&window), Vec::<u64>::new());

    // An end above everything held: nothing goes, and its proof is not held.
    let mut window = window_at(&[10, 20]);
    assert!(!window.go_back_to(block(30, 0), Height(30)));
    assert_eq!(window.heights().count(), 2);
}

#[test]
#[should_panic(expected = "a chain proof ends above the one it was folded onto")]
fn test_a_proof_that_does_not_end_above_the_latest_is_a_bug() {
    let mut window = window_at(&[10, 20]);
    window.push(proof_at(20, 7));
}

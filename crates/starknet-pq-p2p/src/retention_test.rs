use super::*;

/// The finality depth the rules are checked against here.
const DEPTH: u64 = 5;

fn newest(num_blocks: u64) -> BlocksKept {
    BlocksKept::Newest(num_blocks)
}

#[test]
fn everything_kept_never_has_a_first_kept_height() {
    for head_height in [0, 1, 1_000, u64::MAX] {
        assert_eq!(BlocksKept::All.first_kept(Height(head_height)), None);
    }
}

#[test]
fn nothing_goes_until_the_chain_is_longer_than_the_blocks_kept() {
    // Three blocks kept: under a head at 2 they are heights 0 to 2, and nothing is below them.
    assert_eq!(newest(3).first_kept(Height(0)), None);
    assert_eq!(newest(3).first_kept(Height(2)), None);
    // Under a head at 3 they are heights 1 to 3: only genesis is below, which never goes.
    assert_eq!(newest(3).first_kept(Height(3)), Some(Height(1)));
    assert_eq!(newest(3).first_kept(Height(4)), Some(Height(2)));
    assert_eq!(newest(3).first_kept(Height(100)), Some(Height(98)));
}

#[test]
fn one_block_kept_is_the_head_and_none_kept_is_the_height_after_it() {
    assert_eq!(newest(1).first_kept(Height(7)), Some(Height(7)));
    assert_eq!(newest(0).first_kept(Height(7)), Some(Height(8)));
    assert_eq!(newest(0).first_kept(Height(0)), Some(Height(1)));
}

#[test]
fn blocks_kept_display_as_their_number_or_all() {
    assert_eq!(BlocksKept::All.to_string(), "all");
    assert_eq!(newest(180).to_string(), "180");
}

#[test]
fn undo_records_are_kept_for_the_finality_depth_at_least() {
    let with_undo = |undo| Retention::new(newest(DEPTH), false, undo, newest(DEPTH), DEPTH);
    assert_eq!(
        with_undo(newest(DEPTH)).map(|kept| kept.undo()),
        Ok(newest(DEPTH))
    );
    assert_eq!(
        with_undo(newest(DEPTH - 1)),
        Err(RetentionError::UndoBelowFinality)
    );
    assert_eq!(with_undo(newest(0)), Err(RetentionError::UndoBelowFinality));
}

#[test]
fn bodies_are_kept_for_as_long_as_undo_records_at_least() {
    // Signatures go with the bodies, so both are set together here.
    let with_bodies = |bodies| Retention::new(bodies, false, newest(DEPTH + 1), bodies, DEPTH);
    assert_eq!(
        with_bodies(newest(DEPTH + 1)).map(|kept| kept.bodies()),
        Ok(newest(DEPTH + 1))
    );
    assert_eq!(
        with_bodies(newest(DEPTH)),
        Err(RetentionError::BodiesBelowUndo)
    );
    // Every undo record kept asks for every body.
    assert_eq!(
        Retention::new(
            newest(u64::MAX),
            false,
            BlocksKept::All,
            newest(u64::MAX),
            DEPTH
        ),
        Err(RetentionError::BodiesBelowUndo)
    );
}

#[test]
fn signatures_are_kept_for_the_finality_depth_at_least() {
    let with_signatures =
        |signatures| Retention::new(signatures, true, newest(DEPTH), BlocksKept::All, DEPTH);
    assert_eq!(
        with_signatures(newest(DEPTH)).map(|kept| kept.signatures()),
        Ok(newest(DEPTH))
    );
    assert_eq!(
        with_signatures(newest(DEPTH - 1)),
        Err(RetentionError::SignaturesBelowFinality)
    );
}

#[test]
fn signatures_are_not_kept_for_longer_than_bodies() {
    let with_signatures =
        |signatures| Retention::new(signatures, false, newest(DEPTH), newest(DEPTH + 1), DEPTH);
    assert_eq!(
        with_signatures(newest(DEPTH + 1)).map(|kept| kept.signatures()),
        Ok(newest(DEPTH + 1))
    );
    assert_eq!(
        with_signatures(newest(DEPTH + 2)),
        Err(RetentionError::SignaturesAboveBodies)
    );
    assert_eq!(
        with_signatures(BlocksKept::All),
        Err(RetentionError::SignaturesAboveBodies)
    );
}

#[test]
fn waiting_for_the_proof_needs_every_body() {
    let with_bodies = |bodies| Retention::new(newest(DEPTH), true, newest(DEPTH), bodies, DEPTH);
    let kept = with_bodies(BlocksKept::All).unwrap();
    assert!(kept.wait_for_proof());
    assert_eq!(kept.bodies(), BlocksKept::All);
    // The most blocks short of all of them.
    assert_eq!(
        with_bodies(newest(u64::MAX)),
        Err(RetentionError::WaitForProofWithoutAllBodies)
    );
    assert_eq!(
        with_bodies(newest(DEPTH)),
        Err(RetentionError::WaitForProofWithoutAllBodies)
    );
}

#[test]
fn without_the_proof_a_body_is_not_kept_past_its_signature() {
    let with_bodies =
        |bodies| Retention::new(newest(DEPTH + 1), false, newest(DEPTH), bodies, DEPTH);
    let kept = with_bodies(newest(DEPTH + 1)).unwrap();
    assert!(!kept.wait_for_proof());
    assert_eq!(kept.bodies(), newest(DEPTH + 1));
    assert_eq!(
        with_bodies(newest(DEPTH + 2)),
        Err(RetentionError::UnprovenBodyAlone)
    );
    assert_eq!(
        with_bodies(BlocksKept::All),
        Err(RetentionError::UnprovenBodyAlone)
    );
}

#[test]
fn each_preset_is_what_the_rules_accept_for_its_values() {
    let final_blocks = newest(DEPTH);
    assert_eq!(
        Ok(Retention::unpruned()),
        Retention::new(
            BlocksKept::All,
            false,
            BlocksKept::All,
            BlocksKept::All,
            DEPTH
        )
    );
    assert_eq!(
        Ok(Retention::pruned(DEPTH)),
        Retention::new(final_blocks, false, final_blocks, final_blocks, DEPTH)
    );
    assert_eq!(
        Ok(Retention::archive(DEPTH)),
        Retention::new(final_blocks, true, newest(129_600), BlocksKept::All, DEPTH)
    );
    assert_eq!(
        Ok(Retention::full_archive()),
        Retention::new(
            BlocksKept::All,
            true,
            BlocksKept::All,
            BlocksKept::All,
            DEPTH
        )
    );
}

#[test]
fn an_archive_keeps_undo_records_for_30_days_or_the_finality_depth_if_that_is_more() {
    for (finality_depth, num_undo_blocks) in [
        (1, 129_600),
        (FINALITY_DEPTH_BLOCKS, 129_600),
        (129_599, 129_600),
        (129_600, 129_600),
        (129_601, 129_601),
        (u64::MAX, u64::MAX),
    ] {
        assert_eq!(
            Ok(Retention::archive(finality_depth)),
            Retention::new(
                newest(finality_depth),
                true,
                newest(num_undo_blocks),
                BlocksKept::All,
                finality_depth
            ),
            "a finality depth of {finality_depth}"
        );
    }
}

#[test]
fn only_the_presets_that_delete_by_depth_have_a_pruning_pass() {
    assert!(!Retention::unpruned().prunes_by_depth());
    assert!(!Retention::full_archive().prunes_by_depth());
    assert!(Retention::pruned(DEPTH).prunes_by_depth());
    // An archive node keeps every body and still deletes undo records.
    assert!(Retention::archive(DEPTH).prunes_by_depth());
}

#[test]
fn a_proven_signature_stays_only_where_the_node_waits_for_the_proof() {
    assert_eq!(Retention::unpruned().proven_signatures(), newest(0));
    assert_eq!(Retention::pruned(DEPTH).proven_signatures(), newest(0));
    assert_eq!(Retention::archive(DEPTH).proven_signatures(), newest(DEPTH));
    assert_eq!(
        Retention::full_archive().proven_signatures(),
        BlocksKept::All
    );
}

#[test]
fn each_refusal_says_which_rule_it_breaks() {
    let messages: Vec<String> = [
        RetentionError::UndoBelowFinality,
        RetentionError::BodiesBelowUndo,
        RetentionError::SignaturesBelowFinality,
        RetentionError::SignaturesAboveBodies,
        RetentionError::WaitForProofWithoutAllBodies,
        RetentionError::UnprovenBodyAlone,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        messages,
        [
            "undo records must be kept for at least the finality depth",
            "bodies must be kept for at least as long as undo records",
            "signatures must be kept for at least the finality depth",
            "signatures cannot be kept for longer than bodies",
            "waiting for the proof needs every body kept",
            "without waiting for the proof, signatures and bodies must be kept for the same \
             number of blocks (an unproven body alone is not built yet)",
        ]
    );
}

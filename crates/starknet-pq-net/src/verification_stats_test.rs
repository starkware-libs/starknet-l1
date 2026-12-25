use starknet_pq_p2p::message::TxsReply;
use starknet_pq_p2p::transaction::Transaction;
use starknet_pq_test_utils::FakeTxGenerator;

use super::*;

#[test]
fn a_message_of_one_scheme_names_it_and_any_other_names_none() {
    let blake2s = signed(SignatureScheme::SlhBlake2s128f);
    let sha2 = signed(SignatureScheme::SlhDsaSha2_128f);
    assert_eq!(
        sole_scheme(&txs(vec![blake2s.clone(), blake2s.clone()])),
        Some(SignatureScheme::SlhBlake2s128f)
    );
    assert_eq!(
        sole_scheme(&txs(vec![sha2.clone()])),
        Some(SignatureScheme::SlhDsaSha2_128f)
    );
    assert_eq!(sole_scheme(&txs(vec![blake2s, sha2])), None);
    assert_eq!(sole_scheme(&txs(Vec::new())), None);
    assert_eq!(sole_scheme(&Message::TxAnnounce(Vec::new())), None);
}

#[test]
fn each_scheme_has_its_own_figures_and_a_message_that_verified_nothing_adds_none() {
    for (index, scheme) in SignatureScheme::ALL.into_iter().enumerate() {
        let stats = VerificationStats::default();
        stats.record(scheme, 2, Duration::from_nanos(700));
        stats.record(scheme, 1, Duration::from_nanos(50));
        stats.record(scheme, 0, Duration::from_nanos(9));
        let mut expected = [SchemeVerification::default(); SignatureScheme::ALL.len()];
        expected[index] = SchemeVerification {
            num_signatures_verified: 3,
            handling_nanos: 750,
        };
        assert_eq!(stats.snapshot(), expected, "{scheme:?}");
    }
}

#[test]
fn signatures_count_only_where_nothing_else_took_the_time() {
    let before = HandlingSnapshot {
        is_synced: true,
        num_pending_blocks: 2,
        signatures_verified: 5,
        invalid_signatures: 1,
    };
    let after = HandlingSnapshot {
        signatures_verified: 7,
        ..before
    };
    assert_eq!(num_signatures_verified(before, after), Some(2));
    let syncing_before = HandlingSnapshot {
        is_synced: false,
        ..before
    };
    assert_eq!(num_signatures_verified(syncing_before, after), None);
    let with_a_block_completed = HandlingSnapshot {
        num_pending_blocks: 1,
        ..after
    };
    assert_eq!(
        num_signatures_verified(before, with_a_block_completed),
        None
    );
    let with_an_invalid_signature = HandlingSnapshot {
        invalid_signatures: 2,
        ..after
    };
    assert_eq!(
        num_signatures_verified(before, with_an_invalid_signature),
        None
    );
}

fn signed(scheme: SignatureScheme) -> Transaction {
    FakeTxGenerator::with_scheme(7, scheme)
        .action_transaction()
        .transaction
}

fn txs(txs: Vec<Transaction>) -> Message {
    Message::Txs(TxsReply {
        txs,
        not_found: Vec::new(),
    })
}

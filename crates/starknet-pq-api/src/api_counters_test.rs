use starknet_pq_ledger_core::Nonce;
use starknet_pq_p2p::hash::TxHash;

use super::*;
use crate::api_error::Role;

#[test]
fn each_count_goes_under_its_own_kind() {
    let now = Instant::now();
    for (index, method) in ApiMethod::ALL.into_iter().enumerate() {
        let counters = ApiCounters::default();
        counters.count_call(method, Duration::from_micros(7_900));
        let mut expected = ApiCounters::default().counts(now);
        // Whole milliseconds, rounded down.
        expected.call_times[index].observe_ms(7);
        assert_eq!(counters.counts(now), expected, "{method:?}");
    }
    for (index, answer) in SubmitAnswer::ALL.into_iter().enumerate() {
        let counters = ApiCounters::default();
        counters.count_submission(answer);
        let mut expected = ApiCounters::default().counts(now);
        expected.submissions[index] = 1;
        assert_eq!(counters.counts(now), expected, "{answer:?}");
    }
}

#[test]
fn senders_are_counted_once_each() {
    let now = Instant::now();
    let counters = ApiCounters::default();
    counters.count_sender(Address::from([1; 32]), now);
    counters.count_sender(Address::from([2; 32]), now);
    counters.count_sender(Address::from([1; 32]), now);
    assert_eq!(counters.counts(now).num_recent_senders, 2);
}

#[test]
fn a_submission_s_status_and_errors_have_their_kinds() {
    assert_eq!(SubmitAnswer::from(StatusName::Pool), SubmitAnswer::Pool);
    assert_eq!(
        SubmitAnswer::from(StatusName::Included),
        SubmitAnswer::Included
    );
    for (error, answer) in [
        (ApiError::InvalidParams, SubmitAnswer::Malformed),
        (ApiError::MalformedTransaction, SubmitAnswer::Malformed),
        (
            ApiError::InvalidSignature {
                role: Role::Owner,
                signature_index: 0,
            },
            SubmitAnswer::Authorization,
        ),
        (ApiError::InvalidTripletIndex, SubmitAnswer::Authorization),
        (
            ApiError::NonceTooLow {
                expected_nonce: Nonce(1),
            },
            SubmitAnswer::Nonce,
        ),
        (
            ApiError::NonceTooHigh {
                expected_nonce: Nonce(1),
            },
            SubmitAnswer::Nonce,
        ),
        (
            ApiError::ReplacementUnderpriced {
                pool_tx_hash: TxHash::default(),
            },
            SubmitAnswer::Replacement,
        ),
        (
            ApiError::ReplacementNotAllowed {
                pool_tx_hash: TxHash::default(),
            },
            SubmitAnswer::Replacement,
        ),
        (ApiError::InsufficientFunds, SubmitAnswer::InsufficientFunds),
        (ApiError::PriceBelowMinimum, SubmitAnswer::Price),
        (ApiError::PriceAboveMaximum, SubmitAnswer::Price),
        (ApiError::PoolFull, SubmitAnswer::PoolFull),
        (ApiError::TransferBlocked, SubmitAnswer::RuleNotMet),
        (ApiError::DelayedFeeCapExceeded, SubmitAnswer::RuleNotMet),
        (ApiError::StopActionsRequired, SubmitAnswer::RuleNotMet),
        (ApiError::SubmissionBatch, SubmitAnswer::Internal),
    ] {
        assert_eq!(SubmitAnswer::from(&error), answer, "{error:?}");
    }
}

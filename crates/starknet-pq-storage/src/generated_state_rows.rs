//! Account policies, delayed transfers and watcher histories for the storage tests.

use proptest::prelude::*;
use starknet_pq_ledger_core::transaction::{MAX_RECIPIENTS, Transfer, Transfers};
use starknet_pq_ledger_core::{
    AccountPolicy, AccountPolicyState, Amount, BoundedVec, CancelCount, Delay, DelayedTransfer,
    DelayedTransferKey, Digest, LogicalKey, MAX_BLOCK_TIMESTAMP, PublicKey, SignatureScheme,
    Triplet, TripletIndex, WatcherState,
};
use starknet_pq_p2p::hash::{Address, TxHash};

fn policy(seeds: Vec<u8>, watchers: Vec<Address>, delay: Delay) -> AccountPolicy {
    let keys = seeds
        .into_iter()
        .map(|seed| {
            let key = PublicKey::new(SignatureScheme::SlhBlake2s128s, &[seed; 32]).unwrap();
            LogicalKey::new(key, None).unwrap()
        })
        .collect();
    let rows = BoundedVec::new(vec![Triplet::new(false, 1, delay).unwrap()]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(keys).unwrap(),
        rows.clone(),
        rows,
        Some(Address::from([0xc5; 32])),
        BoundedVec::new(watchers).unwrap(),
        Some(1),
        None,
    )
    .unwrap()
}

pub(crate) fn configured(policy: AccountPolicy) -> AccountPolicyState {
    AccountPolicyState::request(
        None,
        policy,
        TripletIndex::new(0).unwrap(),
        true,
        0,
        |_| unreachable!(),
    )
    .unwrap()
}

fn pending(current: AccountPolicy, proposal: AccountPolicy, now: u64) -> AccountPolicyState {
    let idle = WatcherState::default();
    AccountPolicyState::request(
        Some(&configured(current)),
        proposal,
        TripletIndex::new(0).unwrap(),
        true,
        now,
        |_| &idle,
    )
    .unwrap()
}

pub(crate) fn account_policy_state(seed: u8) -> AccountPolicyState {
    let stored = policy(
        vec![seed, seed.wrapping_add(1)],
        vec![Address::from([0xa1; 32])],
        Delay::TwoHours,
    );
    pending(stored, policy(vec![seed], vec![], Delay::Zero), 1000)
}

pub(crate) fn generated_account_policy_state() -> impl Strategy<Value = AccountPolicyState> {
    (
        proptest::collection::btree_set(any::<u8>(), 1..=12),
        proptest::collection::btree_set(any::<[u8; 32]>(), 0..=6),
        proptest::sample::select(vec![Delay::Zero, Delay::TenMinutes, Delay::OneWeek]),
        proptest::option::of((any::<u8>(), 0..=MAX_BLOCK_TIMESTAMP)),
    )
        .prop_map(|(seeds, watchers, delay, proposal)| {
            let stored = policy(
                seeds.into_iter().collect(),
                watchers.into_iter().map(Address::from).collect(),
                delay,
            );
            match proposal {
                Some((seed, time)) => {
                    pending(stored, policy(vec![seed], vec![], Delay::Zero), time)
                }
                None => configured(stored),
            }
        })
}

/// The key of the queued transfer that is released at second `release_time` and took
/// `sequence_number`.
pub(crate) const fn queue_key(release_time: u64, sequence_number: u64) -> DelayedTransferKey {
    DelayedTransferKey {
        release_time,
        sequence_number,
    }
}

/// A transfer of 500 that account `sender_byte` requested at second 1,000 for a fee of 700, which
/// waits in the queue; it paid to create its recipient's record.
pub(crate) fn queued_transfer(sender_byte: u8) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash::from([sender_byte; 32]),
        Address(Digest([sender_byte; 32])),
        1_000,
        CancelCount(u32::from(sender_byte)),
        Amount(700),
        1,
        Transfers::new(vec![Transfer {
            recipient: Address(Digest([0xee; 32])),
            amount: Amount(500),
        }])
        .expect("one transfer is a list of transfers"),
    )
    .expect("one record for one transfer")
}

/// The release times and the sequence numbers of the generated keys: the least, the greatest
/// and two between, so that generated writes meet on the same rows and the ends of the key
/// space are among them.
pub(crate) const GENERATED_KEY_PARTS: [u64; 4] = [0, 1, 1 << 40, u64::MAX];

/// A key of the queue with each part from [`GENERATED_KEY_PARTS`].
pub(crate) fn generated_queue_key() -> impl Strategy<Value = DelayedTransferKey> {
    (
        proptest::sample::select(GENERATED_KEY_PARTS.to_vec()),
        proptest::sample::select(GENERATED_KEY_PARTS.to_vec()),
    )
        .prop_map(|(release_time, sequence_number)| queue_key(release_time, sequence_number))
}

/// A queued transfer in every shape a row takes: any request, sender, time, cancel count and fee,
/// from no transfer to the most, and any number of records paid for that they allow.
pub(crate) fn generated_queued_transfer() -> impl Strategy<Value = DelayedTransfer> {
    (
        any::<[u8; 32]>(),
        any::<[u8; 32]>(),
        0..=MAX_BLOCK_TIMESTAMP,
        any::<u32>(),
        any::<u128>(),
        proptest::collection::vec((any::<[u8; 32]>(), 1_u128..), 0..=MAX_RECIPIENTS),
        any::<proptest::sample::Index>(),
    )
        .prop_map(
            |(tx_hash, sender, requested_at, cancel_count, fee, transfers, num_records)| {
                let transfers: Vec<Transfer> = transfers
                    .into_iter()
                    .map(|(recipient, amount)| Transfer {
                        recipient: Address(Digest(recipient)),
                        amount: Amount(amount),
                    })
                    .collect();
                // Any count from none to one per transfer.
                let num_records_paid_for = u8::try_from(num_records.index(transfers.len() + 1))
                    .expect("at most MAX_RECIPIENTS, which fits a byte");
                DelayedTransfer::new(
                    TxHash::from(tx_hash),
                    Address(Digest(sender)),
                    requested_at,
                    CancelCount(cancel_count),
                    Amount(fee),
                    num_records_paid_for,
                    Transfers::new(transfers).expect("at most MAX_RECIPIENTS transfers"),
                )
                .expect("valid request time and no more records than transfers")
            },
        )
}

/// An absent row, a raise, or a retained raise after a decrease or clear.
pub(crate) fn generated_watcher() -> impl Strategy<Value = WatcherState> {
    let decrease = proptest::sample::select(vec![None, Some(Delay::TwoHours), Some(Delay::Zero)]);
    prop_oneof![
        1 => Just(WatcherState::default()),
        3 => (any::<u32>(), decrease).prop_map(|(timestamp, next_level)| {
            let mut watcher = WatcherState::default();
            watcher.transition(Delay::SixHours, u64::from(timestamp)).unwrap();
            if let Some(level) = next_level {
                let due = watcher.current().unwrap().lowering_allowed_at();
                watcher.transition(level, due).unwrap();
            }
            watcher
        }),
    ]
}

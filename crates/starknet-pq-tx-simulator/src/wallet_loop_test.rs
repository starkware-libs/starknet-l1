use std::cell::RefCell;
use std::collections::HashMap;

use starknet_pq_ledger_core::{
    AccountPolicy, AccountRecord, Amount, BoundedVec, ChainId, Delay, Digest, GasPrice, KeyHash,
    LogicalKey, Nonce, PendingPolicyChange, PolicyRef, SigningKey, Transfer, Transfers, Triplet,
    TripletIndex,
};
use starknet_pq_p2p::node::{PolicyStateAtHead, Refusal, TxInclusion};
use starknet_pq_p2p::storage::ChainHead;
use starknet_pq_p2p::transfer_status::{
    DelayedState, DelayedStatus, DelayedStatusError, DropReason,
};
use starknet_pq_p2p::tx_execution::TxFailure;
use starknet_pq_p2p::units::Height;

use super::*;
use crate::wallet::{Order, Payment, WalletAccount, WalletConfig};

#[test]
fn a_transaction_the_node_holds_stays_the_accounts_live_transaction() {
    for held in [SubmitOutcome::Pool, SubmitOutcome::AlreadyIncluded] {
        assert!(node_holds(held), "{held:?}");
    }
    for dropped in [
        SubmitOutcome::Refused(Refusal::InsufficientFunds),
        SubmitOutcome::InvalidSignature,
        SubmitOutcome::NeverIncludable(TxFailure::PriceBelowMinimum),
    ] {
        assert!(!node_holds(dropped), "{dropped:?}");
    }
}

#[test]
fn accounts_are_dealt_out_over_the_connected_peers() {
    let addr = |port: u16| SocketAddr::from(([10, 0, 0, 1], port));
    let peers = [
        (PeerId(7), addr(1)),
        (PeerId(3), addr(2)),
        (PeerId(9), addr(3)),
    ];
    let dealt: Vec<_> = (0..5).map(|account| peer_of(account, &peers)).collect();
    let expected = [7, 3, 9, 7, 3].map(|id| Some(PeerId(id)));
    assert_eq!(dealt, expected);
    // One peer left: every account goes to it. None: nobody to announce to.
    assert_eq!(peer_of(4, &peers[1..2]), Some(PeerId(3)));
    assert_eq!(peer_of(4, &[]), None);
}

#[tokio::test]
async fn test_the_loop_follows_its_delayed_transfers_in_one_round_trip_a_refresh() {
    let (wallet, transfers) = wallet_with_two_delayed_transfers();
    let mut node = ScriptedNode {
        record: record(2),
        ..ScriptedNode::default()
    };

    // Neither ended: the first waits, and the node holds no request of the second yet.
    node.statuses
        .insert(transfers[0], Ok(status_of(DelayedState::Waiting)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(ends(&wallet), (2, 0, 0));

    // The first is released in `END_BLOCK`. A policy change canceled the second, which no
    // block has dropped yet: it still waits.
    let released = DelayedState::Released {
        block_hash: END_BLOCK,
        height: Height(1),
    };
    node.statuses.insert(transfers[0], Ok(status_of(released)));
    node.statuses
        .insert(transfers[1], Ok(status_of(DelayedState::Waiting)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(ends(&wallet), (1, 1, 0));

    // The release phase of `END_BLOCK` drops the second.
    let dropped = DelayedState::Dropped {
        reason: DropReason::Canceled,
        block_hash: END_BLOCK,
        height: Height(1),
    };
    node.statuses.insert(transfers[1], Ok(status_of(dropped)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(ends(&wallet), (0, 1, 1));

    // The node's status index breaks its rules for the second: it stays as the wallet saw it.
    node.statuses
        .insert(transfers[1], Err(DelayedStatusError::NoRequest));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(ends(&wallet), (0, 1, 1));

    // A reorg took `END_BLOCK` out: the first waits again.
    node.statuses
        .insert(transfers[0], Ok(status_of(DelayedState::Waiting)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(ends(&wallet), (1, 0, 1));

    // Each refresh asked about both transfers in one call.
    assert_eq!(node.asked.into_inner(), vec![transfers.to_vec(); 5]);
}

#[tokio::test]
async fn test_payments_in_a_pruned_block_stay_confirmed_until_released() {
    let (wallet, transfers) = wallet_with_two_delayed_transfers();
    let mut node = ScriptedNode {
        record: record(2),
        ..ScriptedNode::default()
    };
    for transfer in transfers {
        node.statuses
            .insert(transfer, Ok(status_of(DelayedState::Waiting)));
    }
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    let counts = |stats: WalletStats| (stats.confirmed, stats.reverted);
    assert_eq!(counts(stats(&wallet)), (2, 0));
    assert_eq!(ends(&wallet), (2, 0, 0));

    // The node prunes the block of both, and no longer reports their inclusion.
    node.pruned_up_to = Height(1);
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(counts(stats(&wallet)), (2, 0));
    assert_eq!(ends(&wallet), (2, 0, 0));

    // The transfers still end as the node reports.
    let released = DelayedState::Released {
        block_hash: END_BLOCK,
        height: Height(2),
    };
    node.statuses.insert(transfers[0], Ok(status_of(released)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(counts(stats(&wallet)), (2, 0));
    assert_eq!(ends(&wallet), (1, 1, 0));
}

#[tokio::test]
async fn test_a_different_hash_at_the_same_nonce_does_not_hold_the_sender() {
    let mut wallet = Wallet::new(vec![delayed_account()], CONFIG);
    wallet.observe_policy_state(0, observed(delayed_account().policy().clone()));
    wallet.observe_account(0, record(1), 1_000, |_| true);
    let hash = wallet
        .sign_and_record(0, payment(), 1_000)
        .unwrap()
        .tx_hash(CONFIG.chain_id);
    let wallet = Arc::new(Mutex::new(wallet));
    // Reserving the displaced payment of 100 would block this account.
    let mut node = ScriptedNode {
        record: AccountRecord {
            balance: Amount(50),
            nonce: Nonce(2),
            ..AccountRecord::default()
        },
        displaced: Some(hash),
        account_head: END_BLOCK,
        status_head: END_BLOCK,
        ..ScriptedNode::default()
    };
    let mut refreshed_at = None;
    assert!(!refresh(&node, &wallet, &mut refreshed_at).await.unwrap());
    assert_eq!(refreshed_at, None);
    assert_eq!(stats(&wallet).pending, 1);

    assert_eq!(node.asked.borrow().len(), 0);
    node.account_head = BlockHash::default();
    assert!(!refresh(&node, &wallet, &mut refreshed_at).await.unwrap());
    assert_eq!(refreshed_at, None);
    assert_eq!(stats(&wallet).pending, 1);

    node.status_head = BlockHash::default();
    assert!(refresh(&node, &wallet, &mut refreshed_at).await.unwrap());
    let after = stats(&wallet);
    assert_eq!((after.confirmed, after.pending, after.waiting), (0, 0, 0));
    assert!(lock(&wallet).may_send(0));

    // A reorg can change the winner without changing the account's nonce.
    node.displaced = None;
    node.statuses
        .insert(hash, Ok(status_of(DelayedState::Waiting)));
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(stats(&wallet).confirmed, 1);
    assert_eq!(ends(&wallet), (1, 0, 0));
    assert!(!lock(&wallet).may_send(0));

    node.displaced = Some(hash);
    node.statuses.clear();
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(stats(&wallet).reverted, 1);
    assert_eq!(ends(&wallet), (0, 0, 0));
    assert!(lock(&wallet).may_send(0));

    // Undoing both spends makes the original signed transaction pending again.
    node.record = record(1);
    assert!(refresh(&node, &wallet, &mut None).await.unwrap());
    assert_eq!(stats(&wallet).pending, 1);
    let mut wallet = lock(&wallet);
    assert!(!wallet.may_send(0));
    let due = wallet.take_due_rebroadcasts(1_000 + CONFIG.rebroadcast_after_secs);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1.tx_hash(CONFIG.chain_id), hash);
}

#[tokio::test]
async fn test_a_refresh_carries_a_pending_change_through_to_the_hold() {
    // After setup the account sent a cancel at nonce 1. A block
    // stamped 1_010 includes it, and the node's head shows it pending until 1_012.
    let mut wallet = Wallet::new(vec![delayed_account(), single_key_account(2)], CONFIG);
    wallet.observe_account(0, record(1), 1_000, |_| true);
    wallet.observe_policy_state(0, observed(delayed_account().policy().clone()));

    let cancel = Order::Cancel { price: GasPrice(3) };
    wallet.sign_and_record(0, cancel, 1_000).unwrap();
    let wallet = Arc::new(Mutex::new(wallet));
    let address = lock(&wallet).address(0);
    let policy = delayed_account().policy().clone();
    let mut node = ScriptedNode {
        record: record(2),
        ..ScriptedNode::default()
    };
    let pending = PendingPolicyChange::schedule(
        PolicyRef::Stored(&policy),
        None,
        policy.clone(),
        TripletIndex::new(0).unwrap(),
        true,
        1010,
        Delay::Zero,
    )
    .unwrap();
    node.policy_states.insert(
        address,
        PolicyStateAtHead {
            pending: Some((pending, 1610)),
            ..observed(policy.clone())
        },
    );
    refresh(&node, &wallet, &mut None).await.unwrap();
    assert!(!lock(&wallet).may_send(0));
    assert_eq!(
        lock(&wallet).prepare(0, payment()).err(),
        Some(OrderError::ChangePending)
    );
    // The other account, which the node holds no policy of, is not held.
    assert!(lock(&wallet).may_send(1));
    // The account's row then gives no policy in force: the wallet keeps the policy it saw, and
    // the hold with it.
    node.policy_states.insert(address, observed(policy));
    refresh(&node, &wallet, &mut None).await.unwrap();
    assert!(lock(&wallet).may_send(0));
    assert!(lock(&wallet).prepare(0, payment()).is_ok());
}

#[tokio::test]
async fn test_a_refresh_changes_the_signing_key_and_invalidates_the_old_signature() {
    // Account 0 guards account 1, which its guardian recovers to the key of seed 7.
    let guardian = single_key_account(1);
    let key = SigningKey::slh_blake2s_128s(&[3; 48]);
    let policy = policy(&key, Some(guardian.address()));
    let recovery_key = SigningKey::slh_blake2s_128s(&[7; 48]);
    let recovery_key_hash = recovery_key.public_key().key_hash();
    let recovered = policy
        .with_single_key(recovery_key.public_key().clone())
        .unwrap();
    let address = key.address();
    let key_hash = key.public_key().key_hash();
    let account = WalletAccount::with_guardian(key, policy, &guardian)
        .unwrap()
        .with_recovery_key(recovery_key)
        .unwrap();
    let wallet = Arc::new(Mutex::new(Wallet::new(vec![guardian, account], CONFIG)));
    let mut node = ScriptedNode {
        record: record(5),
        ..ScriptedNode::default()
    };

    // The recovery is in force at the node's head: the recovery key signs.
    node.policy_states.insert(address, observed(recovered));
    refresh(&node, &wallet, &mut None).await.unwrap();
    assert_eq!(owner_of_payment(&wallet), Some(recovery_key_hash));

    // Roll back the recovery while a payment at the same nonce is in flight.
    let mut driver = WalletLoop::new(Arc::clone(&wallet), Routing::AllPeers);
    driver.failed_at.resize(2, None);
    driver.next_account = 1;
    let transfer = payment();
    let mut orders = move |_: usize, _: Nonce| transfer.clone();
    assert!(driver.start_signing(&mut orders, 2));
    node.policy_states.remove(&address);
    refresh(&node, &wallet, &mut None).await.unwrap();
    assert_eq!(owner_of_payment(&wallet), Some(key_hash));
    let completion = driver.next_signature().await.unwrap().unwrap();
    assert_eq!(completion.account, 1);
    assert!(lock(&wallet).may_send(1));
    assert_eq!(lock(&wallet).record(1).nonce, completion.nonce);
    assert_eq!(driver.revalidate(completion, 2), None);
}

/// The hash of the key that signs a payment of `wallet`'s account 1 for its owner.
fn owner_of_payment(wallet: &SharedWallet) -> Option<KeyHash> {
    let unsigned = lock(wallet).prepare(1, payment()).unwrap();
    unsigned
        .sign()
        .transaction
        .authorization
        .sender()
        .first()
        .map(|entry| entry.public_key().key_hash())
}

#[test]
fn test_an_urgent_order_goes_first_until_it_fails_and_the_others_take_turns() {
    /// Orders whose only urgent one is `account`'s at `nonce`.
    struct UrgentAt {
        account: usize,
        nonce: Nonce,
    }
    impl OrderSource for UrgentAt {
        fn next_order(&mut self, _account: usize, _nonce: Nonce) -> Order {
            Order::Cancel { price: GasPrice(3) }
        }
        fn is_urgent(&self, account: usize, nonce: Nonce) -> bool {
            account == self.account && nonce == self.nonce
        }
    }
    let mut wallet = Wallet::new((1..=3).map(single_key_account), CONFIG);
    for account in 0..3 {
        wallet.observe_account(account, record(5), 1_000, |_| true);
    }
    let in_turn = |account| {
        Some(Sender {
            account,
            urgent: false,
        })
    };
    let next_sender =
        |wallet: &Wallet, orders: &dyn OrderSource, next_account, failed_at: &[Option<Nonce>]| {
            super::next_sender(wallet, orders, next_account, failed_at, &HashSet::new())
        };
    // No order is urgent: the turn goes on from `next_account`.
    let none_urgent = |_: usize, _: Nonce| Order::Cancel { price: GasPrice(3) };
    assert_eq!(
        next_sender(&wallet, &none_urgent, 1, &NONE_FAILED),
        in_turn(1)
    );
    assert_eq!(
        next_sender(&wallet, &none_urgent, 2, &NONE_FAILED),
        in_turn(2)
    );
    // An account that may not send is passed over, wrapping around.
    wallet.sign_and_record(2, payment(), 1_000).unwrap();
    assert_eq!(
        next_sender(&wallet, &none_urgent, 2, &NONE_FAILED),
        in_turn(0)
    );

    // Account 1's order at nonce 5 is urgent: it goes before account 0, whose turn it is.
    let urgent = UrgentAt {
        account: 1,
        nonce: Nonce(5),
    };
    assert_eq!(
        next_sender(&wallet, &urgent, 0, &NONE_FAILED),
        Some(Sender {
            account: 1,
            urgent: true,
        })
    );
    // An urgent order at another nonce, or of an account that may not send, waits its turn.
    let other_nonce = UrgentAt {
        account: 1,
        nonce: Nonce(6),
    };
    assert_eq!(
        next_sender(&wallet, &other_nonce, 0, &NONE_FAILED),
        in_turn(0)
    );
    let busy = UrgentAt {
        account: 2,
        nonce: Nonce(5),
    };
    assert_eq!(next_sender(&wallet, &busy, 0, &NONE_FAILED), in_turn(0));

    // Account 1's urgent order was not sent at nonce 5: there it waits its turn like any
    // other. One that failed at an earlier nonce goes first again.
    let failed_at_5 = [None, Some(Nonce(5)), None];
    assert_eq!(next_sender(&wallet, &urgent, 0, &failed_at_5), in_turn(0));
    assert_eq!(next_sender(&wallet, &urgent, 1, &failed_at_5), in_turn(1));
    assert_eq!(
        next_sender(&wallet, &urgent, 0, &[None, Some(Nonce(4)), None]),
        Some(Sender {
            account: 1,
            urgent: true,
        })
    );

    // None may send: no sender.
    wallet.sign_and_record(0, payment(), 1_000).unwrap();
    wallet.sign_and_record(1, payment(), 1_000).unwrap();
    assert_eq!(next_sender(&wallet, &urgent, 0, &NONE_FAILED), None);
}

/// The block of the test's release phase.
const END_BLOCK: BlockHash = BlockHash(Digest([0xe1; 32]));

/// The node's answers as a test sets them, with the questions it was asked.
#[derive(Default)]
struct ScriptedNode {
    /// The record of every account, whatever its address.
    record: AccountRecord,
    /// The policy in force of each account at the node's head, with its pending change while
    /// that change is not due, or the error of a row that gives none; an account not here has
    /// its initial policy.
    policy_states: HashMap<Address, PolicyStateAtHead>,
    /// What the node's status index says of each transfer, or the error of an index that
    /// breaks its rules; a transfer not here is one whose request the current chain does not
    /// hold.
    statuses: HashMap<TxHash, Result<DelayedStatus, DelayedStatusError>>,
    displaced: Option<TxHash>,
    /// The highest block whose transactions the node pruned. Every transaction it includes is
    /// in block 1.
    pruned_up_to: Height,
    account_head: BlockHash,
    status_head: BlockHash,
    /// The hashes of each `tx_statuses` call, in order.
    asked: RefCell<Vec<Vec<TxHash>>>,
}

impl NodeReads for ScriptedNode {
    async fn head_hash(&self) -> Result<BlockHash, ServiceStopped> {
        Ok(BlockHash::default())
    }

    async fn account(&self, address: Address) -> Result<AccountAtHead, ServiceStopped> {
        Ok(AccountAtHead {
            head: head(self.account_head),
            record: self.record.clone(),
            policy_state: self
                .policy_states
                .get(&address)
                .cloned()
                .unwrap_or_default(),
        })
    }

    async fn tx_statuses(&self, tx_hashes: Vec<TxHash>) -> Result<Vec<TxStatus>, ServiceStopped> {
        let statuses = tx_hashes
            .iter()
            .map(|tx_hash| TxStatus {
                head: head(self.status_head),
                txs_kept_from_height: self.pruned_up_to.plus(1),
                inclusion: (Some(*tx_hash) != self.displaced && self.pruned_up_to < Height(1))
                    .then_some(TxInclusion {
                        block_hash: self.status_head,
                        height: Height(1),
                        position: 0,
                    }),
                delayed: self.statuses.get(tx_hash).copied().transpose(),
            })
            .collect();
        self.asked.borrow_mut().push(tx_hashes);
        Ok(statuses)
    }
}

fn head(hash: BlockHash) -> ChainHead {
    ChainHead {
        hash,
        height: Height(1),
        total_work: Default::default(),
    }
}

/// A wallet of [`delayed_account`], which paid at nonces 0 and 1, both payments included.
/// Returns it with the hashes of the two transfers.
fn wallet_with_two_delayed_transfers() -> (SharedWallet, [TxHash; 2]) {
    let mut wallet = Wallet::new(vec![delayed_account()], CONFIG);
    wallet.observe_policy_state(0, observed(delayed_account().policy().clone()));
    let mut transfers = [TxHash::default(); 2];
    for (nonce, transfer) in (0u64..).zip(&mut transfers) {
        wallet.observe_account(0, record(nonce), 1_000, |_| true);
        *transfer = wallet
            .sign_and_record(0, payment(), 1_000)
            .unwrap()
            .tx_hash(CONFIG.chain_id);
    }
    wallet.observe_account(0, record(2), 1_001, |_| true);
    (Arc::new(Mutex::new(wallet)), transfers)
}

/// The account of key 1 whose transfers and owner's changes wait 2 seconds.
fn observed(policy: AccountPolicy) -> PolicyStateAtHead {
    PolicyStateAtHead {
        active: Some(policy),
        ..PolicyStateAtHead::default()
    }
}

fn policy(key: &SigningKey, guardian: Option<Address>) -> AccountPolicy {
    let mut changes = vec![Triplet::new(false, 1, Delay::TenMinutes).unwrap()];
    if guardian.is_some() {
        changes.push(Triplet::new(true, 0, Delay::TwoHours).unwrap());
    }
    AccountPolicy::new(
        BoundedVec::new(vec![
            LogicalKey::new(key.public_key().clone(), None).unwrap(),
        ])
        .unwrap(),
        BoundedVec::new(vec![
            Triplet::new(guardian.is_some(), 1, Delay::TenMinutes).unwrap(),
        ])
        .unwrap(),
        BoundedVec::new(changes).unwrap(),
        guardian,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap()
}

fn delayed_account() -> WalletAccount {
    let key = SigningKey::slh_blake2s_128s(&[1; 48]);
    let policy = policy(&key, None);
    WalletAccount::new(key, policy).unwrap()
}

/// A record of 10,000,000 at `nonce`.
fn record(nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(10_000_000),
        nonce: Nonce(nonce),
        ..AccountRecord::default()
    }
}

/// (waiting, released, dropped) of `wallet`'s stats.
fn ends(wallet: &SharedWallet) -> (u64, u64, u64) {
    let stats = stats(wallet);
    (stats.waiting, stats.released, stats.dropped)
}

/// What the status index says of a transfer in `state`, with the release time of its request.
fn status_of(state: DelayedState) -> DelayedStatus {
    DelayedStatus {
        state,
        release_time: 1_005,
    }
}

/// No order of the test's three accounts failed.
const NONE_FAILED: [Option<Nonce>; 3] = [None; 3];

const CONFIG: WalletConfig = WalletConfig {
    chain_id: ChainId::from_static("DEV_5"),
    rebroadcast_after_secs: 30,
    keep_nonces: 2,
};

/// A payment of 100 at a price of 3.
fn payment() -> Payment {
    Payment {
        transfers: Transfers::new(vec![Transfer {
            recipient: SigningKey::slh_blake2s_128s(&[9; 48]).address(),
            amount: Amount(100),
        }])
        .unwrap(),
        price: GasPrice(3),
        metadata: None,
    }
}

/// The account of key `seed` that signs alone and pays at once.
fn single_key_account(seed: u8) -> WalletAccount {
    let key = SigningKey::slh_blake2s_128s(&[seed; 48]);
    let policy = AccountPolicy::single_key(key.public_key().clone());
    WalletAccount::new(key, policy).unwrap()
}

#[tokio::test]
async fn test_parallel_signing_reserves_distinct_senders_until_collection() {
    let mut wallet = Wallet::new((1..=3).map(single_key_account), CONFIG);
    for account in 0..3 {
        wallet.observe_account(account, record(5), 1_000, |_| true);
    }
    let shared = Arc::new(Mutex::new(wallet));
    let mut driver = WalletLoop::new(Arc::clone(&shared), Routing::OnePeerPerAccount);
    driver.failed_at.resize(3, None);
    let transfer = payment();
    let mut orders = move |_: usize, _: Nonce| transfer.clone();
    for _ in 0..3 {
        assert!(driver.start_signing(&mut orders, 3));
    }
    assert!(!driver.start_signing(&mut orders, 3));
    assert_eq!(driver.num_signing(), 3);
    assert_eq!(driver.reserved, HashSet::from([0, 1, 2]));
    assert_eq!(stats(&shared).sent, 0);

    // One nonce moved while signing. The last sender is no longer active.
    lock(&shared).observe_account(1, record(6), 1_001, |_| true);
    let mut accepted = Vec::new();
    for _ in 0..3 {
        let completion = driver.next_signature().await.unwrap().unwrap();
        let account = completion.account;
        if let Some(signed) = driver.revalidate(completion, 2) {
            accepted.push((account, signed.nonce));
        }
    }
    assert_eq!(accepted, [(0, Nonce(5))]);
    assert_eq!(driver.num_signing(), 0);
    assert_eq!(driver.reserved, HashSet::new());
    // Even a still-active sender cannot pay if there is no other ready account.
    assert!(driver.start_signing(&mut orders, 2));
    let completion = driver.next_signature().await.unwrap().unwrap();
    assert_eq!(completion.account, 0);
    assert_eq!(driver.revalidate(completion, 1), None);
    driver.next_account = 0;
    assert!(driver.start_signing(&mut orders, 2));
    let completion = driver.next_signature().await.unwrap().unwrap();
    assert_eq!(completion.account, 0);
    // A balance change can invalidate a payment even at the same nonce.
    lock(&shared).observe_account(
        0,
        AccountRecord {
            balance: Amount(0),
            ..record(5)
        },
        1_002,
        |_| true,
    );
    assert_eq!(driver.revalidate(completion, 2), None);
    assert_eq!(stats(&shared).sent, 0);
}

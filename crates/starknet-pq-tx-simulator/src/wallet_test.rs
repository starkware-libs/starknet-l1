use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, SeedSource,
};
use starknet_pq_ledger_core::{
    AccountPolicyState, Amount, BLOCK_GAS_LIMIT, BoundedVec, DelayParams, Digest, FeeParams,
    LogicalKey, METADATA_BYTES, PendingPolicyChange, PreparationError, PublicKey,
    SignaturePosition, SignatureScheme, SignerError, TokenId, Transfer, Triplet,
};
use starknet_pq_p2p::executor::Executor;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::storage::{MemoryStorage, StateRow, Storage, WriteOp};
use starknet_pq_p2p::transfer_status::DropReason;
use starknet_pq_p2p::tx_execution::{ExecutionParams, TxFailure};

use starknet_pq_p2p::units::Height;

use super::*;

const NETWORK: ChainId = ChainId::from_static("DEV_5");
const CONFIG: WalletConfig = WalletConfig {
    chain_id: NETWORK,
    rebroadcast_after_secs: 30,
    keep_nonces: 2,
};
const FUNDS: u128 = 10_000_000;

fn key(seed: u8) -> SigningKey {
    SigningKey::slh_blake2s_128s(&[seed; 48])
}

/// Start the fixture with the requested policies already in force.
fn configured_wallet(accounts: Vec<WalletAccount>, config: WalletConfig) -> Wallet {
    let mut wallet = Wallet::new(accounts, config);
    for entry in &mut wallet.accounts {
        entry.policy_state = configured_in_force(entry.account.policy.clone());
    }
    wallet
}

/// The policy of a single-key account of key `seed`.
fn single_policy(seed: u8) -> AccountPolicy {
    AccountPolicy::single_key(key(seed).public_key().clone())
}

/// The account of key `seed` under its single-key policy.
fn account(seed: u8) -> WalletAccount {
    WalletAccount::new(key(seed), single_policy(seed)).expect("the policy lists the key")
}

/// A wallet of accounts 1 and 2, each observed with `FUNDS` at nonce 0.
fn wallet() -> Wallet {
    let mut wallet = Wallet::new(vec![account(1), account(2)], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    wallet.observe(1, record(FUNDS, 0), 1_000);
    wallet
}

fn record(balance: u128, nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        ..AccountRecord::default()
    }
}

/// A payment of `amount` to account 9 at a price of 3.
fn payment(amount: u128) -> Payment {
    payment_to(key(9).address(), amount)
}

/// The body of `transaction`, an action's.
fn body_of(transaction: &Transaction) -> &TxBody {
    &transaction.body
}

/// A payment of `amount` to `recipient` at a price of 3.
fn payment_to(recipient: Address, amount: u128) -> Payment {
    Payment {
        transfers: Transfers::new(vec![Transfer {
            recipient,
            amount: Amount(amount),
        }])
        .unwrap(),
        price: GasPrice(3),
        metadata: None,
    }
}

#[test]
fn test_wallet_rejects_self_payment_and_overflow_then_combines_and_sorts_a_valid_batch() {
    let mut wallet = configured_wallet(vec![account(1)], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let own = payment_to(wallet.address(0), 1);
    assert_eq!(
        wallet.sign_and_record(0, own, 1_000),
        Err(OrderError::InvalidBody(TxBodyError::SelfTransfer))
    );
    let transfer = |byte, amount| Transfer {
        recipient: Address::from([byte; 32]),
        amount: Amount(amount),
    };
    let batch = |entries| Payment {
        transfers: Transfers::new(entries).unwrap(),
        price: GasPrice(3),
        metadata: None,
    };
    for second_recipient in [2, 3] {
        let order = batch(vec![transfer(2, u128::MAX), transfer(second_recipient, 1)]);
        assert_eq!(
            wallet.sign_and_record(0, order, 1_000),
            Err(OrderError::ArithmeticOverflow)
        );
    }
    assert_eq!(
        OrderError::ArithmeticOverflow.to_string(),
        "the transfer total or transaction cost exceeds the amount range"
    );
    assert_eq!(wallet.stats().sent, 0);
    let order = batch(vec![transfer(3, 10), transfer(2, 2), transfer(3, 5)]);
    let signed = wallet.sign_and_record(0, order, 1_000).unwrap();
    assert_eq!(
        signed.body.action,
        Action::Transfer {
            triplet_index: first(),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![transfer(2, 2), transfer(3, 15)]).unwrap()
        }
    );
}

#[test]
fn test_wallet_signs_a_transfer_without_recipients() {
    let mut wallet = configured_wallet(vec![account(1)], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let empty_payment = Payment {
        transfers: Transfers::new(vec![]).unwrap(),
        ..payment(1)
    };
    let signed_payment = wallet.sign_and_record(0, empty_payment, 1_000).unwrap();
    assert_eq!(
        signed_payment.body.action,
        Action::Transfer {
            triplet_index: first(),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![]).unwrap()
        }
    );
}

#[test]
fn test_a_payment_carries_the_metadata_it_names_and_none_otherwise() {
    let mut wallet = configured_wallet(vec![account(1), account(2), account(3)], CONFIG);
    for account in 0..3 {
        wallet.observe(account, record(FUNDS, 0), 1_000);
    }
    // No metadata unless the payment names some.
    let without = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert_eq!(body_of(&without).metadata, None);
    assert_eq!(body_of(&without).encoded_len(), 113);
    // The metadata the payment names is in the body the key signs, as it is.
    let metadata = Metadata(core::array::from_fn(|index| {
        0x40 + u8::try_from(index).unwrap()
    }));
    let with = wallet
        .sign_and_record(
            1,
            Payment {
                metadata: Some(metadata),
                ..payment(100)
            },
            1_000,
        )
        .unwrap();
    assert_eq!(body_of(&with).metadata, Some(metadata));
    assert_eq!(body_of(&with).encoded_len(), 145);
    assert_roles(&with, Some(2), None);
    // 32 zero bytes are metadata like any other, not none.
    let zeros = wallet
        .sign_and_record(
            2,
            Payment {
                metadata: Some(Metadata([0; METADATA_BYTES])),
                ..payment(100)
            },
            1_000,
        )
        .unwrap();
    assert_eq!(
        body_of(&zeros).metadata,
        Some(Metadata([0; METADATA_BYTES]))
    );
    assert_eq!(body_of(&zeros).encoded_len(), 145);
}

#[test]
fn test_the_balance_of_a_payment_with_metadata_covers_the_gas_of_its_32_bytes() {
    let with_metadata = || Payment {
        metadata: Some(Metadata([0x5a; METADATA_BYTES])),
        ..payment(100)
    };
    let mut wallet = configured_wallet(vec![account(1)], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let max_cost_without = max_cost_of(&wallet, 0, payment(100));
    let max_cost_with = max_cost_without + 3 * 32 * 16;
    // A balance that covers the payment with no metadata is short of the one with.
    wallet.observe(0, record(max_cost_without, 0), 1_000);
    assert!(wallet.prepare(0, payment(100)).is_ok());
    assert_eq!(
        wallet.prepare(0, with_metadata()).err(),
        Some(OrderError::InsufficientFunds)
    );
    wallet.observe(0, record(max_cost_with - 1, 0), 1_000);
    assert_eq!(
        wallet.prepare(0, with_metadata()).err(),
        Some(OrderError::InsufficientFunds)
    );
    wallet.observe(0, record(max_cost_with, 0), 1_000);
    assert_eq!(
        wallet.prepare(0, with_metadata()).unwrap().body.metadata,
        Some(Metadata([0x5a; METADATA_BYTES]))
    );
}

#[test]
fn an_account_is_a_key_and_a_policy_the_key_signs_for_alone() {
    let account = account(1);
    assert_eq!(account.key().public_key(), key(1).public_key());
    assert_eq!(account.policy(), &single_policy(1));
    // A policy that does not list the key.
    assert_eq!(
        WalletAccount::new(key(1), single_policy(2)).err(),
        Some(WalletAccountError::KeyNotInPolicy {
            key_hash: key(1).public_key().key_hash()
        })
    );
    // A policy that lists the key and asks for a second signature.
    let two_of_two = policy(&[1, 2], 2, None, false, Some(1));
    assert_eq!(
        WalletAccount::new(key(1), two_of_two).err(),
        Some(WalletAccountError::ThresholdAboveOne { threshold: 2 })
    );
    // One of two keys signs alone: the wallet can send from it.
    let one_of_two = policy(&[1, 2], 1, None, false, Some(1));
    assert!(WalletAccount::new(key(1), one_of_two).is_ok());
    assert_eq!(
        WalletAccountError::ThresholdAboveOne { threshold: 2 }.to_string(),
        "the requested policy asks for 2 signatures, and the wallet signs with one key"
    );
}

/// The policy of the account of key `seed`, whose transfers wait 2
/// seconds and whose guardian is `guardian`.
fn guarded_policy(seed: u8, guardian: &WalletAccount) -> AccountPolicy {
    policy(&[seed], 1, Some(guardian.address()), false, Some(1))
}

#[test]
fn test_an_account_with_a_guardian_is_paid_from_only_with_its_guardian_s_key() {
    let guardian = account(1);
    let guardian_address = guardian.address();
    let guarded = guarded_policy(3, &guardian);
    // A transfer of the account needs its guardian's signature.
    assert_eq!(
        WalletAccount::new(key(3), guarded.clone()).err(),
        Some(WalletAccountError::NoGuardianKey {
            guardian: guardian_address
        })
    );
    // Another account as its guardian, or a guardian for an account that names none.
    let other = account(2);
    assert_eq!(
        WalletAccount::with_guardian(key(3), guarded.clone(), &other).err(),
        Some(WalletAccountError::NotTheGuardian {
            named: Some(guardian_address),
            given: other.address(),
        })
    );
    assert_eq!(
        WalletAccount::with_guardian(key(3), single_policy(3), &guardian).err(),
        Some(WalletAccountError::NotTheGuardian {
            named: None,
            given: guardian_address,
        })
    );
    // The account's own key is checked as without a guardian.
    assert_eq!(
        WalletAccount::with_guardian(key(4), guarded.clone(), &guardian).err(),
        Some(WalletAccountError::KeyNotInPolicy {
            key_hash: key(4).public_key().key_hash()
        })
    );
    assert_eq!(
        WalletAccountError::NoGuardianKey {
            guardian: guardian_address
        }
        .to_string(),
        format!(
            "the requested policy names the guardian {guardian_address}, and the wallet \
             holds no key of it"
        )
    );

    // Its payment is signed by both: its key and the guardian's, over the body's hash.
    let account = WalletAccount::with_guardian(key(3), guarded.clone(), &guardian)
        .expect("the policy lists the key and names the guardian");
    assert!(account.transfers_wait());
    let mut wallet = configured_wallet(vec![account], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert_eq!(body_of(&tx).sender, key(3).address());
    assert_roles(&tx, Some(3), Some(1));
}

#[test]
fn test_the_balance_of_an_account_with_a_guardian_covers_both_signatures() {
    let guardian = account(1);
    let guarded = guarded_policy(3, &guardian);
    let account = WalletAccount::with_guardian(key(3), guarded.clone(), &guardian)
        .expect("the policy lists the key and names the guardian");
    let mut wallet = configured_wallet(vec![account], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let unsigned = wallet.prepare(0, payment(100)).unwrap();
    let max_gas = upper_bound_with_signers(&unsigned.body, &signers(true));
    let max_cost = action_max_cost(&unsigned.body, max_gas).unwrap().0;
    // The owner's signature alone costs less: a balance that covers only that is short.
    let owner_alone = action_max_cost(
        &unsigned.body,
        upper_bound_with_signers(&unsigned.body, &signers(false)),
    )
    .unwrap()
    .0;
    assert!(owner_alone < max_cost, "{owner_alone} {max_cost}");
    wallet.observe(0, record(max_cost - 1, 0), 1_000);
    assert_eq!(
        wallet.prepare(0, payment(100)).err(),
        Some(OrderError::InsufficientFunds)
    );
    wallet.observe(0, record(max_cost, 0), 1_000);
    assert!(wallet.prepare(0, payment(100)).is_ok());
}

#[test]
fn test_setup_uses_the_initial_key_and_the_guardian_can_cosign_at_nonce_zero() {
    let guardian = account(1);
    let target = guarded_policy(3, &guardian);
    let guarded = WalletAccount::with_guardian(key(3), target.clone(), &guardian).unwrap();
    let mut wallet = Wallet::new(vec![guardian, guarded], CONFIG);
    wallet.observe(1, record(FUNDS, 0), 1_000);
    // Only setup may spend nonce zero when the requested policy differs.
    for order in [Order::Pay(payment(100)), CANCEL, OVERDRAW, RECOVER] {
        assert_eq!(
            wallet.sign_and_record(1, order, 1_000),
            Err(OrderError::SetupRequired)
        );
    }
    assert_eq!(wallet.stats().sent, 0);
    let setup = Order::Configure { price: GasPrice(3) };
    let tx = wallet.sign_and_record(1, setup.clone(), 1_000).unwrap();
    let body = body_of(&tx);
    assert_eq!(body.sender, key(3).address());
    assert_eq!(body.nonce, Nonce(0));
    assert_roles(&tx, Some(3), None);
    assert_eq!(
        body.action,
        Action::ChangePolicy {
            triplet_index: first(),
            stop_actions: true,
            proposed_policy: target.clone()
        }
    );
    wallet.observe(1, record(FUNDS, 1), 1_001);
    wallet.observe_policy_state(1, after_one_change(target, None));
    assert_eq!(
        wallet.prepare(1, setup).err(),
        Some(OrderError::AlreadyUsed)
    );
    assert!(wallet.may_send(1));
    assert_roles(&signed(&wallet, 1, payment(100)), Some(3), Some(1));
    wallet.observe(1, record(FUNDS, 0), 1_002);
    wallet.observe_policy_state(1, PolicyStateAtHead::default());
    assert_eq!(wallet.take_due_rebroadcasts(2_000), vec![(1, tx)]);
    wallet.forget(1, Nonce(0));
    assert_eq!(
        wallet.prepare(1, payment(100)).err(),
        Some(OrderError::SetupRequired)
    );
}

#[test]
fn a_payment_is_signed_by_the_account_at_its_nonce() {
    let mut wallet = wallet();
    assert_eq!(wallet.num_accounts(), 2);
    // The initial key hash is the address.
    assert_eq!(wallet.address(0), key(1).address());
    wallet.observe(0, record(FUNDS, 7), 1_000);
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert_eq!(
        body_of(&tx),
        &TxBody {
            version: TransactionVersion::V1,
            sender: key(1).address(),
            nonce: Nonce(7),
            price: GasPrice(3),
            action: Action::Transfer {
                triplet_index: first(),
                token_id: TokenId::Strk,
                transfers: payment(100).transfers
            },
            metadata: None,
        }
    );
    assert_roles(&tx, Some(1), None);
    assert_eq!(
        single_policy(1).keys()[0].slots().next(),
        Some(key(1).public_key())
    );
    assert_eq!(wallet.record(0), &record(FUNDS, 7));
}

#[test]
fn test_an_accounts_first_payment_uses_nonce_zero() {
    let mut wallet = wallet();
    let first = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert_eq!(body_of(&first).nonce, Nonce(0));
    // The signature is by the key the requested policy lists.
    assert_roles(&first, Some(1), None);
    // The next one, once the first is included, carries none.
    wallet.observe(0, record(FUNDS - 500, 1), 1_000);
    let second = wallet.sign_and_record(0, payment(100), 1_010).unwrap();
    assert_eq!(body_of(&second).nonce, Nonce(1));
}

#[test]
fn an_account_has_a_single_live_transaction() {
    let mut wallet = wallet();
    assert!(wallet.is_idle(0));
    wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert!(!wallet.is_idle(0));
    assert!(wallet.is_idle(1), "the other account is free");
    assert_eq!(
        wallet.sign_and_record(0, payment(100), 1_001),
        Err(OrderError::Busy)
    );
    // The state shows the transaction included: the account can send again, at the next nonce.
    wallet.observe(0, record(FUNDS - 500, 1), 1_000);
    assert!(wallet.is_idle(0));
    let next = wallet.sign_and_record(0, payment(100), 1_010).unwrap();
    assert_eq!(body_of(&next).nonce, Nonce(1));
}

#[test]
fn the_balance_must_cover_the_most_the_payment_can_cost() {
    let mut wallet = wallet();
    let draft = TxBody {
        version: TransactionVersion::V1,
        sender: wallet.address(0),
        nonce: Nonce(0),
        price: GasPrice(3),
        action: Action::Transfer {
            triplet_index: first(),
            token_id: TokenId::Strk,
            transfers: payment(100).transfers,
        },
        metadata: None,
    };
    // The wallet budgets for the recipient being a new record, under its one signature.
    let max_gas = upper_bound_with_signers(&draft, &signers(false));
    let max_cost = 100 + 3 * u128::from(max_gas.0);
    wallet.observe(0, record(max_cost - 1, 0), 1_000);
    assert_eq!(
        wallet.sign_and_record(0, payment(100), 1_000),
        Err(OrderError::InsufficientFunds)
    );
    let price = GasPrice(u128::MAX);
    for order in [
        Order::Pay(Payment {
            price,
            ..payment(100)
        }),
        Order::Overdraw {
            recipient: key(9).address(),
            price,
        },
    ] {
        assert_eq!(
            wallet.sign_and_record(0, order, 1_000),
            Err(OrderError::ArithmeticOverflow)
        );
    }
    assert!(wallet.is_idle(0), "nothing was recorded");
    wallet.observe(0, record(max_cost, 0), 1_000);
    assert!(wallet.sign_and_record(0, payment(100), 1_000).is_ok());
    assert_eq!(wallet.stats().sent, 1);
}

#[test]
fn stats_follow_sending_confirmation_and_balances() {
    let mut wallet = wallet();
    assert_eq!(
        wallet.stats(),
        WalletStats {
            num_accounts: 2,
            balance: Amount(2 * FUNDS),
            ..WalletStats::default()
        }
    );
    wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.sign_and_record(1, payment(100), 1_000).unwrap();
    let stats = wallet.stats();
    assert_eq!((stats.sent, stats.pending, stats.confirmed), (2, 2, 0));
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    let stats = wallet.stats();
    assert_eq!((stats.sent, stats.pending, stats.confirmed), (2, 1, 1));
    assert_eq!(stats.balance, Amount(2 * FUNDS - 400));
    // Observing the same state again changes nothing.
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    assert_eq!(wallet.stats(), stats);
    assert!(stats.to_string().contains("sent=2 confirmed=1 pending=1"));
}

#[test]
fn a_transaction_not_included_in_time_is_announced_again() {
    let mut wallet = wallet();
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert!(wallet.take_due_rebroadcasts(1_029).is_empty());
    assert_eq!(wallet.take_due_rebroadcasts(1_030), vec![(0, tx.clone())]);
    // The clock starts again from the rebroadcast.
    assert!(wallet.take_due_rebroadcasts(1_059).is_empty());
    assert_eq!(wallet.take_due_rebroadcasts(1_060), vec![(0, tx)]);
    assert_eq!(wallet.stats().rebroadcasts, 2);
    // Once included, it is never announced again.
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    assert!(wallet.take_due_rebroadcasts(9_999).is_empty());
}

#[test]
fn a_payment_prepared_and_signed_apart_is_recorded_only_when_handed_back() {
    let mut wallet = wallet();
    let unsigned = wallet.prepare(0, payment(100)).unwrap();
    // Nothing is recorded while it is being signed.
    assert!(wallet.is_idle(0));
    assert_eq!(wallet.stats().sent, 0);
    let signed_order = unsigned.sign();
    assert_eq!(signed_order.nonce, Nonce(0));
    assert_eq!(body_of(&signed_order.transaction).nonce, Nonce(0));
    assert_roles(&signed_order.transaction, Some(1), None);
    wallet.record_sent(0, signed_order.clone(), 1_000);
    assert!(!wallet.is_idle(0));
    assert_eq!(wallet.stats().sent, 1);
    assert_eq!(
        wallet.prepare(0, payment(100)).err(),
        Some(OrderError::Busy)
    );
    assert_eq!(
        wallet.take_due_rebroadcasts(1_030),
        vec![(0, signed_order.transaction)]
    );
}

#[test]
fn a_new_peer_makes_the_pending_transactions_due_at_once() {
    let mut wallet = wallet();
    let _included = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    let pending = wallet.sign_and_record(1, payment(100), 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    assert!(wallet.take_due_rebroadcasts(1_001).is_empty());
    wallet.make_rebroadcasts_due();
    // The transaction comes with the number of its account, the wallet's second.
    assert_eq!(wallet.take_due_rebroadcasts(1_001), vec![(1, pending)]);
    // The clock starts again from that announcement.
    assert!(wallet.take_due_rebroadcasts(1_030).is_empty());
}

#[test]
fn a_reorg_makes_a_confirmed_transaction_pending_again_without_signing_a_new_one() {
    let mut wallet = wallet();
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    assert_eq!(wallet.stats().confirmed, 1);
    // The block that included it left the chain: the account is back at nonce 0.
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let stats = wallet.stats();
    assert_eq!((stats.confirmed, stats.pending, stats.reverted), (0, 1, 1));
    assert!(!wallet.is_idle(0));
    assert_eq!(
        wallet.sign_and_record(0, payment(100), 1_100),
        Err(OrderError::Busy)
    );
    // The same transaction is announced again, not a new one for the same nonce.
    assert_eq!(wallet.take_due_rebroadcasts(1_100), vec![(0, tx)]);
    wallet.observe(0, record(FUNDS - 400, 1), 1_000);
    assert_eq!(wallet.stats().confirmed, 1);
}

#[test]
fn sent_transactions_are_remembered_a_few_nonces_back() {
    let mut wallet = wallet();
    for nonce in 0..5u64 {
        wallet.observe(0, record(FUNDS, nonce), 1_000);
        wallet.sign_and_record(0, payment(1), 1_000).unwrap();
    }
    wallet.observe(0, record(FUNDS, 5), 1_000);
    assert_eq!(wallet.stats().confirmed, 5);
    // `keep_nonces` is 2: a reorg back to nonce 3 finds the transaction sent there; one back
    // to nonce 1 does not, and the account is free to sign a new one.
    wallet.observe(0, record(FUNDS, 3), 1_000);
    assert!(!wallet.is_idle(0));
    wallet.observe(0, record(FUNDS, 1), 1_000);
    assert!(wallet.is_idle(0));
}

#[test]
fn a_transaction_the_node_refused_is_forgotten() {
    let mut wallet = wallet();
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.forget(0, body_of(&tx).nonce);
    assert!(wallet.is_idle(0));
    assert_eq!(wallet.stats().sent, 0);
    wallet.forget(0, body_of(&tx).nonce);
    assert_eq!(wallet.stats().sent, 0);
    assert_eq!(
        OrderError::Busy.to_string(),
        "the account's last transaction is not included yet"
    );
}

fn inclusion_at_or_below(wallet: &Wallet, bound_ms: u64) -> u64 {
    wallet
        .timings()
        .inclusion
        .cumulative_counts()
        .find_map(|(upper_bound_ms, count)| (upper_bound_ms == bound_ms).then_some(count))
        .unwrap()
}

#[test]
fn the_time_to_inclusion_runs_from_sending_to_the_first_confirmation() {
    let mut wallet = wallet();
    assert_eq!(wallet.timings().inclusion.count(), 0);
    wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.sign_and_record(1, payment(100), 1_004).unwrap();
    // Not included yet: nothing is timed, however often the account is observed.
    wallet.observe(0, record(FUNDS, 0), 1_005);
    assert_eq!(wallet.timings().inclusion.count(), 0);

    // Account 0's is included 12 seconds after it was sent, account 1's after 46.
    wallet.observe(0, record(FUNDS - 400, 1), 1_012);
    wallet.observe(1, record(FUNDS - 400, 1), 1_050);
    assert_eq!(wallet.timings().inclusion.count(), 2);
    assert_eq!(wallet.timings().inclusion.sum_ms(), 58_000);
    assert_eq!(inclusion_at_or_below(&wallet, 10_000), 0);
    assert_eq!(inclusion_at_or_below(&wallet, 15_000), 1);
    assert_eq!(inclusion_at_or_below(&wallet, 45_000), 1);
    assert_eq!(inclusion_at_or_below(&wallet, 60_000), 2);

    // Observed again, and rebroadcasts in between, do not time it again.
    wallet.observe(0, record(FUNDS - 400, 1), 1_090);
    assert_eq!(wallet.timings().inclusion.count(), 2);
}

#[test]
fn a_reverted_transaction_included_again_is_timed_once() {
    let mut wallet = wallet();
    wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 400, 1), 1_003);
    // A reorg takes it out, and a later block includes it again.
    wallet.observe(0, record(FUNDS, 0), 1_010);
    assert_eq!(wallet.stats().reverted, 1);
    wallet.observe(0, record(FUNDS - 400, 1), 1_200);
    assert_eq!(wallet.stats().confirmed, 1);
    assert_eq!(wallet.timings().inclusion.count(), 1);
    assert_eq!(wallet.timings().inclusion.sum_ms(), 3_000);
}

#[test]
fn a_clock_that_went_back_times_an_inclusion_at_zero() {
    let mut wallet = wallet();
    wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 400, 1), 990);
    assert_eq!(wallet.timings().inclusion.count(), 1);
    assert_eq!(wallet.timings().inclusion.sum_ms(), 0);
    assert_eq!(inclusion_at_or_below(&wallet, 1_000), 1);
}

#[test]
fn signing_times_are_kept_to_the_millisecond() {
    let mut wallet = wallet();
    wallet.record_signing(Duration::from_micros(90_400));
    wallet.record_signing(Duration::from_millis(3));
    wallet.record_signing(Duration::from_secs(11));
    let signing = &wallet.timings().signing;
    assert_eq!(signing.count(), 3);
    assert_eq!(signing.sum_ms(), 90 + 3 + 11_000);
    assert_eq!(
        signing.cumulative_counts().collect::<Vec<_>>(),
        vec![
            (1, 0),
            (2, 0),
            (5, 1),
            (10, 1),
            (25, 1),
            (50, 1),
            (100, 2),
            (250, 2),
            (500, 2),
            (1_000, 2),
            (2_500, 2),
            (5_000, 2),
            (10_000, 2),
        ]
    );
    // Signing is not sending: the wallet's other figures stand.
    assert_eq!(wallet.stats().sent, 0);
    assert_eq!(wallet.timings().inclusion.count(), 0);
}

/// The account of key `seed` whose transfers wait ten minutes.
fn delayed_account(seed: u8) -> WalletAccount {
    WalletAccount::new(key(seed), policy(&[seed], 1, None, false, Some(1))).unwrap()
}

/// A confirmed transfer with a ten-minute base delay.
fn wallet_with_a_delayed_transfer() -> (Wallet, TxHash) {
    let mut wallet = configured_wallet(vec![delayed_account(1)], CONFIG);
    wallet.observe(0, record(FUNDS, 0), 1_000);
    let delayed_transfer = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    assert_eq!(wallet.followed_transactions(), vec![]);
    wallet.observe(0, record(FUNDS - 300, 1), 1_001);
    (wallet, delayed_transfer.tx_hash(NETWORK))
}

/// (waiting, released, dropped) of `wallet`'s stats.
fn ends(wallet: &Wallet) -> (u64, u64, u64) {
    let stats = wallet.stats();
    (stats.waiting, stats.released, stats.dropped)
}

#[test]
fn test_an_included_delayed_transfer_waits_until_a_release_phase_releases_it() {
    let (mut wallet, delayed_tx) = wallet_with_a_delayed_transfer();
    assert_eq!(
        wallet.followed_transactions(),
        vec![(0, Nonce(0), delayed_tx)]
    );
    assert_eq!(ends(&wallet), (1, 0, 0));

    // The node holds no request of it yet, then it waits, then a phase moved it later: it
    // still waits.
    assert_eq!(wallet.observe_release(0, Nonce(0), None), None);
    assert_eq!(wallet.observe_release(0, Nonce(0), waiting(1_005)), None);
    assert_eq!(wallet.observe_release(0, Nonce(0), waiting(1_010)), None);
    assert_eq!(ends(&wallet), (1, 0, 0));

    // Released: reported once, counted once, and still followed.
    assert_eq!(
        wallet.observe_release(0, Nonce(0), released()),
        Some(TransferEnd::Released)
    );
    assert_eq!(wallet.observe_release(0, Nonce(0), released()), None);
    assert_eq!(ends(&wallet), (0, 1, 0));
    assert_eq!(
        wallet.followed_transactions(),
        vec![(0, Nonce(0), delayed_tx)]
    );
    assert!(
        wallet
            .stats()
            .to_string()
            .ends_with("waiting=0 released=1 dropped=0")
    );
}

#[test]
fn test_a_delayed_transfer_dropped_either_way_is_dropped() {
    for state in [
        dropped_state(DropReason::Canceled),
        dropped_state(DropReason::InsufficientFunds),
    ] {
        let (mut wallet, _) = wallet_with_a_delayed_transfer();
        assert_eq!(
            wallet.observe_release(0, Nonce(0), status_of(state)),
            Some(TransferEnd::Dropped),
            "{state:?}"
        );
        assert_eq!(ends(&wallet), (0, 0, 1), "{state:?}");
    }
}

#[test]
fn test_a_canceled_transfer_awaits_its_release_until_a_block_drops_it() {
    let (mut wallet, _) = wallet_with_a_delayed_transfer();
    let max_cost = max_cost_of(&wallet, 0, payment(100));
    // A policy change canceled it, and no block has dropped it yet: a reorg that takes out
    // the change can still pay it, so it waits and its 100 stay promised.
    assert_eq!(
        wallet.observe_release(0, Nonce(0), status_of(DelayedState::Waiting)),
        None
    );
    assert_eq!(ends(&wallet), (1, 0, 0));
    wallet.observe(0, record(max_cost + 99, 1), 1_002);
    assert_eq!(
        wallet.prepare(0, payment(100)).err(),
        Some(OrderError::InsufficientFunds)
    );

    // The release phase of `END_BLOCK` drops it: it ended, and its 100 are promised no more.
    assert_eq!(
        wallet.observe_release(0, Nonce(0), status_of(dropped_state(DropReason::Canceled))),
        Some(TransferEnd::Dropped)
    );
    assert_eq!(ends(&wallet), (0, 0, 1));
    assert!(wallet.prepare(0, payment(100)).is_ok());
}

#[test]
fn test_a_reorg_takes_back_how_a_delayed_transfer_ended() {
    let (mut wallet, delayed_tx) = wallet_with_a_delayed_transfer();
    wallet.observe_release(0, Nonce(0), released());

    // A reorg took out the block that released it: it waits again, and a phase on the new
    // branch drops it.
    assert_eq!(wallet.observe_release(0, Nonce(0), waiting(1_005)), None);
    assert_eq!(ends(&wallet), (1, 0, 0));
    assert_eq!(
        wallet.observe_release(0, Nonce(0), dropped(DropReason::InsufficientFunds)),
        Some(TransferEnd::Dropped)
    );
    assert_eq!(ends(&wallet), (0, 0, 1));

    // A deeper reorg took out its request: it is pending, not followed, and counted nowhere.
    wallet.observe(0, record(FUNDS, 0), 1_002);
    assert_eq!(wallet.stats().reverted, 1);
    assert_eq!(wallet.followed_transactions(), vec![]);
    assert_eq!(ends(&wallet), (0, 0, 0));
    // What the node says of it then changes nothing.
    assert_eq!(wallet.observe_release(0, Nonce(0), released()), None);
    assert_eq!(ends(&wallet), (0, 0, 0));

    // Included again, it waits again.
    wallet.observe(0, record(FUNDS - 300, 1), 1_003);
    assert_eq!(
        wallet.followed_transactions(),
        vec![(0, Nonce(0), delayed_tx)]
    );
    assert_eq!(ends(&wallet), (1, 0, 0));
}

#[test]
fn test_inclusion_status_overrides_the_watcher_delay_at_signing() {
    let watched = AccountPolicy::new(
        BoundedVec::new(single_policy(1).keys().to_vec()).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![key(2).address()]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    let account = WalletAccount::new(key(1), watched).unwrap();
    let config = WalletConfig {
        keep_nonces: 0,
        ..CONFIG
    };
    let mut wallet = configured_wallet(vec![account], config);
    wallet.observe(0, record(FUNDS, 1), 1_000);
    let tx = wallet.sign_and_record(0, payment(100), 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 300, 2), 1_001);
    assert_eq!(
        wallet.followed_transactions(),
        vec![(0, Nonce(1), tx.tx_hash(NETWORK))]
    );
    // Even if the first status read fails, another refresh must keep the amount reserved.
    wallet.observe(0, record(FUNDS - 300, 2), 1_002);
    assert_eq!(wallet.promised(0), Some(Amount(100)));
    // The watcher raised an alert after signing. The amount is still in the balance.
    wallet.observe_release(0, Nonce(1), waiting(8_201));
    assert_eq!(wallet.promised(0), Some(Amount(100)));
    // The same transfer paid immediately on a branch without the alert.
    wallet.observe_release(0, Nonce(1), None);
    assert_eq!(wallet.promised(0), Some(Amount(0)));
    wallet.observe(0, record(FUNDS - 400, 2), 1_003);
    assert_eq!(wallet.followed_transactions(), vec![]);
}

#[test]
fn test_an_unknown_nonce_has_no_release_to_observe() {
    let (mut wallet, _) = wallet_with_a_delayed_transfer();
    assert_eq!(wallet.observe_release(0, Nonce(5), released()), None);
    assert_eq!(ends(&wallet), (1, 0, 0));
}

#[test]
fn test_a_payment_may_not_spend_the_amounts_of_a_transfer_awaiting_its_release() {
    let ends_of_the_wait = [
        DelayedState::Released {
            block_hash: END_BLOCK,
            height: Height(1),
        },
        dropped_state(DropReason::Canceled),
        dropped_state(DropReason::InsufficientFunds),
    ];
    for state in ends_of_the_wait {
        // Account 0's transfer of 100 at nonce 0 awaits its release: its 100 are still in the
        // balance.
        let (mut wallet, _) = wallet_with_a_delayed_transfer();
        let max_cost = max_cost_of(&wallet, 0, payment(100));
        wallet.observe(0, record(max_cost + 99, 1), 1_002);
        assert_eq!(
            wallet.prepare(0, payment(100)).err(),
            Some(OrderError::InsufficientFunds),
            "{state:?}"
        );
        wallet.observe(0, record(max_cost + 100, 1), 1_002);
        assert!(wallet.prepare(0, payment(100)).is_ok(), "{state:?}");

        // Moved later, it still awaits its release.
        wallet.observe_release(0, Nonce(0), waiting(1_010));
        wallet.observe(0, record(max_cost + 99, 1), 1_003);
        assert_eq!(
            wallet.prepare(0, payment(100)).err(),
            Some(OrderError::InsufficientFunds),
            "{state:?}"
        );

        // Released or dropped, its amounts are promised no more.
        wallet.observe_release(0, Nonce(0), status_of(state));
        wallet.observe(0, record(max_cost, 1), 1_004);
        assert!(wallet.prepare(0, payment(100)).is_ok(), "{state:?}");
        wallet.observe(0, record(max_cost - 1, 1), 1_004);
        assert_eq!(
            wallet.prepare(0, payment(100)).err(),
            Some(OrderError::InsufficientFunds),
            "{state:?}"
        );
    }
}

#[test]
fn test_a_transfer_awaiting_its_release_is_remembered_past_keep_nonces() {
    let (mut wallet, delayed_tx) = wallet_with_a_delayed_transfer();
    let mut followed = vec![(0, Nonce(0), delayed_tx)];
    for nonce in 1..4u64 {
        let transaction = wallet.sign_and_record(0, payment(1), 1_010).unwrap();
        wallet.observe(0, record(FUNDS - 300, nonce + 1), 1_011);
        followed.push((0, Nonce(nonce), transaction.tx_hash(NETWORK)));
    }
    // `keep_nonces` is 2 and the account is at nonce 4: the transfers at nonces 0 and 1 are
    // remembered only because they await their release.
    assert_eq!(wallet.followed_transactions(), followed);
    assert_eq!(ends(&wallet), (4, 0, 0));

    // Released at nonce 4, they are forgotten once the account's nonce is past 4 + 2.
    for nonce in 0..2 {
        wallet.observe_release(0, Nonce(nonce), released());
    }
    wallet.observe(0, record(FUNDS - 300, 6), 1_012);
    assert_eq!(wallet.followed_transactions(), followed);
    wallet.observe(0, record(FUNDS - 300, 7), 1_012);
    assert_eq!(wallet.followed_transactions(), followed[2..].to_vec());
    assert_eq!(ends(&wallet), (2, 2, 0));
}

#[test]
fn test_an_ended_transfer_is_remembered_keep_nonces_past_its_end() {
    let (mut wallet, delayed_tx) = wallet_with_a_delayed_transfer();
    // The account pays at nonces 1 to 3 while its transfer at nonce 0 waits.
    let mut later = Vec::new();
    for nonce in 1..4u64 {
        let transaction = wallet.sign_and_record(0, payment(1), 1_010).unwrap();
        wallet.observe(0, record(FUNDS - 300, nonce + 1), 1_011);
        later.push((0, Nonce(nonce), transaction.tx_hash(NETWORK)));
    }
    let followed = |first: Option<TxHash>, later: &[(usize, Nonce, TxHash)]| {
        let mut followed: Vec<_> = first.map(|tx| (0, Nonce(0), tx)).into_iter().collect();
        followed.extend_from_slice(later);
        followed
    };
    // Released at nonce 4: `keep_nonces`, 2, counts from there, not from nonce 0.
    assert_eq!(
        wallet.observe_release(0, Nonce(0), released()),
        Some(TransferEnd::Released)
    );
    wallet.observe(0, record(FUNDS - 400, 4), 1_012);
    assert_eq!(
        wallet.followed_transactions(),
        followed(Some(delayed_tx), &later)
    );

    // A reorg took out the block that released it alone: it waits again, and its amounts
    // are promised again.
    assert_eq!(wallet.observe_release(0, Nonce(0), waiting(1_005)), None);
    assert_eq!(ends(&wallet), (4, 0, 0));
    let max_cost = max_cost_of(&wallet, 0, payment(100));
    wallet.observe(0, record(max_cost + 102, 4), 1_013);
    assert_eq!(
        wallet.prepare(0, payment(100)).err(),
        Some(OrderError::InsufficientFunds)
    );
    wallet.observe(0, record(max_cost + 103, 4), 1_013);
    assert!(wallet.prepare(0, payment(100)).is_ok());

    // Released again, it is forgotten once the account has used two nonces past 4.
    wallet.observe_release(0, Nonce(0), released());
    for nonce in 4..7u64 {
        wallet.observe(0, record(FUNDS - 400, nonce), 1_014);
        let transaction = wallet.sign_and_record(0, payment(1), 1_014).unwrap();
        later.push((0, Nonce(nonce), transaction.tx_hash(NETWORK)));
    }
    wallet.observe(0, record(FUNDS - 400, 6), 1_015);
    assert_eq!(
        wallet.followed_transactions(),
        followed(Some(delayed_tx), &later[..5])
    );
    wallet.observe(0, record(FUNDS - 400, 7), 1_015);
    assert_eq!(wallet.followed_transactions(), followed(None, &later));
    assert_eq!(ends(&wallet), (6, 1, 0));
}

#[test]
fn test_a_transfer_ended_again_in_another_block_is_remembered_keep_nonces_past_that_end() {
    let (mut wallet, delayed_tx) = wallet_with_a_delayed_transfer();
    // Released at nonce 1, then the account pays at nonces 1 and 2.
    assert_eq!(
        wallet.observe_release(0, Nonce(0), released()),
        Some(TransferEnd::Released)
    );
    let mut later = Vec::new();
    for nonce in 1..3u64 {
        let transaction = wallet.sign_and_record(0, payment(1), 1_010).unwrap();
        wallet.observe(0, record(FUNDS - 300, nonce + 1), 1_011);
        later.push((0, Nonce(nonce), transaction.tx_hash(NETWORK)));
    }

    // At nonce 3, a reorg replaced the block that released it with one that releases it too:
    // the end is the same, and `keep_nonces`, 2, now counts from 3.
    let released_again = DelayedState::Released {
        block_hash: OTHER_END_BLOCK,
        height: Height(1),
    };
    assert_eq!(
        wallet.observe_release(0, Nonce(0), status_of(released_again)),
        None
    );
    assert_eq!(ends(&wallet), (2, 1, 0));
    for nonce in 3..5u64 {
        let transaction = wallet.sign_and_record(0, payment(1), 1_012).unwrap();
        wallet.observe(0, record(FUNDS - 300, nonce + 1), 1_013);
        later.push((0, Nonce(nonce), transaction.tx_hash(NETWORK)));
    }
    let mut followed = vec![(0, Nonce(0), delayed_tx)];
    followed.extend_from_slice(&later);
    assert_eq!(wallet.followed_transactions(), followed);

    // Past nonce 5 it is forgotten.
    wallet.observe(0, record(FUNDS - 300, 6), 1_014);
    assert_eq!(wallet.followed_transactions(), later);
}

#[test]
fn test_a_cancel_is_a_change_that_changes_nothing_signed_by_the_owner_alone() {
    let guardian = account(1);
    let guarded = guarded_policy(3, &guardian);
    let account = WalletAccount::with_guardian(key(3), guarded.clone(), &guardian)
        .expect("the policy lists the key and names the guardian");
    let mut wallet = configured_wallet(vec![guardian, account], CONFIG);
    wallet.observe(0, record(FUNDS, 1), 1_000);
    wallet.observe(1, record(FUNDS, 4), 1_000);
    let tx = wallet.sign_and_record(1, CANCEL, 1_000).unwrap();
    let body = body_of(&tx);
    assert_eq!(
        body.action,
        Action::ChangePolicy {
            triplet_index: first(),
            stop_actions: true,
            proposed_policy: guarded
        }
    );
    // The guardian does not sign it, though it co-signs the account's transfers.
    assert_eq!(
        (body.sender, body.nonce, body.price),
        (key(3).address(), Nonce(4), GasPrice(3))
    );
    assert_roles(&tx, Some(3), None);
    // The cancel is included and waits for no release.
    wallet.observe(1, record(FUNDS - 10, 5), 1_001);
    assert_eq!(wallet.stats().confirmed, 1);
    assert_eq!(
        wallet.followed_transactions(),
        vec![(1, Nonce(4), tx.tx_hash(NETWORK))]
    );
    assert_eq!(ends(&wallet), (0, 0, 0));

    let mut first = Wallet::new(vec![self::account(5)], CONFIG);
    first.observe(0, record(FUNDS, 0), 1_000);
    let tx = first.sign_and_record(0, CANCEL, 1_000).unwrap();
    assert_eq!(body_of(&tx).nonce, Nonce(0));
}

#[test]
fn test_cancel_never_uses_a_guardian_row() {
    let mut wallet = recovery_wallet(CONFIG);
    let guardian_only = Triplet::new(true, 0, Delay::TwoHours).unwrap();
    let policy = |rows| {
        AccountPolicy::new(
            BoundedVec::new(vec![
                LogicalKey::new(key(3).public_key().clone(), None).unwrap(),
            ])
            .unwrap(),
            BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
            BoundedVec::new(rows).unwrap(),
            Some(key(1).address()),
            BoundedVec::new(vec![]).unwrap(),
            Some(1),
            None,
        )
        .unwrap()
    };
    let owner_second = policy(vec![guardian_only, Triplet::INITIAL]);
    wallet.observe_policy_state(1, configured_in_force(owner_second.clone()));
    let tx = signed(&wallet, 1, CANCEL);
    assert_eq!(
        body_of(&tx).action,
        Action::ChangePolicy {
            triplet_index: TripletIndex::new(1).unwrap(),
            stop_actions: true,
            proposed_policy: owner_second
        }
    );
    assert_roles(&tx, Some(3), None);

    wallet.observe_policy_state(1, configured_in_force(policy(vec![guardian_only])));
    assert_eq!(
        wallet.prepare(1, CANCEL).err(),
        Some(OrderError::NoCancelRow)
    );
}

#[test]
fn test_the_balance_covers_a_cancel_and_the_amounts_awaiting_release() {
    // Account 0's transfer of 100 at nonce 0 awaits its release: the change may not spend its
    // 100 either.
    let (mut wallet, _) = wallet_with_a_delayed_transfer();
    let max_cost = max_cost_of(&wallet, 0, CANCEL);
    wallet.observe(0, record(max_cost + 100, 1), 1_002);
    assert!(wallet.prepare(0, CANCEL).is_ok());
    wallet.observe(0, record(max_cost + 99, 1), 1_002);
    assert_eq!(
        wallet.prepare(0, CANCEL).err(),
        Some(OrderError::InsufficientFunds)
    );
}

fn first() -> TripletIndex {
    TripletIndex::new(0).unwrap()
}
fn signed(wallet: &Wallet, index: usize, order: impl Into<Order>) -> Transaction {
    wallet.prepare(index, order).unwrap().sign().transaction
}
fn assert_roles(tx: &Transaction, owner: Option<u8>, guardian: Option<u8>) {
    let public = |seed| key(seed).public_key().clone();
    assert_eq!(
        tx.authorization.signers(),
        RoleLists::from_single_signers(owner.map(public), guardian.map(public))
    );
    assert_eq!(
        tx.authorization.verify_signatures(&tx.tx_hash(NETWORK)),
        Ok(())
    );
}
fn policy(
    seeds: &[u8],
    threshold: u8,
    guardian: Option<Address>,
    recover: bool,
    role: Option<u8>,
) -> AccountPolicy {
    let keys = seeds
        .iter()
        .map(|&seed| LogicalKey::new(key(seed).public_key().clone(), None).unwrap())
        .collect();
    let transfer = Triplet::new(guardian.is_some(), threshold, Delay::TenMinutes).unwrap();
    let mut changes = vec![Triplet::new(false, 1, Delay::TenMinutes).unwrap()];
    if recover {
        changes.push(Triplet::new(true, 0, Delay::TwoHours).unwrap());
    }
    AccountPolicy::new(
        BoundedVec::new(keys).unwrap(),
        BoundedVec::new(vec![transfer]).unwrap(),
        BoundedVec::new(changes).unwrap(),
        guardian,
        BoundedVec::new(vec![]).unwrap(),
        role,
        None,
    )
    .unwrap()
}
fn signers(guardian: bool) -> RoleLists<PublicKey> {
    let public = |byte| PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap();
    RoleLists::from_single_signers(Some(public(1)), guardian.then(|| public(2)))
}

fn configured_in_force(policy: AccountPolicy) -> PolicyStateAtHead {
    PolicyStateAtHead {
        active: Some(policy),
        ..PolicyStateAtHead::default()
    }
}
fn after_one_change(policy: AccountPolicy, requested: Option<u64>) -> PolicyStateAtHead {
    let pending = requested.map(|now| {
        let change = PendingPolicyChange::schedule(
            PolicyRef::Stored(&policy),
            None,
            policy.clone(),
            first(),
            true,
            now,
            Delay::Zero,
        )
        .unwrap();
        let deadline = change.initial_deadline();
        (change, deadline)
    });
    PolicyStateAtHead {
        pending,
        ..configured_in_force(policy)
    }
}
fn delayed_policy() -> AccountPolicy {
    delayed_account(1).policy().clone()
}

#[test]
fn test_a_change_holds_its_account_while_the_node_shows_it_pending() {
    // Account 0's transfers and owner's changes wait ten minutes.
    let mut wallet = configured_wallet(vec![delayed_account(1), account(2)], CONFIG);
    wallet.observe(0, record(FUNDS, 3), 1_000);
    wallet.observe(1, record(FUNDS, 3), 1_000);
    wallet.sign_and_record(0, CANCEL, 1_000).unwrap();
    assert_eq!(wallet.prepare(0, payment(1)).err(), Some(OrderError::Busy));

    // A block stamped 1_005 includes it: the node shows it pending, due at 1_007.
    let cancel_pending = after_one_change(delayed_policy(), Some(1_005));
    wallet.observe(0, record(FUNDS - 10, 4), 1_005);
    wallet.observe_policy_state(0, cancel_pending.clone());
    assert!(!wallet.may_send(0));
    for order in [Order::from(payment(1)), CANCEL, OVERDRAW] {
        assert_eq!(
            wallet.prepare(0, order).err(),
            Some(OrderError::ChangePending)
        );
    }
    assert!(wallet.is_idle(0), "nothing was recorded");
    // The other account is not held.
    assert!(wallet.may_send(1));
    assert!(wallet.prepare(1, payment(1)).is_ok());

    // Observed again later, the node still shows it pending: the wallet holds the account as
    // long as the node does, and keeps no deadline of its own.
    wallet.observe(0, record(FUNDS - 10, 4), 1_020);
    wallet.observe_policy_state(0, cancel_pending);
    assert!(!wallet.may_send(0));

    // The node shows nothing pending: the account pays again.
    wallet.observe_policy_state(0, after_one_change(delayed_policy(), None));
    assert!(wallet.may_send(0));
    assert!(wallet.prepare(0, payment(1)).is_ok());
    assert_eq!(
        OrderError::ChangePending.to_string(),
        "the account's policy change is not due"
    );
}

#[test]
fn test_a_change_the_node_shows_due_when_first_seen_holds_its_account_not_at_all() {
    // The wallet first sees the cancel included at a head where it is due already: nothing
    // holds the account, however late that is.
    let mut wallet = configured_wallet(vec![delayed_account(1)], CONFIG);
    wallet.observe(0, record(FUNDS, 3), 1_000);
    wallet.sign_and_record(0, CANCEL, 1_000).unwrap();
    wallet.observe(0, record(FUNDS - 10, 4), 1_060);
    wallet.observe_policy_state(0, after_one_change(delayed_policy(), None));
    assert!(wallet.may_send(0));
    assert!(wallet.prepare(0, payment(1)).is_ok());
}

#[test]
fn test_a_pending_change_the_wallet_did_not_send_holds_its_account() {
    // The node shows a change of the recoverable account pending that the wallet did not
    // send: someone else signed it with the account's key.
    let mut wallet = recovery_wallet(CONFIG);
    let policy = recoverable_policy();
    wallet.observe_policy_state(1, after_one_change(policy.clone(), Some(1_000)));
    assert_eq!(wallet.stats().sent, 0);
    assert!(!wallet.may_send(1));
    for order in [Order::from(payment(1)), CANCEL, OVERDRAW, RECOVER] {
        assert_eq!(
            wallet.prepare(1, order).err(),
            Some(OrderError::ChangePending)
        );
    }
    assert!(wallet.may_send(0), "the guardian is not held");

    // Due at the node's head: nothing holds the account.
    wallet.observe_policy_state(1, after_one_change(policy, None));
    assert!(wallet.may_send(1));
    assert!(wallet.prepare(1, payment(1)).is_ok());
}

#[test]
fn test_a_reorg_back_to_a_pending_change_holds_its_account_again() {
    let mut wallet = configured_wallet(vec![delayed_account(1)], CONFIG);
    // The account's transactions before nonce 3 are not the wallet's.
    wallet.observe(0, record(FUNDS, 3), 1_000);
    wallet.observe_policy_state(0, configured_in_force(delayed_policy()));
    wallet.sign_and_record(0, CANCEL, 1_000).unwrap();
    let pending_from = |requested_at| after_one_change(delayed_policy(), Some(requested_at));
    wallet.observe(0, record(FUNDS - 10, 4), 1_005);
    wallet.observe_policy_state(0, pending_from(1_005));
    assert!(!wallet.may_send(0));
    wallet.observe_policy_state(0, after_one_change(delayed_policy(), None));
    assert!(wallet.may_send(0));

    // A reorg to a branch that holds the change's block too, whose head is stamped before the
    // change is due: the account's nonce is the same, and the change holds it again.
    wallet.observe(0, record(FUNDS - 10, 4), 1_006);
    wallet.observe_policy_state(0, pending_from(1_005));
    assert_eq!(
        wallet.prepare(0, payment(1)).err(),
        Some(OrderError::ChangePending)
    );

    // A reorg to a branch without the change's block: the account is back at nonce 3 under
    // its previous policy, and the change is its live transaction again.
    wallet.observe(0, record(FUNDS, 3), 1_007);
    wallet.observe_policy_state(0, configured_in_force(delayed_policy()));
    assert_eq!(wallet.prepare(0, payment(1)).err(), Some(OrderError::Busy));
    // A block of that branch stamped 1_010 includes it: it holds the account until the node
    // shows it due.
    wallet.observe(0, record(FUNDS - 10, 4), 1_010);
    wallet.observe_policy_state(0, pending_from(1_010));
    assert_eq!(
        wallet.prepare(0, payment(1)).err(),
        Some(OrderError::ChangePending)
    );
    wallet.observe_policy_state(0, after_one_change(delayed_policy(), None));
    assert!(wallet.may_send(0));
}

#[test]
fn test_an_overdraft_promises_more_than_any_account_holds_and_budgets_its_fee_alone() {
    // Account 0's transfer of 100 at nonce 0 awaits its release; a payment may not spend its
    // 100, and an overdraft promises far more than the balance.
    let (mut wallet, _) = wallet_with_a_delayed_transfer();
    let unsigned = wallet.prepare(0, OVERDRAW).unwrap();
    assert_eq!(
        unsigned.body.action,
        Action::Transfer {
            triplet_index: first(),
            token_id: TokenId::Strk,
            transfers: one_transfer([9; 32].into(), OVERDRAFT_AMOUNT)
        }
    );
    assert_eq!(unsigned.amounts, OVERDRAFT_AMOUNT);
    assert_eq!(unsigned.body.price, GasPrice(3));

    // A block charges a delayed transfer only its fee: the least balance it is sent from is
    // its most fees, whatever the account promised before.
    let most_fees = most_fees(&unsigned.body);
    wallet.observe(0, record(most_fees, 1), 1_002);
    assert_eq!(
        wallet.prepare(0, OVERDRAW).unwrap().amounts,
        OVERDRAFT_AMOUNT
    );
    wallet.observe(0, record(most_fees - 1, 1), 1_002);
    assert_eq!(
        wallet.prepare(0, OVERDRAW).err(),
        Some(OrderError::InsufficientFunds)
    );
}

#[test]
fn test_an_overdrawn_account_pays_again_once_its_promised_amounts_are_within_its_balance() {
    // Account 0's transfer of 100 at nonce 0 awaits its release, and so does its overdraft at
    // nonce 1: together they promise more than the balance.
    let (mut wallet, _) = wallet_with_a_delayed_transfer();
    let overdraft = wallet.sign_and_record(0, OVERDRAW, 1_002).unwrap();
    // Its block charged it its most fees.
    let most_fees = most_fees(body_of(&overdraft));
    wallet.observe(0, record(FUNDS - 300 - most_fees, 2), 1_003);
    assert_eq!(ends(&wallet), (2, 0, 0));
    assert!(!wallet.may_send(0));
    assert_eq!(
        wallet.prepare(0, payment(1)).err(),
        Some(OrderError::InsufficientFunds)
    );

    // The transfer of 100 is released, and the account receives more than the network holds
    // while its overdraft waits: the overdraft is still above the balance.
    wallet.observe_release(0, Nonce(0), released());
    wallet.observe(0, record(*OVERDRAFT_AMOUNT - 1, 2), 1_004);
    assert!(!wallet.may_send(0));
    // Promised amounts that equal the balance are within it.
    wallet.observe(0, record(*OVERDRAFT_AMOUNT, 2), 1_004);
    assert!(wallet.may_send(0));

    // The overdraft is dropped: nothing is promised.
    wallet.observe(0, record(*OVERDRAFT_AMOUNT - 1, 2), 1_005);
    wallet.observe_release(0, Nonce(1), dropped(DropReason::InsufficientFunds));
    assert_eq!(ends(&wallet), (0, 1, 1));
    assert!(wallet.may_send(0));
}

#[test]
fn test_the_node_takes_an_overdraft_from_an_account_whose_transfers_wait_for_its_fee_alone() {
    // A delayed transfer's block charges only its fee: the node takes an overdraft far above
    // the balance. It refuses one from an account whose transfers do not wait, since an
    // immediate transfer must cover its amounts.
    let mut wallet = configured_wallet(vec![delayed_account(1), account(2)], CONFIG);
    let mut storage = MemoryStorage::new();
    for index in 0..2 {
        wallet.observe(index, record(FUNDS, 1), 1_000);
    }
    storage.write(account_rows(
        wallet.address(0),
        1,
        installed(delayed_policy()),
    ));
    let waiting_overdraft = signed(&wallet, 0, OVERDRAW);
    assert_eq!(node_check(&storage, 1_000, &waiting_overdraft), Ok(()));

    storage.write(account_rows(
        wallet.address(1),
        1,
        installed(single_policy(2)),
    ));
    let immediate_overdraft = signed(&wallet, 1, OVERDRAW);
    assert_eq!(
        node_check(&storage, 1_000, &immediate_overdraft),
        Err(TxFailure::Balance)
    );
}

// Recovery.

const RECOVERY_DELAY: u64 = Delay::TwoHours.seconds();

/// The seed of the key a recovery of the tests installs.
const RECOVERY_SEED: u8 = 7;

/// A recovery at a price of 3.
const RECOVER: Order = Order::Recover { price: GasPrice(3) };

/// The policy of the account of key 3 whose transfers and owner's changes wait ten minutes
/// and whose guardian, account 1, alone recovers it after [`RECOVERY_DELAY`].
fn recoverable_policy() -> AccountPolicy {
    recoverable_policy_under(3, &account(1))
}

/// The policy of the account of key `seed`, whose transfers and
/// owner's changes wait ten minutes and whose guardian, `guardian`, alone recovers it after
/// [`RECOVERY_DELAY`].
fn recoverable_policy_under(seed: u8, guardian: &WalletAccount) -> AccountPolicy {
    policy(&[seed], 1, Some(guardian.address()), true, Some(1))
}

/// The account of [`recoverable_policy`], under its guardian account 1.
fn recoverable_account() -> WalletAccount {
    WalletAccount::with_guardian(key(3), recoverable_policy(), &account(1))
        .expect("the policy lists the key and names the guardian")
}

/// A wallet under `config` of account 1, the guardian, at nonce 1, and the recoverable account
/// with the recovery key of [`RECOVERY_SEED`], at nonce 4, each with `FUNDS`.
fn recovery_wallet(config: WalletConfig) -> Wallet {
    let recoverable = recoverable_account()
        .with_recovery_key(key(RECOVERY_SEED))
        .expect("a guardian and a recovery delay");
    let mut wallet = configured_wallet(vec![account(1), recoverable], config);
    wallet.observe(0, record(FUNDS, 1), 1_000);
    wallet.observe(1, record(FUNDS, 4), 1_000);
    wallet
}

/// The change a recovery to the key of [`RECOVERY_SEED`] makes: that key alone, at a
/// threshold of 1.
fn recovered_policy() -> AccountPolicy {
    recoverable_policy()
        .with_single_key(key(RECOVERY_SEED).public_key().clone())
        .unwrap()
}

#[test]
fn test_a_recovery_key_is_for_an_account_with_a_guardian_and_a_recovery_delay() {
    assert_eq!(
        account(3).with_recovery_key(key(RECOVERY_SEED)).err(),
        Some(WalletAccountError::RecoveryKeyWithoutGuardian)
    );
    let never = WalletAccount::with_guardian(key(3), guarded_policy(3, &account(1)), &account(1))
        .expect("the policy lists the key and names the guardian");
    assert!(never.recovery_key().is_none());
    assert_eq!(
        never.with_recovery_key(key(RECOVERY_SEED)).err(),
        Some(WalletAccountError::RecoveryOff)
    );
    let recoverable = recoverable_account()
        .with_recovery_key(key(RECOVERY_SEED))
        .unwrap();
    assert_eq!(
        recoverable.recovery_key().map(SigningKey::public_key),
        Some(key(RECOVERY_SEED).public_key())
    );
    assert_eq!(
        WalletAccountError::RecoveryKeyWithoutGuardian.to_string(),
        "the account has no guardian to sign a recovery"
    );
    assert_eq!(
        WalletAccountError::RecoveryOff.to_string(),
        "the requested policy has no guardian-only change row"
    );
}

#[test]
fn test_a_recovery_is_signed_by_the_guardian_alone_and_paid_at_its_threshold_alone() {
    let mut wallet = recovery_wallet(CONFIG);
    let unsigned = wallet.prepare(1, RECOVER).unwrap();
    let guardian_only = RoleLists::from_single_signers(None, Some(key(1).public_key().clone()));
    let max_cost = |roles: &RoleLists<PublicKey>| {
        action_max_cost(
            &unsigned.body,
            upper_bound_with_signers(&unsigned.body, roles),
        )
        .unwrap()
        .0
    };
    let recovery_cost = max_cost(&guardian_only);
    assert!(recovery_cost < max_cost(&signers(true)));
    wallet.observe(1, record(recovery_cost - 1, 4), 1_000);
    assert_eq!(
        wallet.sign_and_record(1, RECOVER, 1_000),
        Err(OrderError::InsufficientFunds)
    );
    wallet.observe(1, record(recovery_cost, 4), 1_000);

    let tx = wallet.sign_and_record(1, RECOVER, 1_000).unwrap();
    assert_eq!(
        body_of(&tx),
        &TxBody {
            version: TransactionVersion::V1,
            sender: key(3).address(),
            nonce: Nonce(4),
            price: GasPrice(3),
            action: Action::ChangePolicy {
                triplet_index: TripletIndex::new(1).unwrap(),
                stop_actions: true,
                proposed_policy: recovered_policy()
            },
            metadata: None,
        }
    );
    assert_roles(&tx, None, Some(1));
    assert_eq!(
        wallet.sign_and_record(1, RECOVER, 1_001),
        Err(OrderError::Busy)
    );
}

#[test]
fn test_a_recovery_is_refused_without_its_key_or_a_guardian() {
    // An account with a guardian and no recovery key, and one with no guardian.
    let mut wallet = configured_wallet(vec![account(1), recoverable_account(), account(2)], CONFIG);
    for account in 0..3 {
        wallet.observe(account, record(FUNDS, 4), 1_000);
    }
    for account in [1, 2] {
        assert_eq!(
            wallet.sign_and_record(account, RECOVER, 1_000),
            Err(OrderError::NoRecoveryKey)
        );
    }
    // With no stored policy the account has its original key and no guardian.
    let mut wallet = recovery_wallet(CONFIG);
    wallet.observe_policy_state(1, PolicyStateAtHead::default());
    assert_eq!(
        wallet.sign_and_record(1, RECOVER, 1_000),
        Err(OrderError::NoGuardian)
    );
    assert!(wallet.is_idle(1));
    assert_eq!(wallet.stats().sent, 0);
    assert_eq!(
        OrderError::NoRecoveryKey.to_string(),
        "the wallet holds no recovery key"
    );
}

#[test]
fn test_a_recovery_holds_its_account_while_pending_then_its_key_signs_until_a_reorg() {
    // `keep_nonces` is 0: the wallet forgets the recovery as soon as it sees it included, and
    // the node's policy holds the account all the same.
    let mut wallet = recovery_wallet(WalletConfig {
        keep_nonces: 0,
        ..CONFIG
    });
    wallet.sign_and_record(1, RECOVER, 1_000).unwrap();
    // The second change row supplies the delay from inclusion at 1_003.
    let policy = recoverable_policy();
    let pending = PendingPolicyChange::schedule(
        PolicyRef::Stored(&policy),
        None,
        recovered_policy(),
        TripletIndex::new(1).unwrap(),
        true,
        1003,
        Delay::Zero,
    )
    .unwrap();
    let recovery_pending = PolicyStateAtHead {
        pending: Some((pending, 1003 + RECOVERY_DELAY)),
        ..configured_in_force(policy.clone())
    };
    wallet.observe(1, record(FUNDS - 10, 5), 1_003);
    wallet.observe_policy_state(1, recovery_pending.clone());
    assert!(!wallet.may_send(1));
    for order in [Order::from(payment(1)), CANCEL, OVERDRAW, RECOVER] {
        assert_eq!(
            wallet.prepare(1, order).err(),
            Some(OrderError::ChangePending)
        );
    }
    assert!(wallet.may_send(0), "the guardian is not held");

    // Due, and in force at the node's head: the recovery key signs, the guardian co-signs.
    wallet.observe_policy_state(1, after_one_change(recovered_policy(), None));
    assert!(wallet.may_send(1));
    assert_roles(
        &signed(&wallet, 1, payment(100)),
        Some(RECOVERY_SEED),
        Some(1),
    );
    assert_roles(&signed(&wallet, 1, CANCEL), Some(RECOVERY_SEED), None);

    // A reorg to a branch that holds the recovery's block, whose head is stamped before it is
    // due: it is pending again, and holds the account again.
    wallet.observe(1, record(FUNDS - 10, 5), 1_009);
    wallet.observe_policy_state(1, recovery_pending);
    assert_eq!(
        wallet.prepare(1, payment(100)).err(),
        Some(OrderError::ChangePending)
    );

    // A reorg to a chain without the recovery's block: the account is back at nonce 4 under
    // its previous policy, nothing holds it, and its original key signs again.
    wallet.observe(1, record(FUNDS, 4), 1_010);
    wallet.observe_policy_state(1, configured_in_force(policy));
    assert!(wallet.may_send(1));
    assert_roles(&signed(&wallet, 1, payment(100)), Some(3), Some(1));
}

#[test]
fn test_only_a_recovery_is_sent_when_no_key_of_the_wallet_signs_alone_under_the_policy_in_force() {
    let mut wallet = recovery_wallet(CONFIG);
    let guardian = Some(key(1).address());
    let foreign = policy(&[8], 1, guardian, true, Some(1));
    wallet.observe_policy_state(1, configured_in_force(foreign));
    for order in [Order::from(payment(100)), CANCEL, OVERDRAW] {
        assert_eq!(
            wallet.prepare(1, order).err(),
            Some(OrderError::NoKeyInForce)
        );
    }
    assert_roles(&signed(&wallet, 1, RECOVER), None, Some(1));
    let two = policy(&[3, RECOVERY_SEED], 2, guardian, true, Some(1));
    wallet.observe_policy_state(1, configured_in_force(two));
    for order in [Order::from(payment(100)), OVERDRAW] {
        assert_eq!(
            wallet.prepare(1, order).err(),
            Some(OrderError::ThresholdInForceAboveOne { threshold: 2 })
        );
    }
    // The change row still only requires one key, independently of transfer rules.
    assert_roles(&signed(&wallet, 1, CANCEL), Some(3), None);
    assert_eq!(
        wallet.prepare(1, RECOVER).err(),
        Some(OrderError::RecoveryThresholdAboveOne)
    );
    assert_eq!(wallet.stats().sent, 0);
    wallet.observe_policy_state(1, PolicyStateAtHead::default());
    assert_roles(&signed(&wallet, 1, CANCEL), Some(3), None);
}

/// Checks `transaction` against the state in `storage` as a node's admission does, at a head
/// stamped `timestamp`, on the network of [`execution_params`].
fn node_check(storage: &MemoryStorage, timestamp: u64, tx: &Transaction) -> Result<(), TxFailure> {
    let params = execution_params();
    tx.authorization
        .verify_signatures(&tx.tx_hash(NETWORK))
        .unwrap();
    Executor::new(8)
        .check_action_at_head(
            storage,
            &params,
            timestamp,
            &tx.body,
            &tx.authorization.signers(),
        )
        .map(|_| ())
}

/// The network the tests check the wallet's transactions on: a devnet's shortest transfer
/// delay of 2 seconds.
fn execution_params() -> ExecutionParams {
    ExecutionParams {
        chain_id: NETWORK,
        unsafe_schemes: &[],
        fee_params: FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap(),
        delay_params: DelayParams::new(BLOCK_GAS_LIMIT).unwrap(),
    }
}

#[test]
fn test_the_node_takes_the_recovery_and_once_it_is_due_the_recovery_key_s_payment() {
    let mut wallet = recovery_wallet(CONFIG);
    let mut storage = MemoryStorage::new();
    let active = installed(recoverable_policy());
    let owner = wallet.address(1);
    storage.write(account_rows(owner, 4, active.clone()));
    let recovery = signed(&wallet, 1, RECOVER);
    assert_eq!(node_check(&storage, 1000, &recovery), Ok(()));
    let Action::ChangePolicy {
        triplet_index: index,
        stop_actions: true,
        proposed_policy: next,
    } = recovery.body.action
    else {
        panic!("expected recovery")
    };
    let row = AccountPolicyState::request(
        Some(&active),
        next.clone(),
        index,
        true,
        1000,
        |_| unreachable!(),
    )
    .unwrap();
    storage.write(account_rows(owner, 5, row));
    wallet.observe(1, record(FUNDS, 5), 1001);
    let old = signed(&wallet, 1, payment(100));
    wallet.observe_policy_state(1, after_one_change(next, None));
    let new = signed(&wallet, 1, payment(100));
    let due = 1000 + RECOVERY_DELAY;
    assert_eq!(
        node_check(&storage, due - 1, &old),
        Err(TxFailure::Preparation(PreparationError::PendingChange))
    );
    assert_eq!(node_check(&storage, due, &new), Ok(()));
    assert_eq!(
        node_check(&storage, due, &old),
        signer_error(SignerError::UnauthorizedKey(SignaturePosition::Sender(0)))
    );
}

#[test]
fn test_an_alert_that_holds_a_change_past_its_own_due_time_holds_the_account() {
    let mut wallet = recovery_wallet(CONFIG);
    let active = recoverable_policy();
    let mut view = after_one_change(active.clone(), Some(1000));
    let (pending, deadline) = view.pending.as_mut().unwrap();
    assert_eq!(pending.initial_deadline(), 1600);
    *deadline = 1000 + Delay::OneDay.seconds();
    wallet.observe(1, record(FUNDS, 5), 1601);
    wallet.observe_policy_state(1, view);
    assert_eq!(
        wallet.prepare(1, payment(100)).err(),
        Some(OrderError::ChangePending)
    );
    wallet.observe_policy_state(1, after_one_change(active, None));
    assert!(wallet.may_send(1));
}

// The guardian and the recovery follow the policy in force.

/// The seed of the key a recovery of the guardian installs, in the tests whose guardian is
/// recoverable too.
const GUARDIAN_RECOVERY_SEED: u8 = 8;

/// The policy of the guardian of [`wallet_with_a_recoverable_guardian`]: the account of
/// key 1 whose guardian, account 5, alone recovers it.
fn recoverable_guardian_policy() -> AccountPolicy {
    recoverable_policy_under(1, &account(5))
}

/// A wallet of account 5; the account of [`recoverable_guardian_policy`], whose recovery
/// key is that of [`GUARDIAN_RECOVERY_SEED`]; and the account of key 3 that it guards, whose
/// recovery key is that of [`RECOVERY_SEED`]: at nonces 1, 1 and 4, each with `FUNDS`.
fn wallet_with_a_recoverable_guardian() -> Wallet {
    let guardian_of_guardian = account(5);
    let guardian =
        WalletAccount::with_guardian(key(1), recoverable_guardian_policy(), &guardian_of_guardian)
            .and_then(|guardian| guardian.with_recovery_key(key(GUARDIAN_RECOVERY_SEED)))
            .expect("the policy lists the key, names the guardian and has a recovery delay");
    let guarded =
        WalletAccount::with_guardian(key(3), recoverable_policy_under(3, &guardian), &guardian)
            .and_then(|guarded| guarded.with_recovery_key(key(RECOVERY_SEED)))
            .expect("the policy lists the key, names the guardian and has a recovery delay");
    let mut wallet = configured_wallet(vec![guardian_of_guardian, guardian, guarded], CONFIG);
    for (account, nonce) in [(0, 1), (1, 1), (2, 4)] {
        wallet.observe(account, record(FUNDS, nonce), 1_000);
    }
    wallet
}

/// The rows of the account at `address` at `nonce` with `FUNDS`, under `policy`.
fn account_rows(address: Address, nonce: u64, policy_state: AccountPolicyState) -> Vec<WriteOp> {
    vec![
        WriteOp::PutStateRow(StateRow::Account(address, record(FUNDS, nonce))),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(address, Some(policy_state))),
    ]
}

fn installed(policy: AccountPolicy) -> AccountPolicyState {
    AccountPolicyState::request(None, policy, first(), true, 0, |_| unreachable!()).unwrap()
}

fn signer_error(error: SignerError) -> Result<(), TxFailure> {
    Err(TxFailure::Preparation(PreparationError::Signers(error)))
}

#[test]
fn test_a_guardian_of_the_wallet_co_signs_and_recovers_with_the_key_its_policy_in_force_lists() {
    let mut wallet = wallet_with_a_recoverable_guardian();
    let stale = signed(&wallet, 2, payment(100));
    assert_roles(&stale, Some(3), Some(1));
    let recovered = recoverable_guardian_policy()
        .with_single_key(key(GUARDIAN_RECOVERY_SEED).public_key().clone())
        .unwrap();
    wallet.observe_policy_state(1, configured_in_force(recovered.clone()));
    let updated = signed(&wallet, 2, payment(100));
    assert_roles(&updated, Some(3), Some(GUARDIAN_RECOVERY_SEED));
    assert_roles(
        &signed(&wallet, 2, RECOVER),
        None,
        Some(GUARDIAN_RECOVERY_SEED),
    );
    let mut storage = MemoryStorage::new();
    storage.write(account_rows(wallet.address(1), 1, installed(recovered)));
    storage.write(account_rows(
        wallet.address(2),
        4,
        installed(recoverable_policy()),
    ));
    assert_eq!(node_check(&storage, 1000, &updated), Ok(()));
    assert_eq!(
        node_check(&storage, 1000, &stale),
        signer_error(SignerError::UnauthorizedKey(SignaturePosition::Guardian(0)))
    );
    for (threshold, expected) in [
        (None, OrderError::GuardianDisabled),
        (
            Some(2),
            OrderError::GuardianThresholdInForceAboveOne { threshold: 2 },
        ),
    ] {
        wallet.observe_policy_state(
            1,
            configured_in_force(policy(&[1, 8], 1, None, false, threshold)),
        );
        for order in [Order::Pay(payment(100)), RECOVER] {
            assert_eq!(wallet.prepare(2, order).err(), Some(expected));
        }
    }
    wallet.observe_policy_state(
        1,
        configured_in_force(policy(&[1, 8], 2, None, false, Some(1))),
    );
    assert_roles(&signed(&wallet, 2, RECOVER), None, Some(1));
    wallet.observe_policy_state(1, configured_in_force(single_policy(9)));
    assert_eq!(
        wallet.prepare(2, payment(100)).err(),
        Some(OrderError::NoGuardianKeyInForce)
    );
}

#[test]
fn test_a_recovery_under_a_policy_in_force_with_a_recovery_delay_of_never_is_refused() {
    let mut wallet = recovery_wallet(CONFIG);
    let stale = signed(&wallet, 1, RECOVER);
    let never = guarded_policy(3, &account(1));
    wallet.observe_policy_state(1, configured_in_force(never.clone()));
    assert_eq!(
        wallet.sign_and_record(1, RECOVER, 1000),
        Err(OrderError::RecoveryOff)
    );
    assert!(wallet.is_idle(1));
    assert_eq!(wallet.stats().sent, 0);
    assert_roles(&signed(&wallet, 1, payment(100)), Some(3), Some(1));
    let mut storage = MemoryStorage::new();
    storage.write(account_rows(wallet.address(1), 4, installed(never)));
    assert_eq!(
        node_check(&storage, 1000, &stale),
        signer_error(SignerError::MissingTriplet {
            index: 1,
            num_rows: 1
        })
    );
}

#[test]
fn test_a_policy_in_force_naming_no_guardian_has_payments_signed_by_the_owner_alone() {
    let mut wallet = recovery_wallet(CONFIG);
    let by_both = signed(&wallet, 1, payment(100));
    let current = single_policy(3);
    wallet.observe_policy_state(1, configured_in_force(current.clone()));
    let alone = signed(&wallet, 1, payment(100));
    assert_roles(&alone, Some(3), None);
    let cost = action_max_cost(
        &alone.body,
        upper_bound_with_signers(&alone.body, &signers(false)),
    )
    .unwrap();
    wallet.observe(1, record(cost.0, 4), 1000);
    assert!(wallet.prepare(1, payment(100)).is_ok());
    let mut storage = MemoryStorage::new();
    storage.write(account_rows(wallet.address(1), 4, installed(current)));
    assert_eq!(node_check(&storage, 1000, &alone), Ok(()));
    assert_eq!(
        node_check(&storage, 1000, &by_both),
        signer_error(SignerError::GuardianCount {
            expected: 0,
            actual: 1
        })
    );
}

#[test]
fn test_a_policy_in_force_naming_a_guardian_the_wallet_does_not_hold_refuses_what_it_signs() {
    let mut wallet = recovery_wallet(CONFIG);
    let named = key(5).address();
    wallet.observe_policy_state(
        1,
        configured_in_force(policy(&[3], 1, Some(named), true, Some(1))),
    );
    for order in [Order::Pay(payment(100)), OVERDRAW, RECOVER] {
        assert_eq!(
            wallet.prepare(1, order).err(),
            Some(OrderError::GuardianNotHeld { named })
        );
    }
    assert_roles(&signed(&wallet, 1, CANCEL), Some(3), None);
    assert_eq!(
        wallet.sign_and_record(1, payment(100), 1_000),
        Err(OrderError::GuardianNotHeld { named })
    );
    assert!(wallet.is_idle(1));
    assert_eq!(wallet.stats().sent, 0);
    let mut unguarded = self::wallet();
    unguarded.observe(1, record(FUNDS, 4), 1_000);
    unguarded.observe_policy_state(
        1,
        configured_in_force(policy(&[2], 1, Some(named), false, Some(1))),
    );
    assert_eq!(
        unguarded.prepare(1, payment(100)).err(),
        Some(OrderError::GuardianNotHeld { named })
    );
}

#[test]
fn test_a_policy_in_force_naming_another_account_of_the_wallet_has_that_account_sign() {
    let mut wallet = wallet_with_a_recoverable_guardian();
    let changed = policy(&[3], 1, Some(wallet.address(0)), true, Some(1));
    wallet.observe_policy_state(2, configured_in_force(changed));
    assert_roles(&signed(&wallet, 2, payment(100)), Some(3), Some(5));
    assert_roles(&signed(&wallet, 2, RECOVER), None, Some(5));
    wallet.observe_policy_state(0, configured_in_force(single_policy(9)));
    assert_eq!(
        wallet.prepare(2, payment(100)).err(),
        Some(OrderError::NoGuardianKeyInForce)
    );
}

/// The block of the tests' release phases.
const END_BLOCK: BlockHash = BlockHash(Digest([0xe1; 32]));

/// The block of a release phase on another branch than [`END_BLOCK`]'s.
const OTHER_END_BLOCK: BlockHash = BlockHash(Digest([0xe2; 32]));

/// What the status index says of a transfer in `state`, with the release time of its request.
fn status_of(state: DelayedState) -> Option<DelayedStatus> {
    Some(DelayedStatus {
        state,
        release_time: 1_005,
    })
}

/// What the status index says of a transfer that waits until `release_time`.
fn waiting(release_time: u64) -> Option<DelayedStatus> {
    Some(DelayedStatus {
        state: DelayedState::Waiting,
        release_time,
    })
}

/// What the status index says of a transfer the release phase of [`END_BLOCK`] released.
fn released() -> Option<DelayedStatus> {
    status_of(DelayedState::Released {
        block_hash: END_BLOCK,
        height: Height(1),
    })
}

/// A transfer the release phase of [`END_BLOCK`] dropped for `reason`.
fn dropped_state(reason: DropReason) -> DelayedState {
    DelayedState::Dropped {
        reason,
        block_hash: END_BLOCK,
        height: Height(1),
    }
}

/// What the status index says of a transfer the release phase of [`END_BLOCK`] dropped for
/// `reason`.
fn dropped(reason: DropReason) -> Option<DelayedStatus> {
    status_of(dropped_state(reason))
}

/// The most `order` from `account`, which has no guardian, can cost at its next nonce.
fn max_cost_of(wallet: &Wallet, account: usize, order: impl Into<Order>) -> u128 {
    let unsigned = wallet.prepare(account, order).unwrap();
    let max_gas = upper_bound_with_signers(&unsigned.body, &signers(false));
    action_max_cost(&unsigned.body, max_gas).unwrap().0
}

/// A cancel at a price of 3.
const CANCEL: Order = Order::Cancel { price: GasPrice(3) };

/// An overdraft at a price of 3.
const OVERDRAW: Order = Order::Overdraw {
    recipient: Address(Digest([9; 32])),
    price: GasPrice(3),
};

/// The most `body`, of `account`, which has no guardian, can cost in fees: its most gas at
/// its price.
fn most_fees(body: &TxBody) -> u128 {
    let max_gas = upper_bound_with_signers(body, &signers(false));
    max_gas.checked_mul(body.price).unwrap().0
}

fn chain_params() -> ChainParams {
    ChainParams {
        chain_id: ChainId::from_static("DEV_7"),
        difficulty: 10,
        fee_params: DEFAULT_FEE_PARAMS,
        block_interval_secs: 10,
        difficulty_half_life_blocks: None,
        ..DEVNET_PARAMS
    }
}

#[test]
fn the_wallet_takes_each_funded_account_with_its_policy_guardian_and_recovery_key() {
    let accounts = FundedAccounts::derive(&chain_params(), 8, None);
    let wallet_accounts = wallet_accounts_from(&accounts, 0);
    assert_eq!(wallet_accounts.len(), accounts.len());
    for (index, wallet_account) in wallet_accounts.iter().enumerate() {
        assert_eq!(wallet_account.address(), accounts.address(index));
        assert_eq!(wallet_account.policy(), accounts.policy(index));
        // Odd accounts name account 0 as their guardian, and their payments wait.
        assert_eq!(wallet_account.transfers_wait(), index % 2 == 1);
        // The wallet holds a recovery key for account 5 alone.
        assert_eq!(
            wallet_account.recovery_key().map(SigningKey::public_key),
            accounts.recovery_key(index).map(SigningKey::public_key)
        );
    }
    assert!(wallet_accounts[5].recovery_key().is_some());
    // A devnet of 5 accounts funds no account 5, so the wallet holds no recovery key.
    let few = FundedAccounts::derive(&chain_params(), 5, None);
    assert_eq!(
        wallet_accounts_from(&few, 0)
            .iter()
            .filter(|account| account.recovery_key().is_some())
            .count(),
        0
    );
}

#[test]
fn test_a_grown_simulator_adds_the_new_workers_with_their_recovery_key() {
    let params = chain_params();
    let mut workers = FundedAccounts::default();
    workers.extend_workers(&params, &SeedSource::Public, 1, 2);
    workers.extend_workers(&params, &SeedSource::Public, 1, 6);
    let added = wallet_accounts_from(&workers, 2);
    assert_eq!(added.len(), 4);
    assert_eq!(added[0].address(), workers.address(2));
    assert_eq!(
        added[3].recovery_key().unwrap().address(),
        workers.recovery_key(5).unwrap().address()
    );
}

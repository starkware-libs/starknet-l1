use starknet_pq_ledger_core::{AccountRecord, Amount, RoleLists, TokenId};
use starknet_pq_p2p::node::PolicyStateAtHead;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::ChainId;
use std::ops::Range;
use std::sync::Arc;

use super::*;
use crate::wallet::{Wallet, WalletConfig, wallet_accounts_from};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FundedAccounts, SeedSource, WORKER_BALANCE,
};

// BLAKE2s-128s verification (40,000) and 7,856 signature bytes at 2 gas each, plus
// 16 gas per byte for the body (113), role counts (2) and tagged key (33).
// The sender update, policy read and recipient credit add 1,000 + 500 + 1,000.
const PINNED_GAS: u64 = 60_580;

fn default_payments(accounts: Arc<FundedAccounts>, range: Range<usize>, seed: u64) -> FakePayments {
    let mut payments = FakePayments::new(seed, DEFAULT_FEE_PARAMS.min_price(), false);
    payments.recipients = range.map(|index| accounts.address(index)).collect();
    payments
}

fn accounts() -> Arc<FundedAccounts> {
    Arc::new(FundedAccounts::derive(
        &ChainParams {
            chain_id: ChainId::from_static("DEV_7"),
            difficulty: 2,
            fee_params: DEFAULT_FEE_PARAMS,
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        32,
        Some((&SeedSource::Public, 0)),
    ))
}

#[test]
#[should_panic(expected = "a payment requires a ready sender and a distinct recipient")]
fn test_a_single_ready_worker_cannot_make_a_payment() {
    let mut payments = FakePayments::new(1, GasPrice(1), false);
    payments.recipients.push(Address::from([1; 32]));
    payments.payment(0, Nonce(0));
}

#[test]
fn the_same_seed_account_and_nonce_give_the_same_payment() {
    let accounts = accounts();
    let first = default_payments(Arc::clone(&accounts), 0..accounts.len(), 2026);
    let same = default_payments(Arc::clone(&accounts), 0..accounts.len(), 2026);
    let other = default_payments(Arc::clone(&accounts), 0..accounts.len(), 2027);
    let payment = first.payment(3, Nonce(0));
    assert_eq!(same.payment(3, Nonce(0)), payment);
    assert_ne!(other.payment(3, Nonce(0)), payment);
    assert_ne!(first.payment(3, Nonce(1)), payment);
    assert_ne!(first.payment(4, Nonce(0)), payment);
}

#[test]
fn each_workload_accepts_its_highest_affordable_price_and_rejects_higher_bids() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    // The maximum for a payment includes delay, watcher reads and a new record.
    let single = 1_193_580;
    let guarded = 1_274_320;
    let setup = 1_304_924;
    let recovery_setup = 1_311_116;
    let guardian_only_recovery = 1_335_616;
    let sha2_128f_extra_gas = 113_464;
    for (index, guardian, gas, principal) in [
        (0, None, single, MAX_PAYMENT_AMOUNT),
        (1, Some(scheme), setup + guarded, MAX_PAYMENT_AMOUNT),
        (3, Some(scheme), 2 * setup + 3 * guarded, OVERDRAWN_AMOUNT),
        (
            5,
            Some(scheme),
            recovery_setup + guardian_only_recovery + guarded,
            MAX_PAYMENT_AMOUNT,
        ),
        (
            1,
            Some(SignatureScheme::SlhDsaSha2_128f),
            setup + guarded + sha2_128f_extra_gas,
            MAX_PAYMENT_AMOUNT,
        ),
    ] {
        let limit = (WORKER_BALANCE.0 - principal.0 - 1) / gas;
        let cost = |price| first_cycle_cost(GasPrice(price), scheme, guardian, index);
        assert_eq!(cost(1), Some(Amount(gas + principal.0)));
        assert!(cost(limit).unwrap() < WORKER_BALANCE);
        assert!(cost(limit + 1).unwrap() >= WORKER_BALANCE);
        assert_eq!(cost(u128::MAX), None);
    }
}

#[test]
fn payments_are_within_the_fake_limits_and_go_to_another_funded_account() {
    let accounts = accounts();
    let mut payments = FakePayments::new(1, GasPrice(7), false);
    payments.recipients = (0..accounts.len())
        .map(|index| accounts.address(index))
        .collect();
    for account in 0..accounts.len() {
        for nonce in 0..4 {
            let payment = payments.payment(account, Nonce(nonce));
            assert_eq!(payment.price, GasPrice(7));
            assert_eq!(payment.transfers.len(), 1);
            let transfer = payment.transfers.as_slice()[0];
            assert!((1..=*MAX_PAYMENT_AMOUNT).contains(&*transfer.amount));
            assert_ne!(
                transfer.recipient,
                accounts.address(account),
                "never to itself"
            );
            assert!((0..accounts.len()).any(|index| accounts.address(index) == transfer.recipient));
        }
    }
}

#[test]
fn initial_payments_to_one_funded_recipient_match_the_reference_gas() {
    assert_eq!(fake_payment_gas(), GasAmount(PINNED_GAS));
    let accounts = accounts();
    let payments = default_payments(Arc::clone(&accounts), 0..accounts.len(), 5);
    let body_of = |account: usize, nonce: u64| {
        let payment = payments.payment(account, Nonce(nonce));
        TxBody {
            version: TransactionVersion::V1,
            sender: accounts.address(account),
            nonce: Nonce(nonce),
            price: payment.price,
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                token_id: TokenId::Strk,
                transfers: payment.transfers,
            },
            metadata: None,
        }
    };
    // The reference is of a BLAKE2s-128s key, as account 1 has.
    let signers = RoleLists::from_single_signers(Some(accounts.key(1).public_key()), None);
    for account in 0..accounts.len() {
        for nonce in [0, 1, 2, 1_000_000] {
            assert_eq!(
                calculate(&body_of(account, nonce), &signers, INITIAL_PAYMENT_CONTEXT),
                Ok(fake_payment_gas())
            );
        }
    }
}

#[test]
fn splitmix_matches_the_reference_sequence() {
    // The first outputs of SplitMix64 from seed 0, as in the reference implementation.
    let mut generator = SplitMix64(0);
    assert_eq!(generator.next_u64(), 0xE220_A839_7B1D_CDAF);
    assert_eq!(generator.next_u64(), 0x6E78_9E6A_A1B9_65F4);
    assert_eq!(generator.next_u64(), 0x06C4_5D18_8009_454F);
}

#[test]
fn in_range_stays_within_bounds() {
    let mut generator = SplitMix64(7);
    for _ in 0..10_000 {
        assert!((3..=5).contains(&generator.in_range(3, 5)));
    }
    assert_eq!(generator.in_range(4, 4), 4);
}

#[test]
fn payments_stay_between_the_paying_accounts() {
    let accounts = accounts();
    let num_paying_accounts = 5;
    let payments = default_payments(Arc::clone(&accounts), 0..num_paying_accounts, 9);
    let paying: Vec<Address> = (0..num_paying_accounts)
        .map(|index| accounts.address(index))
        .collect();
    let mut recipients_seen = vec![false; num_paying_accounts];
    for account in 0..num_paying_accounts {
        for nonce in 0..64 {
            let recipient =
                payments.payment(account, Nonce(nonce)).transfers.as_slice()[0].recipient;
            assert_ne!(recipient, paying[account], "never to itself");
            let index = paying
                .iter()
                .position(|address| *address == recipient)
                .expect("the recipient is one of the paying accounts");
            recipients_seen[index] = true;
        }
    }
    // Every paying account is paid by some payment, so none is left out by the limit.
    assert_eq!(recipients_seen, vec![true; num_paying_accounts]);
}

#[test]
fn test_an_account_with_a_long_delay_cancels_a_payment_and_overdraws_another() {
    let mut payments = default_payments(accounts(), 0..8, 3);
    for account in 0..8 {
        let payment = payments.payment(account, Nonce(0));
        let expected = if account % 2 == 1 {
            Order::Configure {
                price: payment.price,
            }
        } else {
            Order::Pay(payment)
        };
        assert_eq!(payments.next_order(account, Nonce(0)), expected);
        assert!(!payments.is_urgent(account, Nonce(0)));
    }
    for (phase, nonce) in (1..=8).enumerate() {
        // Accounts 3 and 7 wait long: a payment, a cancel, a payment of the overdrawn amount
        // and an overdraft. The cancel and the overdraft go ahead of the other accounts' turns.
        for account in [3, 7] {
            let payment = payments.payment(account, Nonce(nonce));
            let price = payment.price;
            let [only] = payment.transfers.as_slice() else {
                unreachable!("each fabricated payment has one transfer");
            };
            let recipient = only.recipient;
            let expected = match phase % 4 {
                0 => Order::Pay(payment),
                1 => Order::Cancel { price },
                2 => Order::Pay(Payment {
                    transfers: Transfers::new(vec![Transfer {
                        recipient,
                        amount: OVERDRAWN_AMOUNT,
                    }])
                    .unwrap(),
                    ..payment
                }),
                _ => Order::Overdraw { recipient, price },
            };
            assert_eq!(payments.next_order(account, Nonce(nonce)), expected);
            assert_eq!(payments.is_urgent(account, Nonce(nonce)), nonce % 2 == 0);
        }
        // The others pay at every nonce, in turn, but account 5 at its recovery's.
        for account in [0, 1, 2, 4, 6] {
            assert_eq!(
                payments.next_order(account, Nonce(nonce)),
                Order::Pay(payments.payment(account, Nonce(nonce)))
            );
            assert!(!payments.is_urgent(account, Nonce(nonce)));
        }
    }
}

#[test]
fn test_account_5_recovers_after_setup_and_then_pays() {
    let mut payments = default_payments(accounts(), 0..8, 3);
    for nonce in 1..=8 {
        let payment = payments.payment(5, Nonce(nonce));
        let price = payment.price;
        let expected = if nonce == 1 {
            Order::Recover { price }
        } else {
            Order::Pay(payment)
        };
        assert_eq!(payments.next_order(5, Nonce(nonce)), expected);
        assert!(!payments.is_urgent(5, Nonce(nonce)));
    }
}

#[test]
fn test_the_wallet_has_account_0_alone_recover_account_5_then_pays_with_its_recovery_key() {
    let accounts = accounts();
    let payments = default_payments(Arc::clone(&accounts), 0..accounts.len(), 3);
    let mut wallet = Wallet::new(
        wallet_accounts_from(&accounts, 0),
        WalletConfig {
            chain_id: ChainId::from_static("DEV_7"),
            rebroadcast_after_secs: 30,
            keep_nonces: 2,
        },
    );
    let record = |nonce: u64| AccountRecord {
        balance: WORKER_BALANCE,
        nonce: Nonce(nonce),
        ..AccountRecord::default()
    };
    let in_force = |policy| PolicyStateAtHead {
        active: Some(policy),
        ..PolicyStateAtHead::default()
    };
    let guardian = accounts.key(0).public_key();
    let recovery_key = accounts.recovery_key(5).unwrap().public_key();
    wallet.observe_account(0, record(0), 1_000, |_| true);
    wallet.observe_account(5, record(*RECOVERY_NONCE), 1_000, |_| true);
    let policy = accounts.policy(5).clone();
    wallet.observe_policy_state(5, in_force(policy.clone()));
    // The recovery: account 0's key alone signs a change to the recovery key alone, at a
    // threshold of 1.
    let recovery = wallet
        .sign_and_record(5, payments.order(5, RECOVERY_NONCE), 1_000)
        .unwrap();
    let change = policy.with_single_key(recovery_key.clone()).unwrap();
    assert_eq!(recovery.body.nonce, RECOVERY_NONCE);
    assert_eq!(
        recovery.body.action,
        Action::ChangePolicy {
            triplet_index: TripletIndex::new(1).unwrap(),
            stop_actions: true,
            proposed_policy: change.clone()
        }
    );
    recovery
        .authorization
        .verify_signatures(&recovery.tx_hash(ChainId::from_static("DEV_7")))
        .unwrap();
    assert_eq!(
        recovery.authorization.signers(),
        RoleLists::from_single_signers(None, Some(guardian.clone()))
    );
    wallet.observe_account(5, record(*RECOVERY_NONCE + 1), 1_010, |_| true);
    wallet.observe_policy_state(5, in_force(change));
    let payment = wallet
        .sign_and_record(5, payments.order(5, Nonce(*RECOVERY_NONCE + 1)), 1_010)
        .unwrap();
    assert_eq!(
        payment.body.action,
        Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            token_id: TokenId::Strk,
            transfers: payments.payment(5, Nonce(*RECOVERY_NONCE + 1)).transfers
        }
    );
    payment
        .authorization
        .verify_signatures(&payment.tx_hash(ChainId::from_static("DEV_7")))
        .unwrap();
    assert_eq!(
        payment.authorization.signers(),
        RoleLists::from_single_signers(Some(recovery_key.clone()), Some(guardian.clone()))
    );
}

#[test]
fn test_a_worker_can_pay_the_overdraft_fee_at_the_default_price() {
    let accounts = accounts();
    let mut wallet = Wallet::new(
        wallet_accounts_from(&accounts, 0),
        WalletConfig {
            chain_id: ChainId::from_static("DEV_7"),
            rebroadcast_after_secs: 30,
            keep_nonces: 2,
        },
    );
    let balance = AccountRecord {
        balance: WORKER_BALANCE,
        nonce: Nonce(5),
        ..AccountRecord::default()
    };
    wallet.observe_account(0, balance.clone(), 1_000, |_| true);
    wallet.observe_account(3, balance, 1_000, |_| true);
    wallet.observe_policy_state(
        3,
        PolicyStateAtHead {
            active: Some(accounts.policy(3).clone()),
            ..PolicyStateAtHead::default()
        },
    );
    let price = DEFAULT_FEE_PARAMS.min_price();
    let overdraft = wallet
        .sign_and_record(
            3,
            Order::Overdraw {
                recipient: accounts.address(0),
                price,
            },
            1_000,
        )
        .unwrap();
    assert_eq!(
        overdraft.body.action,
        Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![Transfer {
                recipient: accounts.address(0),
                amount: OVERDRAFT_AMOUNT,
            }])
            .unwrap(),
        }
    );
}

#[test]
fn single_key_workers_only_pay_even_at_setup_recovery_and_overdraft_nonces() {
    let mut payments = FakePayments::new(1, DEFAULT_FEE_PARAMS.min_price(), true);
    payments.recipients = (0..6).map(|index| Address::from([index; 32])).collect();
    for account in [1, 3, 5] {
        for nonce in (0..=5).map(Nonce) {
            assert_eq!(
                payments.next_order(account, nonce),
                Order::Pay(payments.payment(account, nonce))
            );
            assert!(!payments.is_urgent(account, nonce));
        }
    }
}

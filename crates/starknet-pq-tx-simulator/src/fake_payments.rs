//! Fabricated payments for a development network's transaction simulator: small amounts
//! between this instance's funded workers, and for the
//! accounts whose transfers wait long, policy changes that cancel their payments and overdrafts
//! that fail at release, and for the account with recovery on, one recovery by its
//! guardian. They exercise relay, signature verification, the pool, templates, the executor
//! and its release phase.
//! The simulator bids the network minimum on every order.

use std::collections::HashSet;
use std::time::Duration;

use starknet_pq_ledger_core::{
    GasAmount, GasPrice, PolicyRef, PublicKey, RoleLists, SignatureScheme, TokenId,
    TransactionVersion, TripletIndex, UNIT_DECIMALS,
    inclusion_gas::{InclusionGasContext, calculate, upper_bound_with_signers},
};
use starknet_pq_p2p::hash::Address;
use starknet_pq_p2p::transaction::{Action, Amount, Nonce, Transfer, Transfers, TxBody};

use crate::wallet::{OVERDRAFT_AMOUNT, Order, Payment};
use crate::wallet_loop::OrderSource;
use crate::worker_settings::WorkerSettings;
use starknet_pq_devnet::chain_params::{
    ChainParams, FUNDED_BALANCE, ISSUANCE_SCHEDULE, NUM_FUNDED_ACCOUNTS, RECOVERED_ACCOUNT_INDEX,
    WORKER_BALANCE, account_index, has_long_delay,
};
use starknet_pq_devnet_accounts::funded_policy;

/// Amounts are drawn from `1..=MAX_PAYMENT_AMOUNT`.
const MAX_PAYMENT_AMOUNT: Amount = Amount(100);
/// The 1 STRK payment queued just before the overdraft.
pub const OVERDRAWN_AMOUNT: Amount = Amount(10_u128.pow(UNIT_DECIMALS));
// No devnet account covers an overdraft at its release, whatever it receives while the
// overdraft waits: genesis funds the funded accounts, and the blocks of a chain of any length
// mint at most the schedule's total. Fees move existing funds and mint nothing.
const _: () = assert!(
    FUNDED_BALANCE.0 * (NUM_FUNDED_ACCOUNTS as u128) + ISSUANCE_SCHEDULE.total_rewards.0
        < OVERDRAFT_AMOUNT.0
);
/// The least time between two payments of the transaction simulator: 6000 a minute.
pub const MIN_PAYMENT_INTERVAL: Duration = Duration::from_millis(10);
/// The nonce of the one recovery of [`RECOVERED_ACCOUNT_INDEX`] ([`Order::Recover`]): the one
/// after its owner installs the guardian and recovery delay.
pub const RECOVERY_NONCE: Nonce = Nonce(1);

const INITIAL_PAYMENT_CONTEXT: InclusionGasContext<'static> = InclusionGasContext {
    active_policy: PolicyRef::Initial,
    num_watchers: 0,
    num_new_recipients: 0,
    delayed: false,
};

/// Reference gas for an immediate BLAKE2s-128s payment between funded workers.
pub fn fake_payment_gas() -> GasAmount {
    let owner = PublicKey::new(SignatureScheme::SlhBlake2s128s, &[1; 32])
        .expect("BLAKE2s-128s has a 32-byte public key");
    let body = TxBody {
        sender: owner.address(),
        ..sample_payment()
    };
    let signers = RoleLists::from_single_signers(Some(owner), None);
    calculate(&body, &signers, INITIAL_PAYMENT_CONTEXT)
        .expect("an initial payment to a funded recipient is within the caps")
}

/// One transfer for gas estimates. The price and amount have fixed widths.
fn sample_payment() -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: Address::default(),
        nonce: Nonce(1),
        price: GasPrice(1),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).expect("the initial transfer row"),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![Transfer {
                recipient: Address::from([1; 32]),
                amount: MAX_PAYMENT_AMOUNT,
            }])
            .expect("one transfer is within the limit"),
        },
        metadata: None,
    }
}

/// Check each distinct first cycle before deriving thousands of worker keys.
/// A live increase of the worker count can introduce another signing scheme.
pub(crate) fn affordable(
    workers: WorkerSettings,
    params: &ChainParams,
    instance: u32,
    num_accounts: usize,
) -> bool {
    let guardian = workers.scheme(params, instance, 0);
    let mut checked_shapes = HashSet::new();
    (0..num_accounts).all(|index| {
        let owner = workers.scheme(params, instance, index);
        let position = account_index(index);
        let guarded = !workers.single_key && position % 2 == 1;
        let shape = (
            owner,
            guarded,
            guarded && has_long_delay(position),
            guarded && position == RECOVERED_ACCOUNT_INDEX,
        );
        !checked_shapes.insert(shape)
            || first_cycle_cost(
                params.fee_params.min_price(),
                owner,
                guarded.then_some(guardian),
                position,
            )
            .is_some_and(|cost| cost < WORKER_BALANCE)
    })
}

/// Bound the first cycle at `price` STRK base units per gas using the same
/// signer and state bounds as the wallet. Returns `None` if the fees or total
/// cost overflow `Amount` at this price.
fn first_cycle_cost(
    price: GasPrice,
    owner_scheme: SignatureScheme,
    guardian_scheme: Option<SignatureScheme>,
    index: u64,
) -> Option<Amount> {
    let public = |scheme: SignatureScheme| {
        PublicKey::new(scheme, &[1; 32]).expect("every simulator scheme has a 32-byte public key")
    };
    let owner = public(owner_scheme);
    let guardian = guardian_scheme.map(public);
    let body = sample_payment();
    let payment = RoleLists::from_single_signers(Some(owner.clone()), guardian.clone());
    let payment_fee = upper_bound_with_signers(&body, &payment).checked_mul(price)?;
    let Some(guardian) = guardian else {
        return payment_fee.checked_add(MAX_PAYMENT_AMOUNT);
    };

    let policy = funded_policy(index, owner.clone(), || Address::from([2; 32]));
    let setup = TxBody {
        action: Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).expect("initial change row"),
            stop_actions: true,
            proposed_policy: policy,
        },
        ..body
    };
    let owner_only = RoleLists::from_single_signers(Some(owner), None);
    let setup_fee = upper_bound_with_signers(&setup, &owner_only).checked_mul(price)?;
    let first_payment = setup_fee.checked_add(payment_fee)?;
    if has_long_delay(index) {
        // The owner cancels with the same policy. Both queued payments and the
        // overdraft pay the same two-signature fee. The overdraft never pays principal.
        return first_payment
            .checked_add(setup_fee)?
            .checked_add(payment_fee)?
            .checked_add(payment_fee)?
            .checked_add(OVERDRAWN_AMOUNT);
    }
    let mut cost = first_payment.checked_add(MAX_PAYMENT_AMOUNT)?;
    if index == RECOVERED_ACCOUNT_INDEX {
        // Recovery replaces one key with another of the same encoded size.
        let recovery = RoleLists::from_single_signers(None, Some(guardian));
        cost = cost.checked_add(upper_bound_with_signers(&setup, &recovery).checked_mul(price)?)?;
    }
    Some(cost)
}

/// Deterministic orders for a given seed, worker set, sender and nonce.
pub(crate) struct FakePayments {
    /// The ready prefix can be empty during funding. Sending requires two workers.
    pub(crate) recipients: Vec<Address>,
    single_key: bool,
    seed: u64,
    price: GasPrice,
}

impl FakePayments {
    pub(crate) fn new(seed: u64, price: GasPrice, single_key: bool) -> Self {
        Self {
            recipients: Vec::new(),
            single_key,
            seed,
            price,
        }
    }

    /// A payment to another ready worker.
    fn payment(&self, account: usize, nonce: Nonce) -> Payment {
        let num_accounts = self.recipients.len();
        assert!(
            num_accounts >= 2 && account < num_accounts,
            "a payment requires a ready sender and a distinct recipient"
        );
        let sender = account_index(account);
        let mut generator = SplitMix64(
            self.seed
                ^ sender.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ nonce.wrapping_mul(0xBF58_476D_1CE4_E5B9),
        );
        let offset = generator.in_range(1, u128::from(account_index(num_accounts - 1)));
        let offset = usize::try_from(offset).expect("below the account count");
        let recipient = account
            .checked_add(offset)
            .expect("two bounded worker indices fit")
            % num_accounts;
        Payment {
            transfers: Transfers::new(vec![Transfer {
                recipient: self.recipients[recipient],
                amount: Amount(generator.in_range(1, *MAX_PAYMENT_AMOUNT)),
            }])
            .expect("one transfer is within the limit"),
            price: self.price,
            // The simulator has nothing to say to a reader of its payments.
            metadata: None,
        }
    }

    /// Single-key workers only send payments. In the mixed workload, odd accounts first
    /// install their policy at nonce zero. Account [`RECOVERED_ACCOUNT_INDEX`]
    /// sends, at [`RECOVERY_NONCE`], a recovery ([`Order::Recover`]): its guardian alone makes the
    /// account's recovery key its one key, and the transaction simulator's wallet signs its later
    /// payments with that key once the recovery is in force. One whose transfers wait long
    /// ([`has_long_delay`]) runs a cycle of four nonces:
    ///
    /// 1. the payment;
    /// 2. a policy change that changes nothing, which cancels that payment while it waits
    ///    ([`Order::Cancel`]);
    /// 3. the payment, of [`OVERDRAWN_AMOUNT`];
    /// 4. an overdraft ([`Order::Overdraw`]) of [`OVERDRAFT_AMOUNT`], more than the network
    ///    holds: a release phase pays that payment, then always drops the overdraft for
    ///    insufficient funds. The overdraft uses the payment's ordinary funded recipient.
    ///
    /// `account` is a position among the paying accounts; what an account does follows from its
    /// index.
    fn order(&self, account: usize, nonce: Nonce) -> Order {
        if self.single_key {
            return Order::Pay(self.payment(account, nonce));
        }
        let price = self.price;
        let index = account_index(account);
        if *nonce == 0 && index % 2 == 1 {
            return Order::Configure { price };
        }
        if index == RECOVERED_ACCOUNT_INDEX && nonce == RECOVERY_NONCE {
            return Order::Recover { price };
        }
        let mut payment = self.payment(account, nonce);
        if !has_long_delay(index) {
            return Order::Pay(payment);
        }
        let [only] = payment.transfers.as_slice() else {
            unreachable!("each fabricated payment has one transfer");
        };
        let recipient = only.recipient;
        match *nonce % 4 {
            1 => Order::Pay(payment),
            2 => Order::Cancel { price },
            3 => {
                payment.transfers = Transfers::new(vec![Transfer {
                    recipient,
                    amount: OVERDRAWN_AMOUNT,
                }])
                .expect("one transfer is within the limit");
                Order::Pay(payment)
            }
            _ => Order::Overdraw { recipient, price },
        }
    }
}

impl OrderSource for FakePayments {
    fn next_order(&mut self, account: usize, nonce: Nonce) -> Order {
        self.order(account, nonce)
    }

    /// True of a change and of an overdraft: each must reach a block before the account's
    /// payment at the nonce before it is released, a long delay after that payment's block,
    /// and the account's turn may come later than that.
    fn is_urgent(&self, account: usize, nonce: Nonce) -> bool {
        !self.single_key && follows_a_payment(account_index(account), nonce)
    }
}

/// Whether the order of the funded account of index `index` at `nonce` follows a payment of
/// the account that it must reach a block before: a change or an overdraft
/// ([`FakePayments::order`]).
fn follows_a_payment(index: u64, nonce: Nonce) -> bool {
    has_long_delay(index) && *nonce != 0 && nonce.is_multiple_of(2)
}

/// SplitMix64, the generator of Steele, Lea and Flood (2014); its output is uniform enough
/// for choosing recipients and amounts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SplitMix64(u64);

impl SplitMix64 {
    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    /// A value in `min..=max`, with a slight bias towards low values that does not matter
    /// here.
    fn in_range(&mut self, min: u128, max: u128) -> u128 {
        min + u128::from(self.next_u64()) % (max - min + 1)
    }
}

#[cfg(test)]
#[path = "fake_payments_test.rs"]
mod fake_payments_test;

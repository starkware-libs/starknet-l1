//! The wallet's accounts and the transactions it sent, without I/O.
//!
//! The wallet tracks transaction inclusion by hash and keeps one order per sender nonce.
//! At a common chain head, the caller supplies each account, policy and transaction
//! status. A pending policy change holds new orders until the node reports it due.

use core::fmt;
use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use starknet_pq_devnet::chain_params::FundedAccounts;
use starknet_pq_ledger_core::transaction::{
    Transaction, TxBodyError, check_recipients, have_positive_amounts, total_amount,
};
use starknet_pq_ledger_core::{
    AccountPolicy, AccountRecord, Action, Address, Amount, ChainId, Delay, GasPrice, KeyHash,
    Metadata, Nonce, PolicyRef, RoleLists, SigningKey, TokenId, TransactionVersion, Transfer,
    Transfers, Triplet, TripletIndex, TxBody, TxHash, action_max_cost,
    inclusion_gas::upper_bound_with_signers,
};
use starknet_pq_metrics::histogram::Histogram;
use starknet_pq_p2p::node::PolicyStateAtHead;
use starknet_pq_p2p::transfer_status::{DelayedState, DelayedStatus};
use starknet_pq_p2p::units::Height;

/// The buckets of [`WalletTimings::inclusion`], in milliseconds: 1 second to 10 minutes.
pub const INCLUSION_BOUNDS_MS: &[u64] = &[
    1_000, 2_000, 5_000, 10_000, 15_000, 20_000, 30_000, 45_000, 60_000, 90_000, 120_000, 180_000,
    300_000, 600_000,
];
/// The buckets of [`WalletTimings::signing`], in milliseconds: 1 millisecond to 10 seconds.
pub const SIGNING_BOUNDS_MS: &[u64] = &[
    1, 2, 5, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000,
];

/// How long the wallet's transactions took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletTimings {
    /// From sending a transaction to first observing it included, to the second and no finer
    /// than the wallet observes its accounts. A transaction a reorg takes out of the chain
    /// and a later block includes again is not counted twice.
    pub inclusion: Histogram,
    /// Signing a transaction, as the caller measured it ([`Wallet::record_signing`]).
    pub signing: Histogram,
}

/// Transfer instructions. The sender signs `price` and pays `gas × price` on inclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payment {
    /// Payments by recipient. The wallet combines duplicates and sorts recipients by address.
    pub transfers: Transfers,
    /// STRK base units per gas, within the network's inclusive `FeeParams` bounds.
    pub price: GasPrice,
    /// The transaction's metadata (`docs/agents/WORKING_DESIGN.md`, item 36); `None` sends none.
    pub metadata: Option<Metadata>,
}

/// What the wallet sends from an account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    Pay(Payment),
    /// Install the wallet account's policy with an owner-signed change at nonce zero.
    Configure {
        price: GasPrice,
    },
    /// Cancel all outstanding transfers by resubmitting the active policy.
    /// This order requires a change row that one owner can sign alone.
    Cancel {
        price: GasPrice,
    },
    /// Promise the recipient [`OVERDRAFT_AMOUNT`], more than any account holds, from an
    /// account whose transfers wait: its block charges only the fee, and its release always
    /// fails, whatever the account receives while it waits. The node refuses one from an
    /// account whose transfers do not wait, since an immediate transfer must cover its amounts.
    Overdraw {
        recipient: Address,
        price: GasPrice,
    },
    /// Replace the account's keys with its recovery key in a guardian-only policy change.
    /// The wallet uses the recovery key once the change takes effect.
    Recover {
        price: GasPrice,
    },
}

/// The amount of every overdraft ([`Order::Overdraw`]): half the largest `u128`, above any
/// balance a network of 128-bit amounts holds in practice, so that no release covers it.
/// Half leaves room to add the account's other promised amounts to it.
pub const OVERDRAFT_AMOUNT: Amount = Amount(u128::MAX / 2);

impl From<Payment> for Order {
    fn from(payment: Payment) -> Self {
        Self::Pay(payment)
    }
}

/// Why the wallet did not send an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderError {
    /// The account's transaction at its current nonce is not included yet: an account has a
    /// single live transaction.
    Busy,
    /// The account's policy in force at the node's head, as the wallet last observed it
    /// ([`Wallet::observe_policy_state`]), has a pending change that is not due, whoever sent it.
    /// If the change cancels transfers, as every change of this wallet does, the node refuses
    /// the account's transfers until it is due. The wallet holds its orders under any pending
    /// change.
    ChangePending,
    /// The balance does not cover the most the transaction can cost on top of the amounts of
    /// the account's delayed transfers that await their release. For an overdraft
    /// ([`Order::Overdraw`]), the balance does not cover its most fees, whatever the account
    /// promised.
    InsufficientFunds,
    /// The transfer amounts or maximum transaction cost exceed the amount range.
    ArithmeticOverflow,
    /// The transfer list breaks a payment rule.
    InvalidBody(TxBodyError),
    /// A different policy needs the first nonce for its setup change.
    SetupRequired,
    /// The setup change is only for a fresh account.
    AlreadyUsed,
    /// A recovery of an account the wallet holds no recovery key of.
    NoRecoveryKey,
    /// The wallet holds no owner key listed in the active policy.
    NoKeyInForce,
    /// The selected row requires more than one owner signature.
    ThresholdInForceAboveOne { threshold: u8 },
    /// The selected row requires a guardian the wallet does not hold.
    GuardianNotHeld { named: Address },
    /// The wallet holds no key listed in the guardian's active policy.
    NoGuardianKeyInForce,
    /// The named account has disabled guardian signatures.
    GuardianDisabled,
    /// The account's guardian is an account of the wallet whose own policy in force, as the
    /// wallet last observed it, asks for `threshold` signatures, more than 1, and the wallet
    /// signs for the guardian with one key: the node would refuse the guardian's signature.
    GuardianThresholdInForceAboveOne { threshold: u8 },
    /// A recovery of an account whose policy in force names no guardian, the one signer of a
    /// recovery. Such a policy has no guardian-only change row too.
    NoGuardian,
    /// No change row allows cancellation with one owner key and no guardian.
    NoCancelRow,
    /// A recovery of an account whose policy in force has no guardian-only change row: the
    /// node refuses every recovery of it.
    RecoveryOff,
    /// A threshold in the proposed policy cannot be met by the one recovery key.
    RecoveryThresholdAboveOne,
}

impl fmt::Display for OrderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(
                formatter,
                "the account's last transaction is not included yet"
            ),
            Self::ChangePending => write!(formatter, "the account's policy change is not due"),
            Self::ArithmeticOverflow => formatter
                .write_str("the transfer total or transaction cost exceeds the amount range"),
            Self::InvalidBody(error) => error.fmt(formatter),
            Self::InsufficientFunds => {
                write!(formatter, "the balance does not cover the transaction")
            }
            Self::SetupRequired => write!(
                formatter,
                "install the requested policy at nonce zero first"
            ),
            Self::AlreadyUsed => write!(formatter, "setup requires nonce zero"),
            Self::NoRecoveryKey => write!(formatter, "the wallet holds no recovery key"),
            Self::NoKeyInForce => write!(
                formatter,
                "the account's policy in force lists no key the wallet holds"
            ),
            Self::ThresholdInForceAboveOne { threshold } => write!(
                formatter,
                "the account's policy in force asks for {threshold} signatures, and the wallet \
                 signs with one key"
            ),
            Self::GuardianNotHeld { named } => write!(
                formatter,
                "the account's policy in force names the guardian {named}, and the wallet holds \
                 no key of it"
            ),
            Self::GuardianDisabled => {
                formatter.write_str("the named account has disabled guardian signatures")
            }
            Self::NoGuardianKeyInForce => write!(
                formatter,
                "the guardian's policy in force lists no key the wallet holds"
            ),
            Self::GuardianThresholdInForceAboveOne { threshold } => write!(
                formatter,
                "the guardian's policy in force asks for {threshold} signatures, and the wallet \
                 signs with one key"
            ),
            Self::NoGuardian => write!(
                formatter,
                "the account's policy in force names no guardian to sign a recovery"
            ),
            Self::NoCancelRow => {
                formatter.write_str("no change row allows cancellation with one owner key alone")
            }
            Self::RecoveryOff => write!(
                formatter,
                "the account's policy in force has no guardian-only change row"
            ),
            Self::RecoveryThresholdAboveOne => formatter
                .write_str("the replacement policy requires more than the one recovery key"),
        }
    }
}

impl std::error::Error for OrderError {}

/// The wallet's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalletConfig {
    /// Chain ID used to compute the transaction hash.
    pub chain_id: ChainId,
    /// A transaction not included this long after it was last announced is announced again.
    pub rebroadcast_after_secs: u64,
    /// Sent transactions are remembered this many nonces back, so that a reorg that takes one
    /// out of the chain finds it again instead of a new one being signed for the same nonce.
    /// A delayed transfer is remembered further back for as long as it awaits its release:
    /// its amounts are promised, and no other payment may spend them.
    /// Once it ended, it is remembered this many nonces past its account's nonce when the
    /// wallet saw it end.
    pub keep_nonces: u64,
}

/// A transaction the wallet sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    transaction: Transaction,
    /// The sum of its amounts.
    amounts: Amount,
    /// When it was sent, in seconds.
    first_sent: u64,
    /// When it was last announced, in seconds.
    last_broadcast: u64,
    /// Whether the current chain includes this exact transaction hash.
    confirmed: bool,
    /// The height of the last block the node reported to include it. Of no use while it is not
    /// `confirmed`.
    included_at: Option<Height>,
    /// Whether its time to inclusion is in the wallet's timings.
    inclusion_timed: bool,
    /// A nonzero base delay guarantees a queue entry even without watcher alerts.
    base_delayed: bool,
    /// A watched transfer reserves its amount until the node reports its inclusion result.
    /// Once observed, only a queued transfer has a delayed state.
    delayed_state: Option<DelayedState>,
    /// While it has ended: its account's nonce when the wallet saw the block that ended it
    /// end it, set again when a reorg has another block end it. Its account may have used
    /// many nonces while it waited, so `keep_nonces` counts from here: a reorg that takes out
    /// only the block that ended it finds it again.
    ended_at_nonce: Option<Nonce>,
}

impl Sent {
    /// Whether it is a delayed transfer the chain includes that no release phase has released
    /// or dropped: its amounts are promised to its recipients.
    fn awaits_release(&self) -> bool {
        self.confirmed
            && match self.delayed_state {
                Some(state) => state == DelayedState::Waiting,
                None => self.base_delayed,
            }
    }

    fn confirmed_transfer(&self) -> bool {
        self.confirmed && matches!(self.transaction.body.action, Action::Transfer { .. })
    }

    /// The nonce from which `keep_nonces` counts, at `nonce`: its own, or the account's nonce
    /// when the wallet saw it end, whichever is later.
    fn remembered_from(&self, nonce: Nonce) -> Nonce {
        self.ended_at_nonce
            .map_or(nonce, |ended_at| ended_at.max(nonce))
    }

    /// What became of the delayed transfer in the end, once a release phase released or
    /// dropped it. One a policy change canceled has not ended until a release phase drops it:
    /// a reorg that takes out the change before then can still pay it, so its amounts stay
    /// promised.
    fn end(&self) -> Option<TransferEnd> {
        match self.delayed_state? {
            DelayedState::Waiting => None,
            DelayedState::Released { .. } => Some(TransferEnd::Released),
            DelayedState::Dropped { .. } => Some(TransferEnd::Dropped),
        }
    }
}

/// What became of a delayed transfer in the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferEnd {
    /// Its amounts were paid.
    Released,
    /// A policy change of the account canceled it, or the balance did not cover its amounts:
    /// nothing was paid. Its fee was, in the block that requested it.
    Dropped,
}

/// Why a key and a policy do not make an account the wallet can send from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalletAccountError {
    /// The policy omits the key identified by `key_hash`.
    KeyNotInPolicy { key_hash: KeyHash },
    /// The policy asks for `threshold` signatures, and the wallet signs with one key.
    ThresholdAboveOne { threshold: u8 },
    /// The policy names a guardian but no guardian key was supplied.
    NoGuardianKey { guardian: Address },
    /// The guardian the wallet was given, at `given`, is not the one the policy names:
    /// `named`, or none.
    NotTheGuardian {
        named: Option<Address>,
        given: Address,
    },
    /// A recovery key for an account with no guardian, the one signer of a recovery.
    RecoveryKeyWithoutGuardian,
    /// A recovery key requires a guardian-only change triplet.
    RecoveryOff,
}

impl fmt::Display for WalletAccountError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyNotInPolicy { key_hash } => write!(
                formatter,
                "the requested policy does not list the key, whose hash is {key_hash}"
            ),
            Self::ThresholdAboveOne { threshold } => write!(
                formatter,
                "the requested policy asks for {threshold} signatures, and the wallet signs \
                 with one key"
            ),
            Self::NoGuardianKey { guardian } => write!(
                formatter,
                "the requested policy names the guardian {guardian}, and the wallet holds no \
                 key of it"
            ),
            Self::NotTheGuardian {
                named: Some(named),
                given,
            } => write!(
                formatter,
                "the requested policy names the guardian {named}, not {given}"
            ),
            Self::NotTheGuardian { named: None, given } => write!(
                formatter,
                "the requested policy names no guardian, and {given} was given as one"
            ),
            Self::RecoveryKeyWithoutGuardian => {
                write!(formatter, "the account has no guardian to sign a recovery")
            }
            Self::RecoveryOff => write!(
                formatter,
                "the requested policy has no guardian-only change row"
            ),
        }
    }
}

impl std::error::Error for WalletAccountError {}

/// A key and the policy to install with [`Order::Configure`]. Until that change takes
/// effect the account signs under its initial policy.
pub struct WalletAccount {
    key: Arc<SigningKey>,
    policy: AccountPolicy,
    guardian: Option<Guardian>,
}

impl WalletAccount {
    /// Creates an account without a guardian.
    ///
    /// # Errors
    ///
    /// The policy omits `key`, names a guardian or requires more than one owner
    /// signature in the first transfer row.
    pub fn new(
        key: impl Into<Arc<SigningKey>>,
        policy: AccountPolicy,
    ) -> Result<Self, WalletAccountError> {
        if let Some(guardian) = PolicyRef::Stored(&policy).guardian() {
            return Err(WalletAccountError::NoGuardianKey { guardian });
        }
        let key = key.into();
        check_signs_alone(&key, &policy)?;
        Ok(Self {
            key,
            policy,
            guardian: None,
        })
    }

    /// Creates an account with `guardian` as a signer for the policy rows that require it.
    /// Only `guardian` signs recovery orders.
    ///
    /// # Errors
    ///
    /// The policy omits `key`, names a different guardian or none, or requires more than
    /// one owner signature in the first transfer row.
    pub fn with_guardian(
        key: impl Into<Arc<SigningKey>>,
        policy: AccountPolicy,
        guardian: &Self,
    ) -> Result<Self, WalletAccountError> {
        let given = guardian.address();
        let named = PolicyRef::Stored(&policy).guardian();
        if named != Some(given) {
            return Err(WalletAccountError::NotTheGuardian { named, given });
        }
        let key = key.into();
        check_signs_alone(&key, &policy)?;
        Ok(Self {
            key,
            policy,
            guardian: Some(Guardian {
                key: Arc::clone(&guardian.key),
                address: given,

                recovery: None,
            }),
        })
    }

    /// This account, whose guardian may recover it to `recovery_key` ([`Order::Recover`]):
    /// once the recovery is in force the wallet signs the account's orders with that key.
    ///
    /// # Errors
    ///
    /// [`WalletAccountError::RecoveryKeyWithoutGuardian`] for an account with no guardian, and
    /// [`WalletAccountError::RecoveryOff`] for one without a guardian-only change row.
    pub fn with_recovery_key(
        mut self,
        recovery_key: impl Into<Arc<SigningKey>>,
    ) -> Result<Self, WalletAccountError> {
        let Some(guardian) = &mut self.guardian else {
            return Err(WalletAccountError::RecoveryKeyWithoutGuardian);
        };
        if recovery_row(&self.policy).is_none() {
            return Err(WalletAccountError::RecoveryOff);
        }
        guardian.recovery = Some(Recovery {
            key: recovery_key.into(),
        });
        Ok(self)
    }

    /// The account's signing key.
    pub fn key(&self) -> &SigningKey {
        &self.key
    }

    /// The key a recovery of the account installs ([`Self::with_recovery_key`]); `None` when
    /// the wallet sends no recovery of it.
    pub fn recovery_key(&self) -> Option<&SigningKey> {
        Some(&self.guardian.as_ref()?.recovery.as_ref()?.key)
    }

    /// The hash of the original public key, unchanged by recovery.
    pub fn address(&self) -> Address {
        self.key.address()
    }

    /// The policy requested by [`Order::Configure`].
    pub fn policy(&self) -> &AccountPolicy {
        &self.policy
    }

    /// Whether payments wait under the requested policy.
    pub fn transfers_wait(&self) -> bool {
        PolicyRef::Stored(&self.policy).transfer_triplets()[0].delay() != Delay::Zero
    }
}

/// The wallet's accounts for `accounts` from index `first` on, with their intended policies,
/// guardians and recovery keys: account 0 is the guardian of each that names one.
pub(crate) fn wallet_accounts_from(accounts: &FundedAccounts, first: usize) -> Vec<WalletAccount> {
    let independent = |index| {
        WalletAccount::new(accounts.shared_key(index), accounts.policy(index).clone())
            .expect("an independent worker signs alone")
    };
    let existing_guardian = (first > 0).then(|| independent(0));
    let mut wallet_accounts = Vec::new();
    for index in first..accounts.len() {
        let policy = accounts.policy(index);
        let account = match existing_guardian
            .as_ref()
            .or_else(|| wallet_accounts.first())
        {
            Some(guardian) if PolicyRef::Stored(policy).guardian().is_some() => {
                let account = WalletAccount::with_guardian(
                    accounts.shared_key(index),
                    policy.clone(),
                    guardian,
                )
                .expect(
                    "a funded account with a guardian lists its key alone, at a threshold \
                             of 1, and names account 0",
                );
                match accounts.shared_recovery_key(index) {
                    Some(recovery_key) => account
                        .with_recovery_key(recovery_key)
                        .expect("the recovered account has a guardian and a recovery delay"),
                    None => account,
                }
            }
            _ => independent(index),
        };
        wallet_accounts.push(account);
    }
    wallet_accounts
}

/// The guardian the wallet can sign for.
struct Guardian {
    key: Arc<SigningKey>,
    address: Address,
    /// What a recovery the guardian signs does ([`Order::Recover`]); `None` when the wallet
    /// sends no recovery of the account.
    recovery: Option<Recovery>,
}

/// A recovery of a wallet account, as the wallet sends it.
struct Recovery {
    /// The key the recovery makes the account's one key.
    key: Arc<SigningKey>,
}

/// The first change row a guardian can sign alone.
fn recovery_row(policy: &AccountPolicy) -> Option<TripletIndex> {
    change_row(policy, |row| {
        row.guardian_required() && row.owner_threshold() == 0
    })
}

fn change_row(policy: &AccountPolicy, matches: impl Fn(&Triplet) -> bool) -> Option<TripletIndex> {
    let index = PolicyRef::Stored(policy)
        .change_policy_triplets()
        .iter()
        .position(matches)?;
    TripletIndex::new(u8::try_from(index).expect("at most six change rows"))
}

/// Checks key membership and the first transfer row's owner threshold.
fn check_signs_alone(key: &SigningKey, policy: &AccountPolicy) -> Result<(), WalletAccountError> {
    let key_hash = key.public_key().key_hash();
    if !policy
        .keys()
        .iter()
        .any(|logical| logical.slots().any(|slot| slot == key.public_key()))
    {
        return Err(WalletAccountError::KeyNotInPolicy { key_hash });
    }
    let threshold = PolicyRef::Stored(policy).transfer_triplets()[0].owner_threshold();
    if threshold > 1 {
        return Err(WalletAccountError::ThresholdAboveOne { threshold });
    }
    Ok(())
}

/// One account: its key and requested policy, what the node's state says about it, and what was
/// sent from it.
struct Account {
    account: WalletAccount,
    /// The address the account pays from: the hash of its original key.
    address: Address,
    record: AccountRecord,
    sent: BTreeMap<Nonce, Sent>,
    /// The last observation, initially the single key at this address.
    policy_state: PolicyStateAtHead,
}

impl Account {
    /// The policy the account's orders are signed under: that of its policy in force, as
    /// the wallet last observed it.
    fn policy_in_force(&self) -> PolicyRef<'_> {
        self.policy_state
            .active
            .as_ref()
            .map_or(PolicyRef::Initial, PolicyRef::Stored)
    }

    fn key_in_force(&self) -> Option<&Arc<SigningKey>> {
        let policy = self.policy_in_force();
        let recovery_key = self
            .account
            .guardian
            .as_ref()
            .and_then(|guardian| Some(&guardian.recovery.as_ref()?.key));
        core::iter::once(&self.account.key)
            .chain(recovery_key)
            .find(|key| match policy {
                PolicyRef::Initial => key.address() == self.address,
                PolicyRef::Stored(policy) => policy
                    .keys()
                    .iter()
                    .any(|logical| logical.slots().any(|slot| slot == key.public_key())),
            })
    }
}

/// An order the wallet agreed to send, before its signature. Signing takes long
/// under the hash-based schemes, so it is done on this value, away from the wallet.
pub struct UnsignedOrder {
    body: TxBody,
    /// The sum of the order's transfer amounts; zero for a change.
    amounts: Amount,
    owner: Option<Arc<SigningKey>>,
    guardian: Option<Arc<SigningKey>>,
    chain_id: ChainId,
}

impl UnsignedOrder {
    /// A refreshed wallet must still choose the same transaction and signing keys.
    pub(crate) fn matches(&self, transaction: &Transaction) -> bool {
        let roles = &transaction.authorization;
        self.body == transaction.body
            && self
                .owner
                .iter()
                .map(|key| key.public_key())
                .eq(roles.sender().iter().map(|entry| entry.public_key()))
            && self
                .guardian
                .iter()
                .map(|key| key.public_key())
                .eq(roles.guardian().iter().map(|entry| entry.public_key()))
    }

    /// Signs the order with the keys selected for it.
    pub fn sign(self) -> SignedOrder {
        let tx_hash = self.body.tx_hash(self.chain_id);
        let sign = |key: Arc<SigningKey>| key.authorize_tx(&tx_hash);
        let authorization =
            RoleLists::from_single_signers(self.owner.map(sign), self.guardian.map(sign));
        SignedOrder {
            nonce: self.body.nonce,
            transaction: Transaction {
                body: self.body,
                authorization,
            },
            amounts: self.amounts,
        }
    }
}

/// A signed transaction ready to hand to the node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedOrder {
    pub transaction: Transaction,
    pub nonce: Nonce,
    /// The sum of the order's transfer amounts; zero for a change.
    amounts: Amount,
}

/// The wallet's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalletStats {
    pub num_accounts: usize,
    /// The sum of the accounts' balances at the node's head.
    pub balance: Amount,
    /// Transactions signed and sent.
    pub sent: u64,
    /// Sent transactions the chain includes now.
    pub confirmed: u64,
    /// Sent transactions waiting for a block.
    pub pending: u64,
    /// Announcements repeated because a transaction was not included in time.
    pub rebroadcasts: u64,
    /// Times a reorg took a confirmed transaction out of the chain.
    pub reverted: u64,
    /// Confirmed delayed transfers that no release phase released or dropped yet.
    pub waiting: u64,
    /// Delayed transfers the chain released now.
    pub released: u64,
    /// Delayed transfers the chain dropped now.
    pub dropped: u64,
}

impl fmt::Display for WalletStats {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "accounts={} balance={} sent={} confirmed={} pending={} rebroadcasts={} reverted={} \
             waiting={} released={} dropped={}",
            self.num_accounts,
            self.balance,
            self.sent,
            self.confirmed,
            self.pending,
            self.rebroadcasts,
            self.reverted,
            self.waiting,
            self.released,
            self.dropped,
        )
    }
}

/// Accounts with their keys, and the transactions sent from them.
pub struct Wallet {
    config: WalletConfig,
    accounts: Vec<Account>,
    sent: u64,
    confirmed: u64,
    rebroadcasts: u64,
    reverted: u64,
    released: u64,
    dropped: u64,
    timings: WalletTimings,
}

impl Wallet {
    pub(crate) const fn chain_id(&self) -> ChainId {
        self.config.chain_id
    }

    /// A wallet over `accounts`, numbered in that order. Every account starts with the record
    /// of an address the state does not know; [`Self::observe_account`] sets the real one.
    pub fn new(accounts: impl IntoIterator<Item = WalletAccount>, config: WalletConfig) -> Self {
        let mut wallet = Self {
            config,
            accounts: Vec::new(),
            sent: 0,
            confirmed: 0,
            rebroadcasts: 0,
            reverted: 0,
            released: 0,
            dropped: 0,
            timings: WalletTimings {
                inclusion: Histogram::new(INCLUSION_BOUNDS_MS),
                signing: Histogram::new(SIGNING_BOUNDS_MS),
            },
        };
        wallet.extend(accounts);
        wallet
    }

    /// Append accounts without disturbing signed orders or their reorg history.
    pub fn extend(&mut self, accounts: impl IntoIterator<Item = WalletAccount>) {
        self.accounts.extend(accounts.into_iter().map(|account| {
            let address = account.address();
            Account {
                address,
                account,
                record: AccountRecord::default(),
                sent: BTreeMap::new(),
                policy_state: PolicyStateAtHead::default(),
            }
        }));
    }

    pub fn num_accounts(&self) -> usize {
        self.accounts.len()
    }

    /// The address of account `account`.
    pub fn address(&self, account: usize) -> Address {
        self.accounts[account].address
    }

    /// What the node's state said about account `account` when last observed.
    pub fn record(&self, account: usize) -> &AccountRecord {
        &self.accounts[account].record
    }

    /// Whether the account has no transaction waiting at its current nonce.
    pub fn is_idle(&self, account: usize) -> bool {
        let account = &self.accounts[account];
        !account.sent.contains_key(&account.record.nonce)
    }

    /// An idle account may send unless a pending change or overdraft holds it.
    pub fn may_send(&self, account: usize) -> bool {
        self.is_idle(account) && !self.change_pending(account) && !self.overdrawn(account)
    }

    /// The sum of the amounts of account `account`'s delayed transfers that await their
    /// release, which no other order may spend. `None` if it does not fit a `u128`.
    fn promised(&self, account: usize) -> Option<Amount> {
        self.accounts[account]
            .sent
            .values()
            .filter(|sent| sent.awaits_release())
            .try_fold(Amount(0), |sum, sent| sum.checked_add(sent.amounts))
    }

    /// Whether the amounts promised to account `account`'s delayed transfers are above its
    /// balance, or above any `u128`: an overdraft ([`Order::Overdraw`]) promises more than the
    /// account holds. No order of the account's is covered until they end or its balance
    /// covers them.
    fn overdrawn(&self, account: usize) -> bool {
        self.promised(account)
            .is_none_or(|promised| promised > self.accounts[account].record.balance)
    }

    /// Whether the policy in force of account `account` at the node's head, as last observed
    /// ([`Self::observe_policy_state`]), has a pending change that is not due, whoever sent the
    /// change and whatever holds it, its own due time or an alert. The node refuses the
    /// account's transfers while a change that cancels transfers is pending, as every change
    /// of this wallet is, and the wallet does not tell one that keeps them apart: it holds
    /// its orders under either. False until the wallet observes a policy of the account, and
    /// while the node holds none: an account that set no policy has no pending change.
    fn change_pending(&self, account: usize) -> bool {
        self.accounts[account].policy_state.pending.is_some()
    }

    /// The account of the wallet at `address`, if it has one.
    fn account_at(&self, address: Address) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|account| account.address == address)
    }

    /// Use the named guardian's own opt-in threshold and active key when it
    /// belongs to this wallet. Otherwise only the configured external key is available.
    fn guardian_signer(&self, account: usize) -> Result<&Arc<SigningKey>, OrderError> {
        let entry = &self.accounts[account];
        let named = entry
            .policy_in_force()
            .guardian()
            .ok_or(OrderError::NoGuardian)?;
        if let Some(guardian) = self.account_at(named) {
            let threshold = guardian
                .policy_in_force()
                .threshold_as_guardian()
                .ok_or(OrderError::GuardianDisabled)?;
            if threshold > 1 {
                return Err(OrderError::GuardianThresholdInForceAboveOne { threshold });
            }
            return guardian
                .key_in_force()
                .ok_or(OrderError::NoGuardianKeyInForce);
        }
        entry
            .account
            .guardian
            .as_ref()
            .filter(|guardian| guardian.address == named)
            .map(|guardian| &guardian.key)
            .ok_or(OrderError::GuardianNotHeld { named })
    }

    /// Update `account` at Unix second `now`. For each spent nonce, `included` must
    /// report whether this wallet's transaction hash is on the same chain as `record`.
    /// Read the policy for [`Self::observe_policy_state`] at that head too. Losing
    /// inclusion frees the reservation. A transaction becomes pending again only
    /// when the account returns to its nonce.
    pub fn observe_account(
        &mut self,
        account: usize,
        record: AccountRecord,
        now: u64,
        included: impl Fn(Nonce) -> bool,
    ) {
        let keep_nonces = self.config.keep_nonces;
        let state_nonce = record.nonce;
        let entry = &mut self.accounts[account];
        let watched = !entry.policy_in_force().watchers().is_empty();
        for (nonce, sent) in &mut entry.sent {
            let included = *nonce < state_nonce && included(*nonce);
            if included && !sent.confirmed {
                sent.confirmed = true;
                // A watcher can delay even a zero-delay transfer. Keep it through pruning
                // until the first successful status read, including after reinclusion.
                if watched && sent.confirmed_transfer() {
                    sent.delayed_state = Some(DelayedState::Waiting);
                }
                self.confirmed += 1;
                if !sent.inclusion_timed {
                    sent.inclusion_timed = true;
                    let inclusion_secs = now.saturating_sub(sent.first_sent);
                    self.timings
                        .inclusion
                        .observe_ms(inclusion_secs.saturating_mul(1_000));
                }
            } else if !included && sent.confirmed {
                sent.confirmed = false;
                self.confirmed -= 1;
                self.reverted += 1;
                // The request left the chain, and every release phase after it with it.
                match sent.end() {
                    Some(TransferEnd::Released) => self.released -= 1,
                    Some(TransferEnd::Dropped) => self.dropped -= 1,
                    None => {}
                }
                sent.delayed_state = None;
                sent.ended_at_nonce = None;
            }
        }
        entry.sent.retain(|nonce, sent| {
            sent.remembered_from(*nonce).saturating_add(keep_nonces) >= *state_nonce
                || sent.awaits_release()
        });
        entry.record = record;
    }

    /// Fixtures with a single sender include every transaction below the observed nonce.
    #[cfg(test)]
    fn observe(&mut self, account: usize, record: AccountRecord, now: u64) {
        self.observe_account(account, record, now, |_| true);
    }

    #[cfg(test)]
    fn followed_transactions(&self) -> Vec<(usize, Nonce, TxHash)> {
        self.transactions_before(|index| self.record(index).nonce)
    }

    /// Records the latest policy observed for `account` at the chain head.
    /// A pending change blocks new orders until it takes effect.
    pub fn observe_policy_state(&mut self, account: usize, policy_state: PolicyStateAtHead) {
        self.accounts[account].policy_state = policy_state;
    }

    /// Signs `order` for `account` and records it as sent at Unix second `now`.
    /// The caller submits the returned transaction to the node.
    ///
    /// # Errors
    ///
    /// As [`Self::prepare`].
    pub fn sign_and_record(
        &mut self,
        account: usize,
        order: impl Into<Order>,
        now: u64,
    ) -> Result<Transaction, OrderError> {
        let signed_order = self.prepare(account, order)?.sign();
        let transaction = signed_order.transaction.clone();
        self.record_sent(account, signed_order, now);
        Ok(transaction)
    }

    /// Prepares an unsigned `order` at the current nonce of `account`.
    /// A send is recorded only by [`Self::record_sent`].
    ///
    /// # Errors
    ///
    /// Returns [`OrderError`] if the order is invalid, the account is busy or needs setup,
    /// a policy change is pending, or the wallet cannot authorize or fund the order.
    pub fn prepare(
        &self,
        account: usize,
        order: impl Into<Order>,
    ) -> Result<UnsignedOrder, OrderError> {
        if !self.is_idle(account) {
            return Err(OrderError::Busy);
        }
        if self.change_pending(account) {
            return Err(OrderError::ChangePending);
        }
        let entry = &self.accounts[account];
        let nonce = entry.record.nonce;
        let order = order.into();
        let initial =
            LazyCell::new(|| AccountPolicy::single_key(entry.account.key.public_key().clone()));
        let current_policy = || {
            entry
                .policy_state
                .active
                .as_ref()
                .unwrap_or_else(|| &initial)
        };
        if *nonce == 0
            && !matches!(order, Order::Configure { .. })
            && current_policy() != entry.account.policy()
        {
            return Err(OrderError::SetupRequired);
        }
        let mut is_overdraft = false;
        let active = entry.policy_in_force();
        let first = TripletIndex::new(0).expect("first row");
        let (action, amounts, price, metadata) = match order {
            Order::Pay(payment) => {
                let transfers = combine_transfers(payment.transfers)?;
                let total =
                    total_amount(transfers.as_slice()).ok_or(OrderError::ArithmeticOverflow)?;
                (
                    Action::Transfer {
                        triplet_index: first,
                        token_id: TokenId::Strk,
                        transfers,
                    },
                    total,
                    payment.price,
                    payment.metadata,
                )
            }
            Order::Configure { price } => {
                if *nonce != 0 {
                    return Err(OrderError::AlreadyUsed);
                }
                (
                    Action::ChangePolicy {
                        triplet_index: first,
                        stop_actions: true,
                        proposed_policy: entry.account.policy().clone(),
                    },
                    Amount(0),
                    price,
                    None,
                )
            }
            Order::Cancel { price } => {
                let policy = current_policy();
                let index = change_row(policy, |row| {
                    !row.guardian_required() && row.owner_threshold() == 1
                })
                .ok_or(OrderError::NoCancelRow)?;
                (
                    Action::ChangePolicy {
                        triplet_index: index,
                        stop_actions: true,
                        proposed_policy: policy.clone(),
                    },
                    Amount(0),
                    price,
                    None,
                )
            }
            Order::Overdraw { recipient, price } => {
                is_overdraft = true;
                (
                    Action::Transfer {
                        triplet_index: first,
                        token_id: TokenId::Strk,
                        transfers: one_transfer(recipient, OVERDRAFT_AMOUNT),
                    },
                    OVERDRAFT_AMOUNT,
                    price,
                    None,
                )
            }
            Order::Recover { price } => {
                let recovery = entry
                    .account
                    .guardian
                    .as_ref()
                    .and_then(|g| g.recovery.as_ref())
                    .ok_or(OrderError::NoRecoveryKey)?;
                let policy = entry
                    .policy_state
                    .active
                    .as_ref()
                    .ok_or(OrderError::NoGuardian)?;
                let index = recovery_row(policy).ok_or(OrderError::RecoveryOff)?;
                let proposal = policy
                    .with_single_key(recovery.key.public_key().clone())
                    .map_err(|_| OrderError::RecoveryThresholdAboveOne)?;
                (
                    Action::ChangePolicy {
                        triplet_index: index,
                        stop_actions: true,
                        proposed_policy: proposal,
                    },
                    Amount(0),
                    price,
                    None,
                )
            }
        };
        let triplet = match &action {
            Action::Transfer {
                triplet_index: index,
                ..
            } => active.transfer_triplets()[usize::from(index.get())],
            Action::ChangePolicy {
                triplet_index: index,
                ..
            } => active.change_policy_triplets()[usize::from(index.get())],
            Action::Alert { .. } => {
                unreachable!("simulator orders are transfers or policy changes")
            }
        };
        let owner = match triplet.owner_threshold() {
            0 => None,
            1 => Some(Arc::clone(
                entry.key_in_force().ok_or(OrderError::NoKeyInForce)?,
            )),
            threshold => return Err(OrderError::ThresholdInForceAboveOne { threshold }),
        };
        let guardian = if triplet.guardian_required() {
            Some(Arc::clone(self.guardian_signer(account)?))
        } else {
            None
        };
        let keys = RoleLists::from_single_signers(
            owner.as_ref().map(|key| key.public_key().clone()),
            guardian.as_ref().map(|key| key.public_key().clone()),
        );
        let body = TxBody {
            version: TransactionVersion::V1,
            sender: entry.address,
            nonce,
            price,
            action,
            metadata,
        };
        if let Action::Transfer { transfers, .. } = &body.action {
            check_recipients(entry.address, transfers).map_err(OrderError::InvalidBody)?;
        }
        let max_gas = upper_bound_with_signers(&body, &keys);
        let (cost, promised_amount) = if is_overdraft {
            // The overdraft is meant to fail at release. Only its inclusion fee must fit.
            (max_gas.checked_mul(price), Some(Amount(0)))
        } else {
            // Ordinary orders must leave enough for outstanding delayed payments.
            (action_max_cost(&body, max_gas), self.promised(account))
        };
        let cost = cost.ok_or(OrderError::ArithmeticOverflow)?;
        let spendable_balance =
            promised_amount.and_then(|amount| entry.record.balance.checked_sub(amount));
        if spendable_balance.is_none_or(|balance| balance < cost) {
            return Err(OrderError::InsufficientFunds);
        }
        Ok(UnsignedOrder {
            body,
            amounts,
            owner,
            guardian,
            chain_id: self.config.chain_id,
        })
    }

    /// Records `signed`, signed from a [`Self::prepare`] of `account`, as sent at `now`.
    pub fn record_sent(&mut self, account: usize, signed: SignedOrder, now: u64) {
        let nonce = signed.nonce;
        let is_transfer = matches!(signed.transaction.body.action, Action::Transfer { .. });
        let sent = Sent {
            transaction: signed.transaction,
            amounts: signed.amounts,
            first_sent: now,
            last_broadcast: now,
            confirmed: false,
            included_at: None,
            inclusion_timed: false,
            base_delayed: is_transfer
                && self.accounts[account].policy_in_force().transfer_triplets()[0].delay()
                    != Delay::Zero,
            delayed_state: None,
            ended_at_nonce: None,
        };
        if self.accounts[account].sent.insert(nonce, sent).is_none() {
            self.sent += 1;
        }
    }

    /// Transactions whose nonce has been spent at the observed head. Recheck
    /// even displaced hashes because a reorg can swap the winner at the same nonce.
    pub(crate) fn transactions_before(
        &self,
        next_nonce: impl Fn(usize) -> Nonce,
    ) -> Vec<(usize, Nonce, TxHash)> {
        self.accounts
            .iter()
            .enumerate()
            .flat_map(|(index, account)| {
                account
                    .sent
                    .range(..next_nonce(index))
                    .map(move |(nonce, sent)| {
                        (
                            index,
                            *nonce,
                            sent.transaction.tx_hash(self.config.chain_id),
                        )
                    })
            })
            .collect()
    }

    /// Records that the block at `height` includes the transaction sent from `account` at
    /// `nonce`, if the wallet still remembers it.
    pub(crate) fn observe_inclusion(&mut self, account: usize, nonce: Nonce, height: Height) {
        if let Some(sent) = self.accounts[account].sent.get_mut(&nonce) {
            sent.included_at = Some(height);
        }
    }

    /// Whether the transaction sent from `account` at `nonce` is confirmed in a block below
    /// `height`.
    pub(crate) fn confirmed_below(&self, account: usize, nonce: Nonce, height: Height) -> bool {
        self.accounts[account].sent.get(&nonce).is_some_and(|sent| {
            sent.confirmed
                && sent
                    .included_at
                    .is_some_and(|included_at| included_at < height)
        })
    }

    /// Update a confirmed transfer's reservation and report a new outcome once.
    /// A transfer with a base delay remains reserved until its release or rejection.
    pub fn observe_release(
        &mut self,
        account: usize,
        nonce: Nonce,
        status: Option<DelayedStatus>,
    ) -> Option<TransferEnd> {
        let state_nonce = self.accounts[account].record.nonce;
        let sent = self.accounts[account].sent.get_mut(&nonce)?;
        if !sent.confirmed_transfer() {
            return None;
        }
        let end_before = sent.end();
        let state_before = sent.delayed_state;
        sent.delayed_state = status.map(|status| status.state);
        let end_now = sent.end();
        if sent.delayed_state != state_before {
            // It ended, waits again, or ended again in another block once a reorg took out the
            // one that ended it: `keep_nonces` counts from the account's nonce now.
            sent.ended_at_nonce = end_now.map(|_| state_nonce);
        }
        if end_now == end_before {
            return None;
        }
        match end_before {
            Some(TransferEnd::Released) => self.released -= 1,
            Some(TransferEnd::Dropped) => self.dropped -= 1,
            None => {}
        }
        match end_now {
            Some(TransferEnd::Released) => self.released += 1,
            Some(TransferEnd::Dropped) => self.dropped += 1,
            None => {}
        }
        end_now
    }

    /// Forgets the transaction sent from `account` at `nonce`: the node did not take it.
    pub fn forget(&mut self, account: usize, nonce: Nonce) {
        if self.accounts[account].sent.remove(&nonce).is_some() {
            self.sent -= 1;
        }
    }

    /// The transactions to announce again at `now`, each with the number of its account: for
    /// each account, the one sent at its current nonce, if it was last announced at least
    /// `rebroadcast_after_secs` ago. They are marked as announced at `now`.
    pub fn take_due_rebroadcasts(&mut self, now: u64) -> Vec<(usize, Transaction)> {
        let after = self.config.rebroadcast_after_secs;
        let mut due = Vec::new();
        for (index, account) in self.accounts.iter_mut().enumerate() {
            let Some(sent) = account.sent.get_mut(&account.record.nonce) else {
                continue;
            };
            if sent.last_broadcast.saturating_add(after) <= now {
                sent.last_broadcast = now;
                due.push((index, sent.transaction.clone()));
            }
        }
        self.rebroadcasts += u64::try_from(due.len()).expect("a rebroadcast count fits in u64");
        due
    }

    /// Makes every pending transaction due for [`Self::take_due_rebroadcasts`] now: for when a peer
    /// connected that has not heard of them.
    pub fn make_rebroadcasts_due(&mut self) {
        for account in &mut self.accounts {
            if let Some(sent) = account.sent.get_mut(&account.record.nonce) {
                sent.last_broadcast = 0;
            }
        }
    }

    /// Takes in how long signing a transaction took, to the millisecond.
    pub fn record_signing(&mut self, elapsed: Duration) {
        self.timings
            .signing
            .observe_ms(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }

    /// How long the wallet's transactions took so far.
    pub const fn timings(&self) -> &WalletTimings {
        &self.timings
    }

    pub fn stats(&self) -> WalletStats {
        WalletStats {
            num_accounts: self.accounts.len(),
            balance: Amount(self.accounts.iter().fold(0u128, |sum, account| {
                sum.saturating_add(*account.record.balance)
            })),
            sent: self.sent,
            confirmed: self.confirmed,
            pending: u64::try_from(
                self.accounts
                    .iter()
                    .filter(|account| account.sent.contains_key(&account.record.nonce))
                    .count(),
            )
            .expect("wallet entries fit in u64"),
            rebroadcasts: self.rebroadcasts,
            reverted: self.reverted,
            waiting: u64::try_from(
                self.accounts
                    .iter()
                    .flat_map(|account| account.sent.values())
                    .filter(|sent| sent.awaits_release())
                    .count(),
            )
            .expect("wallet entries fit in u64"),
            released: self.released,
            dropped: self.dropped,
        }
    }
}

/// Combine amounts in address order before pricing and signing. The common single
/// payment needs no allocation.
fn combine_transfers(transfers: Transfers) -> Result<Transfers, OrderError> {
    if !have_positive_amounts(transfers.as_slice()) {
        return Err(OrderError::InvalidBody(TxBodyError::ZeroTransferAmount));
    }
    if transfers.len() <= 1 {
        return Ok(transfers);
    }
    let mut totals = BTreeMap::new();
    for transfer in transfers.as_slice() {
        let total = totals.entry(transfer.recipient).or_insert(Amount(0));
        *total = total
            .checked_add(transfer.amount)
            .ok_or(OrderError::ArithmeticOverflow)?;
    }
    let entries = totals
        .into_iter()
        .map(|(recipient, amount)| Transfer { recipient, amount })
        .collect();
    Ok(Transfers::new(entries).expect("combining recipients cannot increase the list length"))
}

/// One transfer of `amount` to `recipient`.
fn one_transfer(recipient: Address, amount: Amount) -> Transfers {
    Transfers::new(vec![Transfer { recipient, amount }]).expect("one transfer is within the limit")
}

#[cfg(test)]
#[path = "wallet_test.rs"]
mod wallet_test;

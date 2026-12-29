//! What the tests of the account design's rules share ([`crate::tx_execution`],
//! [`crate::release_phase`]): a network's parameters, accounts named by the hashes of their
//! keys, the transactions they send, and a chain's state with the blocks a test applies to it.

use crate::block::BlockHeader;
use crate::block::test_support::header;
use crate::block_state::BlockState;
use crate::config::test_support::fee_params;
use crate::executor::{Executor, SignedBody, StateFailure};
use crate::hash::{Address, BlockHash, TxHash};
use crate::release_outcome::{ReleaseListEntry, outcomes_of, release_commitment};
use crate::release_phase::run_release_phase;
use crate::rules::test_support::rules;
use crate::storage::{AccountRecord, MemoryStorage, StateRow, StateStorage, Storage, WriteOp};
use crate::transaction::test_support::{TEST_SCHEME, configured, first_row};
use crate::transaction::{Amount, Nonce, Transfer, Transfers};
use crate::tx_execution::{ExecutionParams, Signers, TxFailure, TxOutcome, execute_tx};
use starknet_pq_ledger_core::{
    AccountPolicy, AccountPolicyState, Action, BLOCK_GAS_LIMIT, BoundedVec, ChainId, Delay,
    DelayParams, DelayedTransfer, DelayedTransferKey, Digest, GasAmount, GasPrice, LogicalKey,
    PublicKey, TokenId, TransactionVersion, Triplet, TripletIndex, TxBody,
};

pub(crate) const NETWORK: ChainId = ChainId::from_static("DEV_9");
pub(crate) const HOUR: u64 = 60 * 60;
pub(crate) const DAY: u64 = 24 * HOUR;
/// The timestamp of the first block of a test.
pub(crate) const START: u64 = 1_800_000_000;
/// What the test rules mint per block.
pub(crate) const REWARD: u128 = 1_000_000;
/// What a funded test account starts with.
pub(crate) const FUNDS: u128 = 1_000_000_000;
pub(crate) const PRICE: u128 = 4;
/// Where the test blocks' reward goes.
pub(crate) const PRODUCER: Address = Address(Digest([0xee; 32]));

pub(crate) fn params_with(block_release_gas_limit: GasAmount) -> ExecutionParams {
    ExecutionParams {
        chain_id: NETWORK,
        unsafe_schemes: &[],
        fee_params: fee_params(),
        delay_params: DelayParams::new(block_release_gas_limit).unwrap(),
    }
}

pub(crate) fn params() -> ExecutionParams {
    params_with(BLOCK_GAS_LIMIT)
}

pub(crate) fn key(seed: u8) -> PublicKey {
    PublicKey::new(TEST_SCHEME, &[seed; 32]).unwrap()
}

#[derive(Clone, Debug)]
pub(crate) struct TestAccount {
    pub key: PublicKey,
    pub policy: AccountPolicy,
    pub address: Address,
}

pub(crate) fn plain(seed: u8) -> TestAccount {
    let key = key(seed);
    TestAccount {
        policy: AccountPolicy::single_key(key.clone()),
        address: key.address(),
        key,
    }
}

pub(crate) fn tower(number: u8) -> TestAccount {
    let mut watcher = plain(100 + number);
    let rows = BoundedVec::new(vec![Triplet::INITIAL]).unwrap();
    watcher.policy = AccountPolicy::new(
        BoundedVec::new(watcher.policy.keys().to_vec()).unwrap(),
        rows.clone(),
        rows,
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        Some(1),
    )
    .unwrap();
    watcher
}

pub(crate) fn guarded(seed: u8, guardian: &TestAccount, watchers: Vec<Address>) -> TestAccount {
    let mut owner = plain(seed);
    let both = Triplet::new(true, 1, Delay::TwoHours).unwrap();
    let owner_only = Triplet::new(false, 1, Delay::OneDay).unwrap();
    let guardian_only = Triplet::new(true, 0, Delay::TwoDays).unwrap();
    owner.policy = AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(owner.key.clone(), None).unwrap()]).unwrap(),
        BoundedVec::new(vec![both]).unwrap(),
        BoundedVec::new(vec![owner_only, both, guardian_only]).unwrap(),
        Some(guardian.address),
        BoundedVec::new(watchers).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    owner
}

/// `account` with a policy that caps the fees of its waiting transfers at `delayed_fee_cap`.
pub(crate) fn capped(mut account: TestAccount, delayed_fee_cap: Amount) -> TestAccount {
    account.policy = account
        .policy
        .with_delayed_fee_cap(delayed_fee_cap)
        .unwrap();
    account
}

#[derive(Clone, Debug)]
pub(crate) struct Tx {
    pub body: TxBody,
    pub signers: Signers,
}

impl Tx {
    pub(crate) fn signed(&self) -> SignedBody<'_> {
        SignedBody {
            body: &self.body,
            signers: &self.signers,
        }
    }
    pub(crate) fn tx_hash(&self) -> TxHash {
        self.body.tx_hash(NETWORK)
    }
    pub(crate) fn by_both(mut self, guardian: &TestAccount) -> Self {
        if let Action::ChangePolicy {
            triplet_index: index,
            ..
        } = &mut self.body.action
        {
            *index = TripletIndex::new(1).unwrap();
        }
        self.signers = Signers::from_single_signers(
            Some(self.signers.sender()[0].clone()),
            Some(guardian.key.clone()),
        );
        self
    }
    pub(crate) fn by_guardian(mut self, guardian: &TestAccount) -> Self {
        let Action::ChangePolicy {
            triplet_index: index,
            ..
        } = &mut self.body.action
        else {
            panic!("guardian recovery requires a change")
        };
        *index = TripletIndex::new(2).unwrap();
        self.signers = Signers::from_single_signers(None, Some(guardian.key.clone()));
        self
    }
}

pub(crate) fn transfers(list: &[(Address, u128)]) -> Transfers {
    Transfers::new(
        list.iter()
            .map(|(recipient, amount)| Transfer {
                recipient: *recipient,
                amount: Amount(*amount),
            })
            .collect(),
    )
    .expect("within the cap")
}

/// The action `action` of `sender` at `nonce`, at the test price,
/// signed by the owner alone: by the key of `sender`.
pub(crate) fn action(sender: &TestAccount, nonce: u64, action: Action) -> Tx {
    Tx {
        body: TxBody {
            version: TransactionVersion::V1,
            sender: sender.address,
            nonce: Nonce(nonce),
            price: GasPrice(PRICE),
            action,
            metadata: None,
        },
        signers: Signers::from_single_signers(Some(sender.key.clone()), None),
    }
}

/// A transfer of `sender` at `nonce`, signed by the owner alone.
pub(crate) fn transfer(sender: &TestAccount, nonce: u64, list: &[(Address, u128)]) -> Tx {
    action(
        sender,
        nonce,
        Action::Transfer {
            triplet_index: first_row(),
            token_id: TokenId::Strk,
            transfers: transfers(list),
        },
    )
}

/// A policy change of `sender` at `nonce` that cancels its transfers, signed by the owner
/// alone.
pub(crate) fn change(sender: &TestAccount, nonce: u64, change: AccountPolicy) -> Tx {
    change_policy(sender, nonce, true, change)
}

/// A policy change of `sender` at `nonce` that keeps its transfers, signed by the owner alone.
pub(crate) fn keeping_change(
    sender: &TestAccount,
    nonce: u64,
    proposed_policy: AccountPolicy,
) -> Tx {
    change_policy(sender, nonce, false, proposed_policy)
}

/// A policy change of `sender` at `nonce` that cancels its transfers if `stop_actions`,
/// signed by the owner alone.
pub(crate) fn change_policy(
    sender: &TestAccount,
    nonce: u64,
    stop_actions: bool,
    proposed_policy: AccountPolicy,
) -> Tx {
    action(
        sender,
        nonce,
        Action::ChangePolicy {
            triplet_index: first_row(),
            stop_actions,
            proposed_policy,
        },
    )
}

/// The trivial change of `sender` at `nonce`, signed by the owner alone.
pub(crate) fn trivial_change(sender: &TestAccount, nonce: u64) -> Tx {
    change(sender, nonce, sender.policy.clone())
}

/// An alert of `sender` to `level` at `nonce`.
pub(crate) fn alert(sender: &TestAccount, nonce: u64, level: Delay) -> Tx {
    action(sender, nonce, Action::Alert { level })
}

/// A block that was applied: its header, the hash and the gas of each of its transactions, and
/// the rows its release phase examined, each with its hash and local effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    pub header: BlockHeader,
    pub tx_hashes: Vec<TxHash>,
    pub gas: Vec<GasAmount>,
    pub releases: Vec<ReleaseListEntry>,
}

impl Applied {
    pub(crate) fn gas_sum(&self) -> u128 {
        self.gas.iter().map(|gas| u128::from(gas.0)).sum()
    }
}

/// A chain's state and its executor, with the blocks a test applies to it.
pub(crate) struct World {
    pub storage: MemoryStorage,
    pub executor: Executor,
    pub params: ExecutionParams,
    num_blocks: u64,
}

impl World {
    pub(crate) fn new() -> Self {
        Self::on(params())
    }

    /// A chain with no block, on a network with `params`.
    pub(crate) fn on(params: ExecutionParams) -> Self {
        Self {
            storage: MemoryStorage::new(),
            executor: Executor::new(1_024),
            params,
            num_blocks: 0,
        }
    }

    /// Writes rows to the state, behind the executor's back: its cache is rebuilt.
    pub(crate) fn seed(&mut self, rows: Vec<StateRow>) {
        self.storage
            .write(rows.into_iter().map(WriteOp::PutStateRow).collect());
        self.executor = Executor::new(1_024);
    }

    /// Gives `address` a balance of [`FUNDS`], at nonce 0 and with no policy: an account
    /// that has not sent its first action.
    pub(crate) fn fund(&mut self, address: Address) {
        self.seed(vec![StateRow::Account(address, record(FUNDS, 0))]);
    }

    /// Makes `account` one that already changed its policy from the initial one: [`FUNDS`],
    /// nonce 1, and its policy row in the state.
    pub(crate) fn seed_configured(&mut self, account: &TestAccount) {
        self.seed(vec![
            StateRow::Account(account.address, record(FUNDS, 1)),
            StateRow::AccountPolicyState(account.address, Some(configured(account.policy.clone()))),
        ]);
    }

    /// Sets the balance of `address` behind the executor's back.
    pub(crate) fn set_balance(&mut self, address: Address, balance: u128) {
        let record = AccountRecord {
            balance: Amount(balance),
            ..self.record(address)
        };
        self.seed(vec![StateRow::Account(address, record)]);
    }

    pub(crate) fn record(&self, address: Address) -> AccountRecord {
        self.storage.account(address)
    }

    pub(crate) fn balance(&self, address: Address) -> u128 {
        *self.record(address).balance
    }

    pub(crate) fn nonce(&self, address: Address) -> u64 {
        *self.record(address).nonce
    }

    /// The policy row of `address`, as the state holds it.
    pub(crate) fn policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.storage.account_policy_state(address)
    }

    pub(crate) fn in_force(&self, address: Address, now: u64) -> (AccountPolicy, Option<u64>) {
        let row = self.policy_state(address).unwrap();
        let watchers: std::collections::HashMap<_, _> = row
            .watcher_addresses()
            .map(|id| (id, self.storage.watcher(id)))
            .collect();
        let view = row.in_force(now, |id| watchers[&id].history());
        (
            view.active.clone(),
            view.pending.map(|(_, deadline)| deadline),
        )
    }

    /// Every row of the queue of delayed transfers, in key order.
    pub(crate) fn queue(&self) -> Vec<(DelayedTransferKey, DelayedTransfer)> {
        let mut rows = Vec::new();
        let mut from = Some(DelayedTransferKey {
            release_time: 0,
            sequence_number: 0,
        });
        while let Some((key, delayed_transfer)) =
            from.and_then(|from| self.storage.first_delayed_transfer(from))
        {
            rows.push((key, delayed_transfer));
            from = key.successor();
        }
        rows
    }

    /// The fees of the queued transfers of `address` that no policy change canceled: what its
    /// record's `waiting_fees` must be.
    pub(crate) fn fees_of_live_rows(&self, address: Address) -> Amount {
        let cancel_count = self.record(address).cancel_count;
        Amount(
            self.queue()
                .iter()
                .filter(|(_, row)| row.sender() == address && row.cancel_count() == cancel_count)
                .map(|(_, row)| row.fee().0)
                .sum(),
        )
    }

    /// The sum of every balance of the state.
    pub(crate) fn total_supply(&self) -> u128 {
        self.storage
            .state_rows()
            .into_iter()
            .map(|row| match row {
                StateRow::Account(_, record) => *record.balance,
                _ => 0,
            })
            .sum()
    }

    /// The rows the release phase of a block stamped `now` on the head examines, each with its
    /// hash and local effect, and the gas of each of `txs` executed in order after it, up to
    /// the first that fails: what the header of a block of them must commit to and sum. A
    /// phase that fails gives no row.
    pub(crate) fn releases_and_gas(
        &self,
        now: u64,
        txs: &[Tx],
    ) -> (Vec<ReleaseListEntry>, Vec<GasAmount>) {
        let mut state = BlockState::new(&self.executor, &self.storage);
        let releases = run_release_phase(&mut state, &self.params, now).unwrap_or_default();
        let gas = txs
            .iter()
            .map_while(|tx| {
                let signed = tx.signed();
                execute_tx(&mut state, &self.params, now, signed.body, signed.signers)
                    .ok()
                    .map(|outcome| outcome.gas)
            })
            .collect();
        (releases, gas)
    }

    /// The header of a block of `txs` stamped `now`, with the gas and the
    /// release commitment the state asks of it.
    pub(crate) fn header_of(&self, now: u64, txs: &[Tx]) -> Applied {
        let (releases, gas) = self.releases_and_gas(now, txs);
        let header = BlockHeader {
            reward_address: PRODUCER,
            gas_used: GasAmount(gas.iter().map(|gas| gas.0).sum()),
            timestamp: now,
            release_commitment: release_commitment(&outcomes_of(&releases)),
            // Tells the blocks of a test apart, so that each has its own undo record.
            ..header(BlockHash::default(), self.num_blocks)
        };
        Applied {
            header,
            tx_hashes: txs.iter().map(Tx::tx_hash).collect(),
            gas,
            releases,
        }
    }

    /// Applies a block of `txs` under `header` and writes it.
    pub(crate) fn apply_under(
        &mut self,
        header: &BlockHeader,
        txs: &[Tx],
    ) -> Result<(), StateFailure> {
        let signed: Vec<SignedBody<'_>> = txs.iter().map(Tx::signed).collect();
        let applied = self.executor.apply_block(
            &self.storage,
            &rules(),
            &self.params,
            BLOCK_GAS_LIMIT,
            header,
            &signed,
        )?;
        self.storage.write(applied.writes);
        self.num_blocks += 1;
        Ok(())
    }

    /// Applies a block of `txs` stamped `now` and writes it.
    pub(crate) fn apply(&mut self, now: u64, txs: &[Tx]) -> Result<Applied, StateFailure> {
        let applied = self.header_of(now, txs);
        self.apply_under(&applied.header, txs)?;
        Ok(applied)
    }

    /// The failure of the one transaction `tx` in a block of its own stamped `now`, which
    /// leaves the state as it was.
    pub(crate) fn failure(&mut self, now: u64, tx: &Tx) -> TxFailure {
        let rows_before = self.storage.state_rows();
        let failure = match self.apply(now, core::slice::from_ref(tx)) {
            Err(StateFailure::Tx { index: 0, failure }) => failure,
            other => panic!("expected the transaction to fail, got {other:?}"),
        };
        assert_eq!(self.storage.state_rows(), rows_before);
        failure
    }

    /// Reverts the block `applied`, the head, from its undo record.
    pub(crate) fn revert(&mut self, applied: &Applied) {
        let undo = self
            .storage
            .block_undo(applied.header.hash())
            .expect("the block was applied: it has an undo record");
        let transfer_hashes: Vec<TxHash> = applied
            .tx_hashes
            .iter()
            .copied()
            .chain(applied.releases.iter().map(|release| release.tx_hash))
            .collect();
        let ops = self
            .executor
            .revert(&applied.header, undo, &transfer_hashes);
        self.storage.write(ops);
    }

    /// The transaction against the head, as admission checks it for a block stamped `now`.
    pub(crate) fn outcome_at_head(&self, now: u64, tx: &Tx) -> Result<TxOutcome, TxFailure> {
        self.executor
            .check_action_at_head(&self.storage, &self.params, now, &tx.body, &tx.signers)
    }

    /// The gas of [`Self::outcome_at_head`].
    pub(crate) fn check(&self, now: u64, tx: &Tx) -> Result<GasAmount, TxFailure> {
        self.outcome_at_head(now, tx).map(|outcome| outcome.gas)
    }
}

pub(crate) fn record(balance: u128, nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        ..AccountRecord::default()
    }
}

/// An address with no record and no policy row: a recipient. `byte` is not the seed of an
/// account the test uses, whose address has the same form.
pub(crate) fn fresh(byte: u8) -> Address {
    Address(Digest([byte; 32]))
}

/// The fee of `gas` at the test price.
pub(crate) const fn fee(gas: GasAmount) -> u128 {
    gas.0 as u128 * PRICE
}

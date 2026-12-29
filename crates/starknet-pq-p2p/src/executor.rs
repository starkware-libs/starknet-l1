//! The executor (design §4.2): the account state after the current head, and the two operations
//! that move it with the head.
//!
//! The state lives in the tables `accounts`, `account_policy_states`, `delayed_transfers` and
//! `delayed_meta`; the executor keeps a cache of account records in front of the first, and
//! reads the others from the storage. It reads the execution state alone, through
//! [`StateStorage`]: executing a block needs the state and the block, and nothing of node
//! storage. [`Executor::apply_block`] is a block's state validation: it runs the release
//! phase, checks the rules of each transaction in order and the Gas rule on the block, and
//! either changes the state or reports the block invalid and leaves the state untouched. It
//! also returns the block's undo record: every state row the block wrote, as it
//! was before the block. [`Executor::revert`] undoes the head block from that record, which the
//! caller reads from node storage. Both return the writes, which the node puts in the same
//! storage write as the head move.
//!
//! Gas is a function of a transaction's body and of the state it executes against (design
//! §4.1): a transfer to an address with no record creates the record and pays for it. A record
//! exists exactly when it is not the empty one, since amounts and the reward are positive.
//!
//! The reward address receives the subsidy and every transaction fee after execution.

use hashlink::LruCache;
use starknet_pq_ledger_core::GasAmount;
use std::hash::RandomState;

use crate::block::BlockHeader;
use crate::block_state::BlockState;
use crate::hash::{Address, Digest, TxHash};
use crate::release_outcome::{ReleaseListEntry, outcomes_of, release_commitment};
use crate::release_phase::run_release_phase;
use crate::rules::ConsensusRules;
use crate::signature_type::SignatureTypeTotals;
use crate::storage::{AccountRecord, BlockUndo, StateRow, StateStorage, WriteOp};
use crate::transaction::{Amount, TxBody};
use crate::transfer_status::TransferStatusEntry;
use crate::tx_execution::{ExecutionParams, Signers, TxFailure, TxOutcome, execute_tx};
use crate::tx_list_entry::TxListEntry;

/// Why a block failed state validation (design §4.1), or why none could be built: the rule, and
/// for a transaction's rule the transaction's index in the block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFailure {
    /// The header's `gas_used` is not the sum of the gas of its transactions, which is `found`.
    GasMismatch {
        header_gas_used: GasAmount,
        found: GasAmount,
    },
    /// The header's `gas_used` is above `block_gas_limit`.
    GasAboveLimit,
    /// The header's [`release_commitment`] differs from the digest of the final release outcomes.
    ReleaseCommitmentMismatch { expected: Digest },
    /// A sum over the block's transactions, of their gas or of their fees, would
    /// overflow at the transaction at `index`; or, with `index` the number of transactions, the
    /// producer's income or its balance once credited would.
    Overflow { index: usize },
    /// A transaction of the account design is invalid at its point ([`Executor::apply_block`]).
    /// In a block being built, the transaction that would be next found the state broken.
    Tx { index: usize, failure: TxFailure },
    /// The release phase of the block found the state breaking one of its own rules
    /// ([`Executor::apply_block`]): no block is valid on such a state.
    Release { failure: TxFailure },
}

/// How many transactions may not fit a block before its producer stops looking for ones that do
/// (design §6.2). Each costs an execution. One that fits does not restart the count: a pool
/// could hold large transactions between hundreds of small ones that still fit.
const MAX_MISFITS: usize = 50;

/// The transactions a producer's block holds, and what its header must carry of their
/// execution ([`Executor::block_fields`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockFields {
    /// The header's `gas_used`: the sum of the gas of `tx_list`, at most the block gas limit.
    pub gas_used: GasAmount,
    /// The header's `release_commitment`: the commitment to the final outcomes of the block's
    /// release phase.
    pub release_commitment: Digest,
    /// What `tx_list` pays the block's reward address above the block reward (design §6.4):
    /// the sum of gas times price, at most `u128::MAX`.
    pub fees: Amount,
    /// The transactions the block holds, in order.
    pub tx_list: Vec<TxListEntry>,
    /// The candidates that failed a rule of execution.
    pub failed: Vec<TxHash>,
}

/// A block that passed [`Executor::apply_block`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedBlock {
    /// State changes, undo data, release results and delayed transfer status updates.
    pub writes: Vec<WriteOp>,
    /// Every hash and local effect in examination order, including reschedules.
    /// Only final outcomes enter the header commitment.
    pub releases: Vec<ReleaseListEntry>,
    /// What its transactions came to, by what signed them.
    pub signature_type_totals: SignatureTypeTotals,
}

/// A transaction body and the signer keys committed by its block entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignedBody<'a> {
    pub body: &'a TxBody,
    pub signers: &'a Signers,
}

impl<'a> SignedBody<'a> {
    pub(crate) fn from_entry(body: &'a TxBody, entry: &'a TxListEntry) -> Self {
        Self {
            body,
            signers: &entry.keys,
        }
    }
}

/// The account state after the head, as a cache over the `accounts` table.
#[derive(Debug)]
pub struct Executor {
    cache: LruCache<Address, AccountRecord, RandomState>,
}

impl Executor {
    /// An executor whose cache holds at most `cache_capacity` records.
    pub fn new(cache_capacity: usize) -> Self {
        Self {
            cache: LruCache::with_hasher(cache_capacity, RandomState::new()),
        }
    }

    /// The account's record at the head.
    pub fn view(&self, storage: &impl StateStorage, address: Address) -> AccountRecord {
        self.cache
            .peek(&address)
            .cloned()
            .unwrap_or_else(|| storage.account(address))
    }

    /// Applies releases, `transactions` in block order and the producer's income.
    /// Returns the resulting changes and undo data. Callers must verify the signatures
    /// or their proof before committing the block.
    ///
    /// # Errors
    ///
    /// Returns [`StateFailure`] if the block fails validation, leaving the state unchanged.
    pub fn apply_block(
        &mut self,
        storage: &impl StateStorage,
        rules: &impl ConsensusRules,
        params: &ExecutionParams,
        block_gas_limit: GasAmount,
        header: &BlockHeader,
        transactions: &[SignedBody<'_>],
    ) -> Result<AppliedBlock, StateFailure> {
        let mut state = BlockState::new(self, storage);
        let releases = run_release_phase(&mut state, params, header.timestamp)
            .map_err(|failure| StateFailure::Release { failure })?;
        check_release_commitment(header, release_commitment(&outcomes_of(&releases)))?;
        let ExecutedTransactions {
            block_totals,
            delayed_requests,
            signature_type_totals,
        } = execute_transactions(&mut state, params, header.timestamp, transactions)?;
        close_block(&mut state, rules, block_gas_limit, header, block_totals)?;
        let (rows, rows_before) = state.into_rows();
        let block_hash = header.hash();
        let mut writes = self.write_block(header, rows, rows_before);
        writes.push(WriteOp::PutBlockReleases {
            block_hash,
            releases: releases.clone(),
        });
        let requested = delayed_requests.into_iter().map(|(tx_hash, release_time)| {
            (tx_hash, TransferStatusEntry::Requested { release_time })
        });
        let examined = releases.iter().map(|release| {
            (
                release.tx_hash,
                TransferStatusEntry::Examined(release.effect),
            )
        });
        writes.extend(requested.chain(examined).map(|(tx_hash, entry)| {
            WriteOp::PutTransferStatus {
                tx_hash,
                block_hash,
                entry,
            }
        }));
        Ok(AppliedBlock {
            writes,
            releases,
            signature_type_totals,
        })
    }

    /// Builds a block at `now` (Unix seconds) without committing state. Runs releases first,
    /// then `candidates` in order at each one's signed price, and holds those that pass and
    /// fit, up to `max_txs`. Skips ones that fail a rule of execution, and ones whose gas does
    /// not fit until [`MAX_MISFITS`] did not.
    ///
    /// # Errors
    ///
    /// The state breaks a rule of its own: [`StateFailure::Release`] when the release phase
    /// finds it so, [`StateFailure::Tx`] when a candidate does, and [`StateFailure::Overflow`]
    /// when the fees overflow their sum, since they come out of balances and the total supply
    /// fits a `u128`.
    pub(crate) fn block_fields<'a>(
        &self,
        storage: &impl StateStorage,
        params: &ExecutionParams,
        block_gas_limit: GasAmount,
        max_txs: usize,
        now: u64,
        candidates: impl IntoIterator<Item = (&'a TxBody, TxListEntry)>,
    ) -> Result<BlockFields, StateFailure> {
        let mut state = BlockState::new(self, storage);
        let releases = run_release_phase(&mut state, params, now)
            .map_err(|failure| StateFailure::Release { failure })?;
        let mut gas_used = GasAmount(0);
        let mut fees = Amount(0);
        let mut tx_list = Vec::new();
        let mut failed = Vec::new();
        let mut num_misfits = 0;
        for (body, entry) in candidates {
            if tx_list.len() == max_txs || num_misfits == MAX_MISFITS {
                break;
            }
            let outcome = match execute_tx(&mut state, params, now, body, &entry.keys) {
                Ok(outcome) => outcome,
                Err(failure @ TxFailure::BrokenInvariant(_)) => {
                    let index = tx_list.len();
                    return Err(StateFailure::Tx { index, failure });
                }
                Err(_) => {
                    // A failed transaction left the state as it was.
                    failed.push(entry.tx_hash);
                    continue;
                }
            };
            let Some(gas_with_tx) = gas_used
                .checked_add(outcome.gas)
                .filter(|gas_with_tx| *gas_with_tx <= block_gas_limit)
            else {
                // The transaction passed and is not held: its writes, the ones since the
                // checkpoint its execution made, are taken back.
                state.rollback();
                num_misfits += 1;
                continue;
            };
            gas_used = gas_with_tx;
            fees = fees
                .checked_add(outcome.fee)
                .ok_or(StateFailure::Overflow {
                    index: tx_list.len(),
                })?;
            tx_list.push(entry);
        }
        Ok(BlockFields {
            gas_used,
            release_commitment: release_commitment(&outcomes_of(&releases)),
            fees,
            tx_list,
            failed,
        })
    }

    /// The rows the release phase of a block after the head stamped `now`, in seconds since
    /// the Unix epoch, would examine, in order: each with its hash and local effect. The
    /// final outcomes are what the block's `release_commitment` commits to. Nothing is written.
    ///
    /// # Errors
    ///
    /// [`StateFailure::Release`] when the phase finds the state breaking one of its rules.
    pub fn releases(
        &self,
        storage: &impl StateStorage,
        params: &ExecutionParams,
        now: u64,
    ) -> Result<Vec<ReleaseListEntry>, StateFailure> {
        let mut state = BlockState::new(self, storage);
        run_release_phase(&mut state, params, now)
            .map_err(|failure| StateFailure::Release { failure })
    }

    /// Reports gas, fee, base delay and any release time for `body`, signed by
    /// `signers`, for admission at the current head (design §4.4 step 4). Uses `now` in Unix
    /// seconds without running releases or applying the transaction.
    pub fn check_action_at_head(
        &self,
        storage: &impl StateStorage,
        params: &ExecutionParams,
        now: u64,
        body: &TxBody,
        signers: &Signers,
    ) -> Result<TxOutcome, TxFailure> {
        let mut state = BlockState::new(self, storage);
        execute_tx(&mut state, params, now, body, signers)
    }

    /// The state writes of a valid block followed by its undo record.
    fn write_block(
        &mut self,
        header: &BlockHeader,
        rows: Vec<StateRow>,
        rows_before: Vec<StateRow>,
    ) -> Vec<WriteOp> {
        let mut ops = self.commit(rows);
        ops.push(WriteOp::PutBlockUndo {
            block_hash: header.hash(),
            undo: BlockUndo { rows_before },
        });
        ops
    }

    /// Reverts the head block, whose header is `header`, from `undo`, its undo record: every
    /// row the block wrote is written back as it was before the block, which deletes a row
    /// that was absent. The state is then the one after the parent. The returned writes hold
    /// the state rows and then delete the undo record, the block's
    /// list of releases, and its entry in the status index for each of
    /// `transfer_hashes`: the hashes of its transactions and of the transfers its release phase
    /// examined, which an entry of the block can only be of. A hash the block has no entry for
    /// deletes nothing. No transaction is read, and neither is the state.
    pub fn revert(
        &mut self,
        header: &BlockHeader,
        undo: BlockUndo,
        transfer_hashes: &[TxHash],
    ) -> Vec<WriteOp> {
        let block_hash = header.hash();
        let mut ops = self.commit(undo.rows_before);
        ops.push(WriteOp::DeleteBlockUndo { block_hash });
        ops.push(WriteOp::DeleteBlockReleases { block_hash });
        ops.extend(
            transfer_hashes
                .iter()
                .map(|&tx_hash| WriteOp::DeleteTransferStatus {
                    tx_hash,
                    block_hash,
                }),
        );
        ops
    }

    /// Returns the state writes in key order and updates the account cache.
    fn commit(&mut self, mut rows: Vec<StateRow>) -> Vec<WriteOp> {
        rows.sort_by_key(StateRow::key);
        rows.into_iter()
            .map(|row| {
                if let StateRow::Account(address, record) = &row
                    && self.cache.capacity() > 0
                {
                    self.cache.insert(*address, record.clone());
                }
                WriteOp::PutStateRow(row)
            })
            .collect()
    }
}

/// What the transactions of a block came to.
#[derive(Clone, Copy, Debug)]
struct BlockTotals {
    num_txs: usize,
    /// The sum of their gas.
    gas_sum: GasAmount,
    /// The sum of all transaction fees.
    fees: Amount,
}

/// What the transactions of a block came to: their totals, also by signature type,
/// and each transfer that waits, with its hash, in block order.
struct ExecutedTransactions {
    block_totals: BlockTotals,
    delayed_requests: Vec<(TxHash, u64)>,
    signature_type_totals: SignatureTypeTotals,
}

/// Executes `transactions` in order against `state`, in a block stamped `now`,
/// and returns what they came to, or the failure of the first that fails.
fn execute_transactions(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
    transactions: &[SignedBody<'_>],
) -> Result<ExecutedTransactions, StateFailure> {
    let mut gas_sum = GasAmount(0);
    let mut fees = Amount(0);
    let mut delayed_requests = Vec::new();
    let mut signature_type_totals = SignatureTypeTotals::default();
    for (index, transaction) in transactions.iter().enumerate() {
        let outcome = execute_tx(state, params, now, transaction.body, transaction.signers)
            .map_err(|failure| StateFailure::Tx { index, failure })?;
        gas_sum = gas_sum
            .checked_add(outcome.gas)
            .ok_or(StateFailure::Overflow { index })?;
        fees = fees
            .checked_add(outcome.fee)
            .ok_or(StateFailure::Overflow { index })?;
        signature_type_totals.add_tx(transaction.signers, outcome.gas, outcome.fee);
        if let Some(release_time) = outcome.release_time {
            delayed_requests.push((transaction.body.tx_hash(params.chain_id), release_time));
        }
    }
    let block_totals = BlockTotals {
        num_txs: transactions.len(),
        gas_sum,
        fees,
    };
    Ok(ExecutedTransactions {
        block_totals,
        delayed_requests,
        signature_type_totals,
    })
}

/// Check the header against `expected`, the root of the block's final release outcomes.
fn check_release_commitment(header: &BlockHeader, expected: Digest) -> Result<(), StateFailure> {
    if header.release_commitment != expected {
        return Err(StateFailure::ReleaseCommitmentMismatch { expected });
    }
    Ok(())
}

/// What follows a block's last transaction: the Gas rule on the block, then the producer's
/// income.
fn close_block(
    state: &mut BlockState<'_, impl StateStorage>,
    rules: &impl ConsensusRules,
    block_gas_limit: GasAmount,
    header: &BlockHeader,
    block_totals: BlockTotals,
) -> Result<(), StateFailure> {
    // The Gas rule on the block: the header's `gas_used` is the sum, within the limit.
    if block_totals.gas_sum != header.gas_used {
        return Err(StateFailure::GasMismatch {
            header_gas_used: header.gas_used,
            found: block_totals.gas_sum,
        });
    }
    if header.gas_used > block_gas_limit {
        return Err(StateFailure::GasAboveLimit);
    }
    // The reward and the fees are credited after the transactions: the producer
    // cannot spend them in the same block.
    let overflow = StateFailure::Overflow {
        index: block_totals.num_txs,
    };
    let income = block_totals
        .fees
        .checked_add(rules.block_reward(header))
        .ok_or(overflow)?;
    let mut producer = state.account(header.reward_address);
    producer.balance = producer.balance.checked_add(income).ok_or(overflow)?;
    state.set_account(header.reward_address, producer);
    Ok(())
}

#[cfg(test)]
#[path = "executor_test.rs"]
mod executor_test;

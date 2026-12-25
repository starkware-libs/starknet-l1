use proptest::prelude::*;
use starknet_pq_ledger_core::{
    AccountPolicy, AccountPolicyState, Action, BLOCK_GAS_LIMIT, BoundedVec, CancelCount, ChainId,
    Delay, Digest, FeeParams, GasPrice, Height, LogicalKey, PreparationError, SchemeSet,
    SignaturePosition, SignerError, TransactionVersion, Triplet, TxBody, TxBodyError,
    num_new_recipients,
};
use std::collections::HashMap;

use super::*;
use crate::authorization_record::{KeyBits, SignerKeys};
use crate::block::test_support::header;
use crate::config::test_support::delay_params;
use crate::hash::{BlockHash, TxHash};
use crate::release_outcome::{FinalRelease, ReleaseEffect, ReleaseOutcome};
use crate::rules::test_support::rules;
use crate::storage::{DelayedTransfer, DelayedTransferKey, MemoryStorage, Storage, WatcherState};
use crate::test_world::key;
use crate::transaction::test_support::{TEST_SCHEME, configured, first_row, gas_of, policy};
use crate::transaction::{Amount, Nonce, Transfer, Transfers};
use crate::transfer_status::TransferStatusEntry;
use crate::tx_execution::{ExecutionParams, Signers, TxFailure, TxOutcome};

const FUNDS: u128 = 10_000_000;
const REWARD: u128 = 1_000_000;
const NETWORK: ChainId = ChainId::DEVNET;
/// When a transaction is checked at the head. No test transaction waits, so any time does.
const NOW: u64 = 1_700_000_000;

fn params() -> ExecutionParams {
    ExecutionParams {
        chain_id: NETWORK,
        signature_schemes: SchemeSet::single(TEST_SCHEME),
        unsafe_schemes: &[],
        fee_params: FeeParams::new(GasPrice(1), GasPrice(u128::MAX)).unwrap(),
        delay_params: delay_params(),
    }
}

fn address(seed: u8) -> Address {
    key(seed).address()
}

/// A transaction as a test builds it: its body, and the key said to have signed it.
#[derive(Clone, Debug)]
struct Tx {
    body: TxBody,
    signers: Signers,
}

impl Tx {
    fn signed(&self) -> SignedBody<'_> {
        SignedBody {
            body: &self.body,
            signers: &self.signers,
        }
    }
}

fn signed(transactions: &[Tx]) -> Vec<SignedBody<'_>> {
    transactions.iter().map(Tx::signed).collect()
}

fn transfer_body(sender: Address, nonce: u64, price: u128, list: &[(Address, u128)]) -> TxBody {
    let transfers = list
        .iter()
        .map(|(recipient, amount)| Transfer {
            recipient: *recipient,
            amount: Amount(*amount),
        })
        .collect();
    TxBody {
        version: TransactionVersion::V1,
        sender,
        nonce: Nonce(nonce),
        price: GasPrice(price),
        action: Action::Transfer {
            triplet_index: first_row(),
            transfers: Transfers::new(transfers).expect("within the cap"),
        },
        metadata: None,
    }
}

/// A body of account `from` paying `amount` to account `to`.
fn body(from: u8, nonce: u64, price: u128, to: u8, amount: u128) -> TxBody {
    transfer_body(address(from), nonce, price, &[(address(to), amount)])
}

/// `body` signed by the key of test account `signer`.
fn signed_by(signer: u8, body: TxBody) -> Tx {
    Tx {
        body,
        signers: Signers::from_single_signers(Some(key(signer)), None),
    }
}

/// A transaction of account `from` paying `amount` to account `to`, signed by `from`.
fn transaction(from: u8, nonce: u64, price: u128, to: u8, amount: u128) -> Tx {
    signed_by(from, body(from, nonce, price, to, amount))
}

/// The gas of `body`, a transfer signed by one key, where `record_exists` says which recipients
/// have a record.
fn gas_with(body: &TxBody, record_exists: impl FnMut(&Address) -> bool) -> u128 {
    let Action::Transfer { transfers, .. } = &body.action else {
        unreachable!("a test body is a transfer");
    };
    u128::from(
        gas_of(
            body,
            num_new_recipients(transfers.as_slice(), record_exists),
        )
        .0,
    )
}

/// The gas of a test transaction at `nonce` whose recipient has a record.
fn gas_updating(nonce: u64) -> u128 {
    gas_with(&body(1, nonce, 1, 2, 1), |_| true)
}

/// The gas of a test transaction at `nonce` whose transfer creates the recipient's record.
fn gas_creating(nonce: u64) -> u128 {
    gas_with(&body(1, nonce, 1, 2, 1), |_| false)
}

/// The gas of `tx` at the head's state, where it is valid.
fn gas_at_head(executor: &Executor, storage: &impl StateStorage, tx: &Tx) -> u128 {
    let outcome = executor
        .check_action_at_head(storage, &params(), NOW, &tx.body, &tx.signers)
        .expect("valid at the head");
    u128::from(outcome.gas.0)
}

/// What the check at the head returns for a transfer of `gas` that pays at once.
fn valid_at_head(gas: u128) -> Result<TxOutcome, TxFailure> {
    Ok(TxOutcome {
        gas: GasAmount(u64::try_from(gas).unwrap()),
        fee: Amount(gas),
        base_delay: Delay::Zero,
        release_time: None,
    })
}

fn record(balance: u128, nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        waiting_fees: Amount(0),
    }
}

/// A storage where account `seed` holds `balance`, for each pair.
fn funded(accounts: &[(u8, u128)]) -> MemoryStorage {
    let mut storage = MemoryStorage::new();
    storage.write(
        accounts
            .iter()
            .map(|(seed, balance)| {
                WriteOp::PutStateRow(StateRow::Account(address(*seed), record(*balance, 0)))
            })
            .collect(),
    );
    storage
}

/// A header rewarding account `reward_to`, whose `gas_used` is `gas`.
fn block(reward_to: u8, gas: u128) -> BlockHeader {
    BlockHeader {
        reward_address: address(reward_to),
        gas_used: GasAmount(u64::try_from(gas).unwrap()),
        ..header(BlockHash::default(), 0)
    }
}

fn balance(executor: &Executor, storage: &MemoryStorage, seed: u8) -> u128 {
    *executor.view(storage, address(seed)).balance
}

fn apply(
    executor: &mut Executor,
    storage: &impl StateStorage,
    header: &BlockHeader,
    transactions: &[Tx],
) -> Result<Vec<WriteOp>, StateFailure> {
    let transactions = signed(transactions);
    executor
        .apply_block(
            storage,
            &rules(),
            &params(),
            BLOCK_GAS_LIMIT,
            header,
            &transactions,
        )
        .map(|applied| applied.writes)
}

/// What a block built from `selection` holds and carries, under
/// `block_gas_limit`.
fn block_fields(
    executor: &Executor,
    storage: &impl StateStorage,
    block_gas_limit: GasAmount,
    selection: &[Tx],
) -> BlockFields {
    executor
        .block_fields(storage, &params(), block_gas_limit, NOW, &signed(selection))
        .expect("the release phase passes: the queue is empty")
}

/// The writes that revert the block of `header`, the head, from the undo record `storage`
/// holds for it: the executor reads no node storage, so the record is read here, as the node
/// does. The blocks of these tests request no transfer that waits and release none, so they
/// have no entry in the status index.
fn revert(executor: &mut Executor, storage: &MemoryStorage, header: &BlockHeader) -> Vec<WriteOp> {
    let undo = storage
        .block_undo(header.hash())
        .expect("the block was applied: it has an undo record");
    executor.revert(header, undo, &[])
}

#[test]
fn apply_moves_amounts_and_credits_all_fees_and_the_reward() {
    let mut storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    // Account 1 sends 100 to account 2, which has no record, at a price of 2 per gas;
    // account 9 produces the block.
    let tx = transaction(1, 0, 2, 2, 100);
    let gas = gas_creating(0);
    let header = block(9, gas);
    let ops = apply(&mut executor, &storage, &header, &[tx]).unwrap();
    // Three account rows, the undo record, the keys that signed (the one key of the sender's
    // initial policy), and the list of releases: none, the queue is empty. The sender gets
    // no policy row.
    assert_eq!(ops.len(), 6);
    assert_eq!(
        ops[5],
        WriteOp::PutBlockReleases {
            block_hash: header.hash(),
            releases: Vec::new(),
        }
    );
    assert_eq!(
        ops[4],
        WriteOp::PutBlockSignerKeys {
            block_hash: header.hash(),
            signer_keys: vec![SignerKeys {
                owner_keys: KeyBits::from_bits(0b1).unwrap(),
                custody_keys: KeyBits::NONE,
            }],
        }
    );
    assert_eq!(
        ops[3],
        WriteOp::PutBlockUndo {
            block_hash: header.hash(),
            undo: {
                // The sender as it was, and the two rows the block created as absent ones.
                let mut rows_before = vec![
                    StateRow::Account(address(1), record(FUNDS, 0)),
                    StateRow::Account(address(2), AccountRecord::default()),
                    StateRow::Account(address(9), AccountRecord::default()),
                ];
                rows_before.sort_by_key(StateRow::key);
                BlockUndo { rows_before }
            },
        }
    );
    storage.write(ops);
    assert_eq!(balance(&executor, &storage, 1), FUNDS - 100 - 2 * gas);
    assert_eq!(*executor.view(&storage, address(1)).nonce, 1);
    assert_eq!(balance(&executor, &storage, 2), 100);
    assert_eq!(balance(&executor, &storage, 9), REWARD + 2 * gas);
    let total: u128 = [1, 2, 9]
        .iter()
        .map(|seed| balance(&executor, &storage, *seed))
        .sum();
    assert_eq!(total, FUNDS + REWARD);
    // The table agrees with the cache.
    assert_eq!(*storage.account(address(1)).balance, FUNDS - 100 - 2 * gas);
    assert_eq!(*storage.account(address(9)).balance, REWARD + 2 * gas);
}

#[test]
fn test_apply_records_a_bit_for_each_of_several_keys_that_signed() {
    // Account 1 has a policy of four keys, any two of which sign a transfer.
    let mut keys = [key(1), key(2), key(3), key(4)];
    keys.sort();
    let logical_keys = keys
        .iter()
        .map(|key| LogicalKey::new(key.clone(), None).unwrap())
        .collect();
    let two_of_four = Triplet::new(false, 2, Delay::Zero).unwrap();
    let policy = AccountPolicy::new(
        BoundedVec::new(logical_keys).unwrap(),
        BoundedVec::new(vec![two_of_four]).unwrap(),
        BoundedVec::new(vec![two_of_four]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    let mut storage = funded(&[(1, FUNDS)]);
    storage.write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
        address(1),
        Some(configured(policy)),
    ))]);
    let mut executor = Executor::new(16);
    // The second and the fourth key of the policy sign.
    let tx = Tx {
        body: body(1, 0, 2, 2, 100),
        signers: Signers::new(
            BoundedVec::new(vec![keys[1].clone(), keys[3].clone()]).unwrap(),
            BoundedVec::new(vec![]).unwrap(),
        )
        .unwrap(),
    };
    let mut header = block(9, 0);
    let Err(StateFailure::GasMismatch { found, .. }) =
        apply(&mut executor, &storage, &header, std::slice::from_ref(&tx))
    else {
        panic!("a block that names no gas is refused with the gas it uses");
    };
    header.gas_used = found;
    let ops = apply(&mut executor, &storage, &header, &[tx]).unwrap();
    assert_eq!(
        ops[ops.len() - 2],
        WriteOp::PutBlockSignerKeys {
            block_hash: header.hash(),
            signer_keys: vec![SignerKeys {
                owner_keys: KeyBits::from_bits(0b1010).unwrap(),
                custody_keys: KeyBits::NONE,
            }],
        }
    );
}

#[test]
fn test_a_block_whose_release_commitment_is_not_the_one_of_no_outcome_is_refused() {
    let storage = funded(&[(1, FUNDS)]);
    let expected = release_commitment(&[]);
    let released_something = release_commitment(&[FinalRelease {
        tx_hash: TxHash::from([7; 32]),
        outcome: ReleaseOutcome::Released,
    }]);
    for release_commitment in [released_something, Digest([0; 32])] {
        // A block of the account design's transactions.
        let mut executor = Executor::new(16);
        let header = BlockHeader {
            release_commitment,
            ..block(9, gas_creating(0))
        };
        assert_eq!(
            apply(
                &mut executor,
                &storage,
                &header,
                &[transaction(1, 0, 1, 2, 100)]
            ),
            Err(StateFailure::ReleaseCommitmentMismatch { expected })
        );
        // An empty block is held to the same commitment.
        let empty = BlockHeader {
            release_commitment,
            ..block(9, 0)
        };
        assert_eq!(
            apply(&mut executor, &storage, &empty, &[]),
            Err(StateFailure::ReleaseCommitmentMismatch { expected })
        );
        assert_eq!(balance(&executor, &storage, 9), 0);
    }
    // With the commitment of no outcome the empty block is valid.
    let mut executor = Executor::new(16);
    assert_eq!(block(9, 0).release_commitment, expected);
    apply(&mut executor, &storage, &block(9, 0), &[]).unwrap();
    assert_eq!(balance(&executor, &storage, 9), REWARD);
}

#[test]
fn gas_charges_for_a_record_only_where_the_transfer_creates_it() {
    let mut storage = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    let mut executor = Executor::new(16);
    // To an account that has a record.
    assert_eq!(
        gas_at_head(&executor, &storage, &transaction(1, 0, 1, 2, 5)),
        gas_updating(0)
    );
    // To one that has none.
    assert_eq!(
        gas_at_head(&executor, &storage, &transaction(1, 0, 1, 7, 5)),
        gas_creating(0)
    );
    // Two transactions paying the same new address: only the first creates it.
    let txs = [transaction(1, 0, 1, 7, 5), transaction(2, 0, 1, 7, 5)];
    let in_order = block_fields(&executor, &storage, BLOCK_GAS_LIMIT, &txs);
    assert_eq!(in_order.left_out, Vec::<usize>::new());
    assert_eq!(in_order.failed, Vec::<usize>::new());
    let in_order = u128::from(in_order.gas_used.0);
    assert_eq!(in_order, gas_creating(0) + gas_updating(0));
    // A header carrying the sum of the gas at the head is refused; the exact one is applied.
    let header = block(9, 2 * gas_creating(0));
    assert_eq!(
        apply(&mut executor, &storage, &header, &txs),
        Err(StateFailure::GasMismatch {
            header_gas_used: GasAmount(u64::try_from(2 * gas_creating(0)).unwrap()),
            found: GasAmount(u64::try_from(in_order).unwrap()),
        })
    );
    let header = block(9, in_order);
    storage.write(apply(&mut executor, &storage, &header, &txs).unwrap());
    assert_eq!(balance(&executor, &storage, 1), FUNDS - 5 - gas_creating(0));
    assert_eq!(balance(&executor, &storage, 2), FUNDS - 5 - gas_updating(0));
    // The record exists now: a transfer to it no longer pays for one.
    let to_seven = transaction(3, 0, 1, 7, 5);
    assert_eq!(gas_at_head(&executor, &storage, &to_seven), gas_updating(0));
    // Reverting the block removes the record, and the gas is back up.
    storage.write(revert(&mut executor, &storage, &header));
    assert_eq!(gas_at_head(&executor, &storage, &to_seven), gas_creating(0));
}

#[test]
fn test_a_block_cannot_pay_the_same_recipient_twice_in_one_transaction() {
    let storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let twice = transfer_body(address(1), 0, 1, &[(address(7), 1), (address(7), 2)]);
    let tx = signed_by(1, twice);
    assert_eq!(
        apply(&mut executor, &storage, &block(9, 0), &[tx]),
        Err(StateFailure::Tx {
            index: 0,
            failure: TxFailure::Body(TxBodyError::DuplicateRecipient),
        })
    );
}

#[test]
fn revert_restores_the_state_and_deletes_the_created_records() {
    let mut storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let txs = [transaction(1, 0, 2, 2, 100)];
    let header = block(9, gas_creating(0));
    storage.write(apply(&mut executor, &storage, &header, &txs).unwrap());
    assert_eq!(storage.num_accounts(), 3);
    assert_eq!(storage.num_block_undos(), 1);
    storage.write(revert(&mut executor, &storage, &header));
    assert_eq!(executor.view(&storage, address(1)), record(FUNDS, 0));
    assert_eq!(
        executor.view(&storage, address(2)),
        AccountRecord::default()
    );
    assert_eq!(
        executor.view(&storage, address(9)),
        AccountRecord::default()
    );
    assert_eq!(storage.num_accounts(), 1);
    assert_eq!(storage.num_block_undos(), 0);
}

#[test]
fn apply_then_revert_is_the_identity_over_several_blocks() {
    let mut storage = funded(&[(1, FUNDS), (2, FUNDS)]);
    let mut executor = Executor::new(16);
    // 1 pays 2, which exists; 2 pays 3, which does not.
    let first = (
        block(9, gas_updating(0) + gas_creating(0)),
        vec![
            transaction(1, 0, 1, 2, 100),
            transaction(2, 0, 4, 3, FUNDS / 2),
        ],
    );
    // 2 and 3 each pay 1, which exists.
    let second = (
        block(9, gas_updating(1) + gas_updating(0)),
        vec![transaction(2, 1, 1, 1, 200), transaction(3, 0, 1, 1, 10)],
    );
    storage.write(apply(&mut executor, &storage, &first.0, &first.1).unwrap());
    let after_first: Vec<AccountRecord> = [1, 2, 3, 9]
        .iter()
        .map(|seed| executor.view(&storage, address(*seed)))
        .collect();
    storage.write(apply(&mut executor, &storage, &second.0, &second.1).unwrap());
    assert_eq!(storage.num_block_undos(), 2);
    storage.write(revert(&mut executor, &storage, &second.0));
    let back: Vec<AccountRecord> = [1, 2, 3, 9]
        .iter()
        .map(|seed| executor.view(&storage, address(*seed)))
        .collect();
    assert_eq!(back, after_first);
    storage.write(revert(&mut executor, &storage, &first.0));
    assert_eq!(executor.view(&storage, address(1)), record(FUNDS, 0));
    assert_eq!(executor.view(&storage, address(2)), record(FUNDS, 0));
    assert_eq!(storage.num_accounts(), 2);
    assert_eq!(storage.num_block_undos(), 0);
}

#[test]
fn a_failing_transaction_leaves_the_state_unchanged() {
    let storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let good = transaction(1, 0, 1, 2, 100);
    let cases = [
        (
            transaction(1, 5, 1, 2, 1),
            TxFailure::Nonce {
                expected: Nonce(1),
                found: Nonce(5),
            },
        ),
        (
            transaction(1, 0, 1, 2, 1),
            TxFailure::Nonce {
                expected: Nonce(1),
                found: Nonce(0),
            },
        ),
        (transaction(1, 1, 1, 2, FUNDS), TxFailure::Balance),
        (transaction(3, 0, 1, 2, 1), TxFailure::Balance),
    ];
    for (bad, failure) in cases {
        let header = block(9, gas_creating(0) + gas_updating(0));
        assert_eq!(
            apply(&mut executor, &storage, &header, &[good.clone(), bad]),
            Err(StateFailure::Tx { index: 1, failure })
        );
        assert_eq!(balance(&executor, &storage, 1), FUNDS);
        assert_eq!(balance(&executor, &storage, 2), 0);
        assert_eq!(balance(&executor, &storage, 9), 0);
    }
}

#[test]
fn the_gas_rule_is_checked_against_the_state() {
    let storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let tx = transaction(1, 0, 1, 2, 100);
    let exact = u64::try_from(gas_creating(0)).unwrap();
    // The header's `gas_used` must be the sum, to the unit.
    for wrong in [exact - 1, exact + 1, 0] {
        assert_eq!(
            apply(
                &mut executor,
                &storage,
                &block(9, u128::from(wrong)),
                std::slice::from_ref(&tx)
            ),
            Err(StateFailure::GasMismatch {
                header_gas_used: GasAmount(wrong),
                found: GasAmount(exact),
            })
        );
    }
    let header = block(9, gas_creating(0));
    let txs = [tx.signed()];
    // A block above the limit.
    assert_eq!(
        executor.apply_block(
            &storage,
            &rules(),
            &params(),
            GasAmount(exact - 1),
            &header,
            &txs
        ),
        Err(StateFailure::GasAboveLimit)
    );
    assert_eq!(balance(&executor, &storage, 1), FUNDS);
}

#[test]
fn admission_and_execution_require_the_same_balance_in_the_same_state() {
    let amount = 100;
    let debit = amount + gas_creating(0) * 2;
    let tx = transaction(1, 0, 2, 2, amount);
    let header = block(9, gas_creating(0));
    let exact = funded(&[(1, debit)]);
    let mut executor = Executor::new(16);
    assert_eq!(
        executor
            .check_action_at_head(&exact, &params(), NOW, &tx.body, &tx.signers)
            .unwrap()
            .fee,
        Amount(debit - amount)
    );

    // Below the debit: the block is invalid; exactly the debit: valid.
    let short_of_the_debit = funded(&[(1, debit - 1)]);
    assert_eq!(
        executor.check_action_at_head(&short_of_the_debit, &params(), NOW, &tx.body, &tx.signers),
        Err(TxFailure::Balance)
    );
    assert_eq!(
        apply(
            &mut executor,
            &short_of_the_debit,
            &header,
            std::slice::from_ref(&tx)
        ),
        Err(StateFailure::Tx {
            index: 0,
            failure: TxFailure::Balance
        })
    );
    let the_debit = funded(&[(1, debit)]);
    assert!(apply(&mut executor, &the_debit, &header, &[tx]).is_ok());
    assert_eq!(balance(&executor, &the_debit, 1), 0);
}

#[test]
fn a_block_may_hold_several_transactions_of_one_account_with_consecutive_nonces() {
    let storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let txs = [
        transaction(1, 0, 1, 2, 100),
        transaction(1, 1, 1, 2, 100),
        transaction(1, 2, 1, 3, 100),
    ];
    let header = block(9, gas_creating(0) + gas_updating(1) + gas_creating(2));
    assert!(apply(&mut executor, &storage, &header, &txs).is_ok());
    assert_eq!(*executor.view(&storage, address(1)).nonce, 3);
    assert_eq!(balance(&executor, &storage, 2), 200);
    assert_eq!(balance(&executor, &storage, 3), 100);
    // Out of order, the second one's nonce does not match.
    let mut executor = Executor::new(16);
    let swapped = [txs[1].clone(), txs[0].clone()];
    assert_eq!(
        apply(&mut executor, &storage, &header, &swapped),
        Err(StateFailure::Tx {
            index: 0,
            failure: TxFailure::Nonce {
                expected: Nonce(0),
                found: Nonce(1)
            }
        })
    );
}

#[test]
fn the_producers_income_cannot_be_spent_in_its_own_block_but_received_funds_can() {
    let storage = funded(&[(1, 50 * gas_creating(0) + FUNDS)]);
    let mut executor = Executor::new(16);
    // Account 9 is the producer and has nothing before the block.
    let header = block(9, 2 * gas_creating(0));
    assert_eq!(
        apply(
            &mut executor,
            &storage,
            &header,
            &[transaction(1, 0, 50, 2, 1), transaction(9, 0, 1, 2, 1)]
        ),
        Err(StateFailure::Tx {
            index: 1,
            failure: TxFailure::Balance
        })
    );
    // Account 2 spends what account 1 sent it earlier in the block.
    let txs = [
        transaction(1, 0, 1, 2, FUNDS / 2),
        transaction(2, 0, 1, 3, 50),
    ];
    assert!(apply(&mut executor, &storage, &header, &txs).is_ok());
}

#[test]
fn test_a_block_cannot_pay_the_sender() {
    let storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(16);
    let txs = [transaction(1, 0, 1, 1, 400)];
    assert_eq!(
        apply(&mut executor, &storage, &block(9, 0), &txs),
        Err(StateFailure::Tx {
            index: 0,
            failure: TxFailure::Body(TxBodyError::SelfTransfer),
        })
    );
}

#[test]
fn check_action_at_head_names_each_outcome() {
    let mut storage = funded(&[(1, FUNDS), (4, FUNDS)]);
    let executor = Executor::new(16);
    let check = |storage: &MemoryStorage, tx: &Tx| {
        executor.check_action_at_head(storage, &params(), NOW, &tx.body, &tx.signers)
    };
    assert_eq!(
        check(&storage, &transaction(1, 0, 1, 2, 100)),
        valid_at_head(gas_creating(0))
    );
    assert_eq!(
        check(&storage, &transaction(1, 0, 1, 4, 100)),
        valid_at_head(gas_updating(0))
    );
    assert_eq!(
        check(&storage, &transaction(1, 0, 1, 2, FUNDS)),
        Err(TxFailure::Balance)
    );
    assert_eq!(
        check(&storage, &transaction(1, 2, 1, 2, 100)),
        Err(TxFailure::Nonce {
            expected: Nonce(0),
            found: Nonce(2)
        })
    );
    assert_eq!(
        check(&storage, &transaction(3, 0, 1, 2, 1)),
        Err(TxFailure::Balance)
    );
    // The gas at the head is the gas in the head's state: more where the transfer creates a
    // record.
    assert_eq!(
        check(&storage, &transaction(1, 0, 1, 2, 100)),
        valid_at_head(gas_creating(0))
    );
    assert_eq!(
        check(&storage, &transaction(1, 0, 1, 4, 100)),
        valid_at_head(gas_updating(0))
    );
    // The signers are checked against the policy: a body signed by a key it does not
    // list is refused.
    assert_eq!(
        check(&storage, &signed_by(7, body(1, 0, 1, 2, 100))),
        Err(TxFailure::Preparation(PreparationError::Signers(
            SignerError::UnauthorizedKey(SignaturePosition::Sender(0))
        )))
    );
    storage.write(vec![
        WriteOp::PutStateRow(StateRow::Account(address(1), record(FUNDS, 4))),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(1),
            Some(configured(AccountPolicy::single_key(key(1)))),
        )),
    ]);
    assert_eq!(
        check(&storage, &transaction(1, 3, 1, 2, 100)),
        Err(TxFailure::Nonce {
            expected: Nonce(4),
            found: Nonce(3)
        })
    );
    let overflowing = transfer_body(
        address(1),
        4,
        1,
        &[(address(2), u128::MAX), (address(3), 1)],
    );
    assert_eq!(
        check(&storage, &signed_by(1, overflowing)),
        Err(TxFailure::Preparation(PreparationError::AmountOverflow))
    );
}

#[test]
fn a_block_larger_than_the_cache_keeps_the_bound_and_the_table_still_answers() {
    let mut storage = funded(&[(1, FUNDS)]);
    let mut executor = Executor::new(2);
    let first = block(9, gas_creating(0));
    storage.write(
        apply(
            &mut executor,
            &storage,
            &first,
            &[transaction(1, 0, 1, 2, 100)],
        )
        .unwrap(),
    );
    let second = BlockHeader {
        parent_hash: first.hash(),
        height: Height(2),
        ..block(9, gas_creating(1))
    };
    storage.write(
        apply(
            &mut executor,
            &storage,
            &second,
            &[transaction(1, 1, 1, 3, 100)],
        )
        .unwrap(),
    );
    assert_eq!(executor.cache.len(), 2);
    assert_eq!(balance(&executor, &storage, 2), 100);
    assert_eq!(balance(&executor, &storage, 3), 100);
    let gas_sum = gas_creating(0) + gas_creating(1);
    assert_eq!(balance(&executor, &storage, 1), FUNDS - 200 - gas_sum);
    assert_eq!(balance(&executor, &storage, 9), 2 * REWARD + gas_sum);
}

#[test]
fn only_account_writes_refresh_eviction_order() {
    // Leave storage empty so a cache miss returns the empty record.
    let storage = MemoryStorage::new();
    let mut executor = Executor::new(2);
    let header = block(9, 0);
    let restore = |executor: &mut Executor, rows_before| {
        executor.revert(&header, BlockUndo { rows_before }, &[]);
    };
    restore(
        &mut executor,
        vec![StateRow::Account(address(1), record(700, 3))],
    );
    restore(
        &mut executor,
        vec![
            StateRow::Account(address(2), record(500, 1)),
            StateRow::AccountPolicyState(address(2), None),
            StateRow::DelayedTransfer(
                DelayedTransferKey {
                    release_time: 4,
                    sequence_number: 0,
                },
                None,
            ),
            StateRow::DelayedSequence(0),
        ],
    );
    assert_eq!(executor.view(&storage, address(1)), record(700, 3));
    assert_eq!(executor.view(&storage, address(2)), record(500, 1));

    // Rewrite 1, then read 2. Adding 3 must evict 2.
    restore(
        &mut executor,
        vec![StateRow::Account(address(1), record(800, 2))],
    );
    assert_eq!(executor.view(&storage, address(2)), record(500, 1));
    restore(
        &mut executor,
        vec![StateRow::Account(address(3), record(100, 0))],
    );
    assert_eq!(
        executor.view(&storage, address(2)),
        AccountRecord::default()
    );
    assert_eq!(executor.view(&storage, address(1)), record(800, 2));
    assert_eq!(executor.view(&storage, address(3)), record(100, 0));
}

/// The execution state alone, with no table of node storage behind it.
struct AccountsOnly(HashMap<Address, AccountRecord>);

impl StateStorage for AccountsOnly {
    fn account(&self, address: Address) -> AccountRecord {
        self.0.get(&address).cloned().unwrap_or_default()
    }
    fn account_policy_state(&self, _address: Address) -> Option<AccountPolicyState> {
        None
    }
    fn watcher(&self, _address: Address) -> WatcherState {
        WatcherState::default()
    }
    fn first_delayed_transfer(
        &self,
        _from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        None
    }
    fn next_delayed_sequence_number(&self) -> u64 {
        0
    }
}

#[test]
fn apply_and_revert_need_the_execution_state_and_no_node_storage() {
    // A state that is no `Storage`: this compiles only while the executor asks for nothing
    // but the state reads.
    let state = AccountsOnly(HashMap::from([
        (address(1), record(FUNDS, 0)),
        (address(3), record(FUNDS, 0)),
    ]));
    let mut executor = Executor::new(16);
    let header = block(9, gas_creating(0));
    let txs = [transaction(1, 0, 2, 2, 100)];
    let mut ops = apply(&mut executor, &state, &header, &txs).unwrap();
    assert_eq!(
        gas_at_head(&executor, &state, &transaction(3, 0, 1, 2, 5)),
        gas_updating(0)
    );
    assert_eq!(
        ops.pop(),
        Some(WriteOp::PutBlockReleases {
            block_hash: header.hash(),
            releases: Vec::new(),
        })
    );
    assert_eq!(
        ops.pop(),
        Some(WriteOp::PutBlockSignerKeys {
            block_hash: header.hash(),
            signer_keys: vec![SignerKeys {
                owner_keys: KeyBits::from_bits(0b1).unwrap(),
                custody_keys: KeyBits::NONE,
            }],
        })
    );
    let Some(WriteOp::PutBlockUndo { block_hash, undo }) = ops.pop() else {
        panic!("the write before an applied block's signer keys is its undo record");
    };
    assert_eq!(block_hash, header.hash());
    // Reverting takes the record and reads nothing: its writes are the record's rows, then
    // the deletion of the record, of the block's signer keys and of its list of releases.
    let mut expected: Vec<WriteOp> = undo
        .rows_before
        .iter()
        .cloned()
        .map(WriteOp::PutStateRow)
        .collect();
    expected.push(WriteOp::DeleteBlockUndo { block_hash });
    expected.push(WriteOp::DeleteBlockSignerKeys { block_hash });
    expected.push(WriteOp::DeleteBlockReleases { block_hash });
    // The block's one transaction has no entry in the status index: deleting it deletes
    // nothing, and the executor need not know.
    let tx_hash = txs[0].body.tx_hash(NETWORK);
    expected.push(WriteOp::DeleteTransferStatus {
        tx_hash,
        block_hash,
    });
    assert_eq!(executor.revert(&header, undo, &[tx_hash]), expected);
    assert_eq!(executor.view(&state, address(1)), record(FUNDS, 0));
    assert_eq!(executor.view(&state, address(2)), AccountRecord::default());
}

#[test]
fn the_undo_record_holds_a_row_once_however_many_times_the_block_wrote_it() {
    let storage = funded(&[(1, FUNDS), (2, FUNDS)]);
    let mut executor = Executor::new(16);
    // Account 1 is debited twice and credited once; account 2 is credited once and debited
    // once; account 9 is the producer.
    let txs = [
        transaction(1, 0, 1, 2, 100),
        transaction(2, 0, 1, 1, 30),
        transaction(1, 1, 1, 2, 7),
    ];
    let header = block(9, 2 * gas_updating(0) + gas_updating(1));
    let ops = apply(&mut executor, &storage, &header, &txs).unwrap();
    let mut rows_before = vec![
        StateRow::Account(address(1), record(FUNDS, 0)),
        StateRow::Account(address(2), record(FUNDS, 0)),
        StateRow::Account(address(9), AccountRecord::default()),
    ];
    rows_before.sort_by_key(StateRow::key);
    // Three state rows, the undo record, the keys that signed and the list of releases.
    assert_eq!(ops.len(), 6);
    assert_eq!(
        ops[3],
        WriteOp::PutBlockUndo {
            block_hash: header.hash(),
            undo: BlockUndo { rows_before },
        }
    );
}

/// The address of generated account `index`. Executing reads no key, so it need not be the
/// hash of one.
fn generated_address(index: u8) -> Address {
    Address::from([index; 32])
}

const NUM_GENERATED_ACCOUNTS: u8 = 6;

/// A generated transaction: accounts by index, and `nonce_offset` above the sender's nonce at
/// the transaction's point in the block, so zero is the valid nonce.
#[derive(Clone, Debug)]
struct GeneratedTx {
    sender: u8,
    nonce_offset: u64,
    price: u128,
    /// (recipient, amount) of each transfer.
    transfers: Vec<(u8, u128)>,
}

#[derive(Clone, Debug)]
struct GeneratedBlock {
    reward_to: u8,
    txs: Vec<GeneratedTx>,
}

fn generated_tx() -> impl proptest::strategy::Strategy<Value = GeneratedTx> {
    (
        0..NUM_GENERATED_ACCOUNTS,
        // Mostly the valid nonce; sometimes one that fails the block.
        prop_oneof![9 => Just(0u64), 1 => Just(1u64)],
        1u128..=4,
        proptest::collection::vec((0..NUM_GENERATED_ACCOUNTS, 1u128..10_000), 0..4),
    )
        .prop_map(|(sender, nonce_offset, price, transfers)| GeneratedTx {
            sender,
            nonce_offset,
            price,
            transfers,
        })
}

fn generated_block() -> impl proptest::strategy::Strategy<Value = GeneratedBlock> {
    (
        0..NUM_GENERATED_ACCOUNTS,
        proptest::collection::vec(generated_tx(), 0..5),
    )
        .prop_map(|(reward_to, txs)| GeneratedBlock { reward_to, txs })
}

/// A record of a generated account before the first block: none, whose nonce 0 no generated
/// transaction may use, or one that can pay for many transactions, with a nonce of 1 to 5 and
/// any alert level.
fn generated_record() -> impl proptest::strategy::Strategy<Value = AccountRecord> {
    prop_oneof![
        1 => Just(AccountRecord::default()),
        4 => (
            1_000_000_000u128..1_000_000_000_000,
            1u64..6,
        ).prop_map(|(balance, nonce)| record(balance, nonce)),
    ]
}

/// The transactions of `block` against the state at the head, each signed by its sender's key:
/// each nonce is the sender's at that point of the block, plus the generated offset.
fn generated_txs(executor: &Executor, storage: &MemoryStorage, block: &GeneratedBlock) -> Vec<Tx> {
    let mut num_sent: HashMap<u8, u64> = HashMap::new();
    block
        .txs
        .iter()
        .map(|tx| {
            let sent = num_sent.entry(tx.sender).or_default();
            let nonce = *executor.view(storage, generated_address(tx.sender)).nonce
                + *sent
                + tx.nonce_offset;
            *sent += 1;
            let list: Vec<(Address, u128)> = tx
                .transfers
                .iter()
                .map(|(recipient, amount)| (generated_address(*recipient), *amount))
                .collect();
            let sender = generated_address(tx.sender);
            signed_by(tx.sender, transfer_body(sender, nonce, tx.price, &list))
        })
        .collect()
}

/// Every generated account as the executor sees it at the head.
fn generated_views(executor: &Executor, storage: &MemoryStorage) -> Vec<AccountRecord> {
    (0..NUM_GENERATED_ACCOUNTS)
        .map(|index| executor.view(storage, generated_address(index)))
        .collect()
}

/// Every generated account as the `accounts` table holds it.
fn generated_rows(storage: &MemoryStorage) -> Vec<AccountRecord> {
    (0..NUM_GENERATED_ACCOUNTS)
        .map(|index| storage.account(generated_address(index)))
        .collect()
}

fn total_balance(storage: &MemoryStorage) -> u128 {
    storage
        .state_rows()
        .iter()
        .map(|row| match row {
            StateRow::Account(_, record) => *record.balance,
            // No generated block writes these: the rules that do come with the
            // transactions that change a policy and those that delay a
            // transfer.
            StateRow::AccountPolicyState(..)
            | StateRow::DelayedTransfer(..)
            | StateRow::Watcher(..)
            | StateRow::DelayedSequence(_) => 0,
        })
        .sum()
}

proptest::proptest! {
    /// Undo: after any generated blocks are applied, reverting them newest first leaves the
    /// whole `accounts` table, row for row, as it was before each of them, and no undo record.
    /// On the way: a block that fails changes nothing; the undo record of one that passes
    /// holds exactly the rows it wrote, once each and in key order, as the table held them
    /// before; the supply moves by the reward; and the executor's
    /// cache, of any size, agrees with the table.
    #[test]
    fn apply_then_revert_leaves_the_accounts_table_as_it_was(
        records in proptest::collection::vec(
            generated_record(),
            usize::from(NUM_GENERATED_ACCOUNTS),
        ),
        blocks in proptest::collection::vec(generated_block(), 1..6),
        cache_capacity in proptest::sample::select(vec![0usize, 1, 3, 64]),
    ) {
        let mut storage = MemoryStorage::new();
        // Every account has the policy of its one key, as after its first action.
        storage.write(
            (0..NUM_GENERATED_ACCOUNTS)
                .zip(records)
                .flat_map(|(index, record)| {
                    let address = generated_address(index);
                    let policy_state = configured(AccountPolicy::single_key(key(index)));
                    [
                        StateRow::Account(address, record),
                        StateRow::AccountPolicyState(address, Some(policy_state)),
                    ]
                })
                .map(WriteOp::PutStateRow)
                .collect(),
        );
        let mut executor = Executor::new(cache_capacity);
        // Each applied block's header, with the table as it was before the block.
        let mut applied: Vec<(BlockHeader, Vec<StateRow>)> = Vec::new();
        let mut parent_hash = BlockHash::default();
        for block in &blocks {
            let rows_at_head = storage.state_rows();
            let txs = generated_txs(&executor, &storage, block);
            let mut header = BlockHeader {
                parent_hash,
                // One above the last applied block: a block that fails is not on the chain.
                height: Height(u64::try_from(applied.len()).unwrap() + 1),
                reward_address: generated_address(block.reward_to),
                ..header(parent_hash, 0)
            };
            // The header's `gas_used` is a function of the state: a first attempt without it names
            // the sum, unless a transaction fails or the block is empty.
            let mut outcome = apply(&mut executor, &storage, &header, &txs);
            if let Err(StateFailure::GasMismatch { found, .. }) = outcome {
                prop_assert_eq!(&generated_views(&executor, &storage), &generated_rows(&storage));
                header.gas_used = found;
                outcome = apply(&mut executor, &storage, &header, &txs);
            }
            let Ok(mut ops) = outcome else {
                // A failed block changed neither the table, which got no write, nor the cache.
                prop_assert_eq!(&generated_views(&executor, &storage), &generated_rows(&storage));
                continue;
            };
            // The last writes are the list of releases, none on an empty queue, and the keys
            // that signed: each generated sender's one key.
            prop_assert_eq!(
                ops.pop(),
                Some(WriteOp::PutBlockReleases {
                    block_hash: header.hash(),
                    releases: Vec::new(),
                })
            );
            prop_assert_eq!(
                ops.pop(),
                Some(WriteOp::PutBlockSignerKeys {
                    block_hash: header.hash(),
                    signer_keys: vec![
                        SignerKeys {
                            owner_keys: KeyBits::from_bits(0b1).unwrap(),
                            custody_keys: KeyBits::NONE,
                        };
                        txs.len()
                    ],
                })
            );
            let Some(WriteOp::PutBlockUndo { block_hash, undo }) = ops.last().cloned() else {
                panic!("the write before an applied block's signer keys is its undo record");
            };
            prop_assert_eq!(block_hash, header.hash());
            let written: Vec<StateRow> = ops[..ops.len() - 1]
                .iter()
                .map(|op| match op {
                    WriteOp::PutStateRow(row) => row.clone(),
                    other => panic!("a write of an applied block that is no state row: {other:?}"),
                })
                .collect();
            // One entry per written row, in strictly rising key order.
            let written_keys: Vec<_> = written.iter().map(StateRow::key).collect();
            let undo_keys: Vec<_> = undo.rows_before.iter().map(StateRow::key).collect();
            prop_assert_eq!(&undo_keys, &written_keys);
            prop_assert!(undo_keys.windows(2).all(|pair| pair[0] < pair[1]), "{undo_keys:?}");
            // Each entry is the row as the table held it before the block.
            for row_before in &undo.rows_before {
                let StateRow::Account(address, record_before) = row_before else {
                    panic!("a generated block writes account rows alone: {row_before:?}");
                };
                prop_assert_eq!(record_before, &storage.account(*address));
            }
            let total_before = total_balance(&storage);
            storage.write(std::mem::take(&mut ops));
            prop_assert_eq!(
                total_balance(&storage),
                total_before + REWARD
            );
            prop_assert_eq!(&generated_views(&executor, &storage), &generated_rows(&storage));
            applied.push((header, rows_at_head));
            parent_hash = header.hash();
        }
        prop_assert_eq!(storage.num_block_undos(), applied.len());
        while let Some((header, rows_before_block)) = applied.pop() {
            storage.write(revert(&mut executor, &storage, &header));
            prop_assert_eq!(&storage.state_rows(), &rows_before_block);
            prop_assert_eq!(&generated_views(&executor, &storage), &generated_rows(&storage));
            prop_assert_eq!(storage.num_block_undos(), applied.len());
        }
    }
}

#[test]
fn revert_writes_back_the_rows_of_every_state_table() {
    let mut executor = Executor::new(16);
    let header = block(9, 0);
    let (released_key, created_key) = (
        DelayedTransferKey {
            release_time: 5,
            sequence_number: 3,
        },
        DelayedTransferKey {
            release_time: 9,
            sequence_number: 4,
        },
    );
    let queued = DelayedTransfer::new(
        TxHash::from([4; 32]),
        address(1),
        5,
        CancelCount(0),
        Amount(0),
        1,
        Transfers::new(vec![Transfer {
            recipient: address(3),
            amount: Amount(500),
        }])
        .unwrap(),
    )
    .unwrap();
    let policy_state = configured(policy(&[8], Delay::TwoHours, vec![]));
    // What a block that released one transfer and delayed another would leave behind: the
    // account as it was, its policy as it was, the policy of an account that set its
    // first (absent before), the transfer it released, the one it put in the queue (absent
    // before), and the queue's counter as it was.
    let mut rows_before = vec![
        StateRow::Account(address(1), record(FUNDS, 2)),
        StateRow::AccountPolicyState(address(1), Some(policy_state.clone())),
        StateRow::AccountPolicyState(address(2), None),
        StateRow::DelayedTransfer(released_key, Some(queued.clone())),
        StateRow::DelayedTransfer(created_key, None),
        StateRow::DelayedSequence(4),
    ];
    rows_before.sort_by_key(StateRow::key);
    // The block's transaction requested the transfer it delayed; the other is the one its
    // release phase examined.
    let block_hash = header.hash();
    let (delayed_hash, released_hash) = (TxHash::from([6; 32]), queued.tx_hash());

    let ops = executor.revert(
        &header,
        BlockUndo {
            rows_before: rows_before.clone(),
        },
        &[delayed_hash, released_hash],
    );
    let mut expected: Vec<WriteOp> = rows_before.into_iter().map(WriteOp::PutStateRow).collect();
    expected.push(WriteOp::DeleteBlockUndo { block_hash });
    expected.push(WriteOp::DeleteBlockSignerKeys { block_hash });
    expected.push(WriteOp::DeleteBlockReleases { block_hash });
    expected.push(WriteOp::DeleteTransferStatus {
        tx_hash: delayed_hash,
        block_hash,
    });
    expected.push(WriteOp::DeleteTransferStatus {
        tx_hash: released_hash,
        block_hash,
    });
    assert_eq!(ops, expected);

    // On a state where the block's own rows stand, the writes put every table back, and
    // leave the entry of the released transfer's request, which an earlier block wrote.
    let request_block = BlockHash::from([0xe1; 32]);
    let request = TransferStatusEntry::Requested { release_time: 5 };
    let mut storage = MemoryStorage::new();
    storage.write(vec![
        WriteOp::PutStateRow(StateRow::Account(address(1), record(1, 3))),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(address(1), None)),
        WriteOp::PutStateRow(StateRow::AccountPolicyState(
            address(2),
            Some(policy_state.clone()),
        )),
        WriteOp::PutStateRow(StateRow::DelayedTransfer(created_key, Some(queued.clone()))),
        WriteOp::PutStateRow(StateRow::DelayedSequence(5)),
        WriteOp::PutTransferStatus {
            tx_hash: released_hash,
            block_hash: request_block,
            entry: request,
        },
        WriteOp::PutTransferStatus {
            tx_hash: released_hash,
            block_hash,
            entry: TransferStatusEntry::Examined(ReleaseEffect::Released),
        },
        WriteOp::PutTransferStatus {
            tx_hash: delayed_hash,
            block_hash,
            entry: TransferStatusEntry::Requested { release_time: 9 },
        },
    ]);
    storage.write(ops);
    assert_eq!(
        storage.transfer_status(released_hash),
        vec![(request_block, request)]
    );
    assert_eq!(storage.transfer_status(delayed_hash), vec![]);
    assert_eq!(executor.view(&storage, address(1)), record(FUNDS, 2));
    assert_eq!(storage.account(address(1)), record(FUNDS, 2));
    assert_eq!(storage.account_policy_state(address(1)), Some(policy_state));
    assert_eq!(storage.account_policy_state(address(2)), None);
    // The queue holds the released transfer again, and it alone.
    let least_key = DelayedTransferKey {
        release_time: 0,
        sequence_number: 0,
    };
    assert_eq!(
        storage.first_delayed_transfer(least_key),
        Some((released_key, queued))
    );
    assert_eq!(storage.first_delayed_transfer(created_key), None);
    assert_eq!(storage.next_delayed_sequence_number(), 4);
}

#[test]
fn test_block_fields_leaves_out_each_failing_transaction_and_holds_the_valid_ones() {
    // Account 4 cannot pay for a transfer.
    let storage = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS), (4, 1)]);
    let executor = Executor::new(16);
    let valid = [
        transaction(1, 0, 1, 7, 5),
        transaction(2, 0, 1, 7, 5),
        transaction(3, 0, 1, 8, 5),
    ];
    let selection = [
        valid[0].clone(),
        // Account 1's nonce is 1 once the first is executed.
        transaction(1, 0, 1, 8, 5),
        transaction(4, 0, 1, 7, 5),
        valid[1].clone(),
        // Ahead of account 3's nonce.
        transaction(3, 5, 1, 7, 5),
        valid[2].clone(),
    ];
    // The first creates the record of 7, the second pays it, the third creates that of 8,
    // which no transaction left out did.
    let gas = u64::try_from(2 * gas_creating(0) + gas_updating(0)).unwrap();
    let no_release = release_commitment(&[]);
    assert_eq!(
        block_fields(&executor, &storage, BLOCK_GAS_LIMIT, &selection),
        BlockFields {
            gas_used: GasAmount(gas),
            release_commitment: no_release,
            fees: Amount(u128::from(gas)),
            left_out: vec![1, 2, 4],
            failed: vec![1, 2, 4],
        }
    );
    // The same as from the valid ones alone, which are a valid block of that gas.
    assert_eq!(
        block_fields(&executor, &storage, BLOCK_GAS_LIMIT, &valid),
        BlockFields {
            gas_used: GasAmount(gas),
            release_commitment: no_release,
            fees: Amount(u128::from(gas)),
            left_out: vec![],
            failed: vec![],
        }
    );
    let mut executor = executor;
    let header = block(9, u128::from(gas));
    apply(&mut executor, &storage, &header, &valid).unwrap();
    // Every transaction fails on the head (a sender that cannot pay, a nonce ahead): an empty
    // block.
    let failing = [selection[2].clone(), selection[4].clone()];
    assert_eq!(
        block_fields(&Executor::new(16), &storage, BLOCK_GAS_LIMIT, &failing),
        BlockFields {
            gas_used: GasAmount(0),
            release_commitment: no_release,
            fees: Amount(0),
            left_out: vec![0, 1],
            failed: vec![0, 1],
        }
    );
}

#[test]
fn test_block_fields_stops_at_the_first_transaction_that_passes_the_block_gas_limit() {
    let storage = funded(&[(1, FUNDS), (2, FUNDS), (3, FUNDS)]);
    let executor = Executor::new(16);
    let selection = [
        transaction(1, 0, 1, 7, 5),
        transaction(2, 0, 1, 8, 5),
        // Pays the record the first created: less gas than the second, which creates one.
        transaction(3, 0, 1, 7, 5),
    ];
    let (creating, updating) = (
        u64::try_from(gas_creating(0)).unwrap(),
        u64::try_from(gas_updating(0)).unwrap(),
    );
    assert!(updating < creating);
    let held = |block_gas_limit: u64| {
        let fields = block_fields(&executor, &storage, GasAmount(block_gas_limit), &selection);
        // None failed: the ones left out did not fit.
        assert_eq!(fields.failed, Vec::<usize>::new());
        (fields.gas_used.0, fields.left_out)
    };
    // At exactly their gas all three are held; one unit less leaves out the last.
    let all = 2 * creating + updating;
    assert_eq!(held(all), (all, vec![]));
    assert_eq!(held(all - 1), (2 * creating, vec![2]));
    assert_eq!(held(2 * creating), (2 * creating, vec![2]));
    // The second passes the limit: it is left out with the third, which would have fitted.
    assert!(creating + updating < 2 * creating);
    assert_eq!(held(2 * creating - 1), (creating, vec![1, 2]));
    assert_eq!(held(creating), (creating, vec![1, 2]));
    assert_eq!(held(creating - 1), (0, vec![0, 1, 2]));
    assert_eq!(held(0), (0, vec![0, 1, 2]));
}

#[test]
fn test_block_fields_leaves_out_a_fee_that_overflows_the_sum_and_undoes_its_writes() {
    // Two accounts that can each pay a fee above half of `u128::MAX`.
    let storage = funded(&[(1, u128::MAX), (2, u128::MAX), (3, FUNDS), (7, 1)]);
    let executor = Executor::new(16);
    let high_price = u128::MAX / gas_updating(0) / 10 * 6;
    let selection = [
        transaction(1, 0, high_price, 7, 5),
        // Valid on its own, and its fee does not fit beside the first's.
        transaction(2, 0, high_price, 7, 5),
        // Account 2 at nonce 0 again: valid only if the one before left no write.
        transaction(2, 0, 1, 7, 5),
        transaction(3, 0, 1, 7, 5),
    ];
    assert_eq!(
        gas_at_head(&executor, &storage, &selection[1]),
        gas_updating(0)
    );
    assert_eq!(
        block_fields(&executor, &storage, BLOCK_GAS_LIMIT, &selection),
        BlockFields {
            gas_used: GasAmount(u64::try_from(3 * gas_updating(0)).unwrap()),
            release_commitment: release_commitment(&[]),
            fees: Amount(gas_updating(0) * (high_price + 2)),
            left_out: vec![1],
            failed: vec![],
        }
    );
}

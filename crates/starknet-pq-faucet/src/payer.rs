use std::collections::BTreeMap;
use std::collections::btree_map::{Entry, OccupiedEntry};
use std::sync::Arc;

use starknet_pq_ledger_core::{
    Action, Address, BlockHash, ChainId, GasPrice, Nonce, RoleLists, SigningKey, TokenId,
    Transaction, TransactionVersion, Transfer, Transfers, TripletIndex, TxBody, TxHash,
};

use crate::{PAYOUT, PayoutQueue};

/// The depth at which a transaction stays in the chain for good, where the head's transactions
/// have depth 1: a reorg takes it out only if it replaces that many blocks, and the payer
/// expects none that deep.
const FINAL_DEPTH: u64 = 100;

/// The faucet's account at one head. Both come from one answer of the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaucetHead {
    pub hash: BlockHash,
    /// The nonce of the account's next transaction.
    pub nonce: Nonce,
}

/// What the caller asks the node for next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextStep {
    /// Nothing at this head, unless a new request is queued and no transaction was submitted at it.
    Wait,
    /// Submit this transaction, and pass the answer to [`Payer::record_submit_answer`].
    Submit(Arc<Transaction>),
    /// Ask how deep the chain of this head has the transaction `tx_hash`, and pass the answer to
    /// [`Payer::record_inclusion_answer`].
    CheckInclusion { tx_hash: TxHash },
}

/// What the node said to a [`NextStep::Submit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitAnswer {
    /// It has the transaction.
    Accepted,
    /// It may have it: the answer was lost, or does not say.
    Unconfirmed,
    /// It did not take it.
    Refused,
}

/// Pays the payouts of a [`PayoutQueue`], up to 16 in a transaction and one new transaction per
/// block, and sees each into the chain.
///
/// The caller asks for the [`next_step`](Self::next_step) at the node's head, does it, passes the
/// answer on, and asks again until the answer is [`NextStep::Wait`]. A step whose answer never
/// comes is offered again. An answer counts once, and only for the last step given: it names the
/// transaction and the head of its step, and is ignored if either is another one, as when it
/// comes too late. The caller passes each answer on at most once.
///
/// A signed batch is kept until it is 100 blocks deep in the chain. While it is kept and the
/// account's nonce is its own, that same transaction is submitted at every head, never another in
/// its place, so its payouts are paid once however often a reorg takes it out or an answer is
/// lost. This also holds for a transaction the node goes on refusing: nothing else is paid
/// until it is included.
///
/// The faucet alone should use its key. Another transaction of the account takes a nonce only
/// around a restart, which forgets the batches in flight, or when a person uses the key. A batch
/// whose nonce it took is queued again at once. Three consequences are accepted, since avoiding
/// them would take more state and more calls than they cost on a test network:
///
/// - If a reorg then removes that other transaction, the batch can be included as well as the
///   one that replaced it, and its addresses are paid twice.
/// - If a reorg removes that transaction and leaves its nonce free, the batches with later nonces
///   wait until it is included again, or a new request makes a batch with that nonce.
/// - If a reorg gives that transaction the nonce of an included batch, a payout of the batch that
///   the queue already dropped, a day after its request, is lost ([`PayoutQueue::requeue`]).
///
/// Memory: a new batch is signed only at a nonce no kept batch has, which takes a new block, and
/// is forgotten about 100 blocks after its inclusion. So about that many are kept, and up to
/// twice as many after a reorg that deep, each of a transfer to 16 addresses with one signature.
pub struct Payer {
    key: SigningKey,
    chain_id: ChainId,
    price: GasPrice,
    kept_batches: BTreeMap<Nonce, KeptBatch>,
    /// The last head at which the node refused a new batch.
    refused_at: Option<BlockHash>,
    /// The last step given, until it is answered.
    open_step: Option<OpenStep>,
}

impl Payer {
    /// A payer from the account `key` controls under the default policy, whose queue must be
    /// that of the same account ([`PayoutQueue::new`]). Its transactions bid `price`.
    pub fn new(key: SigningKey, chain_id: ChainId, price: GasPrice) -> Self {
        Self {
            key,
            chain_id,
            price,
            kept_batches: BTreeMap::new(),
            refused_at: None,
            open_step: None,
        }
    }

    /// The next thing to ask the node at `head`. Once every step it gives at one head is
    /// answered, it gives none of them again there and comes to [`NextStep::Wait`].
    ///
    /// It signs when it starts a new batch, which takes a moment: call it off the async runtime.
    pub fn next_step(&mut self, head: FaucetHead, queue: &mut PayoutQueue) -> NextStep {
        let open_step = |tx_hash, nonce| {
            Some(OpenStep {
                tx_hash,
                nonce,
                head_hash: head.hash,
            })
        };
        // No answer to an older step counts from here on.
        self.open_step = None;
        // The nonce of these batches is not spent yet, so the chain does not have them.
        for (_, batch) in self.kept_batches.range(head.nonce..) {
            queue.mark_reverted(batch.tx_hash);
        }
        let unchecked_batch = self
            .kept_batches
            .range(..head.nonce)
            .find(|(_, batch)| batch.answered_at != Some(head.hash));
        if let Some((&nonce, batch)) = unchecked_batch {
            let tx_hash = batch.tx_hash;
            self.open_step = open_step(tx_hash, nonce);
            return NextStep::CheckInclusion { tx_hash };
        }
        if let Some(batch) = self.kept_batches.get_mut(&head.nonce) {
            if batch.answered_at == Some(head.hash) {
                return NextStep::Wait;
            }
            batch.is_offered_again = true;
            self.open_step = open_step(batch.tx_hash, head.nonce);
            return NextStep::Submit(Arc::clone(&batch.transaction));
        }
        let addresses = queue.next_batch();
        if addresses.is_empty() || self.refused_at == Some(head.hash) {
            return NextStep::Wait;
        }
        let batch = self.sign_batch(&addresses, head.nonce);
        queue.mark_sent(&addresses, batch.tx_hash, head.nonce);
        self.open_step = open_step(batch.tx_hash, head.nonce);
        let transaction = Arc::clone(&batch.transaction);
        self.kept_batches.insert(head.nonce, batch);
        NextStep::Submit(transaction)
    }

    /// Records the node's answer to the [`NextStep::Submit`] of the transaction `tx_hash`, given
    /// at the head `head_hash`. It is ignored if that is not the last step given, or is answered.
    ///
    /// A new batch that is refused is queued again, for the next head. One that was offered
    /// before is kept, since a node may have it from then.
    pub fn record_submit_answer(
        &mut self,
        tx_hash: TxHash,
        answer: SubmitAnswer,
        head_hash: BlockHash,
        queue: &mut PayoutQueue,
    ) {
        let Some(answered_batch) = self.answer_open_step(tx_hash, head_hash) else {
            return;
        };
        if answer == SubmitAnswer::Refused && !answered_batch.get().is_offered_again {
            answered_batch.remove();
            queue.requeue(tx_hash);
            self.refused_at = Some(head_hash);
        }
    }

    /// Records the node's answer to the [`NextStep::CheckInclusion`] of the transaction
    /// `tx_hash`, given at the head `head_hash`. It is ignored if that is not the last step
    /// given, or is answered: the chain may have the transaction again since an older head.
    ///
    /// `depth` counts the blocks from the transaction's through the head `head_hash`, so it is 1
    /// in the head, and is `None` if the chain does not have the transaction.
    pub fn record_inclusion_answer(
        &mut self,
        tx_hash: TxHash,
        depth: Option<u64>,
        head_hash: BlockHash,
        queue: &mut PayoutQueue,
    ) {
        let Some(answered_batch) = self.answer_open_step(tx_hash, head_hash) else {
            return;
        };
        match depth {
            Some(depth) => {
                queue.mark_included(tx_hash);
                if depth >= FINAL_DEPTH {
                    answered_batch.remove();
                }
            }
            // Another transaction of the account took the nonce.
            None => {
                answered_batch.remove();
                queue.requeue(tx_hash);
            }
        }
    }

    /// Closes the open step, and returns its batch, now answered at `head_hash`. `None`, and
    /// nothing changes, if the open step is not that of `tx_hash` at `head_hash`.
    fn answer_open_step(
        &mut self,
        tx_hash: TxHash,
        head_hash: BlockHash,
    ) -> Option<OccupiedEntry<'_, Nonce, KeptBatch>> {
        let step = self
            .open_step
            .take_if(|step| step.tx_hash == tx_hash && step.head_hash == head_hash)?;
        let Entry::Occupied(mut batch) = self.kept_batches.entry(step.nonce) else {
            unreachable!("a batch is kept until its open step is answered");
        };
        batch.get_mut().answered_at = Some(head_hash);
        Some(batch)
    }

    /// A transaction with `nonce` that pays each of `addresses`, which are in ascending order.
    fn sign_batch(&self, addresses: &[Address], nonce: Nonce) -> KeptBatch {
        let transfers = addresses
            .iter()
            .map(|&recipient| Transfer {
                recipient,
                amount: PAYOUT,
            })
            .collect();
        let body = TxBody {
            version: TransactionVersion::V1,
            sender: self.key.address(),
            nonce,
            price: self.price,
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).expect("the initial transfer row"),
                token_id: TokenId::Strk,
                transfers: Transfers::new(transfers)
                    .expect("a batch of the queue has at most one transfer per recipient slot"),
            },
            metadata: None,
        };
        let tx_hash = body.tx_hash(self.chain_id);
        let owner = self.key.authorize_tx(&tx_hash);
        KeptBatch {
            transaction: Arc::new(Transaction {
                body,
                authorization: RoleLists::from_single_signers(Some(owner), None),
            }),
            tx_hash,
            answered_at: None,
            is_offered_again: false,
        }
    }
}

/// A step given to the caller, which awaits its answer.
struct OpenStep {
    tx_hash: TxHash,
    nonce: Nonce,
    head_hash: BlockHash,
}

/// A signed batch that a reorg may still take off the chain.
struct KeptBatch {
    transaction: Arc<Transaction>,
    tx_hash: TxHash,
    /// The last head at which its step was answered. The account's nonce is the same at one
    /// head, so a batch has one step there.
    answered_at: Option<BlockHash>,
    /// Whether it was offered more than once, so that a node may have it whatever it answers.
    is_offered_again: bool,
}

#[cfg(test)]
#[path = "payer_test.rs"]
mod payer_test;

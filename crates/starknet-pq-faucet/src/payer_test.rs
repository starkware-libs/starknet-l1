use std::collections::{HashMap, HashSet};
use std::iter::repeat;
use std::sync::Arc;

use proptest::prelude::*;
use proptest::sample::Index;
use starknet_pq_ledger_core::{
    Action, Address, BlockHash, ChainId, Digest, Encode, GasPrice, Nonce, SignatureScheme,
    SigningKey, TokenId, Transaction, TransactionVersion, Transfer, Transfers, TripletIndex,
    TxBody, TxHash,
};

use crate::payer::FINAL_DEPTH;
use crate::{
    FaucetHead, NextStep, PAYOUT, PAYOUT_INTERVAL_SECS, Payer, PayoutQueue, PayoutState,
    SubmitAnswer,
};

const CHAIN_ID: ChainId = ChainId::from_static("DEV_7");
const PRICE: GasPrice = GasPrice(3);

/// Addresses order as their numbers do.
fn address(number: u16) -> Address {
    let mut bytes = [0; 32];
    bytes[..2].copy_from_slice(&number.to_be_bytes());
    Address::from(bytes)
}

fn block_hash(number: u64) -> BlockHash {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&number.to_be_bytes());
    BlockHash(Digest(bytes))
}

fn head(block: u64, nonce: u64) -> FaucetHead {
    FaucetHead {
        hash: block_hash(block),
        nonce: Nonce(nonce),
    }
}

/// A payer with the scheme that signs fastest, and its queue with a payout for each of `numbers`.
fn payer_and_queue(numbers: impl IntoIterator<Item = u16>) -> (Payer, PayoutQueue) {
    let key = SigningKey::from_seed(SignatureScheme::SlhBlake2s128f, &[7; 48]).unwrap();
    let mut queue = PayoutQueue::new(key.address());
    for number in numbers {
        assert_eq!(queue.request(address(number), 0), Ok(PayoutState::Queued));
    }
    (Payer::new(key, CHAIN_ID, PRICE), queue)
}

fn next_submission(
    payer: &mut Payer,
    head: FaucetHead,
    queue: &mut PayoutQueue,
) -> Arc<Transaction> {
    match payer.next_step(head, queue) {
        NextStep::Submit(transaction) => transaction,
        step => panic!("expected a submission, got {step:?}"),
    }
}

/// Takes the check of `transaction` at `head` and answers it.
fn check(
    payer: &mut Payer,
    transaction: &Transaction,
    depth: Option<u64>,
    head: FaucetHead,
    queue: &mut PayoutQueue,
) {
    assert_eq!(
        payer.next_step(head, queue),
        NextStep::CheckInclusion {
            tx_hash: transaction.tx_hash(CHAIN_ID),
        }
    );
    payer.record_inclusion_answer(transaction.tx_hash(CHAIN_ID), depth, head.hash, queue);
}

/// Answers a submission of `transaction` at the head `block`.
fn answer(
    payer: &mut Payer,
    transaction: &Transaction,
    answer: SubmitAnswer,
    block: u64,
    queue: &mut PayoutQueue,
) {
    payer.record_submit_answer(
        transaction.tx_hash(CHAIN_ID),
        answer,
        block_hash(block),
        queue,
    );
}

fn sent(transaction: &Transaction) -> Option<PayoutState> {
    Some(PayoutState::Sent {
        tx_hash: transaction.tx_hash(CHAIN_ID),
        nonce: transaction.nonce(),
    })
}

fn included(transaction: &Transaction) -> Option<PayoutState> {
    Some(PayoutState::Included {
        tx_hash: transaction.tx_hash(CHAIN_ID),
        nonce: transaction.nonce(),
    })
}

#[test]
fn one_transaction_per_block() {
    let (mut payer, mut queue) = payer_and_queue(1..=17);

    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    let first_transfers = (1..=16)
        .map(|number| Transfer {
            recipient: address(number),
            amount: PAYOUT,
        })
        .collect();
    let sender = SigningKey::from_seed(SignatureScheme::SlhBlake2s128f, &[7; 48])
        .unwrap()
        .address();
    assert_eq!(
        first.body,
        TxBody {
            version: TransactionVersion::V1,
            sender,
            nonce: Nonce(0),
            price: PRICE,
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                token_id: TokenId::Strk,
                transfers: Transfers::new(first_transfers).unwrap(),
            },
            metadata: None,
        }
    );
    let authorization = first.sole_signature().unwrap();
    assert_eq!(authorization.public_key().address(), sender);
    assert!(authorization.is_valid_signature(&first.tx_hash(CHAIN_ID)));
    assert_eq!(queue.state(&address(16)), sent(&first));
    answer(&mut payer, &first, SubmitAnswer::Accepted, 1, &mut queue);
    assert_eq!(payer.next_step(head(1, 0), &mut queue), NextStep::Wait);
    assert_eq!(queue.state(&address(17)), Some(PayoutState::Queued));

    check(&mut payer, &first, Some(1), head(2, 1), &mut queue);
    assert_eq!(queue.state(&address(16)), included(&first));
    let second = next_submission(&mut payer, head(2, 1), &mut queue);
    assert_eq!(second.nonce(), Nonce(1));
    assert_eq!(paid_addresses(&second), [address(17)]);
}

#[test]
fn a_reorg_resends_the_same_bytes() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    answer(&mut payer, &first, SubmitAnswer::Accepted, 1, &mut queue);
    check(&mut payer, &first, Some(1), head(2, 1), &mut queue);
    assert_eq!(queue.request(address(2), 0), Ok(PayoutState::Queued));

    let resent = next_submission(&mut payer, head(3, 0), &mut queue);

    assert_eq!(resent.encode(), first.encode());
    assert_eq!(queue.state(&address(1)), sent(&first));
    assert_eq!(queue.state(&address(2)), Some(PayoutState::Queued));
}

#[test]
fn an_unconfirmed_submission_is_never_signed_again() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    for block in 1..4 {
        answer(
            &mut payer,
            &first,
            SubmitAnswer::Unconfirmed,
            block,
            &mut queue,
        );
        assert_eq!(payer.next_step(head(block, 0), &mut queue), NextStep::Wait);
        queue
            .request(address(1 + u16::try_from(block).unwrap()), 0)
            .unwrap();

        let resent = next_submission(&mut payer, head(block + 1, 0), &mut queue);
        assert_eq!(resent, first);
    }
}

#[test]
fn a_submission_without_an_answer_is_offered_again() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    queue.request(address(2), 0).unwrap();

    assert_eq!(next_submission(&mut payer, head(1, 0), &mut queue), first);
    assert_eq!(next_submission(&mut payer, head(2, 0), &mut queue), first);

    // The node had it: the nonce passes it, and it is checked like any other.
    check(&mut payer, &first, Some(1), head(3, 1), &mut queue);
    assert_eq!(queue.state(&address(1)), included(&first));
}

#[test]
fn a_new_head_at_the_same_height_is_checked_again() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    check(&mut payer, &first, Some(1), head(2, 1), &mut queue);
    assert_eq!(payer.next_step(head(2, 1), &mut queue), NextStep::Wait);

    // Another block 2, which another transaction of the account is in.
    check(&mut payer, &first, None, head(3, 1), &mut queue);
    let second = next_submission(&mut payer, head(3, 1), &mut queue);
    assert_eq!(second.nonce(), Nonce(1));
    assert_eq!(paid_addresses(&second), [address(1)]);
}

#[test]
fn a_check_without_an_answer_is_offered_again() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    let step = payer.next_step(head(2, 1), &mut queue);

    assert_eq!(payer.next_step(head(2, 1), &mut queue), step);
    check(&mut payer, &first, Some(1), head(2, 1), &mut queue);
}

#[test]
fn a_refused_new_batch_is_queued_again_and_waits_for_the_next_head() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);

    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);

    assert_eq!(queue.state(&address(1)), Some(PayoutState::Queued));
    assert_eq!(payer.next_step(head(1, 0), &mut queue), NextStep::Wait);
    queue.request(address(2), 0).unwrap();
    let second = next_submission(&mut payer, head(2, 0), &mut queue);
    assert_eq!(paid_addresses(&second), [address(1), address(2)]);
}

#[test]
fn a_refused_resend_is_kept() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    // Offered again without an answer: the node may have had it the first time.
    assert_eq!(next_submission(&mut payer, head(1, 0), &mut queue), first);

    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);

    assert_eq!(queue.state(&address(1)), sent(&first));
    assert_eq!(payer.next_step(head(1, 0), &mut queue), NextStep::Wait);
    assert_eq!(next_submission(&mut payer, head(2, 0), &mut queue), first);
}

#[test]
fn a_batch_whose_nonce_was_taken_is_queued_again() {
    let (mut payer, mut queue) = payer_and_queue(1..=17);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);

    check(&mut payer, &first, None, head(2, 1), &mut queue);

    let second = next_submission(&mut payer, head(2, 1), &mut queue);
    assert_eq!(second.nonce(), Nonce(1));
    assert_eq!(paid_addresses(&second), paid_addresses(&first));
}

#[test]
fn a_batch_is_forgotten_at_depth_100() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);

    check(&mut payer, &first, Some(99), head(2, 1), &mut queue);
    assert_eq!(payer.next_step(head(2, 1), &mut queue), NextStep::Wait);
    check(&mut payer, &first, Some(100), head(3, 1), &mut queue);

    assert_eq!(payer.next_step(head(4, 1), &mut queue), NextStep::Wait);
    assert!(payer.kept_batches.is_empty());
    assert_eq!(queue.state(&address(1)), included(&first));
}

#[test]
fn a_batch_first_seen_deep_in_the_chain_is_included() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);

    check(&mut payer, &first, Some(100), head(2, 1), &mut queue);

    assert_eq!(queue.state(&address(1)), included(&first));
}

#[test]
fn a_reorg_marks_every_batch_it_removed() {
    let (mut payer, mut queue) = payer_and_queue(1..=17);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    check(&mut payer, &first, Some(1), head(2, 1), &mut queue);
    let second = next_submission(&mut payer, head(2, 1), &mut queue);
    check(&mut payer, &first, Some(2), head(3, 2), &mut queue);
    check(&mut payer, &second, Some(1), head(3, 2), &mut queue);
    assert_eq!(queue.state(&address(1)), included(&first));
    assert_eq!(queue.state(&address(17)), included(&second));

    let resent = next_submission(&mut payer, head(4, 0), &mut queue);

    assert_eq!(resent, first);
    assert_eq!(queue.state(&address(1)), sent(&first));
    assert_eq!(queue.state(&address(17)), sent(&second));
}

#[test]
fn an_answer_after_the_batch_was_forgotten_changes_nothing() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    check(&mut payer, &first, Some(100), head(2, 1), &mut queue);
    assert!(payer.kept_batches.is_empty());

    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);

    assert_eq!(queue.state(&address(1)), included(&first));
    assert_eq!(payer.next_step(head(2, 1), &mut queue), NextStep::Wait);
}

#[test]
fn a_second_refusal_leaves_the_next_batch_at_the_nonce() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);
    queue.request(address(2), 0).unwrap();
    let second = next_submission(&mut payer, head(2, 0), &mut queue);
    assert_eq!(second.nonce(), first.nonce());

    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);

    assert_eq!(queue.state(&address(1)), sent(&second));
    assert_eq!(queue.state(&address(2)), sent(&second));
    assert_eq!(next_submission(&mut payer, head(2, 0), &mut queue), second);
}

#[test]
fn a_late_refusal_of_a_batch_offered_again_keeps_it() {
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 0), &mut queue);
    assert_eq!(next_submission(&mut payer, head(2, 0), &mut queue), first);

    answer(&mut payer, &first, SubmitAnswer::Refused, 1, &mut queue);

    assert_eq!(queue.state(&address(1)), sent(&first));
    // The step at the newer head is still open.
    assert_eq!(next_submission(&mut payer, head(2, 0), &mut queue), first);
}

#[test]
fn a_late_check_from_an_older_head_is_ignored() {
    for late_depth in [None, Some(100)] {
        let (mut payer, mut queue) = payer_and_queue([1]);
        let first = next_submission(&mut payer, head(1, 0), &mut queue);
        let first_hash = first.tx_hash(CHAIN_ID);
        let step = NextStep::CheckInclusion {
            tx_hash: first_hash,
        };
        assert_eq!(payer.next_step(head(2, 1), &mut queue), step);
        assert_eq!(payer.next_step(head(3, 1), &mut queue), step);

        payer.record_inclusion_answer(first_hash, late_depth, block_hash(2), &mut queue);

        assert_eq!(queue.state(&address(1)), sent(&first));
        check(&mut payer, &first, Some(1), head(3, 1), &mut queue);
        assert_eq!(queue.state(&address(1)), included(&first));
    }
}

#[test]
fn a_late_check_is_ignored_while_the_payer_waits() {
    // Another transaction has nonce 0, and the batch nonce 1.
    let (mut payer, mut queue) = payer_and_queue([1]);
    let first = next_submission(&mut payer, head(1, 1), &mut queue);
    let first_hash = first.tx_hash(CHAIN_ID);
    assert_eq!(
        payer.next_step(head(2, 2), &mut queue),
        NextStep::CheckInclusion {
            tx_hash: first_hash
        }
    );
    // A reorg frees both nonces, and the batch is valid again after one at nonce 0.
    assert_eq!(payer.next_step(head(3, 0), &mut queue), NextStep::Wait);

    payer.record_inclusion_answer(first_hash, None, block_hash(2), &mut queue);

    assert_eq!(queue.state(&address(1)), sent(&first));
}

fn paid_addresses(transaction: &Transaction) -> Vec<Address> {
    let Action::Transfer { transfers, .. } = &transaction.body.action else {
        panic!("the payer only makes transfers");
    };
    transfers
        .as_slice()
        .iter()
        .map(|transfer| transfer.recipient)
        .collect()
}

/// What becomes of one step the payer gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// The node does what was asked and says so.
    Done,
    /// The node takes the transaction, and its answer does not say so.
    TakenUnconfirmed,
    /// The transaction does not reach the node, and the caller cannot tell.
    LostUnconfirmed,
    /// The node takes the transaction, and no answer comes.
    TakenUnanswered,
    /// Nothing reaches the node, and no answer comes.
    LostUnanswered,
    /// The node does not take this copy of the transaction.
    Refused,
    /// The same, and its answer is late.
    RefusedUnanswered,
}

/// An answer to one step, which may reach the payer late, twice or never.
#[derive(Clone, Copy)]
enum PastAnswer {
    Submitted {
        tx_hash: TxHash,
        answer: SubmitAnswer,
        head_hash: BlockHash,
    },
    Checked {
        tx_hash: TxHash,
        depth: Option<u64>,
        head_hash: BlockHash,
    },
}

#[derive(Clone, Debug)]
enum Step {
    Request(u16),
    /// A day passes, and addresses may ask again.
    NextDay,
    /// The caller follows the payer at the head, until an answer is missing or it waits.
    Poll(Vec<Fate>),
    /// The answer to a step given at any time reaches the payer, whether or not it did before.
    RepeatAnswer(Index),
    /// `num_empty_blocks` blocks, then one with up to `num_transactions` of those the node has
    /// had, at any time.
    Mine {
        num_empty_blocks: usize,
        num_transactions: usize,
        choice: Index,
    },
    /// The last `depth` blocks are replaced by as many empty ones and one as in `Mine`.
    Reorg {
        depth: usize,
        num_transactions: usize,
        choice: Index,
    },
    /// A transaction that is not the payer's takes the account's nonce, and no reorg gives it
    /// back.
    TakeNonce,
}

fn step() -> impl Strategy<Value = Step> {
    let fate = prop_oneof![
        4 => Just(Fate::Done),
        1 => Just(Fate::TakenUnconfirmed),
        1 => Just(Fate::LostUnconfirmed),
        1 => Just(Fate::TakenUnanswered),
        1 => Just(Fate::LostUnanswered),
        2 => Just(Fate::Refused),
        1 => Just(Fate::RefusedUnanswered),
    ];
    let num_empty_blocks = prop_oneof![4 => Just(0_usize), 1 => 0..120_usize];
    let depth = prop_oneof![3 => 1..4_usize, 1 => 1..100_usize];
    prop_oneof![
        6 => (1..40_u16).prop_map(Step::Request),
        1 => Just(Step::NextDay),
        8 => prop::collection::vec(fate, 1..5).prop_map(Step::Poll),
        3 => any::<Index>().prop_map(Step::RepeatAnswer),
        4 => (num_empty_blocks, 0..3_usize, any::<Index>()).prop_map(
            |(num_empty_blocks, num_transactions, choice)| Step::Mine {
                num_empty_blocks,
                num_transactions,
                choice,
            }
        ),
        3 => (depth, 0..3_usize, any::<Index>()).prop_map(
            |(depth, num_transactions, choice)| Step::Reorg {
                depth,
                num_transactions,
                choice,
            }
        ),
        1 => Just(Step::TakeNonce),
    ]
}

struct ModelBlock {
    hash: BlockHash,
    /// The account's transactions, in nonce order; `None` for one that is not the payer's.
    transactions: Vec<Option<Arc<Transaction>>>,
}

/// The chain as the faucet's account sees it, with every transaction a node ever took.
struct ModelChain {
    blocks: Vec<ModelBlock>,
    num_blocks_ever: u64,
    /// The first blocks, which no reorg replaces.
    num_permanent_blocks: usize,
    taken_transactions: Vec<Arc<Transaction>>,
}

impl ModelChain {
    fn new() -> Self {
        let mut chain = Self {
            blocks: Vec::new(),
            num_blocks_ever: 0,
            num_permanent_blocks: 1,
            taken_transactions: Vec::new(),
        };
        chain.push_block(Vec::new());
        chain
    }

    fn head(&self) -> FaucetHead {
        let num_transactions: usize = self
            .blocks
            .iter()
            .map(|block| block.transactions.len())
            .sum();
        FaucetHead {
            hash: self.blocks.last().unwrap().hash,
            nonce: Nonce(u64::try_from(num_transactions).unwrap()),
        }
    }

    fn push_block(&mut self, transactions: Vec<Option<Arc<Transaction>>>) {
        self.num_blocks_ever += 1;
        self.blocks.push(ModelBlock {
            hash: block_hash(self.num_blocks_ever),
            transactions,
        });
    }

    fn mine(&mut self, num_empty_blocks: usize, num_transactions: usize, choice: Index) {
        for _ in 0..num_empty_blocks {
            self.push_block(Vec::new());
        }
        let first_nonce = self.head().nonce.0;
        let mut transactions = Vec::new();
        for nonce in (first_nonce..).take(num_transactions) {
            let valid_transactions: Vec<_> = self
                .taken_transactions
                .iter()
                .filter(|transaction| transaction.nonce() == Nonce(nonce))
                .collect();
            if valid_transactions.is_empty() {
                break;
            }
            let chosen = valid_transactions[choice.index(valid_transactions.len())];
            transactions.push(Some(Arc::clone(chosen)));
        }
        self.push_block(transactions);
    }

    /// The blocks from the one that has `tx_hash` through the head, as the node counts them.
    fn depth(&self, tx_hash: TxHash) -> Option<u64> {
        self.blocks
            .iter()
            .rev()
            .position(|block| {
                block
                    .transactions
                    .iter()
                    .flatten()
                    .any(|transaction| transaction.tx_hash(CHAIN_ID) == tx_hash)
            })
            .map(|num_blocks_above| u64::try_from(num_blocks_above).unwrap() + 1)
    }

    fn num_payments(&self) -> HashMap<Address, usize> {
        let mut num_payments = HashMap::new();
        for transaction in self
            .blocks
            .iter()
            .flat_map(|block| block.transactions.iter().flatten())
        {
            for address in paid_addresses(transaction) {
                *num_payments.entry(address).or_default() += 1;
            }
        }
        num_payments
    }
}

/// The payer, its queue and the caller between them and the node.
struct Caller {
    payer: Payer,
    queue: PayoutQueue,
    /// The head last polled, and whether each step answered there is a submission, with its hash.
    polled_head: Option<BlockHash>,
    answered_steps: HashSet<(bool, TxHash)>,
    past_answers: Vec<PastAnswer>,
}

impl Caller {
    fn new() -> Self {
        let (payer, queue) = payer_and_queue([]);
        Self {
            payer,
            queue,
            polled_head: None,
            answered_steps: HashSet::new(),
            past_answers: Vec::new(),
        }
    }

    /// Follows the payer at the head of `chain`: each step meets the next of `fates`, and once
    /// they run out, or an answer does not come, the caller has lost the node.
    fn poll(
        &mut self,
        chain: &mut ModelChain,
        fates: impl IntoIterator<Item = Fate>,
    ) -> Result<(), TestCaseError> {
        let head = chain.head();
        if self.polled_head != Some(head.hash) {
            self.polled_head = Some(head.hash);
            self.answered_steps.clear();
        }
        for fate in fates {
            let (step_id, answer) = match self.payer.next_step(head, &mut self.queue) {
                NextStep::Wait => return Ok(()),
                NextStep::Submit(transaction) => {
                    prop_assert_eq!(transaction.nonce(), head.nonce);
                    let tx_hash = transaction.tx_hash(CHAIN_ID);
                    let (is_taken, answer) = match fate {
                        Fate::Done | Fate::TakenUnanswered => (true, SubmitAnswer::Accepted),
                        Fate::TakenUnconfirmed => (true, SubmitAnswer::Unconfirmed),
                        Fate::LostUnconfirmed | Fate::LostUnanswered => {
                            (false, SubmitAnswer::Unconfirmed)
                        }
                        Fate::Refused | Fate::RefusedUnanswered => (false, SubmitAnswer::Refused),
                    };
                    if is_taken {
                        chain.taken_transactions.push(transaction);
                    }
                    let answer = PastAnswer::Submitted {
                        tx_hash,
                        answer,
                        head_hash: head.hash,
                    };
                    ((true, tx_hash), answer)
                }
                NextStep::CheckInclusion { tx_hash } => {
                    let answer = PastAnswer::Checked {
                        tx_hash,
                        depth: chain.depth(tx_hash),
                        head_hash: head.hash,
                    };
                    ((false, tx_hash), answer)
                }
            };
            // This also bounds the steps of one head.
            prop_assert!(
                !self.answered_steps.contains(&step_id),
                "{step_id:?} was answered at this head"
            );
            self.past_answers.push(answer);
            if matches!(
                fate,
                Fate::TakenUnanswered | Fate::LostUnanswered | Fate::RefusedUnanswered
            ) {
                return Ok(());
            }
            self.answered_steps.insert(step_id);
            self.deliver(answer);
        }
        Ok(())
    }

    /// Those of the addresses in `num_accepted` whose payout is included.
    fn included_addresses(&self, num_accepted: &HashMap<Address, usize>) -> HashSet<Address> {
        num_accepted
            .keys()
            .copied()
            .filter(|address| {
                matches!(
                    self.queue.state(address),
                    Some(PayoutState::Included { .. })
                )
            })
            .collect()
    }

    fn deliver(&mut self, answer: PastAnswer) {
        match answer {
            PastAnswer::Submitted {
                tx_hash,
                answer,
                head_hash,
            } => self
                .payer
                .record_submit_answer(tx_hash, answer, head_hash, &mut self.queue),
            PastAnswer::Checked {
                tx_hash,
                depth,
                head_hash,
            } => self
                .payer
                .record_inclusion_answer(tx_hash, depth, head_hash, &mut self.queue),
        }
    }
}

/// No address is paid more often than its requests were accepted.
fn check_not_overpaid(
    chain: &ModelChain,
    num_accepted: &HashMap<Address, usize>,
) -> Result<(), TestCaseError> {
    for (address, num_payments) in chain.num_payments() {
        prop_assert!(
            num_payments <= num_accepted[&address],
            "{address:?} is paid {num_payments} times"
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn every_accepted_request_is_paid_exactly_once(
        steps in prop::collection::vec(step(), 1..60),
        settling_choice in any::<Index>(),
    ) {
        let mut caller = Caller::new();
        let mut chain = ModelChain::new();
        let mut num_accepted: HashMap<Address, usize> = HashMap::new();
        let mut now_secs = 0;
        let mut dropped_addresses = HashSet::new();
        for step in steps {
            match step {
                Step::Request(number) => {
                    let address = address(number);
                    let state_before = caller.queue.state(&address);
                    let included_before = caller.included_addresses(&num_accepted);
                    let answer = caller.queue.request(address, now_secs);
                    if answer == Ok(PayoutState::Queued)
                        && state_before != Some(PayoutState::Queued)
                    {
                        *num_accepted.entry(address).or_default() += 1;
                    }
                    let included_after = caller.included_addresses(&num_accepted);
                    dropped_addresses.extend(included_before.difference(&included_after).copied());
                }
                Step::NextDay => now_secs += PAYOUT_INTERVAL_SECS,
                Step::Poll(fates) => caller.poll(&mut chain, fates)?,
                Step::RepeatAnswer(index) => if !caller.past_answers.is_empty() {
                    caller.deliver(*index.get(&caller.past_answers));
                },
                Step::Mine { num_empty_blocks, num_transactions, choice } => {
                    chain.mine(num_empty_blocks, num_transactions, choice);
                }
                Step::Reorg { depth, num_transactions, choice } => {
                    let depth = depth.min(chain.blocks.len() - chain.num_permanent_blocks);
                    if depth > 0 {
                        chain.blocks.truncate(chain.blocks.len() - depth);
                        chain.mine(depth, num_transactions, choice);
                    }
                }
                Step::TakeNonce => {
                    chain.push_block(vec![None]);
                    chain.num_permanent_blocks = chain.blocks.len();
                }
            }
            check_not_overpaid(&chain, &num_accepted)?;
        }

        // The node answers again, and the last transaction gets `FINAL_DEPTH` deep.
        for _ in 0..FINAL_DEPTH + 60 {
            caller.poll(&mut chain, repeat(Fate::Done))?;
            chain.mine(0, usize::MAX, settling_choice);
        }
        prop_assert!(caller.payer.kept_batches.is_empty());
        check_not_overpaid(&chain, &num_accepted)?;
        // The queue drops an included payout a day old. It is lost if a reorg then removes its
        // transaction and another one takes the nonce, as `PayoutQueue::requeue` says.
        let is_a_nonce_taken = chain.num_permanent_blocks > 1;
        let mut num_payments = chain.num_payments();
        if is_a_nonce_taken {
            num_payments.retain(|address, _| !dropped_addresses.contains(address));
            num_accepted.retain(|address, _| !dropped_addresses.contains(address));
        }
        prop_assert_eq!(num_payments, num_accepted);
    }
}

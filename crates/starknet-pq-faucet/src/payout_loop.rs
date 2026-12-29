use core::convert::Infallible;
use core::fmt;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;

use starknet_pq_ledger_core::{
    Action, Address, Amount, BlockHash, Transaction, TxHash, UNIT_DECIMALS, to_prefixed_hex,
};
use tokio::sync::{Mutex, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{info, warn};

use crate::payout_desk::PayoutDesk;
use crate::{
    FaucetAccount, FaucetHead, NextStep, NodeCallError, NodeClient, NodeNetwork, SubmitAnswer,
};

/// How often the faucet reads its account, and with it the node's head.
const ROUND_INTERVAL: Duration = Duration::from_secs(1);
/// The balance below which the faucet asks to be funded: 10,000 STRK, about a thousand
/// payouts.
const LOW_BALANCE: Amount = Amount(10_000 * 10_u128.pow(UNIT_DECIMALS));

/// Pays the desk's payouts through the node: it does each step of the payer and passes the answer
/// on, one at a time.
pub(crate) struct PayoutLoop {
    node: NodeClient,
    /// The network as it was when the faucet started, which its transactions are signed for.
    network: NodeNetwork,
    faucet: Address,
    desk: Arc<Mutex<PayoutDesk>>,
    /// When a call to the node last gave a result.
    last_answer: watch::Sender<Instant>,
    /// The last head at which the node was found on the chain of `network`.
    checked_head: Option<BlockHash>,
    /// How many payouts each submitted transaction carries, until the chain has it or the payer
    /// gives it up. For the logs alone.
    num_payouts_in_flight: HashMap<TxHash, usize>,
    /// Whether the last round's reads failed, or the last balance read was low: each is logged
    /// when it begins.
    is_node_failing: bool,
    is_balance_low: bool,
}

impl PayoutLoop {
    /// The loop that pays the payouts of `desk` from the account `faucet` through `node`, which
    /// was on `network` when the faucet started. It sends the time of each result to
    /// `last_answer`.
    pub(crate) fn new(
        node: NodeClient,
        network: NodeNetwork,
        faucet: Address,
        desk: Arc<Mutex<PayoutDesk>>,
        last_answer: watch::Sender<Instant>,
    ) -> Self {
        Self {
            node,
            network,
            faucet,
            desk,
            last_answer,
            checked_head: None,
            num_payouts_in_flight: HashMap::new(),
            is_node_failing: false,
            is_balance_low: false,
        }
    }

    /// Runs a [`round`](Self::round) every second for as long as it is polled.
    ///
    /// # Errors
    ///
    /// See [`PayoutLoopError`].
    pub(crate) async fn run(mut self) -> Result<Infallible, PayoutLoopError> {
        let mut ticker = tokio::time::interval(ROUND_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            self.round().await?;
        }
    }

    /// One pass over the payer's steps at the node's head. A read without an answer ends it, and
    /// what is left waits for the next round, which reads the head again.
    async fn round(&mut self) -> Result<(), PayoutLoopError> {
        match self.do_steps().await {
            Ok(()) => self.is_node_failing = false,
            Err(RoundFailure::Read(error)) if error.is_head_moved() => {}
            Err(RoundFailure::Read(error)) => {
                if !self.is_node_failing {
                    warn!(target: "faucet", %error, "the node does not answer: payouts wait");
                }
                self.is_node_failing = true;
            }
            Err(RoundFailure::Stop(error)) => return Err(error),
        }
        Ok(())
    }

    /// Reads the head and does the payer's steps there until one submits a transaction or none is
    /// left.
    async fn do_steps(&mut self) -> Result<(), RoundFailure> {
        let account = self.node.account(&self.faucet).await;
        let FaucetAccount { head, balance } = self.note_result(account)?;
        if self.checked_head != Some(head.hash) {
            let network = self.node.network().await;
            let network = self.note_result(network)?;
            if network.chain_id != self.network.chain_id
                || network.genesis_hash != self.network.genesis_hash
            {
                return Err(RoundFailure::Stop(PayoutLoopError::OtherChain));
            }
            self.checked_head = Some(head.hash);
        }
        self.log_low_balance(balance);
        loop {
            match self.next_step(head).await {
                NextStep::Wait => return Ok(()),
                NextStep::Submit(transaction) => {
                    self.submit(&transaction, head.hash).await;
                    return Ok(());
                }
                NextStep::CheckInclusion { tx_hash } => {
                    let depth = self.node.inclusion_depth(tx_hash, head.hash).await;
                    let depth = self.note_result(depth)?;
                    self.pass_on_inclusion(tx_hash, depth, head.hash).await;
                }
            }
        }
    }

    /// The payer's next step. It may sign, which keeps a thread busy, so it runs beside the async
    /// tasks. The requests that arrive meanwhile wait for the desk.
    async fn next_step(&self, head: FaucetHead) -> NextStep {
        let desk = Arc::clone(&self.desk);
        match tokio::task::spawn_blocking(move || desk.blocking_lock().next_step(head)).await {
            Ok(step) => step,
            // The panic goes on here and ends the process. A blocking task is not cancelled once it
            // runs, so there is no other error.
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Submits `transaction` at the head `head` and passes the answer on.
    async fn submit(&mut self, transaction: &Transaction, head: BlockHash) {
        let tx_hash = transaction.tx_hash(self.network.chain_id);
        let count = num_payouts(transaction);
        let hash = to_prefixed_hex(tx_hash.as_bytes());
        let submitted = self.node.submit(transaction, tx_hash).await;
        let answer = match self.note_result(submitted) {
            Ok(()) => {
                info!(target: "faucet", %hash, count, "payouts sent");
                SubmitAnswer::Accepted
            }
            Err(error) => {
                let answer = error.submit_answer();
                let message = if answer == SubmitAnswer::Refused {
                    "the node refuses the payouts' transaction: every payout waits"
                } else {
                    "the payouts' transaction may not have reached the node"
                };
                warn!(target: "faucet", %hash, count, %error, "{message}");
                answer
            }
        };
        // A refused transaction that is in flight already stays so: the payer keeps it.
        if answer != SubmitAnswer::Refused {
            self.num_payouts_in_flight.insert(tx_hash, count);
        }
        self.desk
            .lock()
            .await
            .record_submit_answer(tx_hash, answer, head);
    }

    /// Passes on that the chain of the head `head` has the transaction `tx_hash` at `depth`, or
    /// does not have it.
    async fn pass_on_inclusion(&mut self, tx_hash: TxHash, depth: Option<u64>, head: BlockHash) {
        // Logged once per inclusion: a reorg that takes it back submits the transaction again.
        if let Some(count) = self.num_payouts_in_flight.remove(&tx_hash) {
            let hash = to_prefixed_hex(tx_hash.as_bytes());
            if depth.is_some() {
                info!(target: "faucet", %hash, count, "payouts included");
            } else {
                warn!(
                    target: "faucet", %hash, count,
                    "another transaction took the nonce: the payouts are queued again"
                );
            }
        }
        self.desk
            .lock()
            .await
            .record_inclusion_answer(tx_hash, depth, head);
    }

    /// Passes on what a call to the node gave, after it tells the health check of a result. Each
    /// call does, since a round makes one per kept batch and may take long. An error tells it
    /// nothing: no payout gets through a node that answers with errors alone.
    fn note_result<T>(&self, result: Result<T, NodeCallError>) -> Result<T, NodeCallError> {
        if result.is_ok() {
            self.last_answer.send_replace(Instant::now());
        }
        result
    }

    /// Logs that `balance` is low, unless the one before was too.
    fn log_low_balance(&mut self, balance: Amount) {
        let is_low = balance < LOW_BALANCE;
        if is_low && !self.is_balance_low {
            warn!(target: "faucet", balance = balance.0, "the faucet's account needs funds");
        }
        self.is_balance_low = is_low;
    }
}

/// How many payouts a transaction of the payer carries.
fn num_payouts(transaction: &Transaction) -> usize {
    let Action::Transfer { transfers, .. } = &transaction.body.action else {
        unreachable!("the payer signs transfers alone");
    };
    transfers.len()
}

/// Why a round ends before the payer's steps are done.
enum RoundFailure {
    /// The node did not answer a read. The next round tries again.
    Read(NodeCallError),
    /// The loop ends.
    Stop(PayoutLoopError),
}

impl From<NodeCallError> for RoundFailure {
    fn from(error: NodeCallError) -> Self {
        Self::Read(error)
    }
}

/// Why the loop ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayoutLoopError {
    /// The node is on another chain than when the faucet started: what the faucet holds of its
    /// payouts is not true there.
    OtherChain,
}

impl fmt::Display for PayoutLoopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherChain => {
                formatter.write_str("the node is on another chain than when the faucet started")
            }
        }
    }
}

impl std::error::Error for PayoutLoopError {}

#[cfg(test)]
#[path = "payout_loop_test.rs"]
mod payout_loop_test;

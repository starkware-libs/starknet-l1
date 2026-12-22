//! The task of a miner that is given its work: it asks a producer for work with
//! `createauxblock` every [`POLL_INTERVAL`], gives the answer's work to a [`HashingPool`], and
//! hands each proof the pool finds to the producer with `submitauxblock`, as the AuxPoW's
//! encoding, which is the AuxPoW bytes the call takes. After a proof is handed in it asks
//! for work at once, since an accepted block changes the work.
//!
//! A call that fails, or does not answer within [`CALL_TIMEOUT`], is logged and counted,
//! and not made again: the next poll is. Until a first answer the threads are idle; after
//! one they stay on the last work answered, through failed polls and while a proof is handed
//! in.

use core::fmt;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use starknet_pq_primitives::{Address, Encode as _};
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{debug, info, warn};

use crate::aux_block::AuxBlock;
use crate::aux_rpc_client::{AuxRpcClient, AuxRpcError};
use crate::hashing_pool::{FoundProof, HashingPool};
use crate::hashing_thread::AuxWork;

/// How often a miner asks its producer for work.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How long a miner waits for the answer to one call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Answers remembered, the latest last: a proof is handed in for a block of one of them. A
/// thread takes up new work within a batch, so a proof that is handed in as it is found is
/// for one of the last answers. A proof that waited behind others is handed in after the polls that follow
/// theirs, and is for none of them once those polls gave this many other answers.
const NUM_ANSWERS_REMEMBERED: usize = 8;

/// What the task asks and waits with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetcherConfig {
    /// The address the producer's candidates pay.
    pub reward_address: Address,
    /// The time from one poll to the next, above zero; [`POLL_INTERVAL`] outside tests.
    pub poll_interval: Duration,
    /// The longest wait for the answer to one call, above zero; [`CALL_TIMEOUT`] outside
    /// tests.
    pub call_timeout: Duration,
}

impl FetcherConfig {
    /// The config of a miner paid at `reward_address`.
    pub const fn new(reward_address: Address) -> Self {
        Self {
            reward_address,
            poll_interval: POLL_INTERVAL,
            call_timeout: CALL_TIMEOUT,
        }
    }
}

/// Why a config starts no task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetcherConfigError {
    /// The config's `poll_interval` is zero: the polls would not be apart.
    ZeroPollInterval,
    /// The config's `call_timeout` is zero: no call would be answered in time.
    ZeroCallTimeout,
}

impl fmt::Display for FetcherConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroPollInterval => write!(formatter, "the poll interval is zero"),
            Self::ZeroCallTimeout => write!(formatter, "the timeout of a call is zero"),
        }
    }
}

impl std::error::Error for FetcherConfigError {}

/// Counters the task keeps, for the status line and the metrics: they wrap.
#[derive(Debug, Default)]
pub struct FetcherStats {
    /// Polls that gave no work: the call failed, timed out or answered what is not work.
    pub polls_failed: AtomicU64,
    /// Proofs the producer answered `true` to.
    pub proofs_accepted: AtomicU64,
    /// Proofs the producer answered `false` to.
    pub proofs_refused: AtomicU64,
    /// Proofs whose `submitauxblock` failed or timed out, and proofs for a block that is
    /// none of the last answers', which are not handed in.
    pub submits_failed: AtomicU64,
}

/// Why a call gave no answer.
#[derive(Debug, PartialEq, Eq)]
enum CallFailure {
    /// No answer within the config's `call_timeout`.
    TimedOut,
    Rpc(AuxRpcError),
}

impl fmt::Display for CallFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => write!(formatter, "no answer within the time limit"),
            Self::Rpc(error) => write!(formatter, "{error}"),
        }
    }
}

/// Starts the task: `hashing_pool` hashes the work `client`'s producer answers, and each
/// proof from `found_proofs`, the pool's receiver, is handed to that producer. The task runs
/// until it is aborted, which drops the pool and so ends its threads.
///
/// # Errors
///
/// `config` holds a zero duration. No task starts, and `hashing_pool` is dropped.
pub fn spawn(
    client: AuxRpcClient,
    config: FetcherConfig,
    hashing_pool: HashingPool,
    found_proofs: Receiver<FoundProof>,
    stats: Arc<FetcherStats>,
) -> Result<JoinHandle<()>, FetcherConfigError> {
    if config.poll_interval.is_zero() {
        return Err(FetcherConfigError::ZeroPollInterval);
    }
    if config.call_timeout.is_zero() {
        return Err(FetcherConfigError::ZeroCallTimeout);
    }
    Ok(tokio::spawn(async move {
        let mut fetcher = Fetcher {
            client,
            config,
            hashing_pool,
            stats,
            answers: VecDeque::with_capacity(NUM_ANSWERS_REMEMBERED),
        };
        fetcher.run(found_proofs).await;
    }))
}

struct Fetcher {
    client: AuxRpcClient,
    config: FetcherConfig,
    hashing_pool: HashingPool,
    stats: Arc<FetcherStats>,
    /// The last [`NUM_ANSWERS_REMEMBERED`] different answers, the latest last.
    answers: VecDeque<AuxBlock>,
}

impl Fetcher {
    async fn run(&mut self, mut found_proofs: Receiver<FoundProof>) {
        let mut next_poll = interval(self.config.poll_interval);
        // A poll that waited for a slow call is not made up for: polls stay an interval apart.
        next_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                found = found_proofs.recv() => {
                    let Some(proof) = found else {
                        // The pool's threads ended, which they do not while the pool is held.
                        break;
                    };
                    self.submit(&proof).await;
                    self.poll().await;
                    next_poll.reset();
                }
                // The first tick is at once.
                _ = next_poll.tick() => self.poll().await,
            }
        }
        info!(target: "miner::fetcher", "the miner's threads ended");
    }

    /// Asks for work and gives the pool what the producer answers.
    async fn poll(&mut self) {
        let call = self.client.create_aux_block(&self.config.reward_address);
        let aux_block = match within(self.config.call_timeout, call).await {
            Ok(aux_block) => aux_block,
            Err(failure) => {
                self.stats.polls_failed.fetch_add(1, Ordering::Relaxed);
                warn!(target: "miner::fetcher", %failure, "no work from the producer");
                return;
            }
        };
        if self.answers.back() != Some(&aux_block) {
            if self.answers.len() == NUM_ANSWERS_REMEMBERED {
                self.answers.pop_front();
            }
            self.answers.push_back(aux_block);
            info!(
                target: "miner::fetcher",
                block_hash = %aux_block.block_hash,
                height = aux_block.height.0,
                bits = %aux_block.bits,
                "new work",
            );
        }
        self.hashing_pool.set_work(Some(work_of(&aux_block)));
    }

    /// Hands `proof` to the producer.
    async fn submit(&self, proof: &FoundProof) {
        let block_hash = proof.work.block_hash;
        let is_remembered = self
            .answers
            .iter()
            .any(|aux_block| aux_block.block_hash == block_hash);
        if !is_remembered {
            // `NUM_ANSWERS_REMEMBERED` other answers came since the proof's work was answered:
            // while its batch was hashed, or while it waited behind other proofs.
            self.stats.submits_failed.fetch_add(1, Ordering::Relaxed);
            warn!(target: "miner::fetcher", %block_hash, "a proof for work no longer remembered");
            return;
        }
        // An AuxPoW's encoding is the AuxPoW serialization the call takes.
        let aux_pow_bytes = proof.aux_pow.encode();
        let call = self.client.submit_aux_block(&block_hash, &aux_pow_bytes);
        match within(self.config.call_timeout, call).await {
            Ok(true) => {
                self.stats.proofs_accepted.fetch_add(1, Ordering::Relaxed);
                info!(target: "miner::fetcher", %block_hash, "the producer accepted a proof");
            }
            Ok(false) => {
                self.stats.proofs_refused.fetch_add(1, Ordering::Relaxed);
                debug!(target: "miner::fetcher", %block_hash, "the producer refused a proof");
            }
            Err(failure) => {
                self.stats.submits_failed.fetch_add(1, Ordering::Relaxed);
                warn!(target: "miner::fetcher", %block_hash, %failure, "a proof was not handed in");
            }
        }
    }
}

/// The answer of `call`, if it comes within `call_timeout`.
async fn within<T>(
    call_timeout: Duration,
    call: impl Future<Output = Result<T, AuxRpcError>>,
) -> Result<T, CallFailure> {
    match timeout(call_timeout, call).await {
        Ok(answer) => answer.map_err(CallFailure::Rpc),
        Err(_) => Err(CallFailure::TimedOut),
    }
}

/// The work `aux_block` asks for: its block, at the target of its `bits`.
fn work_of(aux_block: &AuxBlock) -> AuxWork {
    AuxWork {
        block_hash: aux_block.block_hash,
        target: aux_block.bits,
    }
}

#[cfg(test)]
#[path = "aux_work_fetcher_test.rs"]
mod aux_work_fetcher_test;

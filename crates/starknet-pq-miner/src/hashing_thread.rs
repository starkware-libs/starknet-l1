//! One hashing thread of a miner that is given its work, as a type without I/O and without a
//! clock: the caller hands it the latest work and steps it a batch of header nonces at a time.
//!
//! A thread hashes simulated Bitcoin mining jobs ([`BitcoinJob`]) that commit to the block hash
//! of its work: one extra nonce after the other, each through its 2^32 header nonces. The extra
//! nonces of a thread are its own ([`ExtraNonceRun`]), so no two threads of a process hash the
//! same header, and a process starts its runs at a random extra nonce, so two processes with
//! the same work do not repeat each other.

use core::num::{NonZeroU16, NonZeroU32};

use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::bitcoin_job::{BitcoinJob, BitcoinJobError};
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_primitives::BlockHash;

/// Nonces of one Bitcoin header: the nonce is 32 bits.
const NONCES_PER_JOB: u64 = 1 << 32;

/// What a thread works on: a block to commit to and the target a header hash must meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxWork {
    pub block_hash: BlockHash,
    pub target: CompactTarget,
}

/// The extra nonces of one thread: `num_extra_nonces` consecutive values from `first` on,
/// wrapping at 2^64. The runs [`ExtraNonceRun::split`] makes for one process share no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtraNonceRun {
    first: u64,
    /// At least 2^48, since a process has at most 2^16 - 1 threads.
    num_extra_nonces: u64,
}

impl ExtraNonceRun {
    /// One run per thread of a process with `num_threads` threads, in thread order: equal
    /// parts of the 2^64 extra nonces, cut from `process_start` on. `process_start` is the
    /// caller's random draw, one per process.
    pub fn split(process_start: u64, num_threads: NonZeroU16) -> Vec<Self> {
        let num_extra_nonces = u64::MAX / u64::from(num_threads.get());
        (0..u64::from(num_threads.get()))
            .map(|thread_index| Self {
                // Extra nonces are a ring of 2^64 values, so the sum is modular by its
                // specification. The product is at most `u64::MAX`.
                first: process_start.wrapping_add(
                    thread_index
                        .checked_mul(num_extra_nonces)
                        .expect("thread_index is below num_threads"),
                ),
                num_extra_nonces,
            })
            .collect()
    }

    /// The first extra nonce of the run.
    pub const fn first(self) -> u64 {
        self.first
    }

    /// How many extra nonces the run holds.
    pub const fn num_extra_nonces(self) -> u64 {
        self.num_extra_nonces
    }

    /// The extra nonce at `index_in_run`, which is below `num_extra_nonces`.
    const fn extra_nonce(self, index_in_run: u64) -> u64 {
        // Modular by specification: extra nonces are a ring of 2^64 values.
        self.first.wrapping_add(index_in_run)
    }

    /// The index after `index_in_run`. The run is a ring: after its last extra nonce comes its
    /// first, so a thread stays in its own run however long it hashes (a run is 2^80 hashes
    /// or more).
    fn index_after(self, index_in_run: u64) -> u64 {
        let next_index = index_in_run
            .checked_add(1)
            .expect("index_in_run is below num_extra_nonces");
        if next_index == self.num_extra_nonces {
            0
        } else {
            next_index
        }
    }
}

/// What one [`HashingThread::step`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// No header of the batch meets the target.
    NothingFound,
    /// The proof: the AuxPoW with the first nonce of the batch whose header meets the target.
    Found(AuxPow),
    /// No header of the batch meets the target, and the batch was the last of its extra
    /// nonce: the thread moved to its next extra nonce.
    ExtraNonceSpent,
    /// No job can commit to the block of this work
    /// ([`BitcoinJobError::MagicInBlockHash`]): nothing was hashed, and nothing will be
    /// until the thread is given other work.
    NoJob,
}

/// What one [`HashingThread::step`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashingStep {
    pub outcome: StepOutcome,
    /// Hashes computed: up to and including the proof, or the whole batch.
    pub num_hashes: u64,
}

/// One hashing thread (see the module documentation).
#[derive(Clone, Debug)]
pub struct HashingThread {
    work: AuxWork,
    extra_nonces: ExtraNonceRun,
    /// Where in `extra_nonces` the extra nonce of `job` is.
    index_in_run: u64,
    /// `None` when no job can commit to the block of `work`.
    job: Option<BitcoinJob>,
    /// Header nonces of `job` tried so far, from nonce 0 up; below [`NONCES_PER_JOB`].
    nonces_tried_in_job: u64,
    batch_size: NonZeroU32,
}

impl HashingThread {
    /// A thread on `work` at the first usable extra nonce of `extra_nonces`, whose steps hash
    /// `batch_size` header nonces each.
    pub fn new(work: AuxWork, extra_nonces: ExtraNonceRun, batch_size: NonZeroU32) -> Self {
        let (job, index_in_run) = job_from_index(&work.block_hash, extra_nonces, 0);
        Self {
            work,
            extra_nonces,
            index_in_run,
            job,
            nonces_tried_in_job: 0,
            batch_size,
        }
    }

    /// The work the thread is on.
    pub const fn work(&self) -> &AuxWork {
        &self.work
    }

    /// The extra nonce the thread is on.
    pub const fn extra_nonce(&self) -> u64 {
        self.extra_nonces.extra_nonce(self.index_in_run)
    }

    /// Gives the thread the latest work. Other work than it is on restarts it: the next step
    /// starts at the first header nonce, on the extra nonce the thread was on. The work it is
    /// already on changes nothing, so the headers it tried are not tried again.
    pub fn set_work(&mut self, work: AuxWork) {
        if work == self.work {
            return;
        }
        self.work = work;
        (self.job, self.index_in_run) =
            job_from_index(&work.block_hash, self.extra_nonces, self.index_in_run);
        self.nonces_tried_in_job = 0;
    }

    /// Hashes the next batch: `batch_size` header nonces, or those left of the current extra
    /// nonce if they are fewer, and stops at the first whose header meets the target. A thread
    /// that found a proof goes on after it at the next step.
    pub fn step(&mut self) -> HashingStep {
        let Some(job) = &self.job else {
            return HashingStep {
                outcome: StepOutcome::NoJob,
                num_hashes: 0,
            };
        };
        let nonces_left_in_job = NONCES_PER_JOB
            .checked_sub(self.nonces_tried_in_job)
            .expect("at most 2^32 nonces of a job are tried");
        // A whole job left, 2^32 nonces, is more than any batch.
        let num_nonces = u32::try_from(nonces_left_in_job).map_or(self.batch_size.get(), |left| {
            left.min(self.batch_size.get())
        });
        let first_nonce = u32::try_from(self.nonces_tried_in_job)
            .expect("fewer than 2^32 nonces of the job were tried");
        let result = job.grind(self.work.target, first_nonce, num_nonces);
        self.nonces_tried_in_job = self
            .nonces_tried_in_job
            .checked_add(result.num_hashes)
            .expect("a batch ends at the job's last nonce at the latest");
        let is_job_spent = self.nonces_tried_in_job == NONCES_PER_JOB;
        if is_job_spent {
            (self.job, self.index_in_run) = job_from_index(
                &self.work.block_hash,
                self.extra_nonces,
                self.extra_nonces.index_after(self.index_in_run),
            );
            self.nonces_tried_in_job = 0;
        }
        let outcome = match result.aux_pow {
            Some(aux_pow) => StepOutcome::Found(aux_pow),
            None if is_job_spent => StepOutcome::ExtraNonceSpent,
            None => StepOutcome::NothingFound,
        };
        HashingStep {
            outcome,
            num_hashes: result.num_hashes,
        }
    }
}

/// The job for `block_hash` with the first usable extra nonce of `extra_nonces` from
/// `index_in_run` on, and that extra nonce's index; no job when the block hash cannot be
/// committed to.
///
/// The loop ends: extra nonces that hold the magic come in stretches of at most 2^32
/// consecutive values, and a run holds at least 2^48.
fn job_from_index(
    block_hash: &BlockHash,
    extra_nonces: ExtraNonceRun,
    index_in_run: u64,
) -> (Option<BitcoinJob>, u64) {
    let mut index_in_run = index_in_run;
    loop {
        match BitcoinJob::new(block_hash, extra_nonces.extra_nonce(index_in_run)) {
            Ok(job) => return (Some(job), index_in_run),
            Err(BitcoinJobError::MagicInExtraNonce) => {
                index_in_run = extra_nonces.index_after(index_in_run);
            }
            Err(BitcoinJobError::MagicInBlockHash) => return (None, index_in_run),
        }
    }
}

#[cfg(test)]
#[path = "hashing_thread_test.rs"]
mod hashing_thread_test;

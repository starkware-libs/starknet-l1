//! The prover's side of proving on several machines (design §8.9): it listens for proving
//! workers, gives each one range at a time, and answers each range with its proof, whichever
//! worker made it.
//!
//! A range goes to the first worker that is free. If that worker's connection fails, says
//! something the protocol does not allow, or stays silent past the range's deadline, the
//! connection is closed and the range goes to another worker. A range the prover abandoned is
//! cancelled on its worker and never answered.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use starknet_pq_authorization_proof::ProofBytes;
use starknet_pq_circuit_proofs::TxSignature;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::worker_protocol::{
    JobId, MAX_WORKER_MESSAGE_BYTES, NotProvenReason, ProofToCombine, ProtocolError, ProverMessage,
    WorkerMessage, read_message, write_message,
};

/// What a connection gets to greet as a worker before the prover closes it.
const GREETING_TIMEOUT: Duration = Duration::from_secs(30);
/// What a worker gets to prove a range before the prover gives the range to another: this, and
/// [`JOB_TIMEOUT_PER_SIGNATURE`] for each of its signatures.
const JOB_TIMEOUT_BASE: Duration = Duration::from_secs(600);
/// See [`JOB_TIMEOUT_BASE`]. A signature takes about 2 seconds on 32 cores.
const JOB_TIMEOUT_PER_SIGNATURE: Duration = Duration::from_secs(30);

/// What a worker gets to take a job off the wire before the prover closes its connection and
/// gives the job to another: a worker that stops reading must not hold a job it never took.
const JOB_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a worker may wait for a job with nothing said before the prover closes its
/// connection. A worker dials again ([`crate::worker_process`]), so an honest one that sat
/// through a quiet stretch loses nothing; a connection that greeted and went away is not kept.
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Most connections the pool holds at once, greeted or not. One past it is closed as it is
/// accepted, so that a flood of connections to the workers' address cannot take the file
/// descriptors of the node the prover runs beside.
const MAX_WORKER_CONNECTIONS: usize = 64;

/// The first number of the jobs that combine proofs. They are numbered apart from the ranges,
/// far above them, so that abandoning ranges, which is by number, never abandons one: a
/// combined proof nobody wants any more costs one fold.
const FIRST_COMBINE_JOB: u64 = 1 << 63;

/// A job's finished proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedProof {
    /// The root proof's bytes.
    pub proof_bytes: ProofBytes,
    /// Time the worker spent proving the job's leaves and folds, the native checks of its
    /// signatures included.
    pub proving_time: Duration,
}

/// What a job proves.
enum JobWork {
    Range(Vec<TxSignature>),
    Combine {
        first: ProofToCombine,
        next: ProofToCombine,
    },
}

/// A job waiting for a worker, or on one.
struct Job {
    id: JobId,
    /// Shared, so that a job given to a second worker is not copied.
    work: Arc<JobWork>,
    reply: oneshot::Sender<Result<FinishedProof, NotProvenReason>>,
}

/// What the tasks of the pool share.
struct Shared {
    format: u8,
    /// The ranges waiting for a worker, the next one to give first. The prover loop keeps
    /// only so many ranges with the pool, and an abandoned one is dropped from here at once.
    waiting: Mutex<VecDeque<Job>>,
    /// Wakes a free worker when a range starts waiting.
    range_waits: Notify,
    /// Jobs numbered below this are abandoned.
    first_live_job: watch::Receiver<u64>,
    num_workers: AtomicUsize,
    /// The number of the next job that combines proofs.
    next_combine_job: AtomicU64,
}

impl Shared {
    /// Queues a job for the next free worker: a range behind those that wait, proofs to
    /// combine ahead of them. A combine is one fold, and the chain proof would otherwise
    /// trail every range already waiting, each of which takes many more.
    fn submit(
        &self,
        id: JobId,
        work: JobWork,
    ) -> oneshot::Receiver<Result<FinishedProof, NotProvenReason>> {
        let (reply, answer) = oneshot::channel();
        let goes_first = matches!(work, JobWork::Combine { .. });
        let job = Job {
            id,
            work: Arc::new(work),
            reply,
        };
        if goes_first {
            self.waiting().push_front(job);
        } else {
            self.waiting().push_back(job);
        }
        self.range_waits.notify_one();
        answer
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, VecDeque<Job>> {
        // A panic while the lock is held leaves a queue that is still whole.
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The next range that waits, once there is one.
    async fn next_job(&self) -> Job {
        loop {
            // Asked for before the queue is read, so that a range pushed in between wakes it.
            let range_waits = self.range_waits.notified();
            if let Some(job) = self.waiting().pop_front() {
                // Another range may wait behind it, for another free worker.
                self.range_waits.notify_one();
                return job;
            }
            range_waits.await;
        }
    }

    /// Puts back the job of a worker that failed, ahead of the ranges after it. A range goes
    /// behind the proofs to combine that wait, which go first ([`Self::submit`]).
    fn requeue(&self, job: Job) {
        if job.id.0 >= *self.first_live_job.borrow() {
            let mut waiting = self.waiting();
            let position = match job.work.as_ref() {
                JobWork::Combine { .. } => 0,
                JobWork::Range(_) => waiting
                    .iter()
                    .position(|waits| matches!(waits.work.as_ref(), JobWork::Range(_)))
                    .unwrap_or(waiting.len()),
            };
            waiting.insert(position, job);
            drop(waiting);
            self.range_waits.notify_one();
        }
    }
}

/// The proving workers connected to a prover.
pub struct WorkerPool {
    first_live_job: watch::Sender<u64>,
    shared: Arc<Shared>,
    local_addr: SocketAddr,
}

impl WorkerPool {
    /// Listens on `listen` for workers that prove in the proof format tagged `format`.
    ///
    /// # Errors
    ///
    /// The address could not be bound.
    pub async fn listen(listen: SocketAddr, format: u8) -> std::io::Result<Self> {
        let listener = TcpListener::bind(listen).await?;
        let local_addr = listener.local_addr()?;
        let (first_live_job, first_live_job_receiver) = watch::channel(0);
        let shared = Arc::new(Shared {
            format,
            waiting: Mutex::new(VecDeque::new()),
            range_waits: Notify::new(),
            first_live_job: first_live_job_receiver,
            num_workers: AtomicUsize::new(0),
            next_combine_job: AtomicU64::new(FIRST_COMBINE_JOB),
        });
        let accepting = Arc::clone(&shared);
        let connection_slots = Arc::new(Semaphore::new(MAX_WORKER_CONNECTIONS));
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, addr)) => {
                        // Past the cap the connection is dropped at once: a worker dials
                        // again later.
                        let Ok(slot) = Arc::clone(&connection_slots).try_acquire_owned() else {
                            warn!(target: "prover", %addr, "too many worker connections; closing");
                            continue;
                        };
                        let shared = Arc::clone(&accepting);
                        tokio::spawn(async move {
                            serve_worker(shared, stream, addr).await;
                            drop(slot);
                        });
                    }
                    Err(error) => {
                        warn!(target: "prover", %error, "a proving worker could not connect");
                        // Out of file descriptors, most likely: do not spin on it.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
        Ok(Self {
            first_live_job,
            shared,
            local_addr,
        })
    }

    /// The address the pool listens on.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Workers connected now, past their greeting.
    pub fn num_workers(&self) -> usize {
        self.shared.num_workers.load(Ordering::Relaxed)
    }

    /// Queues the range numbered `job` for the next free worker. The receiver gets its proof,
    /// or why no proof of it exists; it gets nothing, and reports the sender gone, if the
    /// range is abandoned first. `signatures` must not be empty, and jobs are submitted in
    /// rising order of their number.
    pub fn submit(
        &self,
        job: JobId,
        signatures: Vec<TxSignature>,
    ) -> oneshot::Receiver<Result<FinishedProof, NotProvenReason>> {
        self.shared.submit(job, JobWork::Range(signatures))
    }

    /// Queues `first` and `next` for the next free worker to combine, in this order (design
    /// §8.4). The receiver gets the combined proof, or why there is none.
    pub fn combine(
        &self,
        first: ProofToCombine,
        next: ProofToCombine,
    ) -> oneshot::Receiver<Result<FinishedProof, NotProvenReason>> {
        let job = self.shared.next_combine_job.fetch_add(1, Ordering::Relaxed);
        self.shared
            .submit(JobId(job), JobWork::Combine { first, next })
    }

    /// Abandons every job numbered below `first_live_job`: one waiting is dropped, one on a
    /// worker is cancelled there.
    pub fn abandon_before(&self, first_live_job: JobId) {
        self.first_live_job.send_replace(first_live_job.0);
        self.shared
            .waiting()
            .retain(|job| job.id.0 >= first_live_job.0);
    }
}

/// The time a worker gets for `num_signatures` signatures.
fn job_timeout(num_signatures: usize) -> Duration {
    JOB_TIMEOUT_BASE
        + JOB_TIMEOUT_PER_SIGNATURE
            .saturating_mul(u32::try_from(num_signatures).unwrap_or(u32::MAX))
}

/// Serves one worker's connection until it fails; then its range, if it had one that is still
/// wanted, goes back to the others.
async fn serve_worker(shared: Arc<Shared>, stream: TcpStream, addr: SocketAddr) {
    let (mut reader, mut writer) = stream.into_split();
    // The messages are read on a task of their own: a read cut short by another event would
    // lose the bytes it had taken.
    let (messages, mut received) = mpsc::channel(1);
    let reading = tokio::spawn(async move {
        loop {
            let message = read_message::<_, WorkerMessage>(&mut reader, MAX_WORKER_MESSAGE_BYTES);
            let message = message.await;
            let failed = message.is_err();
            if messages.send(message).await.is_err() || failed {
                return;
            }
        }
    });
    let greeting = tokio::time::timeout(GREETING_TIMEOUT, received.recv()).await;
    match greeting {
        Ok(Some(Ok(WorkerMessage::Hello { format }))) if format == shared.format => {
            shared.num_workers.fetch_add(1, Ordering::Relaxed);
            info!(target: "prover", %addr, "a proving worker connected");
            let unfinished = give_jobs(&shared, &mut writer, &mut received).await;
            shared.num_workers.fetch_sub(1, Ordering::Relaxed);
            let requeued = unfinished.is_some();
            if let Some(job) = unfinished {
                shared.requeue(job);
            }
            info!(target: "prover", %addr, requeued, "a proving worker disconnected");
        }
        Ok(Some(Ok(WorkerMessage::Hello { format }))) => {
            warn!(
                target: "prover",
                %addr,
                worker_format = format,
                format = shared.format,
                "a proving worker of another proof format; closing"
            );
        }
        _ => warn!(target: "prover", %addr, "a connection that did not greet as a proving worker"),
    }
    reading.abort();
}

/// Gives the worker ranges, one at a time, until its connection fails. Returns the range it
/// held then, if that range is still wanted.
async fn give_jobs(
    shared: &Shared,
    writer: &mut OwnedWriteHalf,
    received: &mut mpsc::Receiver<Result<WorkerMessage, ProtocolError>>,
) -> Option<Job> {
    let mut first_live_job = shared.first_live_job.clone();
    loop {
        // An idle worker says nothing, so anything read here ends the connection: it closed,
        // or the worker broke the protocol.
        let job = tokio::select! {
            job = shared.next_job() => job,
            _ = received.recv() => return None,
            () = tokio::time::sleep(IDLE_TIMEOUT) => return None,
        };
        if job.id.0 < *first_live_job.borrow_and_update() {
            continue;
        }
        // One fold, for proofs to combine: the base alone.
        let (prove, time_given) = match job.work.as_ref() {
            JobWork::Range(signatures) => (
                ProverMessage::Prove {
                    job: job.id,
                    signatures: signatures.clone(),
                },
                job_timeout(signatures.len()),
            ),
            JobWork::Combine { first, next } => (
                ProverMessage::Combine {
                    job: job.id,
                    first: first.clone(),
                    next: next.clone(),
                },
                JOB_TIMEOUT_BASE,
            ),
        };
        // The write has a deadline of its own: a worker that does not read would otherwise
        // hold the job before its deadline even started.
        let written = tokio::time::timeout(JOB_WRITE_TIMEOUT, write_message(writer, &prove)).await;
        if !matches!(written, Ok(Ok(()))) {
            return Some(job);
        }
        let deadline = tokio::time::sleep(time_given);
        tokio::pin!(deadline);
        let mut is_cancelled = false;
        let answer = loop {
            tokio::select! {
                message = received.recv() => break message,
                () = &mut deadline => {
                    warn!(target: "prover", job = job.id.0, "a proving worker passed its deadline");
                    return (!is_cancelled).then_some(job);
                }
                changed = first_live_job.changed(), if !is_cancelled => {
                    if changed.is_ok() && job.id.0 < *first_live_job.borrow_and_update() {
                        is_cancelled = true;
                        if write_message(writer, &ProverMessage::Cancel { job: job.id })
                            .await
                            .is_err()
                        {
                            return None;
                        }
                    }
                }
            }
        };
        match answer {
            Some(Ok(WorkerMessage::Proven {
                job: answered,
                proof_bytes,
                proving_ms,
            })) if answered == job.id => {
                // The prover may have abandoned the range; then nobody waits for the proof.
                let _ = job.reply.send(Ok(FinishedProof {
                    proof_bytes,
                    proving_time: Duration::from_millis(proving_ms),
                }));
            }
            Some(Ok(WorkerMessage::NotProven {
                job: answered,
                reason,
            })) if answered == job.id => match reason {
                // Cancelled without having been asked to: the worker is at fault.
                NotProvenReason::Cancelled if !is_cancelled => return Some(job),
                NotProvenReason::Cancelled => {}
                reason => {
                    let _ = job.reply.send(Err(reason));
                }
            },
            // The connection failed, or the worker answered another job or greeted again.
            _ => return (!is_cancelled).then_some(job),
        }
    }
}

#[cfg(test)]
#[path = "worker_pool_test.rs"]
mod worker_pool_test;

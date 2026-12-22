//! The `spq-prover work` process: a proving worker (design §8.9, "proving on several
//! machines"). It has no node and no chain. It connects to a prover, proves the ranges the
//! prover gives it, one at a time, and sends each proof back.

use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::ProofBytes;
use starknet_pq_circuit_proofs::{AuthorizationProver, ProveError, SetupError, TxSignature};
use starknet_pq_ledger_core::Digest;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::worker_protocol::{
    JobId, MAX_PROVER_MESSAGE_BYTES, NotProvenReason, ProofToCombine, ProverMessage, WorkerMessage,
    read_message, write_message,
};
use starknet_pq_proof_verifier::ProofFormat;

/// How long a worker waits before it dials its prover again.
pub const DEFAULT_REDIAL_INTERVAL: Duration = Duration::from_secs(5);

/// How long a dial of the prover may take before the worker gives it up and dials again. An
/// address whose machine is gone, such as a restarted pod's old address that the name still
/// gave, drops the dial without an answer, and the operating system would retry it for about
/// two minutes. A prover on a working network answers in milliseconds.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything a proving worker takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerConfig {
    /// The prover's address for workers, as `host:port`; the name is resolved at every dial.
    pub prover: String,
    pub format: ProofFormat,
    /// The wait between two dials of a prover that is not reachable.
    pub redial_interval: Duration,
}

/// Why a proving worker stopped.
#[derive(Debug)]
pub enum WorkerError {
    /// The prover's circuits did not build: a fault of this build.
    Setup(SetupError),
    /// The proving thread did not start, or stopped.
    Thread(std::io::Error),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(error) => write!(formatter, "the proof circuits did not build: {error}"),
            Self::Thread(error) => write!(formatter, "the proving thread failed: {error}"),
        }
    }
}

impl std::error::Error for WorkerError {}

/// What a job proves.
enum JobWork {
    /// The signatures of a range's transactions.
    Range(Vec<TxSignature>),
    /// One proof out of two (design §8.4).
    Combine {
        first: ProofToCombine,
        next: ProofToCombine,
    },
}

/// A job for the proving thread, with where its answer goes: the connection it came on.
struct Job {
    id: JobId,
    work: JobWork,
    answers: mpsc::UnboundedSender<WorkerMessage>,
    /// Set when the prover cancels this job or the connection it came on ends. It is this
    /// job's alone: the same range given again, on a later connection, is another job.
    is_cancelled: Arc<AtomicBool>,
    /// Set by the proving thread when it hands the job's answer over.
    is_answered: Arc<AtomicBool>,
}

/// Runs a proving worker until its proving thread fails. The circuits are built before the
/// first dial: seconds, and the worker's memory from then on.
///
/// # Errors
///
/// The circuits did not build, or the proving thread did not start or stopped.
pub async fn run_worker(config: &WorkerConfig) -> WorkerError {
    // One job waits at most, behind the one being proven: a prover gives a worker one range at
    // a time, and the range of a connection that ended is cancelled, so its place frees soon.
    let (jobs, queued) = std::sync::mpsc::sync_channel::<Job>(1);
    let (ready, setup) = tokio::sync::oneshot::channel();
    let proof_config = config.format.config();
    let spawned = thread::Builder::new()
        .name("spq-prover".to_string())
        .spawn(move || match AuthorizationProver::new(&proof_config) {
            Ok(prover) => {
                let _ = ready.send(Ok(()));
                for job in queued {
                    let answer = prove(&prover, &job);
                    // Before the answer is handed over, not after: a prover gives its next
                    // range as soon as it has the answer, and `serve` ends the connection of
                    // one that gives a range while this still reads false.
                    job.is_answered.store(true, Ordering::Release);
                    // The connection the job came on may be gone; the prover then gave the
                    // range to another worker.
                    let _ = job.answers.send(answer);
                }
            }
            Err(error) => {
                let _ = ready.send(Err(error));
            }
        });
    if let Err(error) = spawned {
        return WorkerError::Thread(error);
    }
    match setup.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return WorkerError::Setup(error),
        Err(_) => {
            return WorkerError::Thread(std::io::Error::other(
                "the proving thread stopped during setup",
            ));
        }
    }
    loop {
        match dial(&config.prover, DIAL_TIMEOUT).await {
            Ok(stream) => {
                info!(target: "prover", prover = %config.prover, "connected to the prover");
                let ended = serve(stream, config.format, &jobs).await;
                match ended {
                    ServeEnded::Connection(reason) => {
                        warn!(target: "prover", %reason, "the prover's connection ended");
                    }
                    ServeEnded::ThreadStopped => {
                        return WorkerError::Thread(std::io::Error::other(
                            "the proving thread stopped",
                        ));
                    }
                }
            }
            Err(error) => {
                warn!(target: "prover", prover = %config.prover, %error, "the prover is not reachable");
            }
        }
        tokio::time::sleep(config.redial_interval).await;
    }
}

/// Connects to `prover`, a `host:port` whose name is resolved again, giving up after
/// `timeout`.
///
/// # Errors
///
/// The name does not resolve, the connection is refused, or `timeout` passes first
/// ([`std::io::ErrorKind::TimedOut`]).
async fn dial(prover: &str, timeout: Duration) -> std::io::Result<TcpStream> {
    tokio::time::timeout(timeout, TcpStream::connect(prover))
        .await
        .unwrap_or_else(|_elapsed| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {timeout:?}"),
            ))
        })
}

/// A job as the connection that gave it remembers it.
struct GivenJob {
    id: JobId,
    is_cancelled: Arc<AtomicBool>,
    is_answered: Arc<AtomicBool>,
}

enum ServeEnded {
    Connection(String),
    ThreadStopped,
}

/// Serves one connection to the prover until it ends. The job it was proving then, if any, is
/// cancelled: the prover gives its range to another worker.
async fn serve(
    stream: TcpStream,
    format: ProofFormat,
    jobs: &std::sync::mpsc::SyncSender<Job>,
) -> ServeEnded {
    let (mut reader, mut writer) = stream.into_split();
    if let Err(error) = write_message(
        &mut writer,
        &WorkerMessage::Hello {
            format: format.tag(),
        },
    )
    .await
    {
        return ServeEnded::Connection(error.to_string());
    }
    let (answers, mut to_send) = mpsc::unbounded_channel::<WorkerMessage>();
    // Answers are written on a task of their own, so that a proof is sent while the next
    // message is awaited.
    let writing = tokio::spawn(async move {
        while let Some(answer) = to_send.recv().await {
            if write_message(&mut writer, &answer).await.is_err() {
                return;
            }
        }
    });
    // The job given last on this connection.
    let mut current: Option<GivenJob> = None;
    let ended = loop {
        match read_message::<_, ProverMessage>(&mut reader, MAX_PROVER_MESSAGE_BYTES).await {
            Ok(message @ (ProverMessage::Prove { .. } | ProverMessage::Combine { .. })) => {
                let (job, work) = match message {
                    ProverMessage::Prove { job, signatures } => (job, JobWork::Range(signatures)),
                    ProverMessage::Combine { job, first, next } => {
                        (job, JobWork::Combine { first, next })
                    }
                    ProverMessage::Cancel { .. } => unreachable!("matched just above"),
                };
                // A prover gives a job only once the one before is answered. One that does
                // not would have the worker hold every job it sends.
                if current
                    .as_ref()
                    .is_some_and(|given| !given.is_answered.load(Ordering::Acquire))
                {
                    break ServeEnded::Connection(
                        "the prover gave a range before the one before was answered".to_string(),
                    );
                }
                let given = GivenJob {
                    id: job,
                    is_cancelled: Arc::new(AtomicBool::new(false)),
                    is_answered: Arc::new(AtomicBool::new(false)),
                };
                let job = Job {
                    id: job,
                    work,
                    answers: answers.clone(),
                    is_cancelled: Arc::clone(&given.is_cancelled),
                    is_answered: Arc::clone(&given.is_answered),
                };
                current = Some(given);
                match jobs.try_send(job) {
                    Ok(()) => {}
                    // The thread still holds the ranges of connections that ended; dial again
                    // once it has let them go.
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        break ServeEnded::Connection(
                            "the proving thread is busy with ranges of earlier connections"
                                .to_string(),
                        );
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                        break ServeEnded::ThreadStopped;
                    }
                }
            }
            // A cancel of another job than the last one given: that job is answered already.
            Ok(ProverMessage::Cancel { job }) => {
                if let Some(given) = &current
                    && given.id == job
                {
                    given.is_cancelled.store(true, Ordering::Release);
                }
            }
            Err(error) => break ServeEnded::Connection(error.to_string()),
        }
    };
    // The writer stops first, and is waited for: once the job is cancelled the proving thread
    // answers that it is, at any moment, and a connection that ended carries no answer.
    writing.abort();
    let _ = writing.await;
    // Nobody waits for the proof of the job this connection carried.
    if let Some(given) = current {
        given.is_cancelled.store(true, Ordering::Release);
    }
    ended
}

/// Does `job`'s work: proves a range's signatures, stopping between two of them if the job
/// is cancelled, or combines two proofs.
fn prove(prover: &AuthorizationProver, job: &Job) -> WorkerMessage {
    let started = Instant::now();
    let not_proven = |reason| WorkerMessage::NotProven {
        job: job.id,
        reason,
    };
    let signatures = match &job.work {
        JobWork::Range(signatures) => signatures,
        JobWork::Combine { first, next } => {
            if job.is_cancelled.load(Ordering::Acquire) {
                return not_proven(NotProvenReason::Cancelled);
            }
            let combined = prover.combine(
                first.proof_bytes.as_slice(),
                &Digest(first.output),
                next.proof_bytes.as_slice(),
                &Digest(next.output),
            );
            return match combined {
                Ok(bytes) => proof_answer(job.id, bytes, started.elapsed(), None),
                Err(error) => {
                    warn!(target: "prover", job = job.id.0, ?error, "proofs do not combine");
                    not_proven(reason_of(error))
                }
            };
        }
    };
    let mut proof = prover.start();
    for signature in signatures {
        if job.is_cancelled.load(Ordering::Acquire) {
            return not_proven(NotProvenReason::Cancelled);
        }
        if let Err(error) = proof.push(signature) {
            warn!(target: "prover", job = job.id.0, ?error, "a range cannot be proven");
            return not_proven(reason_of(error));
        }
    }
    if job.is_cancelled.load(Ordering::Acquire) {
        return not_proven(NotProvenReason::Cancelled);
    }
    match proof.finish() {
        Ok(bytes) => proof_answer(job.id, bytes, started.elapsed(), Some(signatures.len())),
        Err(error) => {
            warn!(target: "prover", job = job.id.0, ?error, "a range cannot be proven");
            not_proven(reason_of(error))
        }
    }
}

/// A backend result outside the wire bounds fails the job before the worker reports success.
/// Only a range has a signature count.
fn proof_answer(
    job: JobId,
    bytes: Vec<u8>,
    proving_time: Duration,
    num_signatures: Option<usize>,
) -> WorkerMessage {
    let proof_bytes = match ProofBytes::new(bytes) {
        Ok(proof_bytes) => proof_bytes,
        Err(error) => {
            warn!(target: "prover", job = job.0, %error, "invalid proof length from backend");
            return WorkerMessage::NotProven {
                job,
                reason: NotProvenReason::ProvingFailed,
            };
        }
    };
    // The time the worker reports and logs decides nothing and saturates past half a billion years.
    let proving_ms = u64::try_from(proving_time.as_millis()).unwrap_or(u64::MAX);
    match num_signatures {
        Some(num_signatures) => {
            info!(target: "prover", job = job.0, num_signatures, proving_ms, "range proven")
        }
        None => info!(target: "prover", job = job.0, proving_ms, "proofs combined"),
    }
    WorkerMessage::Proven {
        job,
        proof_bytes,
        proving_ms,
    }
}

/// What a worker tells its prover of a range it could not prove.
const fn reason_of(error: ProveError) -> NotProvenReason {
    match error {
        // The prover gave something no proof exists of: a signature that does not verify,
        // or a proof to combine that is not a proof of the output given for it.
        ProveError::UnsupportedScheme { .. }
        | ProveError::InvalidSignature { .. }
        | ProveError::MalformedProof { .. }
        | ProveError::RejectedProof { .. } => NotProvenReason::CannotBeProven,
        // A prover sends no empty range, so a worker that finds one is at fault.
        ProveError::Empty | ProveError::ProvingFailed => NotProvenReason::ProvingFailed,
    }
}

#[cfg(test)]
#[path = "worker_process_test.rs"]
mod worker_process_test;

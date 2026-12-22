//! The prover's side against workers played by the test over localhost: who gets a range,
//! what happens to it when its worker fails, and how an abandoned range is cancelled.

use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_authorization_proof::ProofBytes;
use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_ledger_core::SignatureScheme;
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::worker_pool::{FinishedProof, MAX_WORKER_CONNECTIONS, WorkerPool};
use crate::worker_protocol::{
    JobId, MAX_PROVER_MESSAGE_BYTES, NotProvenReason, ProofToCombine, ProverMessage, WorkerMessage,
    read_message, write_message,
};

const FORMAT: u8 = 255;
const WAIT: Duration = Duration::from_secs(20);

fn signatures(seed: u64, count: usize) -> Vec<TxSignature> {
    // The pool carries any signature.
    let mut generator = FakeTxGenerator::with_scheme(seed, SignatureScheme::SlhBlake2s128s);
    (0..count)
        .map(|_| {
            TxSignature::of_transaction(
                FAKE_NETWORK,
                &generator
                    .action_transaction()
                    .expect("a fake signs")
                    .transaction,
            )
            .expect("the owner signs alone")
        })
        .collect()
}

async fn pool() -> WorkerPool {
    WorkerPool::listen(SocketAddr::from(([127, 0, 0, 1], 0)), FORMAT)
        .await
        .expect("a free port")
}

/// A worker of `format` connected to `pool`, past its greeting.
async fn connect(pool: &WorkerPool, format: u8) -> TcpStream {
    let mut stream = TcpStream::connect(pool.local_addr())
        .await
        .expect("the pool listens");
    write_message(&mut stream, &WorkerMessage::Hello { format })
        .await
        .expect("written");
    stream
}

/// Waits until `pool` counts `num_workers` workers.
async fn wait_for_workers(pool: &WorkerPool, num_workers: usize) {
    tokio::time::timeout(WAIT, async {
        while pool.num_workers() != num_workers {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{num_workers} workers; the pool counts {}",
            pool.num_workers()
        )
    });
}

async fn next_message(worker: &mut TcpStream) -> ProverMessage {
    tokio::time::timeout(WAIT, read_message(worker, MAX_PROVER_MESSAGE_BYTES))
        .await
        .expect("a message within the wait")
        .expect("a well-formed message")
}

fn proven(job: JobId, proof_bytes: &[u8]) -> WorkerMessage {
    WorkerMessage::Proven {
        job,
        proof_bytes: ProofBytes::new(proof_bytes.to_vec()).unwrap(),
        proving_ms: 1_500,
    }
}

fn finished(proof_bytes: &[u8]) -> FinishedProof {
    FinishedProof {
        proof_bytes: ProofBytes::new(proof_bytes.to_vec()).unwrap(),
        proving_time: Duration::from_millis(1_500),
    }
}

#[tokio::test]
async fn test_a_range_goes_to_a_worker_and_its_proof_comes_back() {
    let pool = pool().await;
    let range = signatures(1, 3);
    let answer = pool.submit(JobId(0), range.clone());
    // No worker yet: the range waits.
    let mut worker = connect(&pool, FORMAT).await;
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Prove {
            job: JobId(0),
            signatures: range
        }
    );
    assert_eq!(pool.num_workers(), 1);
    write_message(&mut worker, &proven(JobId(0), &[1, 2, 3]))
        .await
        .expect("written");
    assert_eq!(answer.await, Ok(Ok(finished(&[1, 2, 3]))));

    // The worker is free again, and a range it cannot prove is answered with the reason.
    let range = signatures(2, 1);
    let answer = pool.submit(JobId(1), range.clone());
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Prove {
            job: JobId(1),
            signatures: range
        }
    );
    let not_proven = WorkerMessage::NotProven {
        job: JobId(1),
        reason: NotProvenReason::CannotBeProven,
    };
    write_message(&mut worker, &not_proven)
        .await
        .expect("written");
    assert_eq!(answer.await, Ok(Err(NotProvenReason::CannotBeProven)));
}

#[tokio::test]
async fn test_proofs_to_combine_go_to_a_worker_ahead_of_the_ranges_that_wait() {
    let pool = pool().await;
    let mut worker = connect(&pool, FORMAT).await;
    // One range on the worker, two waiting behind it.
    let ranges = [signatures(1, 1), signatures(2, 1), signatures(3, 1)];
    let mut answers = Vec::new();
    for (job, range) in (0..).zip(&ranges) {
        answers.push(pool.submit(JobId(job), range.clone()));
    }
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Prove {
            job: JobId(0),
            signatures: ranges[0].clone()
        }
    );
    // Proofs to combine: one fold, so they do not wait behind the ranges.
    let first = ProofToCombine {
        proof_bytes: ProofBytes::new(vec![1, 2]).unwrap(),
        output: [3; 32],
    };
    let next = ProofToCombine {
        proof_bytes: ProofBytes::new(vec![4]).unwrap(),
        output: [5; 32],
    };
    let combined = pool.combine(first.clone(), next.clone());
    write_message(&mut worker, &proven(JobId(0), &[9]))
        .await
        .expect("written");
    assert_eq!(answers.remove(0).await, Ok(Ok(finished(&[9]))));
    // Numbered apart from the ranges, far above them.
    let combine_job = JobId(1 << 63);
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Combine {
            job: combine_job,
            first,
            next
        }
    );
    // Abandoning every range leaves the combine on its worker and drops the ranges that
    // waited: their answers report the sender gone at once.
    pool.abandon_before(JobId(3));
    for answer in answers {
        let answer = tokio::time::timeout(WAIT, answer)
            .await
            .expect("an abandoned range is answered within the wait");
        assert!(answer.is_err());
    }
    // No cancel reaches the worker. A fixed wait, to show that nothing comes within it.
    let nothing = tokio::time::timeout(
        Duration::from_millis(300),
        read_message::<_, ProverMessage>(&mut worker, MAX_PROVER_MESSAGE_BYTES),
    )
    .await;
    assert!(nothing.is_err(), "the worker was sent {nothing:?}");
    write_message(&mut worker, &proven(combine_job, &[7, 7]))
        .await
        .expect("written");
    assert_eq!(combined.await, Ok(Ok(finished(&[7, 7]))));
}

#[tokio::test]
async fn test_a_range_put_back_after_its_worker_fails_goes_behind_the_proofs_to_combine() {
    let pool = pool().await;
    let mut failing = connect(&pool, FORMAT).await;
    let range = signatures(1, 1);
    let _answer = pool.submit(JobId(0), range.clone());
    assert_eq!(
        next_message(&mut failing).await,
        ProverMessage::Prove {
            job: JobId(0),
            signatures: range.clone()
        }
    );
    // Proofs to combine start waiting, then the worker that held the range fails.
    let first = ProofToCombine {
        proof_bytes: ProofBytes::new(vec![1]).unwrap(),
        output: [2; 32],
    };
    let next = ProofToCombine {
        proof_bytes: ProofBytes::new(vec![3]).unwrap(),
        output: [4; 32],
    };
    let _combined = pool.combine(first.clone(), next.clone());
    drop(failing);
    wait_for_workers(&pool, 0).await;
    // The next worker gets the combine first, then the range that was put back.
    let mut worker = connect(&pool, FORMAT).await;
    let combine_job = JobId(1 << 63);
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Combine {
            job: combine_job,
            first,
            next
        }
    );
    write_message(&mut worker, &proven(combine_job, &[5]))
        .await
        .expect("written");
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Prove {
            job: JobId(0),
            signatures: range
        }
    );
}

#[tokio::test]
async fn test_two_workers_prove_two_ranges_at_once_and_each_proof_answers_its_range() {
    let pool = pool().await;
    let mut first_worker = connect(&pool, FORMAT).await;
    let mut second_worker = connect(&pool, FORMAT).await;
    wait_for_workers(&pool, 2).await;
    let first_answer = pool.submit(JobId(0), signatures(1, 2));
    let second_answer = pool.submit(JobId(1), signatures(2, 2));
    let job_of = |message| match message {
        ProverMessage::Prove { job, .. } => job,
        other => panic!("expected a range, got {other:?}"),
    };
    let first_job = job_of(next_message(&mut first_worker).await);
    let second_job = job_of(next_message(&mut second_worker).await);
    let mut jobs = [first_job, second_job];
    jobs.sort();
    assert_eq!(jobs, [JobId(0), JobId(1)], "one range each");
    // The later range's proof is made first.
    let later_worker = if first_job == JobId(1) {
        &mut first_worker
    } else {
        &mut second_worker
    };
    write_message(later_worker, &proven(JobId(1), &[11]))
        .await
        .expect("written");
    assert_eq!(second_answer.await, Ok(Ok(finished(&[11]))));
    let earlier_worker = if first_job == JobId(0) {
        &mut first_worker
    } else {
        &mut second_worker
    };
    write_message(earlier_worker, &proven(JobId(0), &[10]))
        .await
        .expect("written");
    assert_eq!(first_answer.await, Ok(Ok(finished(&[10]))));
}

#[tokio::test]
async fn test_the_range_of_a_worker_that_fails_goes_to_another() {
    let pool = pool().await;
    let range = signatures(1, 2);
    let answer = pool.submit(JobId(0), range.clone());
    let prove = ProverMessage::Prove {
        job: JobId(0),
        signatures: range,
    };

    // The first worker takes the range and its connection ends.
    let mut gone = connect(&pool, FORMAT).await;
    assert_eq!(next_message(&mut gone).await, prove);
    drop(gone);
    // The second answers another job than the one it was given.
    let mut confused = connect(&pool, FORMAT).await;
    assert_eq!(next_message(&mut confused).await, prove);
    write_message(&mut confused, &proven(JobId(5), &[9]))
        .await
        .expect("written");
    // The third says it cancelled a range nobody cancelled.
    let mut quitter = connect(&pool, FORMAT).await;
    assert_eq!(next_message(&mut quitter).await, prove);
    let cancelled = WorkerMessage::NotProven {
        job: JobId(0),
        reason: NotProvenReason::Cancelled,
    };
    write_message(&mut quitter, &cancelled)
        .await
        .expect("written");
    // The fourth proves it.
    let mut worker = connect(&pool, FORMAT).await;
    assert_eq!(next_message(&mut worker).await, prove);
    write_message(&mut worker, &proven(JobId(0), &[4]))
        .await
        .expect("written");
    assert_eq!(answer.await, Ok(Ok(finished(&[4]))));
    wait_for_workers(&pool, 1).await;
}

#[tokio::test]
async fn test_an_abandoned_range_is_cancelled_on_its_worker_and_dropped_from_the_queue() {
    let pool = pool().await;
    let mut worker = connect(&pool, FORMAT).await;
    let on_worker = pool.submit(JobId(0), signatures(1, 2));
    let waiting = pool.submit(JobId(1), signatures(2, 2));
    let live_range = signatures(3, 2);
    assert!(matches!(
        next_message(&mut worker).await,
        ProverMessage::Prove { job: JobId(0), .. }
    ));

    pool.abandon_before(JobId(2));
    let live = pool.submit(JobId(2), live_range.clone());
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Cancel { job: JobId(0) }
    );
    // The worker answers the cancelled range; only then does it get the next one, which is
    // the live one: the abandoned range that waited is never sent.
    let cancelled = WorkerMessage::NotProven {
        job: JobId(0),
        reason: NotProvenReason::Cancelled,
    };
    write_message(&mut worker, &cancelled)
        .await
        .expect("written");
    assert_eq!(
        next_message(&mut worker).await,
        ProverMessage::Prove {
            job: JobId(2),
            signatures: live_range
        }
    );
    // Neither abandoned range is answered.
    assert!(on_worker.await.is_err());
    assert!(waiting.await.is_err());
    write_message(&mut worker, &proven(JobId(2), &[2]))
        .await
        .expect("written");
    assert_eq!(live.await, Ok(Ok(finished(&[2]))));
    assert_eq!(
        pool.num_workers(),
        1,
        "a cancelled range does not cost the worker"
    );
}

#[tokio::test]
async fn test_a_worker_of_another_format_and_a_stranger_get_no_range() {
    let pool = pool().await;
    let answer = pool.submit(JobId(0), signatures(1, 1));
    // Another proof format: the pool closes the connection.
    let mut other_format = connect(&pool, FORMAT - 1).await;
    let closed = tokio::time::timeout(
        WAIT,
        read_message::<_, ProverMessage>(&mut other_format, MAX_PROVER_MESSAGE_BYTES),
    )
    .await
    .expect("closed within the wait");
    assert!(closed.is_err(), "{closed:?}");
    // Not a worker's greeting.
    let mut stranger = TcpStream::connect(pool.local_addr())
        .await
        .expect("the pool listens");
    write_message(&mut stranger, &proven(JobId(0), &[1]))
        .await
        .expect("written");
    let closed = tokio::time::timeout(
        WAIT,
        read_message::<_, ProverMessage>(&mut stranger, MAX_PROVER_MESSAGE_BYTES),
    )
    .await
    .expect("closed within the wait");
    assert!(closed.is_err(), "{closed:?}");
    assert_eq!(pool.num_workers(), 0);

    // The range still waits for a worker of the pool's format.
    let mut worker = connect(&pool, FORMAT).await;
    assert!(matches!(
        next_message(&mut worker).await,
        ProverMessage::Prove { job: JobId(0), .. }
    ));
    write_message(&mut worker, &proven(JobId(0), &[6]))
        .await
        .expect("written");
    assert_eq!(answer.await, Ok(Ok(finished(&[6]))));
}

#[tokio::test]
async fn test_a_connection_past_the_cap_is_closed_and_one_that_leaves_frees_its_place() {
    let pool = pool().await;
    let mut workers = Vec::new();
    for _ in 0..MAX_WORKER_CONNECTIONS {
        workers.push(connect(&pool, FORMAT).await);
    }
    wait_for_workers(&pool, MAX_WORKER_CONNECTIONS).await;
    // One more: the pool closes it without reading its greeting, so it reads the end.
    let mut one_too_many = connect(&pool, FORMAT).await;
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(WAIT, one_too_many.read(&mut byte))
        .await
        .expect("closed within the wait");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    assert_eq!(pool.num_workers(), MAX_WORKER_CONNECTIONS);

    // A worker leaves, and the next connection is a worker again.
    drop(workers.pop());
    wait_for_workers(&pool, MAX_WORKER_CONNECTIONS - 1).await;
    workers.push(connect(&pool, FORMAT).await);
    wait_for_workers(&pool, MAX_WORKER_CONNECTIONS).await;
}

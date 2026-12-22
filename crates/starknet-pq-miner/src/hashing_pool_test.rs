use std::time::Duration;

use starknet_pq_pow::aux_pow::ChainId;
use starknet_pq_pow::bitcoin_job::{BitcoinJob, BitcoinJobError};
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_primitives::{BlockHash, Digest};

use super::*;

const CHAIN_ID: ChainId = ChainId(0x5350);
const PROCESS_START: u64 = 0x0123_4567_89ab_cdef;
/// One header in 16 meets it on average.
fn one_in_16() -> CompactTarget {
    CompactTarget::from_bits(0x200f_ffff).expect("a canonical target in range")
}
/// No header meets it in the time a test runs: one in 2^192 does.
const NEVER_MET: CompactTarget = CompactTarget::HARDEST;
/// How long a test waits for the threads before it fails.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a test watches to see that the threads did nothing.
const QUIET_TIME: Duration = Duration::from_millis(200);

fn work(hash_byte: u8, target: CompactTarget) -> AuxWork {
    AuxWork {
        block_hash: BlockHash(Digest([hash_byte; 32])),
        target,
    }
}

/// Work on a block hash that holds the merged-mining magic, which no job can commit to.
fn work_without_job() -> AuxWork {
    // The coinbase carries the block hash reversed, so these bytes read as the magic there.
    let mut block_hash_bytes = [3u8; 32];
    block_hash_bytes[..4].copy_from_slice(&[0x6d, 0x6d, 0xbe, 0xfa]);
    let work = AuxWork {
        block_hash: BlockHash(Digest(block_hash_bytes)),
        target: CompactTarget::EASIEST,
    };
    assert_eq!(
        BitcoinJob::new(&work.block_hash, PROCESS_START).err(),
        Some(BitcoinJobError::MagicInBlockHash)
    );
    work
}

fn config(num_threads: u16) -> HashingPoolConfig {
    HashingPoolConfig {
        num_threads: NonZeroU16::new(num_threads).unwrap(),
        process_start: PROCESS_START,
        batch_size: NonZeroU32::new(256).unwrap(),
    }
}

fn pool(num_threads: u16) -> (HashingPool, Receiver<FoundProof>, Arc<HashingStats>) {
    let stats = Arc::new(HashingStats::default());
    let (pool, found) = HashingPool::spawn(config(num_threads), &stats).unwrap();
    (pool, found, stats)
}

/// The next proof, or `None` when the threads ended.
async fn next_proof(found: &mut Receiver<FoundProof>) -> Option<FoundProof> {
    tokio::time::timeout(TEST_TIMEOUT, found.recv())
        .await
        .unwrap_or_else(|_| panic!("no proof and no end of the threads within {TEST_TIMEOUT:?}"))
}

/// The first proof the thread on `extra_nonces` finds for `work`.
fn first_proof_of(work: AuxWork, extra_nonces: ExtraNonceRun) -> FoundProof {
    let job = BitcoinJob::new(&work.block_hash, extra_nonces.first()).unwrap();
    let nonce = (0u32..)
        .find(|&nonce| {
            work.target
                .full()
                .is_met_by(&job.aux_pow(nonce).pow_digest())
        })
        .unwrap();
    FoundProof {
        work,
        aux_pow: job.aux_pow(nonce),
    }
}

#[tokio::test]
async fn every_thread_finds_the_first_proof_of_its_own_extra_nonces() {
    let work = work(1, one_in_16());
    let config = config(3);
    let mut expected_proofs: Vec<FoundProof> =
        ExtraNonceRun::split(config.process_start, config.num_threads)
            .into_iter()
            .map(|extra_nonces| first_proof_of(work, extra_nonces))
            .collect();
    let (pool, mut found, _stats) = pool(3);
    pool.set_work(Some(work));

    while !expected_proofs.is_empty() {
        let proof = next_proof(&mut found).await.unwrap();
        assert_eq!(proof.work, work);
        assert_eq!(
            proof.aux_pow.check(&work.block_hash, CHAIN_ID, work.target),
            Ok(())
        );
        expected_proofs.retain(|expected| *expected != proof);
    }
}

#[tokio::test]
async fn a_pool_without_work_hashes_nothing() {
    let (pool, mut found, stats) = pool(2);

    // A fixed wait, to show that nothing happens: idle threads compute no hash.
    tokio::time::sleep(QUIET_TIME).await;
    assert_eq!(stats.hashes.load(Ordering::Relaxed), 0);
    assert!(found.try_recv().is_err());

    // The same threads hash once they are given work.
    let work = work(1, one_in_16());
    pool.set_work(Some(work));
    assert_eq!(next_proof(&mut found).await.unwrap().work, work);
}

#[tokio::test]
async fn other_work_replaces_the_work_the_threads_are_on() {
    let unmet_work = work(1, NEVER_MET);
    let other_work = work(2, one_in_16());
    let (pool, mut found, stats) = pool(2);
    pool.set_work(Some(unmet_work));
    // The threads are on the first work: they hash, and find nothing.
    threads_hashing(&stats).await;

    pool.set_work(Some(other_work));
    let proof = next_proof(&mut found).await.unwrap();
    assert_eq!(proof.work, other_work);
    assert_eq!(
        proof
            .aux_pow
            .check(&other_work.block_hash, CHAIN_ID, other_work.target),
        Ok(())
    );
}

#[tokio::test]
async fn taking_the_work_away_stops_the_threads() {
    let work = work(1, one_in_16());
    let (pool, mut found, stats) = pool(2);
    pool.set_work(Some(work));
    next_proof(&mut found).await.unwrap();

    pool.set_work(None);
    // Each thread finishes the batch it is on; the count then stands still. The proofs are
    // taken as they come, so that no thread waits for room.
    let hashes_once_idle = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let hashes_before = stats.hashes.load(Ordering::Relaxed);
            tokio::time::sleep(QUIET_TIME).await;
            while found.try_recv().is_ok() {}
            if stats.hashes.load(Ordering::Relaxed) == hashes_before {
                break hashes_before;
            }
        }
    })
    .await
    .expect("the threads go idle");
    // A thread that waited for room has sent its proof by now; with those taken, the queue
    // stays empty.
    while found.try_recv().is_ok() {}
    // A fixed wait, to show that nothing happens: the idle threads stay idle.
    tokio::time::sleep(QUIET_TIME).await;
    assert_eq!(stats.hashes.load(Ordering::Relaxed), hashes_once_idle);
}

#[tokio::test]
async fn work_no_job_can_commit_to_is_not_hashed_and_other_work_is() {
    let (pool, mut found, stats) = pool(2);
    pool.set_work(Some(work_without_job()));

    // A fixed wait, to show that nothing happens: the target is the easiest, so any hash
    // would be a proof.
    tokio::time::sleep(QUIET_TIME).await;
    assert_eq!(stats.hashes.load(Ordering::Relaxed), 0);
    assert!(found.try_recv().is_err());

    let work = work(1, one_in_16());
    pool.set_work(Some(work));
    assert_eq!(next_proof(&mut found).await.unwrap().work, work);
}

#[tokio::test]
async fn dropping_the_pool_ends_the_threads() {
    let (pool, mut found, _stats) = pool(3);
    pool.set_work(Some(work(1, NEVER_MET)));

    drop(pool);
    // The channel closes when the last thread has dropped its sender.
    assert_eq!(next_proof(&mut found).await, None);
}

#[tokio::test]
async fn dropping_the_pool_ends_idle_threads() {
    let (pool, mut found, _stats) = pool(3);

    drop(pool);
    assert_eq!(next_proof(&mut found).await, None);
}

/// Waits until the threads have hashed something.
async fn threads_hashing(stats: &HashingStats) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        while stats.hashes.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the threads hash the work they were given");
}

#[tokio::test]
async fn dropping_the_receiver_ends_threads_that_find_no_proof() {
    let (pool, found, stats) = pool(2);
    pool.set_work(Some(work(1, NEVER_MET)));
    threads_hashing(&stats).await;

    drop(found);
    // The pool is still held, so only the dropped receiver ends the threads: the count
    // then stands still.
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let hashes_before = stats.hashes.load(Ordering::Relaxed);
            tokio::time::sleep(QUIET_TIME).await;
            if stats.hashes.load(Ordering::Relaxed) == hashes_before {
                break;
            }
        }
    })
    .await
    .expect("the threads end");
    drop(pool);
}

#[tokio::test]
async fn a_full_queue_of_proofs_makes_the_threads_wait_and_loses_none() {
    let work = work(1, CompactTarget::EASIEST);
    let (pool, mut found, stats) = pool(1);
    pool.set_work(Some(work));

    // One hash in two is a proof. The thread fills the queue, finds one more and waits for
    // room: it has hashed up to the header nonce of that proof.
    let job = BitcoinJob::new(&work.block_hash, PROCESS_START).unwrap();
    let proof_nonces: Vec<u32> = (0u32..)
        .filter(|&nonce| {
            work.target
                .full()
                .is_met_by(&job.aux_pow(nonce).pow_digest())
        })
        .take(FOUND_PROOFS_CAPACITY + 1)
        .collect();
    let last_proof_nonce = *proof_nonces
        .last()
        .expect("the queue holds a proof or more");
    let num_hashes_before_waiting = u64::from(last_proof_nonce) + 1;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while stats.hashes.load(Ordering::Relaxed) < num_hashes_before_waiting {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the thread fills the queue");
    // A fixed wait, to show that nothing happens: the thread hashes no further.
    tokio::time::sleep(QUIET_TIME).await;
    assert_eq!(
        stats.hashes.load(Ordering::Relaxed),
        num_hashes_before_waiting
    );

    // The proofs come in the order of the header nonces: none was dropped.
    for nonce in proof_nonces {
        assert_eq!(
            next_proof(&mut found).await,
            Some(FoundProof {
                work,
                aux_pow: job.aux_pow(nonce),
            })
        );
    }
}

use core::num::{NonZeroU16, NonZeroU32};
use std::sync::Mutex;

use serde_json::{Value, json};
use starknet_pq_ledger_core::{BlockHash, Digest};
use starknet_pq_pow::aux_pow::ChainId;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::submitted_aux_pow::read_submitted_aux_pow;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::aux_block::block_hash_to_get_hex;
use crate::aux_rpc_endpoint::AuxRpcEndpoint;
use crate::hashing_pool::{HashingPoolConfig, HashingStats};
use crate::http_test_support::read_request;

const CHAIN_ID: ChainId = ChainId(0x5350);
/// How long a test waits for the task before it fails.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a test watches to see that nothing happens.
const QUIET_TIME: Duration = Duration::from_millis(200);
/// A poll interval short enough for a test to see many polls.
const SHORT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// A poll interval no test lasts: a poll within it was not made by the clock.
const NEVER_BY_THE_CLOCK: Duration = Duration::from_secs(3600);

fn reward_address() -> Address {
    Address::from([0xa4; 32])
}

fn block_hash(hash_byte: u8) -> BlockHash {
    BlockHash(Digest([hash_byte; 32]))
}

/// The answer to `createauxblock` for the block `hash_byte` names, at the target of `bits`.
fn aux_block_answer(hash_byte: u8, bits: CompactTarget) -> Value {
    json!({
        "hash": block_hash_to_get_hex(&block_hash(hash_byte)),
        "chainid": CHAIN_ID.0,
        "previousblockhash": "00".repeat(32),
        "coinbasevalue": 5_000_000_000_u64,
        "bits": bits.to_string(),
        "height": 7,
        "target": "00".repeat(32),
    })
}

/// What a stub producer does with a call.
enum StubAnswer {
    Result(Value),
    /// A JSON-RPC error with this code.
    Error(i64),
    /// The stub reads the call and never answers it.
    Silence,
}

/// One call a stub producer read: its method and its positional parameters.
#[derive(Clone, Debug, PartialEq)]
struct ReceivedCall {
    method: String,
    params: Value,
}

/// A stub of a producer's mining RPC. It reads one call per connection, records it, and
/// answers what `answer_of` says for the call and the number of calls read before it.
struct StubProducer {
    host_and_port: String,
    calls: Arc<Mutex<Vec<ReceivedCall>>>,
}

impl StubProducer {
    async fn start(
        answer_of: impl Fn(&ReceivedCall, usize) -> StubAnswer + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_and_port = listener.local_addr().unwrap().to_string();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded_calls = Arc::clone(&calls);
        let answer_of = Arc::new(answer_of);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let recorded_calls = Arc::clone(&recorded_calls);
                let answer_of = Arc::clone(&answer_of);
                tokio::spawn(async move {
                    serve_one_call(stream, &recorded_calls, answer_of.as_ref()).await;
                });
            }
        });
        Self {
            host_and_port,
            calls,
        }
    }

    fn client(&self) -> AuxRpcClient {
        let url = format!("http://{}", self.host_and_port);
        AuxRpcClient::new(AuxRpcEndpoint::from_url(&url).unwrap(), None)
    }

    fn calls(&self) -> Vec<ReceivedCall> {
        self.calls.lock().unwrap().clone()
    }

    /// The first `num_calls` calls, once the stub has read that many.
    async fn first_calls(&self, num_calls: usize) -> Vec<ReceivedCall> {
        eventually(&format!("{num_calls} calls to the stub producer"), || {
            let calls = self.calls();
            (calls.len() >= num_calls).then(|| calls[..num_calls].to_vec())
        })
        .await
    }
}

async fn serve_one_call(
    mut stream: TcpStream,
    recorded_calls: &Mutex<Vec<ReceivedCall>>,
    answer_of: &(impl Fn(&ReceivedCall, usize) -> StubAnswer + Sync),
) {
    let Some((_, request)) = read_request(&mut stream).await else {
        return;
    };
    let call = ReceivedCall {
        method: request["method"].as_str().unwrap().to_owned(),
        params: request["params"].clone(),
    };
    let answer = {
        let mut recorded_calls = recorded_calls.lock().unwrap();
        let answer = answer_of(&call, recorded_calls.len());
        recorded_calls.push(call);
        answer
    };
    let response_body = match answer {
        StubAnswer::Result(result) => json!({"jsonrpc": "2.0", "id": 1, "result": result}),
        StubAnswer::Error(code) => json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": code, "message": "stub"},
        }),
        StubAnswer::Silence => {
            // Holds the connection open until the client gives up and closes it.
            let _ = stream.read(&mut [0u8; 1]).await;
            return;
        }
    }
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{response_body}",
        response_body.len()
    );
    // A task that was aborted may have closed first.
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The value `condition` gives, once it gives one.
async fn eventually<T>(waited_for: &str, condition: impl Fn() -> Option<T>) -> T {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(value) = condition() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{waited_for}: not within {TEST_TIMEOUT:?}"))
}

/// A running task with one hashing thread, against `producer`.
struct RunningFetcher {
    task: JoinHandle<()>,
    fetcher_stats: Arc<FetcherStats>,
    hashing_stats: Arc<HashingStats>,
}

impl RunningFetcher {
    fn start(producer: &StubProducer, poll_interval: Duration, call_timeout: Duration) -> Self {
        let hashing_stats = Arc::new(HashingStats::default());
        let (hashing_pool, found_proofs) = HashingPool::spawn(
            HashingPoolConfig {
                num_threads: NonZeroU16::new(1).unwrap(),
                process_start: 0x0123_4567_89ab_cdef,
                batch_size: NonZeroU32::new(16).unwrap(),
            },
            &hashing_stats,
        )
        .unwrap();
        let fetcher_stats = Arc::new(FetcherStats::default());
        let task = spawn(
            producer.client(),
            FetcherConfig {
                reward_address: reward_address(),
                poll_interval,
                call_timeout,
            },
            hashing_pool,
            found_proofs,
            Arc::clone(&fetcher_stats),
        )
        .unwrap();
        Self {
            task,
            fetcher_stats,
            hashing_stats,
        }
    }

    fn hashes(&self) -> u64 {
        self.hashing_stats.hashes.load(Ordering::Relaxed)
    }
}

impl Drop for RunningFetcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn create_call() -> ReceivedCall {
    ReceivedCall {
        method: "createauxblock".to_owned(),
        params: json!([format!("0x{}", reward_address())]),
    }
}

/// A stub that answers every `createauxblock` with easy work for block 1 and every
/// `submitauxblock` with `submit_answer()`.
async fn producer_of_easy_work(
    submit_answer: impl Fn() -> StubAnswer + Send + Sync + 'static,
) -> StubProducer {
    StubProducer::start(move |call, _| match call.method.as_str() {
        "createauxblock" => StubAnswer::Result(aux_block_answer(1, CompactTarget::EASIEST)),
        _ => submit_answer(),
    })
    .await
}

#[test]
fn the_default_config_polls_every_second_and_waits_five_for_a_call() {
    assert_eq!(
        FetcherConfig::new(reward_address()),
        FetcherConfig {
            reward_address: reward_address(),
            poll_interval: Duration::from_secs(1),
            call_timeout: Duration::from_secs(5),
        }
    );
}

/// What `spawn` answers for a config of these durations, against a stub that gives work
/// no hash meets in a test's time. A task that started is aborted.
async fn spawn_with(
    poll_interval: Duration,
    call_timeout: Duration,
) -> Result<(), FetcherConfigError> {
    let producer =
        StubProducer::start(|_, _| StubAnswer::Result(aux_block_answer(1, CompactTarget::HARDEST)))
            .await;
    let (hashing_pool, found_proofs) = HashingPool::spawn(
        HashingPoolConfig {
            num_threads: NonZeroU16::new(1).unwrap(),
            process_start: 0,
            batch_size: NonZeroU32::new(16).unwrap(),
        },
        &Arc::new(HashingStats::default()),
    )
    .unwrap();
    spawn(
        producer.client(),
        FetcherConfig {
            reward_address: reward_address(),
            poll_interval,
            call_timeout,
        },
        hashing_pool,
        found_proofs,
        Arc::new(FetcherStats::default()),
    )
    .map(|task| task.abort())
}

#[tokio::test]
async fn a_zero_duration_in_the_config_starts_no_task_and_the_shortest_starts_one() {
    let shortest = Duration::from_nanos(1);
    assert_eq!(
        spawn_with(Duration::ZERO, shortest).await,
        Err(FetcherConfigError::ZeroPollInterval)
    );
    assert_eq!(
        spawn_with(shortest, Duration::ZERO).await,
        Err(FetcherConfigError::ZeroCallTimeout)
    );
    assert_eq!(spawn_with(shortest, shortest).await, Ok(()));
}

#[test]
fn work_is_the_answers_block_at_the_target_of_its_bits() {
    let bits = CompactTarget::from_bits(0x1d00_ffff).unwrap();
    assert_eq!(
        work_of(&AuxBlock::from_json(&aux_block_answer(1, bits)).unwrap()),
        AuxWork {
            block_hash: block_hash(1),
            target: bits,
        }
    );
}

#[tokio::test]
async fn a_proof_is_handed_in_as_aux_pow_bytes_and_work_is_asked_for_at_once() {
    let producer = producer_of_easy_work(|| StubAnswer::Result(json!(true))).await;
    let fetcher = RunningFetcher::start(&producer, NEVER_BY_THE_CLOCK, TEST_TIMEOUT);

    // The poll at the start, the proof, and a poll that the clock did not make.
    let calls = producer.first_calls(3).await;
    assert_eq!(calls[0], create_call());
    assert_eq!(calls[1].method, "submitauxblock");
    assert_eq!(calls[2], create_call());

    let submit_params = calls[1].params.as_array().unwrap();
    assert_eq!(submit_params.len(), 2);
    assert_eq!(
        submit_params[0],
        json!(block_hash_to_get_hex(&block_hash(1)))
    );
    let aux_pow_hex = submit_params[1].as_str().unwrap();
    let aux_pow_bytes: Vec<u8> = (0..aux_pow_hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&aux_pow_hex[index..index + 2], 16).unwrap())
        .collect();
    let aux_pow = read_submitted_aux_pow(&aux_pow_bytes).unwrap();
    let easiest_work =
        work_of(&AuxBlock::from_json(&aux_block_answer(1, CompactTarget::EASIEST)).unwrap());
    assert_eq!(
        aux_pow.check(&block_hash(1), CHAIN_ID, easiest_work.target),
        Ok(())
    );

    eventually("an accepted proof is counted", || {
        (fetcher
            .fetcher_stats
            .proofs_accepted
            .load(Ordering::Relaxed)
            >= 1)
            .then_some(())
    })
    .await;
    assert_eq!(
        fetcher.fetcher_stats.proofs_refused.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fetcher.fetcher_stats.submits_failed.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fetcher.fetcher_stats.polls_failed.load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn a_refused_proof_is_counted_and_work_is_asked_for_at_once() {
    let producer = producer_of_easy_work(|| StubAnswer::Result(json!(false))).await;
    let fetcher = RunningFetcher::start(&producer, NEVER_BY_THE_CLOCK, TEST_TIMEOUT);

    let calls = producer.first_calls(3).await;
    assert_eq!(calls[1].method, "submitauxblock");
    assert_eq!(calls[2], create_call());
    eventually("a refused proof is counted", || {
        (fetcher.fetcher_stats.proofs_refused.load(Ordering::Relaxed) >= 1).then_some(())
    })
    .await;
    assert_eq!(
        fetcher
            .fetcher_stats
            .proofs_accepted
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fetcher.fetcher_stats.submits_failed.load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn a_failed_submit_is_counted_not_made_again_and_work_is_asked_for_at_once() {
    // -8: the producer does not know the block.
    let producer = producer_of_easy_work(|| StubAnswer::Error(-8)).await;
    let fetcher = RunningFetcher::start(&producer, NEVER_BY_THE_CLOCK, TEST_TIMEOUT);

    // Every proof is handed in once: after each submit comes a poll, not the submit again.
    let calls = producer.first_calls(5).await;
    assert_eq!(calls[1].method, "submitauxblock");
    assert_eq!(calls[2], create_call());
    assert_eq!(calls[3].method, "submitauxblock");
    // The second submit is the thread's next proof, another header than the first.
    assert_ne!(calls[3].params, calls[1].params);
    assert_eq!(calls[4], create_call());
    eventually("failed submits are counted", || {
        (fetcher.fetcher_stats.submits_failed.load(Ordering::Relaxed) >= 2).then_some(())
    })
    .await;
    assert_eq!(
        fetcher
            .fetcher_stats
            .proofs_accepted
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fetcher.fetcher_stats.proofs_refused.load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn a_submit_that_is_not_answered_in_time_is_a_failed_submit() {
    let producer = producer_of_easy_work(|| StubAnswer::Silence).await;
    // Polls by the clock too, so that a poll that took longer than the limit is made again.
    let fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, Duration::from_millis(50));

    eventually("a submit that is not answered is counted", || {
        (fetcher.fetcher_stats.submits_failed.load(Ordering::Relaxed) >= 1).then_some(())
    })
    .await;
    // The task went on to ask for work.
    let call_after_submit = eventually("a call after the submit", || {
        let calls = producer.calls();
        let submit_index = calls
            .iter()
            .position(|call| call.method == "submitauxblock")?;
        calls.get(submit_index + 1).cloned()
    })
    .await;
    assert_eq!(call_after_submit, create_call());
    assert_eq!(
        fetcher
            .fetcher_stats
            .proofs_accepted
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fetcher.fetcher_stats.proofs_refused.load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn the_threads_are_idle_until_a_poll_gives_work() {
    // -10: the producer is syncing.
    let producer = StubProducer::start(|_, _| StubAnswer::Error(-10)).await;
    let fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, TEST_TIMEOUT);

    // A failed poll is followed by the next, an interval later.
    eventually("failed polls are counted", || {
        (fetcher.fetcher_stats.polls_failed.load(Ordering::Relaxed) >= 3).then_some(())
    })
    .await;
    assert!(producer.calls().iter().all(|call| *call == create_call()));
    assert_eq!(fetcher.hashes(), 0);
}

#[tokio::test]
async fn a_failed_poll_leaves_the_threads_on_the_last_work() {
    let failures = [
        // -10: the producer is syncing.
        || StubAnswer::Error(-10),
        // An answer that is not work: `bits` of the target zero.
        || {
            let mut answer = aux_block_answer(2, CompactTarget::EASIEST);
            answer["bits"] = json!("00000000");
            StubAnswer::Result(answer)
        },
    ];
    for failure in failures {
        // Work no hash meets in a test's time, once; then the failure.
        let producer = StubProducer::start(move |_, num_calls_before| {
            if num_calls_before == 0 {
                StubAnswer::Result(aux_block_answer(1, CompactTarget::HARDEST))
            } else {
                failure()
            }
        })
        .await;
        let fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, TEST_TIMEOUT);

        eventually("failed polls are counted", || {
            (fetcher.fetcher_stats.polls_failed.load(Ordering::Relaxed) >= 2).then_some(())
        })
        .await;
        // The threads still hash after the polls failed.
        let hashes_after_failures = fetcher.hashes();
        eventually("the threads go on hashing", || {
            (fetcher.hashes() > hashes_after_failures).then_some(())
        })
        .await;
        assert!(producer.calls().iter().all(|call| *call == create_call()));
    }
}

#[tokio::test]
async fn a_poll_that_is_not_answered_in_time_is_a_failed_poll_and_the_next_is_made() {
    let producer = StubProducer::start(|_, _| StubAnswer::Silence).await;
    let fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, Duration::from_millis(50));

    eventually("polls that time out are counted", || {
        (fetcher.fetcher_stats.polls_failed.load(Ordering::Relaxed) >= 2).then_some(())
    })
    .await;
    assert!(producer.calls().len() >= 2);
    assert_eq!(fetcher.hashes(), 0);
}

#[tokio::test]
async fn other_work_from_a_poll_replaces_the_work_the_threads_are_on() {
    // Two polls give work no hash meets in a test's time, the later ones easy work for
    // another block.
    let producer = StubProducer::start(|call, num_calls_before| {
        match (call.method.as_str(), num_calls_before) {
            ("createauxblock", 0 | 1) => {
                StubAnswer::Result(aux_block_answer(1, CompactTarget::HARDEST))
            }
            ("createauxblock", _) => {
                StubAnswer::Result(aux_block_answer(2, CompactTarget::EASIEST))
            }
            _ => StubAnswer::Result(json!(true)),
        }
    })
    .await;
    let _fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, TEST_TIMEOUT);

    let submit = eventually("a proof is handed in", || {
        producer
            .calls()
            .into_iter()
            .find(|call| call.method == "submitauxblock")
    })
    .await;
    assert_eq!(
        submit.params[0],
        json!(block_hash_to_get_hex(&block_hash(2)))
    );
}

#[tokio::test]
async fn polls_by_the_clock_are_an_interval_apart() {
    let producer =
        StubProducer::start(|_, _| StubAnswer::Result(aux_block_answer(1, CompactTarget::HARDEST)))
            .await;
    let _fetcher = RunningFetcher::start(&producer, Duration::from_secs(3600), TEST_TIMEOUT);

    producer.first_calls(1).await;
    // A fixed wait, to show that nothing happens: with no proof, the next poll waits for
    // the interval.
    tokio::time::sleep(QUIET_TIME).await;
    assert_eq!(producer.calls(), vec![create_call()]);
}

#[tokio::test]
async fn aborting_the_task_ends_the_hashing_threads() {
    let producer =
        StubProducer::start(|_, _| StubAnswer::Result(aux_block_answer(1, CompactTarget::HARDEST)))
            .await;
    let fetcher = RunningFetcher::start(&producer, SHORT_POLL_INTERVAL, TEST_TIMEOUT);
    eventually("the threads hash", || (fetcher.hashes() > 0).then_some(())).await;

    fetcher.task.abort();
    // The aborted task drops the pool: the threads end after their batch, and the count
    // then stands still.
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let hashes_before = fetcher.hashes();
            tokio::time::sleep(QUIET_TIME).await;
            if fetcher.hashes() == hashes_before {
                break;
            }
        }
    })
    .await
    .expect("the threads end");
}

//! The metrics endpoint: the process's figures in the Prometheus text exposition format
//! (version 0.0.4), and the HTTP answer to a scrape of `GET /metrics`.
//!
//! The endpoint is for a monitoring system inside the deployment. It is not authenticated and
//! not encrypted, and it answers one small request per connection.

use core::fmt::{self, Write as _};
use core::num::NonZeroU16;
use std::io;
use std::time::Duration;

use starknet_pq_api::api_counters::{ApiCounts, ApiMethod, SubmitAnswer};
use starknet_pq_api::mining_counters::{
    CalledMethod, MiningCounts, RequestRefusal, SubmissionOutcome,
};
use starknet_pq_ledger_core::{GasAmount, SignatureScheme};
use starknet_pq_metrics::histogram::Histogram;
use starknet_pq_net::discovery_stats::{DialKind, DiscoveryCounts, DiscoverySizes};
use starknet_pq_net::message_stats::{MessageKindStats, NUM_MESSAGE_KINDS, SEND_WAIT_BOUNDS_MS};
use starknet_pq_net::proof_check_stats::ProofCheckCounts;
use starknet_pq_net::verification_stats::SchemeVerification;
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::duration_counts::DurationCounts;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::node::NodeMetrics;
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::refusal_counts::RefusalReason;
use starknet_pq_p2p::signature_type::{SignatureType, SignatureTypeTotals, TypeTotals};
use starknet_pq_p2p::units::ChainId;
use starknet_pq_pow::work::Work;
use starknet_pq_producer::runner::Status;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::rpc_miner::RpcMinerStatus;

/// The path a scrape asks for.
const METRICS_PATH: &str = "/metrics";
/// The most bytes of a request that are read. A scrape's request is a few hundred bytes.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024;
/// How long a connection has to send its request and take the answer.
pub const SCRAPE_TIMEOUT: Duration = Duration::from_secs(5);
/// Scrapes answered at the same time; a connection beyond them is closed unanswered.
pub const MAX_CONCURRENT_SCRAPES: usize = 16;
/// How long the endpoint waits after an accept that failed: one that fails for lack of file
/// descriptors fails again at once.
pub const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The end of a request's head.
const HEAD_END: &[u8] = b"\r\n\r\n";
/// Microseconds in a millisecond and in a second: a histogram's sum is written in seconds.
const MICROS_PER_MILLI: u64 = 1_000;
const MICROS_PER_SECOND: u64 = 1_000_000;

/// What the process is in its network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A node of `spq-devnet run`: it relays, validates and produces blocks for the miners
    /// that call it.
    Node,
    /// Follows the chain and sends payments.
    TxSimulator,
    /// Follows the chain and proves its authorizations (design §8.9): `spq-prover prove`.
    Prover,
    /// Hashes the work of one producer's mining calls and runs no node: `spq-miner`.
    Miner,
}

impl Role {
    /// The value of the `role` label.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::TxSimulator => "tx-simulator",
            Self::Prover => "prover",
            Self::Miner => "miner",
        }
    }
}

/// What does not change while the process runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub chain_id: ChainId,
    pub role: Role,
    /// Expected hashes per block at the genesis block's target.
    pub difficulty: u64,
    /// The network's block interval, in seconds.
    pub block_interval_secs: u64,
    /// The most gas the transactions of a block use. Delayed releases have a budget of their own.
    pub block_gas_limit: GasAmount,
    /// The most the node's pool holds.
    pub pool_limits: PoolLimits,
    /// When the process started, in seconds since the Unix epoch.
    pub start_time_secs: u64,
}

/// The process's figures at one moment: the status line's, and those only a scrape reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub status: Status,
    pub node: NodeMetrics,
    /// Blocks removed by observed reorgs since the process started.
    pub blocks_dropped: u64,
    /// Gas of the main chain's blocks above genesis.
    pub chain_gas: u128,
    /// The head's header; `None` if the node no longer had it when it was asked.
    pub head_header: Option<BlockHeader>,
    /// The time between each block that joined the main chain and its parent.
    pub block_intervals: Histogram,
    /// What the node's peer discovery holds and did.
    pub discovery: DiscoveryCounts,
    /// What the connections carried and what handling it cost, at each kind's
    /// [`Message::kind`].
    pub messages: [MessageKindStats; NUM_MESSAGE_KINDS],
    /// What verifying the signatures peers sent cost, in the order of [`SignatureScheme::ALL`].
    pub scheme_verifications: [SchemeVerification; SignatureScheme::ALL.len()],
    /// The authorization proofs verified for the node, and the time that took.
    pub proof_checks: ProofCheckCounts,
    /// Size of the database on disk: of all files of its directory, RocksDB's logs included. `None`
    /// for a process that keeps its chain in memory, or if a file could not be read.
    pub storage_file_bytes: Option<u64>,
    /// How long the writes of the database that connect a block took; `None` for a process
    /// that keeps its chain in memory.
    pub storage_connect_writes: Option<DurationCounts>,
}

/// Durations counted in buckets, as [`Exposition::histogram`] writes them: what the histograms
/// of the crates below have in common.
pub trait DurationBuckets {
    /// Each bucket's inclusive upper bound in milliseconds with the number of durations at or
    /// below it, in increasing order of the bounds.
    fn cumulative_counts(&self) -> impl Iterator<Item = (u64, u64)> + '_;

    /// The number of durations counted, those above every bound included.
    fn count(&self) -> u64;

    /// The sum of the durations counted, in microseconds.
    fn sum_micros(&self) -> u64;
}

impl DurationBuckets for Histogram {
    fn cumulative_counts(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        Self::cumulative_counts(self)
    }

    fn count(&self) -> u64 {
        Self::count(self)
    }

    fn sum_micros(&self) -> u64 {
        // A metric: it saturates, as the histogram's own sum does.
        Self::sum_ms(self).saturating_mul(MICROS_PER_MILLI)
    }
}

impl DurationBuckets for DurationCounts {
    fn cumulative_counts(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        Self::cumulative_counts(self)
    }

    fn count(&self) -> u64 {
        Self::count(self)
    }

    fn sum_micros(&self) -> u64 {
        Self::sum_micros(self)
    }
}

/// The first six bytes of `block_hash` as a big-endian number. Six bytes are exact in the
/// double a Prometheus sample is, so processes on the same head expose the same value and a
/// query can count the distinct heads of a network.
pub fn head_hash_prefix(block_hash: BlockHash) -> u64 {
    let digest = block_hash.0.as_bytes();
    let mut bytes = [0; 8];
    bytes[2..].copy_from_slice(&digest[..6]);
    u64::from_be_bytes(bytes)
}

/// The text of a scrape under construction, for [`render`] and for the lines a process built on
/// the devnet adds to it.
#[derive(Default)]
pub struct Exposition(String);

impl Exposition {
    pub const fn new() -> Self {
        Self(String::new())
    }

    /// The text written so far.
    pub fn into_text(self) -> String {
        self.0
    }

    /// The `# HELP` and `# TYPE` lines that open the metric `name`.
    fn open(&mut self, name: &str, kind: &str, help: &str) {
        // Writing to a `String` does not fail.
        let _ = writeln!(self.0, "# HELP {name} {help}");
        let _ = writeln!(self.0, "# TYPE {name} {kind}");
    }

    /// One sample of `series`, `labels` being what goes between the braces, or empty for none.
    fn sample(&mut self, series: &str, labels: &str, value: impl fmt::Display) {
        let _ = if labels.is_empty() {
            writeln!(self.0, "{series} {value}")
        } else {
            writeln!(self.0, "{series}{{{labels}}} {value}")
        };
    }

    /// A value that goes up and down.
    pub fn gauge(&mut self, name: &str, help: &str, value: impl fmt::Display) {
        self.open(name, "gauge", help);
        self.sample(name, "", value);
    }

    /// A count since the process started.
    pub fn counter(&mut self, name: &str, help: &str, value: impl fmt::Display) {
        self.open(name, "counter", help);
        self.sample(name, "", value);
    }

    /// Durations since the process started, in seconds: a cumulative count per bucket, the
    /// sum and the count.
    pub fn histogram(&mut self, name: &str, help: &str, histogram: &impl DurationBuckets) {
        self.open(name, "histogram", help);
        self.histogram_samples(name, "", histogram);
    }

    /// The samples of one histogram of the metric `name`, `labels` being what tells it from
    /// the metric's others, or empty for its only one.
    fn histogram_samples(&mut self, name: &str, labels: &str, histogram: &impl DurationBuckets) {
        let bucket = format!("{name}_bucket");
        let separator = if labels.is_empty() { "" } else { "," };
        for (upper_bound_ms, cumulative_count) in histogram.cumulative_counts() {
            let upper_bound = seconds_from_millis(upper_bound_ms);
            self.sample(
                &bucket,
                &format!("{labels}{separator}le=\"{upper_bound}\""),
                cumulative_count,
            );
        }
        self.sample(
            &bucket,
            &format!("{labels}{separator}le=\"+Inf\""),
            histogram.count(),
        );
        self.sample(
            &format!("{name}_sum"),
            labels,
            seconds_from_micros(histogram.sum_micros()),
        );
        self.sample(&format!("{name}_count"), labels, histogram.count());
    }

    /// One histogram per kind of message: the time its messages took from being queued to a
    /// peer to being written to its connection, in seconds.
    fn send_waits(
        &mut self,
        name: &str,
        help: &str,
        messages: &[MessageKindStats; NUM_MESSAGE_KINDS],
    ) {
        self.open(name, "histogram", help);
        let bucket = format!("{name}_bucket");
        for (kind_name, stats) in Message::KIND_NAMES.iter().zip(messages) {
            // A metric: the sum of a kind's buckets is the count of its messages.
            let mut cumulative_count: u64 = 0;
            for (bound_ms, count) in SEND_WAIT_BOUNDS_MS.iter().zip(stats.send_wait_counts) {
                cumulative_count = cumulative_count.saturating_add(count);
                let labels = format!(
                    "message=\"{kind_name}\",le=\"{}\"",
                    seconds_from_millis(*bound_ms)
                );
                self.sample(&bucket, &labels, cumulative_count);
            }
            let num_waits = stats
                .send_wait_counts
                .iter()
                .fold(0u64, |total, count| total.saturating_add(*count));
            let labels = format!("message=\"{kind_name}\"");
            self.sample(&bucket, &format!("{labels},le=\"+Inf\""), num_waits);
            self.sample(
                &format!("{name}_sum"),
                &labels,
                seconds_from_nanos(stats.send_wait_nanos),
            );
            self.sample(&format!("{name}_count"), &labels, num_waits);
        }
    }

    /// One counter per kind of message, and per direction when `sent` is given: `received`
    /// and `sent` pick the value out of a kind's figures.
    fn per_message_kind<V: fmt::Display>(
        &mut self,
        name: &str,
        help: &str,
        messages: &[MessageKindStats; NUM_MESSAGE_KINDS],
        received: impl Fn(&MessageKindStats) -> V,
        sent: Option<&dyn Fn(&MessageKindStats) -> V>,
    ) {
        self.open(name, "counter", help);
        for (kind_name, stats) in Message::KIND_NAMES.iter().zip(messages) {
            match sent {
                Some(sent) => {
                    let labels = format!("message=\"{kind_name}\",direction=\"received\"");
                    self.sample(name, &labels, received(stats));
                    let labels = format!("message=\"{kind_name}\",direction=\"sent\"");
                    self.sample(name, &labels, sent(stats));
                }
                None => {
                    let labels = format!("message=\"{kind_name}\"");
                    self.sample(name, &labels, received(stats));
                }
            }
        }
    }
}

/// The figures of peer discovery: the connections by kind, the address book's sizes, the dials
/// and how they ended, and the addresses exchanged with peers.
fn discovery(out: &mut Exposition, counts: &DiscoveryCounts) {
    let DiscoveryCounts {
        sizes:
            DiscoverySizes {
                num_new_addresses,
                num_tried_addresses,
                num_waiting_addresses,
                num_inbound,
                num_full_relay_outbound,
                num_blocks_only_outbound,
            },
        dials_started,
        dials_answered,
        dials_failed,
        num_inbound_refused,
        num_addresses_received,
        num_addresses_taken,
        num_addresses_added,
        num_addresses_sent,
        num_self_announcements,
    } = counts;

    let name = "spq_connections";
    out.open(
        name,
        "gauge",
        "Connections by kind: inbound (accepted), and those the node dialed, full_relay \
         (blocks, transactions and addresses) and blocks_only.",
    );
    for (kind, num_connections) in [
        ("inbound", num_inbound),
        ("full_relay", num_full_relay_outbound),
        ("blocks_only", num_blocks_only_outbound),
    ] {
        out.sample(name, &format!("kind=\"{kind}\""), num_connections);
    }
    out.counter(
        "spq_inbound_refused_total",
        "Connections refused when they were accepted: from a banned address, or past a cap.",
        num_inbound_refused,
    );

    let name = "spq_address_book_addresses";
    out.open(
        name,
        "gauge",
        "Addresses in the address book, by table: new (heard of) and tried (connected to).",
    );
    for (table, num_addresses) in [("new", num_new_addresses), ("tried", num_tried_addresses)] {
        out.sample(name, &format!("table=\"{table}\""), num_addresses);
    }
    out.gauge(
        "spq_address_book_waiting_addresses",
        "Addresses that wait for the occupant of a slot of the tried table to be tested.",
        num_waiting_addresses,
    );

    let name = "spq_dials_started_total";
    out.open(
        name,
        "counter",
        "Dials started, by kind: given (a peer the node was given), full_relay and \
         blocks_only (an address of the book, or for blocks_only an anchor, into a slot of \
         that kind), feeler (a test of an address).",
    );
    for (kind, num_dials) in DialKind::ALL.into_iter().zip(dials_started) {
        out.sample(name, &format!("kind=\"{}\"", kind.name()), num_dials);
    }
    let name = "spq_dials_ended_total";
    out.open(
        name,
        "counter",
        "Dials by kind and by how they ended: answered (the peer's handshake was taken) or \
         failed (no connection, or the peer left before a handshake that was taken).",
    );
    for (result, dials) in [("answered", dials_answered), ("failed", dials_failed)] {
        for (kind, num_dials) in DialKind::ALL.into_iter().zip(dials) {
            let labels = format!("kind=\"{}\",result=\"{result}\"", kind.name());
            out.sample(name, &labels, num_dials);
        }
    }

    out.counter(
        "spq_addresses_received_total",
        "Addresses in the Addr messages of peers.",
        num_addresses_received,
    );
    out.counter(
        "spq_addresses_taken_total",
        "Addresses received within the peer's allowance, which were reported to the address \
         book.",
        num_addresses_taken,
    );
    out.counter(
        "spq_addresses_added_total",
        "Addresses taken that the address book did not hold and added.",
        num_addresses_added,
    );
    out.counter(
        "spq_addresses_sent_total",
        "Addresses told to peers: in answers to GetAddr, forwarded, and the node's own.",
        num_addresses_sent,
    );
    out.counter(
        "spq_self_announcements_total",
        "Announcements of the node's own address queued to a peer.",
        num_self_announcements,
    );
}

/// The transactions, gas and fees of the blocks that joined the chain, by signature type.
fn signature_type_totals(out: &mut Exposition, totals: &SignatureTypeTotals) {
    let mut per_type = |name, help, value: fn(&TypeTotals) -> u128| {
        out.open(name, "counter", help);
        for (signature_type, type_totals) in SignatureType::ALL.into_iter().zip(&totals.0) {
            let labels = format!("signature_type=\"{}\"", signature_type.label());
            out.sample(name, &labels, value(type_totals));
        }
    };
    per_type(
        "spq_chain_signature_type_txs_total",
        "Transactions of the blocks that joined the chain, by the scheme of their signatures; \
         mixed is more than one scheme.",
        |totals| totals.num_txs.into(),
    );
    per_type(
        "spq_chain_signature_type_gas_total",
        "Gas of the transactions of the blocks that joined the chain, by the scheme of their \
         signatures.",
        |totals| totals.gas.0.into(),
    );
    per_type(
        "spq_chain_signature_type_fees_total",
        "Fees of the transactions of the blocks that joined the chain, in base units (10^-18 \
         STRK), by the scheme of their signatures.",
        |totals| totals.fees.0,
    );
}

/// The figures of the JSON-RPC API, for a process that serves it.
pub fn render_api(counts: &ApiCounts) -> String {
    let mut out = Exposition::new();
    let name = "spq_api_call_seconds";
    out.open(
        name,
        "histogram",
        "Time from an API method being called to its answer, by method.",
    );
    for (method, call_times) in ApiMethod::ALL.into_iter().zip(&counts.call_times) {
        out.histogram_samples(name, &format!("method=\"{}\"", method.name()), call_times);
    }
    let name = "spq_api_submissions_total";
    out.open(
        name,
        "counter",
        "Transactions submitted to the API, by outcome: pool or included, where the node holds \
         it; else the kind of the error.",
    );
    for (answer, count) in SubmitAnswer::ALL.into_iter().zip(counts.submissions) {
        out.sample(name, &format!("outcome=\"{}\"", answer.label()), count);
    }
    out.gauge(
        "spq_api_recent_senders",
        "Distinct senders whose submissions returned pool in the last hour, including retries.",
        counts.num_recent_senders,
    );
    out.0
}

/// The counts of a mining calls' port in the Prometheus text exposition format: what a
/// process that serves the port adds to [`render`]'s text. Every label is there from the
/// start, at zero.
pub fn render_mining_port(counts: &MiningCounts) -> String {
    let mut out = Exposition::new();
    let name = "spq_mining_calls_total";
    out.open(
        name,
        "counter",
        "Calls on the mining port that reached a method, by method; other is every method \
         the port does not serve.",
    );
    for (method, count) in CalledMethod::ALL.into_iter().zip(counts.calls) {
        out.sample(name, &format!("method=\"{}\"", method.label()), count);
    }
    let name = "spq_mining_submissions_total";
    out.open(
        name,
        "counter",
        "Calls of submitauxblock, by outcome: stored, the block joined the chain; else the \
         one reason it did not.",
    );
    for (outcome, count) in SubmissionOutcome::ALL.into_iter().zip(counts.submissions) {
        out.sample(name, &format!("outcome=\"{}\"", outcome.label()), count);
    }
    let name = "spq_mining_requests_refused_total";
    out.open(
        name,
        "counter",
        "Requests the mining port refused before it read a method, by reason.",
    );
    for (reason, count) in RequestRefusal::ALL.into_iter().zip(counts.refusals) {
        out.sample(name, &format!("reason=\"{}\"", reason.label()), count);
    }
    out.0
}

/// What does not change while a miner runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinerInfo {
    /// Threads that hash.
    pub num_threads: NonZeroU16,
    /// When the process started, in seconds since the Unix epoch.
    pub start_time_secs: u64,
}

/// A miner's figures (`spq-miner`) in the Prometheus text exposition format: the body
/// of the answer to a scrape of a miner. A miner runs no node, so it has none of [`render`]'s
/// figures, and its `spq_info` has the role alone: it knows no chain ID.
/// The counters count since the process started and wrap, as the status line's do.
pub fn render_miner(info: &MinerInfo, status: &RpcMinerStatus) -> String {
    let mut out = Exposition::new();
    out.open(
        "spq_info",
        "gauge",
        "The process's role, miner; always 1. A miner runs no node: it has no chain ID.",
    );
    out.sample("spq_info", &format!("role=\"{}\"", Role::Miner.name()), 1);
    out.gauge(
        "spq_process_start_time_seconds",
        "When the process started, in seconds since the Unix epoch.",
        info.start_time_secs,
    );
    out.gauge("spq_miner_threads", "Threads that hash.", info.num_threads);
    out.counter(
        "spq_miner_hashes_total",
        "SHA-256d hashes of simulated Bitcoin block headers, by all the threads.",
        status.hashes,
    );
    let name = "spq_miner_proofs_total";
    out.open(
        name,
        "counter",
        "Proofs of work the miner found, by outcome: accepted and refused, the producer \
         answered submitauxblock with true and with false; failed, the call failed or timed \
         out, or the miner dropped the proof without a call because its work was no longer \
         among the producer's answers it remembers.",
    );
    for (outcome, count) in [
        ("accepted", status.proofs_accepted),
        ("refused", status.proofs_refused),
        ("failed", status.submits_failed),
    ] {
        out.sample(name, &format!("outcome=\"{outcome}\""), count);
    }
    out.counter(
        "spq_miner_polls_failed_total",
        "Calls of createauxblock that gave no work: the call failed, timed out or answered \
         what is not work.",
        status.polls_failed,
    );
    out.0
}

/// `snapshot` and `info` in the Prometheus text exposition format: the body of the answer to
/// a scrape. Counters and histograms count since the process started. The head header's
/// metrics are there only when `snapshot.head_header` is set, the size of the storage only
/// when `snapshot.storage_file_bytes` is, and the durations of its writes only when
/// `snapshot.storage_connect_writes` is.
pub fn render(info: &ProcessInfo, snapshot: &MetricsSnapshot) -> String {
    let mut out = Exposition::new();
    let status = &snapshot.status;
    let node = &snapshot.node;

    let info_labels = format!(
        "chain_id=\"{}\",role=\"{}\"",
        info.chain_id,
        info.role.name()
    );
    out.open(
        "spq_info",
        "gauge",
        "The process's chain ID and role; always 1.",
    );
    out.sample("spq_info", &info_labels, 1);
    out.gauge(
        "spq_process_start_time_seconds",
        "When the process started, in seconds since the Unix epoch.",
        info.start_time_secs,
    );
    // The head's difficulty; the one the chain started at while the head's header is unknown.
    let difficulty = snapshot
        .head_header
        .map_or(Work::from(u128::from(info.difficulty)), |head_header| {
            head_header.difficulty_target.work()
        });
    out.gauge(
        "spq_difficulty_hashes",
        "Expected hashes per block at the head's difficulty target.",
        difficulty,
    );
    out.gauge(
        "spq_block_interval_target_seconds",
        "The network's block interval: the timeouts are multiples of it, and the difficulty \
         adjustment holds it unless the difficulty is fixed.",
        info.block_interval_secs,
    );

    out.gauge("spq_chain_height", "Height of the head.", status.height.0);
    out.gauge(
        "spq_chain_head_hash_prefix",
        "First six bytes of the head's hash as a number: equal on processes with the same head.",
        head_hash_prefix(status.head),
    );
    if let Some(head_header) = &snapshot.head_header {
        out.gauge(
            "spq_chain_head_timestamp_seconds",
            "The head header's timestamp, in seconds since the Unix epoch.",
            head_header.timestamp,
        );
        out.gauge(
            "spq_chain_head_gas_used",
            "Gas of the head's transactions.",
            head_header.gas_used,
        );
    }
    out.gauge(
        "spq_chain_gas",
        "Gas of the main chain's blocks above genesis; a reorg can lower it.",
        snapshot.chain_gas,
    );
    out.gauge(
        "spq_block_gas_limit",
        "The most gas the transactions of a block use; delayed releases have a budget of their own.",
        info.block_gas_limit.0,
    );
    out.gauge(
        "spq_chain_blocks_with_txs",
        "Main-chain blocks with at least one transaction.",
        status.blocks_with_txs,
    );
    out.gauge(
        "spq_chain_own_blocks",
        "Main-chain blocks this node stored from proofs handed in to it since it started.",
        status.own_in_chain,
    );
    out.counter(
        "spq_chain_reorgs_total",
        "Observed head changes that dropped at least one main-chain block.",
        status.num_reorgs,
    );
    out.counter(
        "spq_chain_blocks_dropped_total",
        "Blocks removed by observed reorgs.",
        snapshot.blocks_dropped,
    );
    out.gauge(
        "spq_chain_reorg_max_depth",
        "Blocks removed by the deepest observed reorg.",
        status.max_reorg_depth,
    );
    out.gauge(
        "spq_proven_height",
        "Height of the last block of the node's proven chain; 0 while it has none.",
        status.proven_height.0,
    );

    out.gauge("spq_peers", "Connected peers.", status.num_peers);
    discovery(&mut out, &snapshot.discovery);
    out.gauge(
        "spq_pool_txs",
        "Transactions in the pool, waiting for a block.",
        status.pool_size,
    );
    out.gauge(
        "spq_pool_limit_txs",
        "The most transactions the pool holds.",
        info.pool_limits.max_txs,
    );
    out.gauge(
        "spq_pool_bytes",
        "Bytes of the transactions in the pool, as encoded.",
        node.pool_bytes,
    );
    out.gauge(
        "spq_pool_limit_bytes",
        "The most bytes of transactions the pool holds.",
        info.pool_limits.max_bytes,
    );
    out.gauge(
        "spq_pending_held_bytes",
        "Bytes of the transactions held in memory for pending blocks alone.",
        node.held_bytes,
    );
    out.counter(
        "spq_txs_pooled_total",
        "Transactions that entered the pool.",
        node.txs_pooled,
    );
    let name = "spq_txs_refused_total";
    out.open(
        name,
        "counter",
        "Transactions refused by the pool, by reason; rule_not_met is every rule of execution \
         but the nonce and the balance.",
    );
    for (reason, count) in RefusalReason::ALL.into_iter().zip(node.txs_refused.0) {
        out.sample(name, &format!("reason=\"{}\"", reason.label()), count);
    }
    out.counter(
        "spq_txs_dropped_in_template_total",
        "Pool transactions dropped because they failed in a block built for a template.",
        node.txs_dropped_in_template,
    );
    out.counter(
        "spq_signatures_verified_total",
        "Transaction signatures verified.",
        node.signatures_verified,
    );
    out.counter(
        "spq_signatures_invalid_total",
        "Transaction signatures that did not verify.",
        node.invalid_signatures,
    );
    out.counter(
        "spq_proofs_verified_total",
        "Authorization proofs of listings that verified.",
        snapshot.proof_checks.num_verified,
    );
    out.counter(
        "spq_proofs_rejected_total",
        "Authorization proofs of listings that did not verify.",
        snapshot.proof_checks.num_rejected,
    );
    out.open(
        "spq_interval_syncs_total",
        "counter",
        "Syncs of an interval from proofs, by how each ended: committed, declined by its peer \
         (no interval, none in time, or one the node does not take), a fault of its peer, or \
         abandoned when its peer left.",
    );
    for (outcome, count) in [
        ("committed", node.intervals_committed),
        ("declined", node.intervals_declined),
        ("faulted", node.intervals_faulted),
        ("abandoned", node.intervals_abandoned),
    ] {
        out.sample(
            "spq_interval_syncs_total",
            &format!("outcome=\"{outcome}\""),
            count,
        );
    }
    out.counter(
        "spq_proof_verification_seconds_total",
        "Time spent verifying authorization proofs, on threads of their own: not part of \
         the time to handle a message.",
        seconds_from_nanos(snapshot.proof_checks.verification_nanos),
    );
    out.open(
        "spq_blocks_invalid_total",
        "counter",
        "Blocks that failed validation, by the validation that failed.",
    );
    out.sample(
        "spq_blocks_invalid_total",
        "validation=\"stateless\"",
        node.invalid_blocks,
    );
    out.sample(
        "spq_blocks_invalid_total",
        "validation=\"state\"",
        node.state_invalid_blocks,
    );

    out.counter(
        "spq_chain_blocks_connected_total",
        "Blocks that passed state validation and joined the chain, again each time one joins.",
        node.blocks_connected,
    );
    out.counter(
        "spq_chain_blocks_disconnected_total",
        "Blocks reverted off the chain.",
        node.blocks_disconnected,
    );
    out.counter(
        "spq_chain_txs_connected_total",
        "Transactions of the blocks that joined the chain.",
        node.txs_connected,
    );
    signature_type_totals(&mut out, &node.connected_by_signature_type);
    out.counter(
        "spq_chain_txs_disconnected_total",
        "Transactions of the blocks reverted off the chain.",
        node.txs_disconnected,
    );
    out.open(
        "spq_releases_total",
        "counter",
        "Delayed transfers the release phases of the blocks that joined the chain examined, by \
         what they did with each.",
    );
    for (effect, count) in [
        ("released", node.releases_released),
        ("rescheduled", node.releases_rescheduled),
        ("dropped_canceled", node.releases_dropped_canceled),
        (
            "dropped_insufficient_funds",
            node.releases_dropped_insufficient_funds,
        ),
    ] {
        out.sample("spq_releases_total", &format!("effect=\"{effect}\""), count);
    }
    out.histogram(
        "spq_block_interval_seconds",
        "Time between the timestamps of a block that joined the chain and of its parent.",
        &snapshot.block_intervals,
    );

    out.per_message_kind(
        "spq_messages_total",
        "Protocol messages read from and written to peers, by kind.",
        &snapshot.messages,
        |stats| stats.num_received,
        Some(&|stats| stats.num_sent),
    );
    out.per_message_kind(
        "spq_message_bytes_total",
        "Bytes of the frames of the messages read from and written to peers, by kind.",
        &snapshot.messages,
        |stats| stats.received_bytes,
        Some(&|stats| stats.sent_bytes),
    );
    out.per_message_kind(
        "spq_message_handling_seconds_total",
        "Time the node took to handle the messages read, by kind: signature verification \
         for Txs, validation and execution for blocks.",
        &snapshot.messages,
        |stats| seconds_from_nanos(stats.handling_nanos),
        None,
    );
    let scheme_verifications = || {
        SignatureScheme::ALL
            .iter()
            .zip(&snapshot.scheme_verifications)
    };
    let name = "spq_scheme_signatures_verified_total";
    out.open(
        name,
        "counter",
        "Signatures verified that came in messages whose signatures are all of one scheme, by \
         scheme.",
    );
    for (scheme, verification) in scheme_verifications() {
        out.sample(
            name,
            &format!("scheme=\"{}\"", scheme.name()),
            verification.num_signatures_verified,
        );
    }
    let name = "spq_scheme_message_handling_seconds_total";
    out.open(
        name,
        "counter",
        "Time the node took to handle the messages those signatures came in, by scheme.",
    );
    for (scheme, verification) in scheme_verifications() {
        out.sample(
            name,
            &format!("scheme=\"{}\"", scheme.name()),
            seconds_from_nanos(verification.handling_nanos),
        );
    }
    out.send_waits(
        "spq_message_send_wait_seconds",
        "Time the messages written to peers took from being queued to a peer to being \
         written to its connection, by kind: the wait behind the messages queued before.",
        &snapshot.messages,
    );

    if let Some(storage_file_bytes) = snapshot.storage_file_bytes {
        out.gauge(
            "spq_storage_file_bytes",
            "Size of the database on disk, with its logs.",
            storage_file_bytes,
        );
    }

    let prune = &node.prune;
    out.counter(
        "spq_prune_batches_total",
        "Pruning batches that deleted something.",
        prune.num_batches,
    );
    out.counter(
        "spq_prune_blocks_total",
        "Blocks a pruning batch started on: pruned of their undo record, or of their list of \
         transactions, whose rows go in that batch and those after it.",
        prune.num_blocks,
    );
    out.counter(
        "spq_prune_txs_total",
        "Transactions whose body pruning deleted.",
        prune.num_txs,
    );
    out.gauge(
        "spq_prune_lag_blocks",
        "Blocks past a cut-off of the retention that the last pruning batch left for the next, \
         the one it stopped inside included.",
        prune.lag_blocks,
    );
    out.histogram(
        "spq_prune_batch_seconds",
        "Time each pruning batch that deleted something took: its reads and its write.",
        &prune.batch_durations,
    );
    out.histogram(
        "spq_block_connect_seconds",
        "Time the node took to connect each block to the chain: its reads of the block, its \
         execution, its write and taking its transactions out of the pool.",
        &node.block_connect_durations,
    );
    out.histogram(
        "spq_tick_seconds",
        "Time each tick of the node took, whatever it did.",
        &node.tick_durations,
    );
    if let Some(storage_connect_writes) = &snapshot.storage_connect_writes {
        out.histogram(
            "spq_storage_connect_write_seconds",
            "Time each write of the database that connected a block took, to the end of its \
             commit.",
            storage_connect_writes,
        );
    }

    out.0
}

/// `millis` milliseconds in seconds, without trailing zeros: `1500` is `1.5`.
pub fn seconds_from_millis(millis: u64) -> String {
    seconds_with_fraction(millis / 1_000, &format!("{:03}", millis % 1_000))
}

/// `micros` microseconds in seconds, without trailing zeros: `1500` is `0.0015`.
fn seconds_from_micros(micros: u64) -> String {
    seconds_with_fraction(
        micros / MICROS_PER_SECOND,
        &format!("{:06}", micros % MICROS_PER_SECOND),
    )
}

/// `seconds` and the decimals `fraction` of one more, without trailing zeros.
fn seconds_with_fraction(seconds: u64, fraction: &str) -> String {
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        format!("{seconds}")
    } else {
        format!("{seconds}.{fraction}")
    }
}

/// `nanos` nanoseconds in seconds, with all nine decimals.
fn seconds_from_nanos(nanos: u64) -> String {
    format!("{}.{:09}", nanos / 1_000_000_000, nanos % 1_000_000_000)
}

/// The HTTP response to the request whose head (the request line and the headers, as far as
/// they were read) is `request_head`: `metrics` for `GET /metrics`, with or without a query,
/// and an error status for anything else.
pub fn respond(request_head: &[u8], metrics: &str) -> Vec<u8> {
    const PLAIN: &str = "text/plain; charset=utf-8";
    let bad_request = || response("400 Bad Request", PLAIN, "bad request\n");
    let request_line = request_head
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let Ok(request_line) = core::str::from_utf8(request_line) else {
        return bad_request();
    };
    let mut words = request_line.trim_end_matches('\r').split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return bad_request();
    };
    if !version.starts_with("HTTP/1.") {
        return bad_request();
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    if path != METRICS_PATH {
        return response(
            "404 Not Found",
            PLAIN,
            "not found: the metrics are at /metrics\n",
        );
    }
    if method != "GET" {
        return response("405 Method Not Allowed", PLAIN, "method not allowed\n");
    }
    response(
        "200 OK",
        "text/plain; version=0.0.4; charset=utf-8",
        metrics,
    )
}

/// A complete HTTP/1.1 response that closes the connection.
fn response(status: &str, content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The next connection to the metrics endpoint `metrics_listener`; never, without an endpoint.
///
/// # Errors
///
/// The accept failed. The caller waits [`ACCEPT_RETRY_DELAY`] before it accepts again.
pub async fn next_scrape(metrics_listener: Option<&TcpListener>) -> io::Result<TcpStream> {
    match metrics_listener {
        Some(metrics_listener) => metrics_listener.accept().await.map(|(stream, _)| stream),
        None => std::future::pending().await,
    }
}

/// Reads one request from `stream` and answers it with [`respond`], then closes the
/// connection. A connection that does not send a whole request head within
/// [`MAX_REQUEST_BYTES`] gets an error status; one that takes longer than
/// [`SCRAPE_TIMEOUT`], or fails, is dropped.
pub async fn answer_scrape(mut stream: TcpStream, metrics: String) {
    let exchange = async {
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        let complete = loop {
            if request
                .windows(HEAD_END.len())
                .any(|window| window == HEAD_END)
            {
                break true;
            }
            if request.len() >= MAX_REQUEST_BYTES {
                break false;
            }
            let wanted = chunk.len().min(MAX_REQUEST_BYTES - request.len());
            match stream.read(&mut chunk[..wanted]).await? {
                0 => break false,
                num_read => request.extend_from_slice(&chunk[..num_read]),
            }
        };
        let answer = if complete {
            respond(&request, &metrics)
        } else {
            // Without the head's end, a request line cut short could pass for a whole one.
            respond(b"", &metrics)
        };
        stream.write_all(&answer).await?;
        stream.shutdown().await
    };
    // Either way the connection is done: a scraper asks again at its next interval.
    let _ = tokio::time::timeout(SCRAPE_TIMEOUT, exchange).await;
}

#[cfg(test)]
#[path = "metrics_endpoint_test.rs"]
mod metrics_endpoint_test;

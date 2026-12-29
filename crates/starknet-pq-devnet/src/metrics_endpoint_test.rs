use core::array;
use std::fs;
use std::path::Path;
use std::time::Instant;

use serde_json::Value;
use starknet_pq_api::api_counters::ApiCounters;
use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasAmount};
use starknet_pq_p2p::duration_counts::DURATION_BOUNDS_MS;
use starknet_pq_p2p::hash::{Address, Digest};
use starknet_pq_p2p::pruning::PruneMetrics;
use starknet_pq_p2p::refusal_counts::RefusalCounts;
use starknet_pq_p2p::transaction::{Amount, SignatureScheme};
use starknet_pq_p2p::units::Height;
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_producer::chain_watch::BLOCK_INTERVAL_BOUNDS_MS;
use starknet_pq_producer::runner::Status;

use super::*;
use crate::chain_params::POOL_LIMITS;

fn head() -> BlockHash {
    let mut bytes = [0xff; 32];
    bytes[..6].copy_from_slice(&[0x00, 0x01, 0x02, 0x03, 0x04, 0x05]);
    BlockHash::from(bytes)
}

fn info(role: Role) -> ProcessInfo {
    ProcessInfo {
        chain_id: ChainId::from_static("DEV_7"),
        role,
        difficulty: 75_000_000,
        block_interval_secs: 180,
        block_gas_limit: GasAmount(450_000_000),
        pool_limits: PoolLimits {
            max_txs: 10_000,
            max_bytes: 134_217_728,
        },
        start_time_secs: 1_794_750_000,
    }
}

/// A snapshot whose every figure is a different number, so a swapped pair shows.
fn snapshot(head_header: Option<BlockHeader>) -> MetricsSnapshot {
    MetricsSnapshot {
        status: Status {
            height: Height(30),
            head: head(),
            num_peers: 3,
            pool_size: 4,
            own_in_chain: 10,
            num_reorgs: 2,
            max_reorg_depth: 5,
            blocks_with_txs: 21,
            txs_pooled: 59,
            proven_height: Height(24),
        },
        node: NodeMetrics {
            signatures_verified: 61,
            invalid_signatures: 6,
            invalid_blocks: 7,
            state_invalid_blocks: 8,
            txs_pooled: 59,
            txs_refused: RefusalCounts([12, 13, 28, 29, 31, 32, 34]),
            txs_dropped_in_template: 17,
            reorgs: 2,
            blocks_connected: 33,
            blocks_disconnected: 15,
            txs_connected: 70,
            connected_by_signature_type: SignatureTypeTotals(array::from_fn(|index| {
                let index = u8::try_from(index).unwrap();
                TypeTotals {
                    num_txs: 101 + u64::from(index),
                    gas: GasAmount(201 + u64::from(index)),
                    fees: Amount(301 + u128::from(index)),
                }
            })),
            txs_disconnected: 16,
            pool_bytes: 40,
            held_bytes: 41,
            stored_block_scans: 3,
            releases_released: 18,
            releases_rescheduled: 19,
            releases_dropped_canceled: 20,
            releases_dropped_insufficient_funds: 22,
            intervals_committed: 23,
            intervals_declined: 25,
            intervals_faulted: 26,
            intervals_abandoned: 27,
            prune: PruneMetrics {
                num_batches: 28,
                num_blocks: 29,
                num_txs: 31,
                lag_blocks: 32,
                batch_durations: durations(&[3, 40]),
            },
            block_connect_durations: durations(&[1, 150, 70_000]),
            tick_durations: durations(&[7]),
        },
        blocks_dropped: 14,
        chain_gas: 987_654,
        head_header,
        block_intervals: block_intervals(),
        discovery: DiscoveryCounts {
            sizes: DiscoverySizes {
                num_new_addresses: 601,
                num_tried_addresses: 602,
                num_waiting_addresses: 603,
                num_inbound: 604,
                num_full_relay_outbound: 605,
                num_blocks_only_outbound: 606,
            },
            dials_started: [611, 612, 613, 614],
            dials_answered: [621, 622, 623, 624],
            dials_failed: [631, 632, 633, 634],
            num_inbound_refused: 641,
            num_addresses_received: 642,
            num_addresses_taken: 643,
            num_addresses_added: 644,
            num_addresses_sent: 645,
            num_self_announcements: 646,
        },
        messages: messages(),
        scheme_verifications: array::from_fn(|index| {
            let index = u64::try_from(index).unwrap();
            SchemeVerification {
                num_signatures_verified: 401 + index,
                handling_nanos: (501 + index) * 1_000_000_000,
            }
        }),
        proof_checks: ProofCheckCounts {
            num_verified: 5,
            num_rejected: 1,
            verification_nanos: 250_000_000,
        },
        storage_file_bytes: None,
        storage_connect_writes: None,
    }
}

/// Counts of durations of `durations_ms` milliseconds each.
fn durations(durations_ms: &[u64]) -> DurationCounts {
    let mut counts = DurationCounts::default();
    for duration_ms in durations_ms {
        counts.observe(Duration::from_millis(*duration_ms));
    }
    counts
}

/// The samples of the histogram `name` over [`DURATION_BOUNDS_MS`], whose buckets hold
/// `cumulative_counts` in the order of the bounds, and that counted `count` durations of
/// `sum` seconds in all.
fn duration_samples(
    name: &str,
    cumulative_counts: [u64; DURATION_BOUNDS_MS.len()],
    sum: &str,
    count: u64,
) -> Vec<String> {
    let bounds = [
        "0.001", "0.002", "0.005", "0.01", "0.02", "0.05", "0.1", "0.2", "0.5", "1", "2", "5",
        "10", "20", "60",
    ];
    let mut samples: Vec<String> = bounds
        .iter()
        .zip(cumulative_counts)
        .map(|(bound, cumulative_count)| {
            format!("{name}_bucket{{le=\"{bound}\"}} {cumulative_count}")
        })
        .collect();
    samples.push(format!("{name}_bucket{{le=\"+Inf\"}} {count}"));
    samples.push(format!("{name}_sum {sum}"));
    samples.push(format!("{name}_count {count}"));
    samples
}

/// The samples of the node's pruning and of its loop's timings in [`snapshot`], in order.
fn prune_and_timing_samples() -> Vec<String> {
    let mut samples: Vec<String> = [
        "spq_prune_batches_total 28",
        "spq_prune_blocks_total 29",
        "spq_prune_txs_total 31",
        "spq_prune_lag_blocks 32",
    ]
    .map(str::to_string)
    .to_vec();
    // Batches of 3 and 40 ms.
    samples.extend(duration_samples(
        "spq_prune_batch_seconds",
        [0, 0, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
        "0.043",
        2,
    ));
    samples.extend(timing_samples());
    samples
}

/// The samples of the loop's timings in [`snapshot`]: blocks connected in 1 ms, 150 ms and
/// 70 s, the last above every bound, and one tick of 7 ms.
fn timing_samples() -> Vec<String> {
    let mut samples = duration_samples(
        "spq_block_connect_seconds",
        [1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2],
        "70.151",
        3,
    );
    samples.extend(duration_samples(
        "spq_tick_seconds",
        [0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        "0.007",
        1,
    ));
    samples
}

/// Intervals of 4, 10 and 700 seconds: the last is above every bound.
fn block_intervals() -> Histogram {
    let mut block_intervals = Histogram::new(BLOCK_INTERVAL_BOUNDS_MS);
    for interval_ms in [4_000, 10_000, 700_000] {
        block_intervals.observe_ms(interval_ms);
    }
    block_intervals
}

/// Figures for `Txs` (kind 3) and `BlockAnnounce` (kind 4) only.
fn messages() -> [MessageKindStats; NUM_MESSAGE_KINDS] {
    let mut messages = [MessageKindStats::default(); NUM_MESSAGE_KINDS];
    messages[3] = MessageKindStats {
        num_received: 20,
        received_bytes: 160_000,
        num_sent: 21,
        sent_bytes: 168_000,
        send_wait_nanos: 2_250_000_000,
        send_wait_counts: [15, 3, 2, 0, 1, 0],
        handling_nanos: 1_500_000_007,
    };
    messages[4] = MessageKindStats {
        num_received: 30,
        received_bytes: 6_000,
        num_sent: 31,
        sent_bytes: 6_200,
        send_wait_nanos: 12_000_000_001,
        send_wait_counts: [30, 0, 0, 0, 0, 1],
        handling_nanos: 42,
    };
    messages
}

/// The samples of the metrics that are one sample per kind of message, in order.
fn message_samples() -> Vec<String> {
    let counts = [
        (0, 0),
        (0, 0),
        (0, 0),
        (20, 21),
        (30, 31),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ];
    let bytes = [
        (0, 0),
        (0, 0),
        (0, 0),
        (160_000, 168_000),
        (6_000, 6_200),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ];
    let mut samples = Vec::new();
    for (name, values) in [
        ("spq_messages_total", counts),
        ("spq_message_bytes_total", bytes),
    ] {
        for (kind_name, (received, sent)) in Message::KIND_NAMES.iter().zip(values) {
            samples.push(format!(
                "{name}{{message=\"{kind_name}\",direction=\"received\"}} {received}"
            ));
            samples.push(format!(
                "{name}{{message=\"{kind_name}\",direction=\"sent\"}} {sent}"
            ));
        }
    }
    for (kind, kind_name) in Message::KIND_NAMES.iter().enumerate() {
        let seconds = match kind {
            3 => "1.500000007",
            4 => "0.000000042",
            _ => "0.000000000",
        };
        samples.push(format!(
            "spq_message_handling_seconds_total{{message=\"{kind_name}\"}} {seconds}"
        ));
    }
    for (count, scheme) in (401..).zip(SignatureScheme::ALL) {
        samples.push(format!(
            "spq_scheme_signatures_verified_total{{scheme=\"{}\"}} {count}",
            scheme.name()
        ));
    }
    for (seconds, scheme) in (501..).zip(SignatureScheme::ALL) {
        samples.push(format!(
            "spq_scheme_message_handling_seconds_total{{scheme=\"{}\"}} {seconds}.000000000",
            scheme.name()
        ));
    }
    for (kind, kind_name) in Message::KIND_NAMES.iter().enumerate() {
        // Cumulative counts at 1 ms, 10 ms, 100 ms, 1 s and 10 s, then every message.
        let (cumulative_counts, sum, count) = match kind {
            3 => ([15, 18, 20, 20, 21], "2.250000000", 21),
            4 => ([30, 30, 30, 30, 30], "12.000000001", 31),
            _ => ([0; 5], "0.000000000", 0),
        };
        let name = "spq_message_send_wait_seconds";
        for (bound, cumulative_count) in ["0.001", "0.01", "0.1", "1", "10"]
            .iter()
            .zip(cumulative_counts)
        {
            samples.push(format!(
                "{name}_bucket{{message=\"{kind_name}\",le=\"{bound}\"}} {cumulative_count}"
            ));
        }
        samples.push(format!(
            "{name}_bucket{{message=\"{kind_name}\",le=\"+Inf\"}} {count}"
        ));
        samples.push(format!("{name}_sum{{message=\"{kind_name}\"}} {sum}"));
        samples.push(format!("{name}_count{{message=\"{kind_name}\"}} {count}"));
    }
    samples
}

fn head_header() -> BlockHeader {
    BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash: BlockHash::default(),
        height: Height(1),
        tx_list_commitment: Digest::default(),
        release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
        gas_used: GasAmount(4_200),
        reward_address: Address::default(),
        timestamp: 1_794_753_000,
        // 2^228, or 2^256 / (2^228 + 1) expected hashes, one under 2^28: over three times where
        // the chain started.
        difficulty_target: CompactTarget::from_bits(0x1d10_0000).unwrap(),
    }
}

/// The exposition without its `#` lines.
fn samples(exposition: &str) -> Vec<&str> {
    exposition
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect()
}

#[test]
fn the_head_hash_prefix_is_the_first_six_bytes_big_endian() {
    assert_eq!(head_hash_prefix(head()), 0x0001_0203_0405);
    assert_eq!(head_hash_prefix(BlockHash::from([0xff; 32])), (1 << 48) - 1);
    assert_eq!(head_hash_prefix(BlockHash::default()), 0);
}

#[test]
fn a_node_exposes_every_figure_under_its_own_name() {
    let exposition = render(&info(Role::Node), &snapshot(Some(head_header())));
    let mut expected: Vec<String> = [
        "spq_info{chain_id=\"DEV_7\",role=\"node\"} 1",
        "spq_process_start_time_seconds 1794750000",
        "spq_difficulty_hashes 268435455",
        "spq_block_interval_target_seconds 180",
        "spq_chain_height 30",
        "spq_chain_head_hash_prefix 4328719365",
        "spq_chain_head_timestamp_seconds 1794753000",
        "spq_chain_head_gas_used 4200",
        "spq_chain_gas 987654",
        "spq_block_gas_limit 450000000",
        "spq_chain_blocks_with_txs 21",
        "spq_chain_own_blocks 10",
        "spq_chain_reorgs_total 2",
        "spq_chain_blocks_dropped_total 14",
        "spq_chain_reorg_max_depth 5",
        "spq_proven_height 24",
        "spq_peers 3",
        "spq_connections{kind=\"inbound\"} 604",
        "spq_connections{kind=\"full_relay\"} 605",
        "spq_connections{kind=\"blocks_only\"} 606",
        "spq_inbound_refused_total 641",
        "spq_address_book_addresses{table=\"new\"} 601",
        "spq_address_book_addresses{table=\"tried\"} 602",
        "spq_address_book_waiting_addresses 603",
        "spq_dials_started_total{kind=\"given\"} 611",
        "spq_dials_started_total{kind=\"full_relay\"} 612",
        "spq_dials_started_total{kind=\"blocks_only\"} 613",
        "spq_dials_started_total{kind=\"feeler\"} 614",
        "spq_dials_ended_total{kind=\"given\",result=\"answered\"} 621",
        "spq_dials_ended_total{kind=\"full_relay\",result=\"answered\"} 622",
        "spq_dials_ended_total{kind=\"blocks_only\",result=\"answered\"} 623",
        "spq_dials_ended_total{kind=\"feeler\",result=\"answered\"} 624",
        "spq_dials_ended_total{kind=\"given\",result=\"failed\"} 631",
        "spq_dials_ended_total{kind=\"full_relay\",result=\"failed\"} 632",
        "spq_dials_ended_total{kind=\"blocks_only\",result=\"failed\"} 633",
        "spq_dials_ended_total{kind=\"feeler\",result=\"failed\"} 634",
        "spq_addresses_received_total 642",
        "spq_addresses_taken_total 643",
        "spq_addresses_added_total 644",
        "spq_addresses_sent_total 645",
        "spq_self_announcements_total 646",
        "spq_pool_txs 4",
        "spq_pool_limit_txs 10000",
        "spq_pool_bytes 40",
        "spq_pool_limit_bytes 134217728",
        "spq_pending_held_bytes 41",
        "spq_txs_pooled_total 59",
        "spq_txs_refused_total{reason=\"nonce_too_low\"} 12",
        "spq_txs_refused_total{reason=\"nonce_too_high\"} 13",
        "spq_txs_refused_total{reason=\"insufficient_funds\"} 28",
        "spq_txs_refused_total{reason=\"pool_full\"} 29",
        "spq_txs_refused_total{reason=\"replacement_underpriced\"} 31",
        "spq_txs_refused_total{reason=\"replacement_not_allowed\"} 32",
        "spq_txs_refused_total{reason=\"rule_not_met\"} 34",
        "spq_txs_dropped_in_template_total 17",
        "spq_signatures_verified_total 61",
        "spq_signatures_invalid_total 6",
        "spq_proofs_verified_total 5",
        "spq_proofs_rejected_total 1",
        "spq_interval_syncs_total{outcome=\"committed\"} 23",
        "spq_interval_syncs_total{outcome=\"declined\"} 25",
        "spq_interval_syncs_total{outcome=\"faulted\"} 26",
        "spq_interval_syncs_total{outcome=\"abandoned\"} 27",
        "spq_proof_verification_seconds_total 0.250000000",
        "spq_blocks_invalid_total{validation=\"stateless\"} 7",
        "spq_blocks_invalid_total{validation=\"state\"} 8",
        "spq_chain_blocks_connected_total 33",
        "spq_chain_blocks_disconnected_total 15",
        "spq_chain_txs_connected_total 70",
        "spq_chain_signature_type_txs_total{signature_type=\"SLH-DSA-SHA2-128s\"} 101",
        "spq_chain_signature_type_txs_total{signature_type=\"SLH-BLAKE2s-128s\"} 102",
        "spq_chain_signature_type_txs_total{signature_type=\"SLH-BLAKE2s-128f\"} 103",
        "spq_chain_signature_type_txs_total{signature_type=\"SLH-DSA-SHA2-128f\"} 104",
        "spq_chain_signature_type_txs_total{signature_type=\"mixed\"} 105",
        "spq_chain_signature_type_gas_total{signature_type=\"SLH-DSA-SHA2-128s\"} 201",
        "spq_chain_signature_type_gas_total{signature_type=\"SLH-BLAKE2s-128s\"} 202",
        "spq_chain_signature_type_gas_total{signature_type=\"SLH-BLAKE2s-128f\"} 203",
        "spq_chain_signature_type_gas_total{signature_type=\"SLH-DSA-SHA2-128f\"} 204",
        "spq_chain_signature_type_gas_total{signature_type=\"mixed\"} 205",
        "spq_chain_signature_type_fees_total{signature_type=\"SLH-DSA-SHA2-128s\"} 301",
        "spq_chain_signature_type_fees_total{signature_type=\"SLH-BLAKE2s-128s\"} 302",
        "spq_chain_signature_type_fees_total{signature_type=\"SLH-BLAKE2s-128f\"} 303",
        "spq_chain_signature_type_fees_total{signature_type=\"SLH-DSA-SHA2-128f\"} 304",
        "spq_chain_signature_type_fees_total{signature_type=\"mixed\"} 305",
        "spq_chain_txs_disconnected_total 16",
        "spq_releases_total{effect=\"released\"} 18",
        "spq_releases_total{effect=\"rescheduled\"} 19",
        "spq_releases_total{effect=\"dropped_canceled\"} 20",
        "spq_releases_total{effect=\"dropped_insufficient_funds\"} 22",
        "spq_block_interval_seconds_bucket{le=\"1\"} 0",
        "spq_block_interval_seconds_bucket{le=\"2\"} 0",
        "spq_block_interval_seconds_bucket{le=\"5\"} 1",
        "spq_block_interval_seconds_bucket{le=\"10\"} 2",
        "spq_block_interval_seconds_bucket{le=\"15\"} 2",
        "spq_block_interval_seconds_bucket{le=\"20\"} 2",
        "spq_block_interval_seconds_bucket{le=\"30\"} 2",
        "spq_block_interval_seconds_bucket{le=\"45\"} 2",
        "spq_block_interval_seconds_bucket{le=\"60\"} 2",
        "spq_block_interval_seconds_bucket{le=\"90\"} 2",
        "spq_block_interval_seconds_bucket{le=\"120\"} 2",
        "spq_block_interval_seconds_bucket{le=\"180\"} 2",
        "spq_block_interval_seconds_bucket{le=\"300\"} 2",
        "spq_block_interval_seconds_bucket{le=\"600\"} 2",
        "spq_block_interval_seconds_bucket{le=\"+Inf\"} 3",
        "spq_block_interval_seconds_sum 714",
        "spq_block_interval_seconds_count 3",
    ]
    .map(str::to_string)
    .to_vec();
    expected.extend(message_samples());
    expected.extend(prune_and_timing_samples());
    assert_eq!(samples(&exposition), expected);
}

/// The samples of `exposition` from the first of the metric `name` on.
fn samples_from<'a>(exposition: &'a str, name: &str) -> Vec<&'a str> {
    samples(exposition)
        .into_iter()
        .skip_while(|sample| !sample.starts_with(name))
        .collect()
}

#[test]
fn the_durations_of_the_storage_s_connect_writes_are_there_for_a_process_with_a_data_directory() {
    let in_memory = render(&info(Role::Node), &snapshot(None));
    assert!(!in_memory.contains("spq_storage_"));
    let on_disk = MetricsSnapshot {
        storage_connect_writes: Some(durations(&[2, 30])),
        ..snapshot(None)
    };
    let exposition = render(&info(Role::Node), &on_disk);
    assert_eq!(
        samples_from(&exposition, "spq_storage_"),
        duration_samples(
            "spq_storage_connect_write_seconds",
            [0, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
            "0.032",
            2,
        )
    );
    assert!(exposition.contains(
        "# TYPE spq_storage_connect_write_seconds histogram\n\
         spq_storage_connect_write_seconds_bucket"
    ));
}

#[test]
fn writes_that_took_less_than_a_millisecond_add_up_in_the_sum() {
    let mut connect_writes = DurationCounts::default();
    for _ in 0..3 {
        connect_writes.observe(Duration::from_micros(250));
    }
    let on_disk = MetricsSnapshot {
        storage_connect_writes: Some(connect_writes),
        ..snapshot(None)
    };
    let exposition = render(&info(Role::Node), &on_disk);
    assert_eq!(
        samples_from(&exposition, "spq_storage_connect_write_seconds"),
        duration_samples(
            "spq_storage_connect_write_seconds",
            [3; DURATION_BOUNDS_MS.len()],
            "0.00075",
            3,
        )
    );
}

#[test]
fn a_histogram_and_duration_counts_of_the_same_durations_are_written_alike() {
    let durations_ms = [0, 1, 2, 3, 999, 1_000, 60_000, 60_001];
    let mut histogram = Histogram::new(DURATION_BOUNDS_MS);
    for duration_ms in durations_ms {
        histogram.observe_ms(duration_ms);
    }
    let written = |buckets: &dyn Fn(&mut Exposition)| {
        let mut out = Exposition::new();
        buckets(&mut out);
        out.into_text()
    };
    let of_the_histogram = written(&|out| out.histogram("spq_seconds", "Help.", &histogram));
    let of_the_counts =
        written(&|out| out.histogram("spq_seconds", "Help.", &durations(&durations_ms)));
    assert_eq!(of_the_histogram, of_the_counts);
    assert_eq!(
        samples(&of_the_counts),
        duration_samples(
            "spq_seconds",
            [2, 3, 4, 4, 4, 4, 4, 4, 4, 6, 6, 6, 6, 6, 7],
            "122.006",
            8
        )
    );
}

#[test]
fn durations_are_written_in_seconds() {
    assert_eq!(seconds_from_millis(0), "0");
    assert_eq!(seconds_from_millis(1), "0.001");
    assert_eq!(seconds_from_millis(250), "0.25");
    assert_eq!(seconds_from_millis(1_000), "1");
    assert_eq!(seconds_from_millis(1_500), "1.5");
    assert_eq!(seconds_from_millis(600_000), "600");
    assert_eq!(seconds_from_millis(10_007), "10.007");
    assert_eq!(seconds_from_micros(0), "0");
    assert_eq!(seconds_from_micros(1), "0.000001");
    assert_eq!(seconds_from_micros(1_500), "0.0015");
    assert_eq!(seconds_from_micros(1_500_000), "1.5");
    assert_eq!(seconds_from_micros(61_000_007), "61.000007");
    assert_eq!(seconds_from_nanos(0), "0.000000000");
    assert_eq!(seconds_from_nanos(999_999_999), "0.999999999");
    assert_eq!(seconds_from_nanos(61_000_000_001), "61.000000001");
}

#[test]
fn the_storage_file_size_is_there_for_a_process_with_a_data_directory() {
    let in_memory = render(&info(Role::Node), &snapshot(None));
    assert!(!in_memory.contains("spq_storage_file_bytes"));
    let on_disk = MetricsSnapshot {
        storage_file_bytes: Some(1_572_864),
        ..snapshot(None)
    };
    let exposition = render(&info(Role::Node), &on_disk);
    assert!(
        exposition
            .contains("# TYPE spq_storage_file_bytes gauge\nspq_storage_file_bytes 1572864\n")
    );
}

#[test]
fn every_metric_has_a_help_and_a_type_line_before_its_samples() {
    let exposition = render(&info(Role::Node), &snapshot(Some(head_header())));
    assert!(exposition.ends_with('\n'));
    let lines: Vec<&str> = exposition.lines().collect();
    let mut num_metrics = 0;
    let mut index = 0;
    while index < lines.len() {
        let name = lines[index]
            .strip_prefix("# HELP ")
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_else(|| panic!("line {index} is not a HELP line: {}", lines[index]));
        let kind = lines[index + 1]
            .strip_prefix(&format!("# TYPE {name} "))
            .unwrap_or_else(|| panic!("{name} has no TYPE line"));
        // A counter's name says so, and only a counter's; a histogram is in seconds.
        assert_eq!(kind == "counter", name.ends_with("_total"), "{name}");
        assert!(kind != "histogram" || name.ends_with("_seconds"), "{name}");
        assert!(
            ["counter", "gauge", "histogram"].contains(&kind),
            "{name} is a {kind}"
        );
        index += 2;
        let first_sample = index;
        while index < lines.len() && !lines[index].starts_with('#') {
            let series = lines[index].split(['{', ' ']).next().unwrap();
            if kind == "histogram" {
                let suffix = series.strip_prefix(name);
                assert!(
                    [Some("_bucket"), Some("_sum"), Some("_count")].contains(&suffix),
                    "{series} under {name}"
                );
            } else {
                assert_eq!(series, name);
            }
            index += 1;
        }
        assert!(index > first_sample, "{name} has no sample");
        num_metrics += 1;
    }
    // 33 of every process, 10 new with the chain's and the messages', 4 of the proofs and
    // the interval syncs, 5 of the pruning, 2 of the loop's timings and 11 of peer discovery.
    assert_eq!(num_metrics, 33 + 10 + 4 + 5 + 2 + 11);
}

#[test]
fn a_missing_head_header_drops_its_two_figures() {
    let exposition = render(&info(Role::Node), &snapshot(None));
    // Without the head's header, the difficulty is the one the chain started at.
    assert!(exposition.contains("\nspq_difficulty_hashes 75000000\n"));
    assert!(!exposition.contains("spq_chain_head_timestamp_seconds"));
    assert!(!exposition.contains("spq_chain_head_gas_used"));
    assert!(exposition.contains("\nspq_chain_head_hash_prefix 4328719365\n"));
}

#[test]
fn roles_are_named_in_the_info_metric() {
    assert_eq!(Role::Node.name(), "node");
    assert_eq!(Role::TxSimulator.name(), "tx-simulator");
    assert_eq!(Role::Prover.name(), "prover");
    assert_eq!(Role::Miner.name(), "miner");
}

fn miner_status() -> RpcMinerStatus {
    RpcMinerStatus {
        hashes: 9_000_000_000,
        proofs_accepted: 4,
        proofs_refused: 3,
        submits_failed: 2,
        polls_failed: 1,
    }
}

#[test]
fn a_miner_exposes_its_role_threads_hashes_proofs_and_polls() {
    let info = MinerInfo {
        num_threads: NonZeroU16::new(6).unwrap(),
        start_time_secs: 1_794_750_000,
    };
    let exposition = render_miner(&info, &miner_status());
    assert_eq!(
        samples(&exposition),
        [
            "spq_info{role=\"miner\"} 1",
            "spq_process_start_time_seconds 1794750000",
            "spq_miner_threads 6",
            "spq_miner_hashes_total 9000000000",
            "spq_miner_proofs_total{outcome=\"accepted\"} 4",
            "spq_miner_proofs_total{outcome=\"refused\"} 3",
            "spq_miner_proofs_total{outcome=\"failed\"} 2",
            "spq_miner_polls_failed_total 1",
        ]
    );
    let declared: Vec<&str> = exposition
        .lines()
        .filter(|line| line.starts_with("# TYPE "))
        .collect();
    assert_eq!(
        declared,
        [
            "# TYPE spq_info gauge",
            "# TYPE spq_process_start_time_seconds gauge",
            "# TYPE spq_miner_threads gauge",
            "# TYPE spq_miner_hashes_total counter",
            "# TYPE spq_miner_proofs_total counter",
            "# TYPE spq_miner_polls_failed_total counter",
        ]
    );
    // Its info's help names only the label it has.
    assert!(exposition.contains(
        "# HELP spq_info The process's role, miner; always 1. A miner runs no node: it has no \
         chain ID.\n"
    ));
    // A miner runs no node: nothing of the chain, its peers or its pool.
    assert!(!exposition.contains("spq_chain_"), "{exposition}");
    assert!(!exposition.contains("spq_peers"), "{exposition}");
}

fn text(answer: &[u8]) -> &str {
    core::str::from_utf8(answer).unwrap()
}

#[test]
fn a_get_of_the_metrics_path_is_answered_with_the_metrics() {
    let expected = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
                    Content-Length: 12\r\nConnection: close\r\n\r\nspq_peers 3\n";
    for request in [
        "GET /metrics HTTP/1.1\r\nHost: producer-0:9464\r\n\r\n",
        "GET /metrics HTTP/1.0\r\n\r\n",
        "GET /metrics?format=text HTTP/1.1\r\n\r\n",
    ] {
        assert_eq!(
            text(&respond(request.as_bytes(), "spq_peers 3\n")),
            expected
        );
    }
}

#[test]
fn other_paths_methods_and_malformed_requests_get_an_error_status() {
    let status_of = |request: &[u8]| {
        let answer = respond(request, "spq_peers 3\n");
        let answer = text(&answer).to_string();
        // An error never carries the metrics.
        assert!(!answer.contains("spq_peers"), "{answer}");
        assert!(answer.contains("\r\nConnection: close\r\n\r\n"), "{answer}");
        answer.split("\r\n").next().unwrap().to_string()
    };
    for not_found in [
        "GET / HTTP/1.1\r\n\r\n",
        "GET /metrics/ HTTP/1.1\r\n\r\n",
        "GET /metricsx HTTP/1.1\r\n\r\n",
        "GET /METRICS HTTP/1.1\r\n\r\n",
        "POST /other HTTP/1.1\r\n\r\n",
    ] {
        assert_eq!(status_of(not_found.as_bytes()), "HTTP/1.1 404 Not Found");
    }
    for not_allowed in [
        "POST /metrics HTTP/1.1\r\n\r\n",
        "get /metrics HTTP/1.1\r\n\r\n",
    ] {
        assert_eq!(
            status_of(not_allowed.as_bytes()),
            "HTTP/1.1 405 Method Not Allowed"
        );
    }
    for malformed in [
        &b""[..],
        b"\r\n\r\n",
        b"GET\r\n\r\n",
        b"GET /metrics\r\n\r\n",
        b"GET /metrics HTTP/2\r\n\r\n",
        b"GET  /metrics HTTP/1.1\r\n\r\n",
        b"GET /metrics HTTP/1.1 extra\r\n\r\n",
        b"GET /metrics \xff\xfe\r\n\r\n",
    ] {
        assert_eq!(status_of(malformed), "HTTP/1.1 400 Bad Request");
    }
}

#[test]
fn a_mining_port_exposes_every_count_under_its_label() {
    let counts = MiningCounts {
        calls: [1, 2, 19, 20, 3],
        submissions: [4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        refusals: [14, 15, 16, 17, 18],
    };
    let exposition = render_mining_port(&counts);
    let samples: Vec<&str> = exposition
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    assert_eq!(
        samples,
        [
            "spq_mining_calls_total{method=\"createauxblock\"} 1",
            "spq_mining_calls_total{method=\"submitauxblock\"} 2",
            "spq_mining_calls_total{method=\"help\"} 19",
            "spq_mining_calls_total{method=\"getnetworkinfo\"} 20",
            "spq_mining_calls_total{method=\"other\"} 3",
            "spq_mining_submissions_total{outcome=\"stored\"} 4",
            "spq_mining_submissions_total{outcome=\"proof_fails\"} 5",
            "spq_mining_submissions_total{outcome=\"transaction_gone\"} 6",
            "spq_mining_submissions_total{outcome=\"not_connected\"} 7",
            "spq_mining_submissions_total{outcome=\"wrong_params\"} 8",
            "spq_mining_submissions_total{outcome=\"wrong_type\"} 9",
            "spq_mining_submissions_total{outcome=\"unknown_block\"} 10",
            "spq_mining_submissions_total{outcome=\"syncing\"} 11",
            "spq_mining_submissions_total{outcome=\"undecodable_proof\"} 12",
            "spq_mining_submissions_total{outcome=\"internal\"} 13",
            "spq_mining_requests_refused_total{reason=\"authentication\"} 14",
            "spq_mining_requests_refused_total{reason=\"malformed\"} 15",
            "spq_mining_requests_refused_total{reason=\"too_large\"} 16",
            "spq_mining_requests_refused_total{reason=\"timed_out\"} 17",
            "spq_mining_requests_refused_total{reason=\"over_capacity\"} 18",
        ]
    );
    // Each metric is declared once, as a counter, before its samples.
    let declared: Vec<&str> = exposition
        .lines()
        .filter(|line| line.starts_with("# TYPE "))
        .collect();
    assert_eq!(
        declared,
        [
            "# TYPE spq_mining_calls_total counter",
            "# TYPE spq_mining_submissions_total counter",
            "# TYPE spq_mining_requests_refused_total counter",
        ]
    );
}

#[test]
fn an_api_exposes_every_count_under_its_label() {
    let counters = ApiCounters::default();
    let now = Instant::now();
    counters.count_call(ApiMethod::GetHead, Duration::from_millis(1));
    counters.count_call(ApiMethod::GetHead, Duration::from_millis(6_000));
    counters.count_sender(Address::from([1; 32]), now);
    let counts = ApiCounts {
        submissions: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        ..counters.counts(now)
    };
    let exposition = render_api(&counts);
    let samples: Vec<&str> = exposition
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    // Twelve bounds, the unbounded bucket, the sum and the count of each of seven methods,
    // the second of which was called.
    assert_eq!(samples.len(), 7 * 15 + 11 + 1);
    assert_eq!(
        samples[14],
        "spq_api_call_seconds_count{method=\"spq_getNetwork\"} 0"
    );
    assert_eq!(
        samples[15],
        "spq_api_call_seconds_bucket{method=\"spq_getHead\",le=\"0.001\"} 1"
    );
    assert_eq!(
        samples[26..30],
        [
            "spq_api_call_seconds_bucket{method=\"spq_getHead\",le=\"5\"} 1",
            "spq_api_call_seconds_bucket{method=\"spq_getHead\",le=\"+Inf\"} 2",
            "spq_api_call_seconds_sum{method=\"spq_getHead\"} 6.001",
            "spq_api_call_seconds_count{method=\"spq_getHead\"} 2",
        ]
    );
    assert_eq!(
        samples[7 * 15..],
        [
            "spq_api_submissions_total{outcome=\"pool\"} 1",
            "spq_api_submissions_total{outcome=\"included\"} 2",
            "spq_api_submissions_total{outcome=\"malformed\"} 3",
            "spq_api_submissions_total{outcome=\"authorization\"} 4",
            "spq_api_submissions_total{outcome=\"nonce\"} 5",
            "spq_api_submissions_total{outcome=\"insufficient_funds\"} 6",
            "spq_api_submissions_total{outcome=\"price\"} 7",
            "spq_api_submissions_total{outcome=\"pool_full\"} 8",
            "spq_api_submissions_total{outcome=\"replacement\"} 9",
            "spq_api_submissions_total{outcome=\"rule_not_met\"} 10",
            "spq_api_submissions_total{outcome=\"internal\"} 11",
            "spq_api_recent_senders 1",
        ]
    );
    let declared: Vec<&str> = exposition
        .lines()
        .filter(|line| line.starts_with("# TYPE "))
        .collect();
    assert_eq!(
        declared,
        [
            "# TYPE spq_api_call_seconds histogram",
            "# TYPE spq_api_submissions_total counter",
            "# TYPE spq_api_recent_senders gauge",
        ]
    );
}

/// The dashboards query metrics by name: every `spq_` name in them must be one a process
/// exposes, or its panel stays empty without anyone noticing. The transaction simulator's own,
/// `spq_tx_simulator_`, are its crate's to check.
#[test]
fn the_dashboards_query_only_metrics_a_process_exposes() {
    let everything = MetricsSnapshot {
        storage_file_bytes: Some(1),
        ..snapshot(Some(head_header()))
    };
    let mut exposition = render(&info(Role::TxSimulator), &everything);
    exposition.push_str(&render_api(&ApiCounters::default().counts(Instant::now())));
    exposition.push_str(&render_mining_port(&MiningCounts::default()));
    let miner_info = MinerInfo {
        num_threads: NonZeroU16::MIN,
        start_time_secs: 1,
    };
    exposition.push_str(&render_miner(&miner_info, &miner_status()));
    let mut exposed = Vec::new();
    for line in exposition.lines() {
        let Some(declared) = line.strip_prefix("# TYPE ") else {
            continue;
        };
        let (name, kind) = declared.split_once(' ').unwrap();
        if kind == "histogram" {
            exposed.extend(["_bucket", "_sum", "_count"].map(|suffix| format!("{name}{suffix}")));
        } else {
            exposed.push(name.to_string());
        }
    }

    for file in DASHBOARDS {
        let dashboard = read_dashboard(file);
        let mut queried: Vec<&str> = dashboard
            .match_indices("spq_")
            .map(|(start, _)| {
                let name = &dashboard[start..];
                let end = name
                    .find(|character: char| !(character.is_ascii_lowercase() || character == '_'))
                    .unwrap_or(name.len());
                &name[..end]
            })
            .filter(|name| !name.starts_with("spq_tx_simulator_"))
            .collect();
        queried.sort_unstable();
        queried.dedup();
        // The dashboard is about this network: it reads a good part of what is exposed.
        assert!(queried.len() >= 30, "{file}: {queried:?}");
        for name in queried {
            assert!(
                exposed.iter().any(|exposed_name| exposed_name == name),
                "{file}: {name} is not exposed"
            );
        }
    }
}

#[test]
fn the_dashboards_draw_the_limits_the_nodes_have() {
    let max_txs = u64::try_from(POOL_LIMITS.max_txs).unwrap();
    let max_bytes = u64::try_from(POOL_LIMITS.max_bytes).unwrap();
    for file in DASHBOARDS {
        let dashboard: Value = serde_json::from_str(&read_dashboard(file))
            .unwrap_or_else(|error| panic!("{file}: {error}"));
        let tiles = dashboard["mosaicLayout"]["tiles"]
            .as_array()
            .unwrap_or_else(|| panic!("{file} has no tiles"));
        for (title, pointer, limit) in [
            (
                "Mempool waiting txs per node, against the limit",
                "/xyChart/thresholds/0/value",
                max_txs,
            ),
            (
                "Mempool bytes per node, against the limit",
                "/xyChart/thresholds/0/value",
                max_bytes,
            ),
            (
                "Gas per block, against the limit",
                "/xyChart/thresholds/0/value",
                BLOCK_GAS_LIMIT.0,
            ),
            (
                "Mempool waiting txs, fullest node",
                "/scorecard/gaugeView/upperBound",
                max_txs,
            ),
            (
                "Mempool bytes, fullest node",
                "/scorecard/gaugeView/upperBound",
                max_bytes,
            ),
            (
                "Gas per block, 10-minute mean",
                "/scorecard/gaugeView/upperBound",
                BLOCK_GAS_LIMIT.0,
            ),
            // Yellow from 80%, as the guide says.
            (
                "Mempool waiting txs, fullest node",
                "/scorecard/thresholds/0/value",
                max_txs * 8 / 10,
            ),
            (
                "Mempool bytes, fullest node",
                "/scorecard/thresholds/0/value",
                max_bytes * 8 / 10,
            ),
        ] {
            let tile = tiles
                .iter()
                .find(|tile| tile["widget"]["title"] == title)
                .unwrap_or_else(|| panic!("{file}: no panel {title}"));
            let drawn = tile["widget"]
                .pointer(pointer)
                .unwrap_or_else(|| panic!("{file}: {title} draws no limit"));
            assert_eq!(*drawn, limit, "{file}: {title}");
        }
    }
}

/// The devnet's dashboard and the Helm chart's, from the root of the repository.
const DASHBOARDS: [&str; 2] = [
    "deploy/k8s/dashboard.json",
    "deploy/helm/starknet-l1/dashboard.json",
];

/// The text of the dashboard `file`, a path from the root of the repository.
fn read_dashboard(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(file);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

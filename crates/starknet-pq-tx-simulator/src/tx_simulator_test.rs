use std::path::Path;

use starknet_pq_devnet::metrics_endpoint::seconds_from_millis;
use starknet_pq_ledger_core::Amount;
use starknet_pq_metrics::histogram::Histogram;

use super::*;

use crate::wallet::{INCLUSION_BOUNDS_MS, SIGNING_BOUNDS_MS};

/// Two inclusions, after 3 and 12 seconds, and one signing of 90 milliseconds.
fn timings() -> WalletTimings {
    let mut inclusion = Histogram::new(INCLUSION_BOUNDS_MS);
    inclusion.observe_ms(3_000);
    inclusion.observe_ms(12_000);
    let mut signing = Histogram::new(SIGNING_BOUNDS_MS);
    signing.observe_ms(90);
    WalletTimings { inclusion, signing }
}

/// The samples of a histogram of `bounds_ms` holding `durations_ms`.
fn histogram_samples(name: &str, bounds_ms: &[u64], durations_ms: &[u64]) -> Vec<String> {
    let mut samples: Vec<String> = bounds_ms
        .iter()
        .map(|bound_ms| {
            let count = durations_ms
                .iter()
                .filter(|duration_ms| *duration_ms <= bound_ms)
                .count();
            format!(
                "{name}_bucket{{le=\"{}\"}} {count}",
                seconds_from_millis(*bound_ms)
            )
        })
        .collect();
    samples.push(format!(
        "{name}_bucket{{le=\"+Inf\"}} {}",
        durations_ms.len()
    ));
    samples.push(format!(
        "{name}_sum {}",
        seconds_from_millis(durations_ms.iter().sum())
    ));
    samples.push(format!("{name}_count {}", durations_ms.len()));
    samples
}

#[test]
fn the_metrics_hold_every_figure_under_its_own_name_with_help_and_type_lines() {
    let stats = WalletStats {
        num_accounts: 32,
        // Above what a double holds exactly: printed in full all the same.
        balance: Amount(32_000_000_000_000_000_001),
        sent: 59,
        confirmed: 56,
        pending: 3,
        rebroadcasts: 4,
        reverted: 1,
        waiting: 5,
        released: 40,
        dropped: 2,
    };
    // 141 payments per block interval of 180 seconds.
    let exposition = render_metrics(
        &stats,
        Duration::from_millis(1_276),
        GasAmount(52_660),
        &timings(),
    );
    let samples: Vec<&str> = exposition
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    let mut expected: Vec<String> = [
        "spq_tx_simulator_accounts 32",
        "spq_tx_simulator_balance 32000000000000000001",
        "spq_tx_simulator_txs_sent_total 59",
        "spq_tx_simulator_txs_confirmed 56",
        "spq_tx_simulator_txs_pending 3",
        "spq_tx_simulator_rebroadcasts_total 4",
        "spq_tx_simulator_txs_reverted_total 1",
        "spq_tx_simulator_transfers_waiting 5",
        "spq_tx_simulator_transfers_released 40",
        "spq_tx_simulator_transfers_dropped 2",
        "spq_tx_simulator_payment_interval_seconds 1.276",
        "spq_tx_simulator_payment_gas 52660",
    ]
    .map(str::to_string)
    .to_vec();
    expected.extend(histogram_samples(
        "spq_tx_simulator_inclusion_seconds",
        INCLUSION_BOUNDS_MS,
        &[3_000, 12_000],
    ));
    expected.extend(histogram_samples(
        "spq_tx_simulator_signing_seconds",
        SIGNING_BOUNDS_MS,
        &[90],
    ));
    assert_eq!(samples, expected);
    assert!(samples.contains(&"spq_tx_simulator_inclusion_seconds_sum 15"));
    assert!(samples.contains(&"spq_tx_simulator_signing_seconds_bucket{le=\"0.1\"} 1"));
    assert!(samples.contains(&"spq_tx_simulator_signing_seconds_bucket{le=\"0.05\"} 0"));
    assert!(samples.contains(&"spq_tx_simulator_signing_seconds_sum 0.09"));
    // Each of the 14 metrics opens with its HELP and TYPE lines, a counter's name says so, and
    // a histogram is in seconds.
    let declared: Vec<(&str, &str)> = exposition
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .map(|declared| declared.split_once(' ').unwrap())
        .collect();
    assert_eq!(declared.len(), 14);
    for (name, kind) in declared {
        let help_at = exposition.find(&format!("# HELP {name} ")).unwrap();
        let type_at = exposition.find(&format!("# TYPE {name} ")).unwrap();
        assert!(help_at < type_at, "{name}");
        assert_eq!(kind == "counter", name.ends_with("_total"), "{name}");
        assert!(kind != "histogram" || name.ends_with("_seconds"), "{name}");
    }
}

#[test]
fn a_paused_simulator_shows_a_zero_payment_interval() {
    let exposition = render_metrics(
        &WalletStats::default(),
        Duration::ZERO,
        GasAmount(1),
        &timings(),
    );
    assert!(exposition.contains("\nspq_tx_simulator_payment_interval_seconds 0\n"));
}

#[test]
fn the_status_line_names_the_simulator_before_its_figures() {
    let stats = WalletStats {
        num_accounts: 8,
        confirmed: 3,
        ..WalletStats::default()
    };
    let part = status_line_part(&stats);
    assert_eq!(part, format!("tx-simulator: {stats}"));
    assert!(part.starts_with("tx-simulator: accounts=8 "), "{part}");
    assert!(part.contains(" confirmed=3 "), "{part}");
}

/// The dashboard in `deploy/k8s/dashboard.json` queries metrics by name: each
/// `spq_tx_simulator_` name in it must be one the transaction simulator exposes, or its panel
/// stays empty without anyone noticing. The node's names are `starknet-pq-devnet`'s to check.
#[test]
fn the_dashboard_queries_only_tx_simulator_metrics_it_exposes() {
    let exposition = render_metrics(
        &WalletStats::default(),
        Duration::ZERO,
        fake_payment_gas(),
        &timings(),
    );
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

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/k8s/dashboard.json");
    let dashboard = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut queried: Vec<&str> = dashboard
        .match_indices("spq_tx_simulator_")
        .map(|(start, _)| {
            let name = &dashboard[start..];
            let end = name
                .find(|character: char| !(character.is_ascii_lowercase() || character == '_'))
                .unwrap_or(name.len());
            &name[..end]
        })
        .collect();
    queried.sort_unstable();
    queried.dedup();
    // The dashboard shows the simulator's load, its inclusion and signing times.
    assert!(queried.len() >= 5, "{queried:?}");
    for name in queried {
        assert!(
            exposed.iter().any(|exposed_name| exposed_name == name),
            "{name} is not exposed"
        );
    }
}

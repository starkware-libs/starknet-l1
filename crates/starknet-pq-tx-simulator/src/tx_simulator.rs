//! The transaction simulator as a process: a devnet node that produces no blocks, with the
//! simulator's wallet sending fabricated payments on it, built on the node's run loop as any
//! process built on the devnet is ([`RunExtras`]).

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use starknet_pq_ledger_core::GasAmount;
use starknet_pq_net::service::NodeHandle;
use starknet_pq_producer::runner::{RunError, Status};
use tokio::task::JoinHandle;

use crate::fake_payments::fake_payment_gas;
use crate::simulator::{Simulator, SimulatorConfig, Workload};
use crate::wallet::{WalletStats, WalletTimings};
use starknet_pq_devnet::devnet_producer::{
    DevnetConfig, DevnetProducer, RunExtras, TaskStopped, launch as launch_node, run_with,
};
use starknet_pq_devnet::metrics_endpoint::{Exposition, Role, seconds_from_millis};

/// Everything the transaction simulator takes: its node's settings and its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxSimulatorConfig {
    /// The simulator's node, which produces no blocks and keeps no pool of other people's
    /// transactions.
    pub node: DevnetConfig,
    pub simulator: SimulatorConfig,
}

/// A launched transaction simulator: its node, and the task that sends its payments.
pub struct TxSimulator {
    pub node: DevnetProducer,
    simulator: Simulator,
    task: JoinHandle<TaskStopped>,
}

impl TxSimulator {
    pub const fn handle(&self) -> &NodeHandle {
        self.node.handle()
    }

    /// The simulator's figures now.
    pub fn stats(&self) -> WalletStats {
        self.simulator.stats()
    }

    /// Stops the payments and the node.
    pub async fn shutdown(self) {
        self.task.abort();
        self.node.shutdown().await;
    }
}

/// Launches the simulator's node and starts sending payments on it.
///
/// # Errors
///
/// The simulator's settings are invalid, its workers' balance cannot cover the first cycle at
/// the network's minimum price or its source key was refused, all before the node opens its
/// storage; or the node could not be launched.
pub async fn launch(config: &TxSimulatorConfig) -> Result<TxSimulator, RunError> {
    let workload = workload(config).await?;
    let simulator = workload.simulator();
    let node = launch_node(&config.node).await?;
    let task = workload.spawn(node.handle().clone());
    Ok(TxSimulator {
        node,
        simulator,
        task,
    })
}

/// Runs the simulator's node as [`starknet_pq_devnet::devnet_producer::run`] runs a node, sending payments on
/// it: each status line ends with the simulator's figures, and the metrics hold its own.
///
/// # Errors
///
/// The simulator's settings are invalid, its workers' balance cannot cover the first cycle at
/// the network's minimum price, its source key was refused, the payments stopped because the node
/// did, or as [`starknet_pq_devnet::devnet_producer::run`].
pub async fn run(
    config: &TxSimulatorConfig,
    out: &mut (impl Write + ?Sized),
) -> Result<Status, RunError> {
    let workload = workload(config).await?;
    let metrics_of = workload.simulator();
    let status_of = workload.simulator();
    let extras = RunExtras {
        role: Some(Role::TxSimulator),
        extra_metrics: Some(Arc::new(move || {
            render_metrics(
                &metrics_of.stats(),
                metrics_of.payment_interval(),
                fake_payment_gas(),
                &metrics_of.timings(),
            )
        })),
        extra_status: Some(Arc::new(move || status_line_part(&status_of.stats()))),
        on_launch: Some(Box::new(move |handle| workload.spawn(handle))),
    };
    run_with(&config.node, out, extras).await
}

/// The workload of `config`, made on a thread that may block: it reads files and derives keys.
async fn workload(config: &TxSimulatorConfig) -> io::Result<Workload> {
    let simulator = config.simulator.clone();
    let (network, params) = (config.node.network, config.node.params);
    tokio::task::spawn_blocking(move || Workload::new(&simulator, network, params))
        .await
        .expect("making a workload does not panic")
}

/// What the simulator adds to its node's status line: its figures `stats`.
fn status_line_part(stats: &WalletStats) -> String {
    format!("tx-simulator: {stats}")
}

/// The simulator's figures `stats`, its target interval between payments `payment_interval`
/// (zero when paused), the gas of each payment `payment_gas` and its `timings`, in the
/// Prometheus text exposition format: what a scrape of its process adds to its node's.
pub(crate) fn render_metrics(
    stats: &WalletStats,
    payment_interval: Duration,
    payment_gas: GasAmount,
    timings: &WalletTimings,
) -> String {
    let mut out = Exposition::new();
    out.gauge(
        "spq_tx_simulator_accounts",
        "Requested number of active simulator workers.",
        stats.num_accounts,
    );
    out.gauge(
        "spq_tx_simulator_balance",
        "Total balance of all retained simulator workers at the head.",
        stats.balance,
    );
    out.counter(
        "spq_tx_simulator_txs_sent_total",
        "Transactions the transaction simulator signed and sent.",
        stats.sent,
    );
    out.gauge(
        "spq_tx_simulator_txs_confirmed",
        "Sent transactions the chain includes now; a reorg can lower it.",
        stats.confirmed,
    );
    out.gauge(
        "spq_tx_simulator_txs_pending",
        "Sent transactions waiting for a block.",
        stats.pending,
    );
    out.counter(
        "spq_tx_simulator_rebroadcasts_total",
        "Announcements repeated because a transaction was not included in time.",
        stats.rebroadcasts,
    );
    out.counter(
        "spq_tx_simulator_txs_reverted_total",
        "Times a reorg took a confirmed transaction out of the chain.",
        stats.reverted,
    );
    out.gauge(
        "spq_tx_simulator_transfers_waiting",
        "Delayed transfers the chain includes that no release phase released or dropped yet.",
        stats.waiting,
    );
    out.gauge(
        "spq_tx_simulator_transfers_released",
        "Delayed transfers the chain released now; a reorg can lower it.",
        stats.released,
    );
    out.gauge(
        "spq_tx_simulator_transfers_dropped",
        "Delayed transfers the chain dropped now; a reorg can lower it.",
        stats.dropped,
    );
    // A metric's value, which may saturate: no interval reaches `u64::MAX` milliseconds.
    let payment_interval_ms = u64::try_from(payment_interval.as_millis()).unwrap_or(u64::MAX);
    out.gauge(
        "spq_tx_simulator_payment_interval_seconds",
        "Target interval between new simulator orders, zero when paused.",
        seconds_from_millis(payment_interval_ms),
    );
    out.gauge(
        "spq_tx_simulator_payment_gas",
        "Gas of each of the transaction simulator's payments from an account that pays in \
         its block; one from an account whose transfers wait has its guardian's signature \
         and the weight of its release on top. Times the payments per block, about the gas \
         per block the simulator asks for.",
        payment_gas,
    );
    out.histogram(
        "spq_tx_simulator_inclusion_seconds",
        "Time from sending a transaction to first observing it included.",
        &timings.inclusion,
    );
    out.histogram(
        "spq_tx_simulator_signing_seconds",
        "Time to sign a transaction.",
        &timings.signing,
    );
    out.into_text()
}

#[cfg(test)]
#[path = "tx_simulator_test.rs"]
mod tx_simulator_test;

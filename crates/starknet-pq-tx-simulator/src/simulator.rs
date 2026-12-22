//! A devnet workload with stable per-instance accounts and live pacing.

use core::convert::Infallible;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use starknet_pq_ledger_core::{Digest, Transfer};
use starknet_pq_net::service::{NodeHandle, ServiceStopped};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::fake_payments::{FakePayments, MIN_PAYMENT_INTERVAL, RECOVERY_NONCE, affordable};
use crate::simulator_funding::{Funding, missing_credit};
use crate::simulator_keys::SimulatorKeys;
use crate::wallet::{Wallet, WalletConfig, WalletStats, WalletTimings, wallet_accounts_from};
use crate::wallet_loop::{self, Routing, SharedWallet, WalletLoop};
use crate::worker_settings::{SchemeProbabilities, WorkerSettings};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, FundedAccounts, WORKER_BALANCE,
};
use starknet_pq_devnet::devnet_producer::TaskStopped;
use starknet_pq_devnet::testnet_preset::NetworkChoice;

/// A per-process bound on retained keys and wallet state.
pub const MAX_SIMULATOR_ACCOUNTS: u64 = 8_192;
const RELOAD_INTERVAL: Duration = Duration::from_secs(1);
const MAX_TARGET_TPS: u32 = 100;
// Even at one TPS, each instance gets at least one turn per minute.
const MAX_SIMULATORS: u32 = 60;
const MAX_SIGNING_WORKERS: usize = 64;
const MAX_SETTINGS_BYTES: u64 = 1_024;
const REBROADCAST_AFTER_INTERVALS: u64 = 6;
const KEEP_NONCES: u64 = 16;

/// Payments the transaction simulator sends per block interval when it is told no other number.
pub const DEFAULT_TXS_PER_BLOCK: u64 = 5;
/// The seed of the fabricated payments when it is told no other.
pub const DEFAULT_SEED: u64 = 2026;

/// Simulator settings are local to one process and independent of genesis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimulatorConfig {
    /// Stable and unique among instances sharing this chain.
    pub id: u32,
    pub num_accounts: usize,
    /// A live load file overrides the startup count and pacing.
    pub settings: Option<PathBuf>,
    /// Initial pacing when no settings file is specified.
    pub payment_interval: Duration,
    /// Whether the transaction simulator announces each account's payments to one producer
    /// only, the accounts dealt out over the producers it is connected to; otherwise to all of
    /// them.
    pub split_accounts: bool,
    /// The seed of the fabricated payments.
    pub seed: u64,
    /// The file that holds the source account's private key, from which the simulator then
    /// derives all its others; `None` for keys anyone can derive.
    pub source_key_file: Option<PathBuf>,
}

impl Default for SimulatorConfig {
    /// [`DEFAULT_TXS_PER_BLOCK`] payments per block interval of a network that names no
    /// interval, announced to every producer.
    fn default() -> Self {
        Self {
            id: 0,
            num_accounts: 256,
            settings: None,
            payment_interval: payment_interval(DEFAULT_TXS_PER_BLOCK, DEFAULT_BLOCK_INTERVAL_SECS),
            split_accounts: false,
            seed: DEFAULT_SEED,
            source_key_file: None,
        }
    }
}

/// The time between two payments that makes `txs_per_block` of them per block interval of
/// `block_interval_secs` seconds, to the millisecond below and [`MIN_PAYMENT_INTERVAL`] at
/// least.
///
/// # Panics
///
/// If `txs_per_block` is zero.
pub fn payment_interval(txs_per_block: u64, block_interval_secs: u64) -> Duration {
    Duration::from_millis(block_interval_secs.saturating_mul(1_000) / txs_per_block)
        .max(MIN_PAYMENT_INTERVAL)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(rename = "active_accounts")]
    num_active_accounts: usize,
    target_tps: u32,
    #[serde(default = "default_simulator_count")]
    simulator_count: u32,
    #[serde(default = "default_signing_workers")]
    signing_workers: usize,
    #[serde(default)]
    single_key: bool,
    #[serde(default)]
    scheme_probabilities: SchemeProbabilities,
}

const fn default_simulator_count() -> u32 {
    1
}

const fn default_signing_workers() -> usize {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Load {
    workers: WorkerSettings,
    signing_workers: usize,
    num_active_accounts: usize,
    interval: Duration,
}

impl Load {
    fn new(
        num_active_accounts: usize,
        interval: Duration,
        signing_workers: usize,
    ) -> io::Result<Self> {
        if !(1..=MAX_SIGNING_WORKERS).contains(&signing_workers) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("signing_workers must be 1 to {MAX_SIGNING_WORKERS}"),
            ));
        }
        if num_active_accounts == 1
            || !u64::try_from(num_active_accounts)
                .is_ok_and(|count| count <= MAX_SIMULATOR_ACCOUNTS)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("active_accounts must be 0 or 2 to {MAX_SIMULATOR_ACCOUNTS}"),
            ));
        }
        Ok(Self {
            workers: WorkerSettings::default(),
            signing_workers,
            num_active_accounts,
            interval: if interval.is_zero() {
                Duration::ZERO
            } else {
                interval.max(MIN_PAYMENT_INTERVAL)
            },
        })
    }

    fn read(path: &Path) -> io::Result<Self> {
        File::open(path).and_then(Self::from_file).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("simulator settings {}: {error}", path.display()),
            )
        })
    }

    fn from_file(file: File) -> io::Result<Self> {
        let mut bytes = Vec::new();
        file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() > usize::try_from(MAX_SETTINGS_BYTES).expect("settings fit in memory") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "simulator settings too large",
            ));
        }
        let Settings {
            num_active_accounts,
            target_tps,
            simulator_count,
            signing_workers,
            single_key,
            scheme_probabilities,
        } = serde_json::from_slice(&bytes)?;
        if !(1..=MAX_SIMULATORS).contains(&simulator_count) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("simulator_count must be 1 to {MAX_SIMULATORS}"),
            ));
        }
        let interval = match target_tps {
            0 => Duration::ZERO,
            1..=MAX_TARGET_TPS => {
                // Each instance starts one order per share of the network target. Round
                // the interval up so their combined rate stays within the target.
                let nanos = u64::from(simulator_count)
                    .checked_mul(1_000_000_000)
                    .expect("a u32 count of seconds fits in u64 nanoseconds");
                Duration::from_nanos(nanos.div_ceil(u64::from(target_tps)))
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("target_tps must be 0 to {MAX_TARGET_TPS}"),
                ));
            }
        };
        let mut load = Self::new(num_active_accounts, interval, signing_workers)?;
        load.workers = WorkerSettings {
            single_key,
            scheme_probabilities,
        };
        Ok(load)
    }

    fn check_budget(self, params: &ChainParams, instance: u32) -> io::Result<Self> {
        if !affordable(self.workers, params, instance, self.num_active_accounts) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the worker balance cannot cover the first simulator cycle at this minimum price",
            ));
        }
        Ok(self)
    }

    fn reload(self, path: &Path) -> io::Result<Self> {
        let updated = Self::read(path)?;
        if updated.workers != self.workers {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "changing single_key or scheme_probabilities requires a simulator restart",
            ));
        }
        Ok(updated)
    }

    /// Reloading capacity or changing the target cannot grant an extra start.
    /// If `last_start` is `None`, no signing job has started this run, so the next start is due at `now`.
    fn after_reload(self, last_start: Option<Instant>, now: Instant) -> Instant {
        last_start.map_or(now, |last| (last + self.interval).max(now))
    }

    /// One turn of the signing loop. A full queue leaves the deadline due so
    /// the first completion can refill a slot without waiting another tick.
    fn start_if_due(
        self,
        next_send: &mut Instant,
        now: Instant,
        num_signing: usize,
        start: impl FnOnce() -> bool,
    ) -> bool {
        if now < *next_send || num_signing >= self.signing_workers {
            return false;
        }
        let started = start();
        *next_send = self.next_send(*next_send, now, started);
        started
    }

    fn next_send(self, deadline: Instant, now: Instant, started: bool) -> Instant {
        if !started {
            return now + self.interval.min(RELOAD_INTERVAL);
        }
        // Keep the cadence across timer jitter, but never catch up a missed tick
        // with a second immediate start when several signing slots free up.
        let next = deadline + self.interval;
        if next <= now {
            return now + self.interval;
        }
        next
    }

    fn paused(self) -> bool {
        self.num_active_accounts == 0 || self.interval.is_zero()
    }
}

/// What a running simulator shares with its process: the wallet and the load in force, for its
/// status line and metrics.
#[derive(Clone)]
pub(crate) struct Simulator {
    wallet: SharedWallet,
    load: Arc<Mutex<Load>>,
}

impl Simulator {
    pub(crate) fn stats(&self) -> WalletStats {
        let mut stats = wallet_loop::stats(&self.wallet);
        stats.num_accounts = self
            .load
            .lock()
            .expect("the load lock is never poisoned")
            .num_active_accounts;
        stats
    }

    pub(crate) fn payment_interval(&self) -> Duration {
        let load = *self.load.lock().expect("the load lock is never poisoned");
        if load.paused() {
            Duration::ZERO
        } else {
            load.interval
        }
    }

    /// How long the simulator's transactions took to sign and to be included.
    pub(crate) fn timings(&self) -> WalletTimings {
        wallet_loop::timings(&self.wallet)
    }
}

pub(crate) struct Workload {
    params: ChainParams,
    config: SimulatorConfig,
    load: Load,
    payments: FakePayments,
    routing: Routing,
    keys: SimulatorKeys,
    shared: Simulator,
}

impl Workload {
    /// The workload `config` asks for on `network`, which `params` describes. It derives keys,
    /// which takes a moment.
    ///
    /// # Errors
    ///
    /// The settings file could not be read or is invalid, the worker balance cannot cover
    /// the first cycle at the network's minimum price, or the source key was refused
    /// ([`SourceKeyError`](crate::simulator_keys::SourceKeyError)).
    pub(crate) fn new(
        config: &SimulatorConfig,
        network: NetworkChoice,
        params: ChainParams,
    ) -> io::Result<Self> {
        let load = match &config.settings {
            Some(path) => Load::read(path)?,
            None => Load::new(
                config.num_accounts,
                config.payment_interval,
                default_signing_workers(),
            )?,
        };
        load.workers.scheme_probabilities.validate(params.schemes)?;
        load.check_budget(&params, config.id)?;
        let payments = FakePayments::new(
            config.seed,
            params.fee_params.min_price(),
            load.workers.single_key,
        );
        let keys = SimulatorKeys::load(config.source_key_file.as_deref(), network, &params)
            .map_err(io::Error::other)?;
        let wallet = Arc::new(Mutex::new(Wallet::new(
            [],
            WalletConfig {
                network: params.network,
                // The local rebroadcast timer need never fire on overflow.
                rebroadcast_after_secs: REBROADCAST_AFTER_INTERVALS
                    .saturating_mul(params.block_interval_secs),
                keep_nonces: KEEP_NONCES,
            },
        )));
        Ok(Self {
            params,
            config: config.clone(),
            load,
            payments,
            routing: if config.split_accounts {
                Routing::OnePeerPerAccount
            } else {
                Routing::AllPeers
            },
            keys,
            shared: Simulator {
                wallet,
                load: Arc::new(Mutex::new(load)),
            },
        })
    }

    /// The wallet and the load in force, which the running workload updates.
    pub(crate) fn simulator(&self) -> Simulator {
        self.shared.clone()
    }

    /// Sends the workload's payments on the node `handle` reaches, until the node stops.
    pub(crate) fn spawn(self, handle: NodeHandle) -> JoinHandle<TaskStopped> {
        tokio::spawn(async move {
            let Err(stopped) = self.run(&handle).await;
            warn!(target: "devnet::tx_simulator", error = %stopped, "simulator stopped");
            Box::new(stopped) as TaskStopped
        })
    }

    /// Runs until the node stops: the loop returns no other way.
    async fn run(mut self, handle: &NodeHandle) -> Result<Infallible, ServiceStopped> {
        let wallet = Arc::clone(&self.shared.wallet);
        let load = Arc::clone(&self.shared.load);
        let seeds = Arc::clone(&self.keys.seeds);
        let mut funding = Funding::new(self.keys, self.params, self.config.id);
        let mut driver = WalletLoop::new(Arc::clone(&wallet), self.routing);
        let mut workers = FundedAccounts::default();
        let mut num_workers = 0;
        let mut growth = None;
        let mut next_reload = Instant::now() + RELOAD_INTERVAL;
        let mut next_send = Instant::now();
        let mut last_start = None;
        let mut reconciled = None;
        loop {
            // At capacity, wake on completion or reload. A past send deadline must not spin.
            let deadline = if driver.num_signing() >= self.load.signing_workers {
                next_reload
            } else {
                next_send.min(next_reload)
            };
            let completion = tokio::select! {
                result = driver.next_signature(), if driver.num_signing() > 0 => result?,
                () = tokio::time::sleep_until(deadline) => None,
            };
            if Instant::now() >= next_reload {
                next_reload = Instant::now() + RELOAD_INTERVAL;
                if let Some(path) = &self.config.settings {
                    match self.load.reload(path).and_then(|updated| {
                        if updated.num_active_accounts > self.load.num_active_accounts {
                            updated.check_budget(&self.params, self.config.id)
                        } else {
                            Ok(updated)
                        }
                    }) {
                        Ok(updated) if updated != self.load => {
                            self.load = updated;
                            *load.lock().expect("the load lock is never poisoned") = updated;
                            info!(target: "devnet::tx_simulator", ?updated, "simulator load changed");
                            reconciled = None;
                            next_send = updated.after_reload(last_start, Instant::now());
                        }
                        Ok(_) => {}
                        Err(error) => {
                            warn!(target: "devnet::tx_simulator", %error, "keeping previous simulator load")
                        }
                    }
                }
            }
            if growth.as_ref().is_some_and(JoinHandle::is_finished) {
                let task = growth.take().expect("the derivation just finished");
                let (expanded, additions) = task.await.map_err(|_| ServiceStopped)?;
                workers = expanded;
                let mut wallet = wallet.lock().expect("the wallet lock is never poisoned");
                wallet.extend(additions);
                num_workers = wallet.num_accounts();
                reconciled = None;
            }
            if !self.load.paused()
                && growth.is_none()
                && self.load.num_active_accounts > num_workers
            {
                let params = self.params;
                let seeds = Arc::clone(&seeds);
                let instance = self.config.id;
                let count = self.load.num_active_accounts;
                let settings = self.load.workers;
                let mut deriving = std::mem::take(&mut workers);
                growth = Some(tokio::task::spawn_blocking(move || {
                    let additions = if settings == WorkerSettings::default() {
                        deriving.extend_workers(&params, &seeds, instance, count);
                        wallet_accounts_from(&deriving, num_workers)
                    } else {
                        settings.accounts(&params, &seeds, instance, num_workers..count)
                    };
                    for (account, payer) in (num_workers..count).zip(&additions) {
                        if let Some(recovery_key) = payer.recovery_key() {
                            info!(target: "devnet::tx_simulator", account, address = %payer.address(),
                                recovery_public_key = %Digest(recovery_key.public_key().as_bytes().try_into().expect("32-byte public key")),
                                nonce = *RECOVERY_NONCE, "the transaction simulator recovers this account by its guardian");
                        }
                    }
                    (deriving, additions)
                }));
            }
            if self.load.paused() {
                next_send = next_reload;
            }
            let Some(head) = driver.refresh(handle).await? else {
                if completion.is_some() {
                    warn!(target: "devnet::tx_simulator", "discarding signing result: node not ready");
                }
                next_send = next_send.max(Instant::now() + RELOAD_INTERVAL);
                reconciled = None;
                continue;
            };
            if self.load.paused() {
                if completion.is_some() {
                    info!(target: "devnet::tx_simulator", "discarding signing result: simulator paused");
                }
                continue;
            }
            if reconciled != Some(head) {
                let missing_credits = {
                    let wallet = wallet.lock().expect("the wallet lock is never poisoned");
                    let num_active_accounts =
                        self.load.num_active_accounts.min(wallet.num_accounts());
                    let missing_credits: Vec<_> = (0..num_active_accounts)
                        .filter_map(|index| {
                            let amount = missing_credit(wallet.record(index), WORKER_BALANCE)?;
                            Some((
                                index,
                                Transfer {
                                    recipient: wallet.address(index),
                                    amount,
                                },
                            ))
                        })
                        .collect();
                    let num_ready_accounts = missing_credits
                        .first()
                        .map_or(num_active_accounts, |(index, _)| *index);
                    self.payments.recipients = (0..num_ready_accounts)
                        .map(|index| wallet.address(index))
                        .collect();
                    missing_credits
                };
                if !missing_credits.is_empty() {
                    funding.submit(handle, head, &missing_credits).await?;
                }
                reconciled = Some(head);
            }
            let num_ready_accounts = self.payments.recipients.len();
            if let Some(completion) = completion {
                driver
                    .submit(handle, completion, num_ready_accounts)
                    .await?;
            }
            let now = Instant::now();
            if self
                .load
                .start_if_due(&mut next_send, now, driver.num_signing(), || {
                    num_ready_accounts >= 2
                        && driver.start_signing(&mut self.payments, num_ready_accounts)
                })
            {
                last_start = Some(now);
            }
        }
    }
}

#[cfg(test)]
#[path = "simulator_test.rs"]
mod simulator_test;

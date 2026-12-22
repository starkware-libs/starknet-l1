//! A devnet node, optionally producing blocks, and its run loop, which processes built on the
//! devnet extend.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use starknet_pq_api::api_server::{ApiLimits, ApiServer};
use starknet_pq_api::aux_calls::{AuxCalls, TargetName};
use starknet_pq_api::decimal_u64::DecimalU64;
use starknet_pq_api::mining_counters::MiningCounters;
use starknet_pq_api::mining_credential::MiningAuth;
use starknet_pq_api::mining_server::{MiningLimits, MiningServer, serve_mining};
use starknet_pq_api::network_info::{API_VERSION, NetworkInfo};
use starknet_pq_api::node_build::NodeBuild;
use starknet_pq_ledger_core::{Address, Amount, TransactionVersion};
use starknet_pq_net::service::{NodeHandle, ServiceStopped};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::checkpoint_cap::CheckpointCap;
use starknet_pq_p2p::config::NodeConfig;
use starknet_pq_p2p::storage::{MemoryStorage, Storage};
use starknet_pq_p2p::units::Height;
use starknet_pq_producer::chain_watch::ChainWatch;
use starknet_pq_producer::runner::{
    RunConfig, RunError, RunningProducer, Status, launch_on_storage,
};
use starknet_pq_proof_verifier::{FormatVerifier, ProofFormat};
use starknet_pq_storage::redb_storage::RedbStorage;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{MutexGuard, Semaphore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::chain_params::{
    CHAIN_ID, ChainParams, FundedAccounts, MAX_FUTURE_TIMESTAMP_SECS, PROTOCOL_VERSION,
    network_params,
};
use crate::difficulty_adjustment::DifficultyAdjustment;
use crate::metrics_endpoint::{
    ACCEPT_RETRY_DELAY, MAX_CONCURRENT_SCRAPES, MetricsSnapshot, ProcessInfo, Role, answer_scrape,
    next_scrape, render, render_mining_port,
};
use crate::mining_rpc_config::MiningRpcConfig;
use crate::testnet_preset::{
    NetworkChoice, NotTestnetParams, TESTNET_GENESIS_ACCOUNTS, TESTNET_GENESIS_HASH,
    TESTNET_PARAMS, check_genesis_hash,
};

/// The database file inside a process's data directory.
pub const STORAGE_FILE_NAME: &str = "chain.redb";

/// Everything one devnet node takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevnetConfig {
    pub listen: SocketAddr,
    pub peers: Vec<SocketAddr>,
    /// Peers to dial by `host:port` name, resolved again every few seconds.
    pub peer_names: Vec<String>,
    pub params: ChainParams,
    /// Which network the node joins: what its genesis funds, and whether its hash is checked.
    pub network: NetworkChoice,
    /// Whether the node keeps a transaction pool and peers announce transactions to it. A
    /// producer does; the transaction simulator's node does not.
    pub relay_txs: bool,
    /// Whether the node produces blocks: it hands a block candidate to each mining call and
    /// stores the block of a proof of work handed in for one. Every `spq-devnet run` node
    /// does; the transaction simulator's and the prover's do not.
    pub produce_blocks: bool,
    /// Where the node keeps its chain, state and pool across runs; `None` keeps them in
    /// memory, so every run starts from genesis.
    pub data_dir: Option<PathBuf>,
    /// Where [`run`] answers `GET /metrics` in the Prometheus text format; `None` for no
    /// metrics endpoint.
    pub metrics_listen: Option<SocketAddr>,
    /// Where [`run`] serves the JSON-RPC API for wallets ([`starknet_pq_api`]); `None` for no
    /// API.
    pub api_listen: Option<SocketAddr>,
    /// The port [`run`] serves the mining calls on (design §6.8), and what its callers
    /// present; `None` for no such port.
    pub mining_rpc: Option<MiningRpcConfig>,
    pub status_interval: Duration,
    /// How long [`run`] runs; `None` until interrupted.
    pub run_for: Option<Duration>,
    pub verbose: bool,
    /// The proof format of the network (design §8.1): the node is given the verifier of its
    /// proofs (design §8.8), and asks its peers for proven ranges. `None` for a node with no
    /// verifier, which accepts no proof and asks for none.
    pub proof_format: Option<ProofFormat>,
    /// The node's [`NodeConfig::replace_proven_signatures`].
    ///
    /// [`NodeConfig::replace_proven_signatures`]: starknet_pq_p2p::config::NodeConfig::replace_proven_signatures
    pub replace_proven_signatures: bool,
    /// The node's [`NodeConfig::checkpoint_cap`].
    ///
    /// [`NodeConfig::checkpoint_cap`]: starknet_pq_p2p::config::NodeConfig::checkpoint_cap
    pub checkpoint_cap: Option<CheckpointCap>,
}

/// A launched devnet node: the real producer's node with the devnet's parameters.
pub struct DevnetProducer {
    pub producer: RunningProducer,
    /// The accounts the network's genesis funds, each with its balance then.
    genesis_accounts: Arc<[(Address, Amount)]>,
    /// The database file, for a process that keeps its chain on disk.
    storage_path: Option<PathBuf>,
}

impl DevnetProducer {
    pub const fn handle(&self) -> &NodeHandle {
        &self.producer.handle
    }

    /// The node's figures now.
    ///
    /// # Errors
    ///
    /// The service stopped.
    pub async fn status(&self) -> Result<Status, ServiceStopped> {
        self.producer.status().await
    }

    /// The process's figures now, for a scrape of its metrics.
    ///
    /// # Errors
    ///
    /// The service stopped.
    pub async fn metrics_snapshot(&self) -> Result<MetricsSnapshot, ServiceStopped> {
        let status = self.status().await?;
        let handle = self.handle();
        let node = handle.metrics().await?;
        // The header of the status's head, which the chain may have left since.
        let head_header = handle
            .header(status.head)
            .await?
            .map(|stored| stored.header);
        let storage_file_bytes = self
            .storage_path
            .as_ref()
            .and_then(|storage_path| std::fs::metadata(storage_path).ok())
            .map(|metadata| metadata.len());
        let chain_watch = self.chain_watch().await;
        Ok(MetricsSnapshot {
            status,
            node,
            blocks_dropped: chain_watch.blocks_dropped(),
            chain_gas: chain_watch.gas_used(),
            head_header,
            block_intervals: chain_watch.block_intervals().clone(),
            messages: handle.message_stats(),
            proof_checks: handle.proof_check_counts(),
            storage_file_bytes,
        })
    }

    /// Serves the JSON-RPC API on `listener`, for the node of this process on the network
    /// `params` describes. The API runs until the returned server is stopped or dropped.
    ///
    /// # Errors
    ///
    /// The listener could not be handed to the server.
    pub fn serve_api(&self, params: &ChainParams, listener: TcpListener) -> io::Result<ApiServer> {
        starknet_pq_api::api_server::serve(
            listener,
            self.handle().clone(),
            api_network_info(params, &self.genesis_accounts),
            ApiLimits::default(),
        )
    }

    /// Serves the mining calls (design §6.8) on `listener` to the callers `auth` admits, for
    /// the node of this process, the full target of a candidate under `target_name`, counted
    /// in `counters`. They are served until the returned server is stopped or
    /// dropped. Must be called on a tokio runtime.
    ///
    /// # Errors
    ///
    /// The listener has no local address.
    pub fn serve_mining(
        &self,
        listener: TcpListener,
        auth: MiningAuth,
        target_name: TargetName,
        counters: Arc<MiningCounters>,
    ) -> io::Result<MiningServer> {
        serve_mining(
            listener,
            auth,
            Arc::new(AuxCalls::new(
                self.handle().clone(),
                devnet_build(),
                CHAIN_ID,
                target_name,
                Arc::clone(&counters),
            )),
            MiningLimits::default(),
            counters,
        )
    }

    /// The main chain as the producer reported it; held while the guard lives, so keep it short.
    pub async fn chain_watch(&self) -> MutexGuard<'_, ChainWatch> {
        self.producer.chain_watch().await
    }

    /// Stops the node.
    pub async fn shutdown(self) {
        self.producer.shutdown().await;
    }
}

/// Launches the real producer's node with the devnet's configuration and rules, and the genesis
/// accounts of `config.network`: the preset's for [`NetworkChoice::Testnet`], deriving no key,
/// else the funded accounts of `config.params`.
///
/// # Errors
///
/// A testnet node whose settings give another genesis hash than the preset's, or whose `params`
/// are not [`TESTNET_PARAMS`] ([`NotTestnetParams`]), both before any storage is opened; a data
/// directory bound to another network; or a node launch failure.
pub async fn launch(config: &DevnetConfig) -> Result<DevnetProducer, RunError> {
    let genesis_accounts: Arc<[(Address, Amount)]> = match config.network {
        NetworkChoice::Testnet => TESTNET_GENESIS_ACCOUNTS.into(),
        NetworkChoice::Devnet => {
            let params = config.params;
            tokio::task::spawn_blocking(move || FundedAccounts::new(&params).genesis_accounts())
                .await
                .map_err(|error| RunError::Io(io::Error::other(error)))?
                .into()
        }
    };
    let producer = config.produce_blocks.then(ChainParams::producer_config);
    let mut node_config =
        config
            .params
            .node_config(genesis_accounts.to_vec(), config.relay_txs, producer);
    node_config.replace_proven_signatures = config.replace_proven_signatures;
    node_config.checkpoint_cap = config.checkpoint_cap;
    match config.network {
        NetworkChoice::Testnet => {
            check_genesis_hash(TESTNET_GENESIS_HASH, node_config.genesis_header().hash())
                .map_err(|wrong_genesis| RunError::Io(io::Error::other(wrong_genesis)))?;
            // The hash does not cover the block interval or the difficulty adjustment.
            if config.params != TESTNET_PARAMS {
                return Err(RunError::Io(io::Error::other(NotTestnetParams)));
            }
        }
        NetworkChoice::Devnet => {}
    }
    let rules = config.params.rules();
    let run = RunConfig {
        listen: config.listen,
        peers: config.peers.clone(),
        peer_names: config.peer_names.clone(),
    };
    let verifier = config
        .proof_format
        .map(|format| Box::new(FormatVerifier::new(format)) as _);
    let producer = match &config.data_dir {
        None => launch_on_storage(node_config, MemoryStorage::new(), rules, verifier, &run).await?,
        Some(data_dir) => {
            let storage = open_storage(
                data_dir,
                &node_config,
                config.params.difficulty_adjustment(),
            )?;
            launch_on_storage(node_config, storage, rules, verifier, &run).await?
        }
    };
    Ok(DevnetProducer {
        producer,
        genesis_accounts,
        storage_path: config
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.join(STORAGE_FILE_NAME)),
    })
}

/// The build of this crate, which `getnetworkinfo` on the mining port states: the package's
/// name and version, and the protocol version of a devnet node.
pub fn devnet_build() -> NodeBuild {
    let part = |digits: &str| {
        digits
            .parse::<u32>()
            .expect("cargo gives a package's version as three numbers")
    };
    NodeBuild::new(
        env!("CARGO_PKG_NAME"),
        part(env!("CARGO_PKG_VERSION_MAJOR")),
        part(env!("CARGO_PKG_VERSION_MINOR")),
        part(env!("CARGO_PKG_VERSION_PATCH")),
        PROTOCOL_VERSION,
    )
    .expect("this package's minor and patch numbers are below 100, and the flow test of the mining port calls this")
}

/// Opens the database in `data_dir`, creating the directory and the file on the first run.
///
/// # Errors
///
/// The directory or the file could not be created or opened, another process holds the file,
/// or the file belongs to another chain. The genesis hash covers `--network`, the target
/// from `--difficulty`, the price bounds, `--scheme`, delay parameters
/// and block limits. Storage also records the difficulty adjustment (`--block-interval-secs`
/// with an adjustment, `--fixed-difficulty` without).
fn open_storage(
    data_dir: &Path,
    node_config: &NodeConfig,
    difficulty_adjustment: Option<DifficultyAdjustment>,
) -> io::Result<RedbStorage> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(STORAGE_FILE_NAME);
    let mut storage = RedbStorage::open(&path)
        .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
    let genesis_hash = node_config.genesis_header().hash();
    match storage.head() {
        Some(head) => info!(
            target: "devnet::storage",
            path = %path.display(),
            height = head.height.0,
            "continuing from the stored chain"
        ),
        None => info!(target: "devnet::storage", path = %path.display(), "new storage"),
    }
    if let Some(stored) = storage.main_chain_at(Height::GENESIS)
        && stored != genesis_hash
    {
        return Err(io::Error::other(format!(
            "{}: holds the chain of another network (genesis {stored}, this network's is \
             {genesis_hash})",
            path.display()
        )));
    }
    // The genesis hash does not cover the difficulty adjustment.
    let params = network_params(node_config, difficulty_adjustment);
    storage
        .bind_to_network(params.as_bytes())
        .map_err(|other| {
            io::Error::other(format!(
                "{}: holds the chain of a network with other parameters ({}), this run's are \
                 {params}",
                path.display(),
                String::from_utf8_lossy(&other.stored)
            ))
        })?;
    Ok(storage)
}

/// The commit the binary was built from, when the build named one in `SPQ_NODE_COMMIT` (the
/// image build does: see the `Dockerfile`).
pub const NODE_COMMIT: Option<&str> = option_env!("SPQ_NODE_COMMIT");

const TX_VERSIONS: &[u8] = &[TransactionVersion::V1.number()];

/// What the API's `spq_getNetwork` answers for the devnet `params` describe, whose genesis
/// funds `genesis_accounts`.
pub fn api_network_info(
    params: &ChainParams,
    genesis_accounts: &[(Address, Amount)],
) -> NetworkInfo {
    NetworkInfo {
        api_version: API_VERSION,
        network_id: params.network,
        genesis_hash: params.genesis_header(genesis_accounts.to_vec()).hash(),
        schemes: params.schemes.iter().collect(),
        tx_versions: TX_VERSIONS,
        block_interval_seconds: DecimalU64(params.block_interval_secs),
        max_future_timestamp_seconds: DecimalU64(MAX_FUTURE_TIMESTAMP_SECS),
        funded_accounts: Some(DecimalU64(
            u64::try_from(genesis_accounts.len())
                .expect("the number of genesis accounts fits in u64"),
        )),
        // An empty value is a build that was given no commit.
        node_commit: NODE_COMMIT.filter(|commit| !commit.is_empty()),
        fee_params: params.fee_params,
        delay_params: params.delay_params(),
    }
}

/// Metrics lines a process built on the devnet adds to the endpoint's, in the Prometheus text
/// format, each with its `# HELP` and `# TYPE` lines.
pub type ExtraMetrics = Arc<dyn Fn() -> String + Send + Sync>;

/// What a process built on the devnet adds to each status line, after the node's and ` | `.
pub type ExtraStatus = Arc<dyn Fn() -> String + Send + Sync>;

/// Why a task started by [`OnLaunch`] returned.
pub type TaskStopped = Box<dyn std::error::Error + Send + Sync>;

/// Work a process built on the devnet starts once its node runs, given the node's handle. It is
/// meant to run as long as the node: [`run_with`] stops it with the node, and if it returns or
/// panics first the run ends with an error, since the process no longer does its work.
pub type OnLaunch = Box<dyn FnOnce(NodeHandle) -> JoinHandle<TaskStopped> + Send>;

/// What a process built on the devnet, such as a prover or the transaction simulator, adds to
/// [`run`].
#[derive(Default)]
pub struct RunExtras {
    /// The role the metrics name, in place of a node's.
    pub role: Option<Role>,
    pub extra_metrics: Option<ExtraMetrics>,
    pub extra_status: Option<ExtraStatus>,
    pub on_launch: Option<OnLaunch>,
}

/// Launches the producer, writes a status line to `out` every `config.status_interval` for
/// `config.run_for` (or until Ctrl-C or SIGTERM), and returns the last status. With
/// `config.metrics_listen`, answers scrapes of the metrics there meanwhile, each with the
/// figures at that moment.
///
/// # Errors
///
/// [`launch`] failed; the address of the metrics, of the API or of the mining calls could not
/// be bound; the API or the mining calls could not be served, the latter also when the
/// credentials of `config.mining_rpc` are none or its cookie file could not be written; the
/// service stopped; or `out` could not be written.
pub async fn run(
    config: &DevnetConfig,
    out: &mut (impl Write + ?Sized),
) -> Result<Status, RunError> {
    run_with(config, out, RunExtras::default()).await
}

/// [`run`] with what `extras` adds: another role and more lines in the metrics, more on each
/// status line, and a task started with the node's handle and stopped with the node. The task
/// and the node are stopped however the run ends, an error included.
///
/// # Errors
///
/// See [`run`]; also [`RunError::Io`] if the task returned or panicked before the run ended.
pub async fn run_with(
    config: &DevnetConfig,
    out: &mut (impl Write + ?Sized),
    extras: RunExtras,
) -> Result<Status, RunError> {
    // Bound before the launch, so a taken metrics port fails before any storage is opened.
    let metrics_listener = match config.metrics_listen {
        Some(metrics_listen) => Some(TcpListener::bind(metrics_listen).await?),
        None => None,
    };
    // Bound before the launch too: a taken API port fails as early.
    let api_listener = match config.api_listen {
        Some(api_listen) => Some(TcpListener::bind(api_listen).await?),
        None => None,
    };
    // And the mining calls' port.
    let mining_listener = match &config.mining_rpc {
        Some(mining_rpc) => Some(TcpListener::bind(mining_rpc.listen).await?),
        None => None,
    };
    let mut info = process_info(config);
    if let Some(role) = extras.role {
        info.role = role;
    }
    let scrape_slots = Arc::new(Semaphore::new(MAX_CONCURRENT_SCRAPES));
    let producer = launch(config).await?;
    let mut extra_task = extras
        .on_launch
        .map(|on_launch| on_launch(producer.handle().clone()));
    let extra_metrics = extras.extra_metrics;
    let extra_status = extras.extra_status;
    let status_line = |status: &Status| match &extra_status {
        Some(extra_status) => format!("{status} | {}", extra_status()),
        None => status.to_string(),
    };
    let api_server = match api_listener {
        Some(api_listener) => match producer.serve_api(&config.params, api_listener) {
            Ok(api_server) => Some(api_server),
            Err(error) => {
                if let Some(extra_task) = extra_task {
                    extra_task.abort();
                }
                producer.shutdown().await;
                return Err(error.into());
            }
        },
        None => None,
    };
    let mining_counters = Arc::new(MiningCounters::default());
    // After the launch, which holds the data directory, and the bind: only the one node of
    // a data directory writes its cookie file, and removes it at the end.
    let mining = match config.mining_rpc.as_ref().zip(mining_listener) {
        Some((mining_rpc, mining_listener)) => {
            let started = mining_rpc.start_auth(config.data_dir.as_deref()).and_then(
                |(auth, cookie_file)| {
                    producer
                        .serve_mining(
                            mining_listener,
                            auth,
                            mining_rpc.target_name,
                            Arc::clone(&mining_counters),
                        )
                        .map(|mining_server| (mining_server, cookie_file))
                },
            );
            match started {
                Ok(mining) => Some(mining),
                Err(error) => {
                    if let Some(extra_task) = extra_task {
                        extra_task.abort();
                    }
                    if let Some(api_server) = api_server {
                        api_server.stop().await;
                    }
                    producer.shutdown().await;
                    return Err(error.into());
                }
            }
        }
        None => None,
    };
    // Every exit from here on, an error included, passes the cleanup below.
    let served = async {
        if let Some(local_addr) = producer.handle().local_addr() {
            writeln!(out, "listening on {local_addr}")?;
        }
        if let Some(metrics_listener) = &metrics_listener {
            writeln!(out, "metrics on {}", metrics_listener.local_addr()?)?;
        }
        if let Some(api_server) = &api_server {
            writeln!(out, "api on {}", api_server.local_addr())?;
        }
        if let Some((mining_server, cookie_file)) = &mining {
            writeln!(out, "mining calls on {}", mining_server.local_addr())?;
            if let Some(cookie_file) = cookie_file {
                writeln!(out, "mining cookie in {}", cookie_file.path().display())?;
            }
        }
        let deadline = config.run_for.map(|run_for| Instant::now() + run_for);
        let until_deadline = async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
        };
        let interrupted = tokio::signal::ctrl_c();
        // What a service manager or Kubernetes sends to stop a process.
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::pin!(until_deadline, interrupted);
        let mut ticker = tokio::time::interval(config.status_interval);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let status = producer.status().await?;
                    writeln!(out, "{}", status_line(&status))?;
                }
                scrape = next_scrape(metrics_listener.as_ref()) => match scrape {
                    Ok(stream) => {
                        // Beyond the slots the connection is dropped: the scraper asks again.
                        if let Ok(slot) = Arc::clone(&scrape_slots).try_acquire_owned() {
                            let mut metrics = render(&info, &producer.metrics_snapshot().await?);
                            if mining.is_some() {
                                metrics.push_str(&render_mining_port(&mining_counters.counts()));
                            }
                            if let Some(extra_metrics) = &extra_metrics {
                                metrics.push_str(&extra_metrics());
                            }
                            tokio::spawn(async move {
                                answer_scrape(stream, metrics).await;
                                drop(slot);
                            });
                        }
                    }
                    Err(error) => {
                        warn!(target: "devnet::metrics", %error, "metrics connection not accepted");
                        tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                    }
                },
                stopped = task_end(extra_task.as_mut()) => {
                    return Err(RunError::Io(io::Error::other(format!(
                        "the process's task stopped: {stopped}"
                    ))));
                }
                () = &mut until_deadline => break,
                _ = &mut interrupted => break,
                _ = terminate.recv() => break,
            }
        }
        let status = producer.status().await?;
        writeln!(out, "{}", status_line(&status))?;
        Ok::<Status, RunError>(status)
    }
    .await;
    if let Some(extra_task) = extra_task {
        extra_task.abort();
    }
    // Before the node: a call in flight is answered or fails, and none starts on a stopped node.
    if let Some(api_server) = api_server {
        api_server.stop().await;
    }
    // The cookie file is removed once the port it opens no longer answers.
    if let Some((mining_server, cookie_file)) = mining {
        mining_server.stop().await;
        drop(cookie_file);
    }
    producer.shutdown().await;
    served
}

/// What `config` makes of the process, for its metrics.
fn process_info(config: &DevnetConfig) -> ProcessInfo {
    ProcessInfo {
        network: config.params.network,
        schemes: config.params.schemes,
        role: Role::Node,
        difficulty: config.params.difficulty,
        block_interval_secs: config.params.block_interval_secs,
        start_time_secs: now_secs(),
    }
}

/// Why `task` ended, once it has; never, without a task.
async fn task_end(task: Option<&mut JoinHandle<TaskStopped>>) -> String {
    match task {
        Some(task) => match task.await {
            Ok(stopped) => stopped.to_string(),
            Err(join_error) => join_error.to_string(),
        },
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "devnet_producer_test.rs"]
mod devnet_producer_test;

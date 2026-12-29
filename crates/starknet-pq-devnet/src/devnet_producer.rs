//! A devnet node, optionally producing blocks, and its run loop, which processes built on the
//! devnet extend.

use std::fmt;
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
use starknet_pq_net::connection_summary::ConnectionSummary;
use starknet_pq_net::service::{NodeHandle, ServiceStopped};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::config::NodeConfig;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::{BlocksKept, Retention};
use starknet_pq_p2p::storage::{MemoryStorage, PruneFloors, Storage};
use starknet_pq_p2p::units::Height;
use starknet_pq_producer::chain_watch::ChainWatch;
use starknet_pq_producer::runner::{
    DiscoveryOverrides, RunConfig, RunError, RunningProducer, Status, launch_on_storage,
};
use starknet_pq_proof_verifier::{FormatVerifier, ProofFormat};
use starknet_pq_storage::connect_write_durations::ConnectWriteDurations;
use starknet_pq_storage::disk_storage::DiskStorage;
use starknet_pq_storage::rocks_database::RocksDatabase;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{MutexGuard, Semaphore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::chain_params::{
    ChainParams, MAX_FUTURE_TIMESTAMP_SECS, PROTOCOL_VERSION, network_params,
};
use crate::difficulty_adjustment::DifficultyAdjustment;
use crate::metrics_endpoint::{
    ACCEPT_RETRY_DELAY, MAX_CONCURRENT_SCRAPES, MetricsSnapshot, ProcessInfo, Role, answer_scrape,
    next_scrape, render, render_api, render_mining_port,
};
use crate::mining_rpc_config::MiningRpcConfig;
use crate::testnet_preset::{
    NetworkChoice, NotTestnetParams, TESTNET_GENESIS_HASH, TESTNET_PARAMS, check_genesis_hash,
};

/// The name of the database directory inside a data directory.
pub const DATABASE_NAME: &str = "chain.rocksdb";

/// The wallet API listener and its idle timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiListen {
    pub address: SocketAddr,
    /// Must be positive. The idle timer starts on accept, before the first request,
    /// and restarts after the last active request and on each successful write.
    /// The first request headers also have a separate 30-second deadline.
    pub idle_timeout: Duration,
}

/// Everything one devnet node takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevnetConfig {
    pub listen: SocketAddr,
    pub peers: Vec<SocketAddr>,
    /// Peers to dial by `host:port` name, resolved again every few seconds.
    pub peer_names: Vec<String>,
    /// The node's seeds: `ip:port` addresses or `host:port` names it asks for addresses of
    /// nodes when its address book leads it to too few peers (design §1.1).
    pub seeds: Vec<String>,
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
    /// Where the node keeps its chain and state across runs; `None` keeps them in memory, so
    /// every run starts from genesis.
    pub data_dir: Option<PathBuf>,
    /// Where [`run`] answers `GET /metrics` in the Prometheus text format; `None` for no
    /// metrics endpoint.
    pub metrics_listen: Option<SocketAddr>,
    /// Where [`run`] serves the JSON-RPC API for wallets ([`starknet_pq_api`]); `None` for no
    /// API.
    pub api_listen: Option<ApiListen>,
    /// The port [`run`] serves the mining calls on (design §6.8), and what its callers
    /// present; `None` for no such port.
    pub mining_rpc: Option<MiningRpcConfig>,
    pub status_interval: Duration,
    /// How long [`run`] runs; `None` until interrupted.
    pub run_for: Option<Duration>,
    pub verbose: bool,
    /// Whether [`run`] writes the node's connections after each status line: each one's
    /// address, who opened it and what it is for.
    pub log_connections: bool,
    /// The proof format of the network (design §8.1): the node is given the verifier of its
    /// proofs (design §8.8), and asks its peers for proven ranges. `None` for a node with no
    /// verifier, which accepts no proof and asks for none.
    pub proof_format: Option<ProofFormat>,
    /// The node's [`NodeConfig::replace_proven_signatures`].
    ///
    /// [`NodeConfig::replace_proven_signatures`]: starknet_pq_p2p::config::NodeConfig::replace_proven_signatures
    pub replace_proven_signatures: bool,
    /// What a development network changes of the node's peer discovery. The testnet's nodes
    /// change nothing.
    pub discovery: DiscoveryOverrides,
    /// The node's [`NodeConfig::max_pool_bytes`].
    ///
    /// [`NodeConfig::max_pool_bytes`]: starknet_pq_p2p::config::NodeConfig::max_pool_bytes
    pub max_pool_bytes: usize,
    /// The node's [`NodeConfig::pool_tx_ttl_secs`].
    ///
    /// [`NodeConfig::pool_tx_ttl_secs`]: starknet_pq_p2p::config::NodeConfig::pool_tx_ttl_secs
    pub pool_tx_ttl_secs: u64,
    /// The node's [`NodeConfig::inbound_tx_wait_secs`].
    ///
    /// [`NodeConfig::inbound_tx_wait_secs`]: starknet_pq_p2p::config::NodeConfig::inbound_tx_wait_secs
    pub inbound_tx_wait_secs: u64,
    /// The node's [`NodeConfig::retention`]: what it keeps of the blocks behind its head.
    ///
    /// [`NodeConfig::retention`]: starknet_pq_p2p::config::NodeConfig::retention
    pub retention: Retention,
    /// The node's [`NodeConfig::prune_batch_txs`]: the most transactions it deletes in one
    /// batch of its pruning by depth.
    ///
    /// [`NodeConfig::prune_batch_txs`]: starknet_pq_p2p::config::NodeConfig::prune_batch_txs
    pub prune_batch_txs: PruneBatchTxs,
}

/// A launched devnet node: the real producer's node with the devnet's parameters.
pub struct DevnetProducer {
    pub producer: RunningProducer,
    network: NetworkChoice,
    /// The accounts the network's genesis funds, each with its balance then.
    genesis_accounts: Arc<[(Address, Amount)]>,
    /// The database, for a process that keeps its chain on disk.
    storage_path: Option<PathBuf>,
    /// How long the writes of that database that connect a block took.
    storage_connect_writes: Option<ConnectWriteDurations>,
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
            .and_then(|storage_path| storage_bytes(storage_path).ok());
        let chain_watch = self.chain_watch().await;
        Ok(MetricsSnapshot {
            status,
            node,
            blocks_dropped: chain_watch.blocks_dropped(),
            chain_gas: chain_watch.gas_used(),
            head_header,
            block_intervals: chain_watch.block_intervals().clone(),
            discovery: handle.discovery_counts(),
            messages: handle.message_stats(),
            scheme_verifications: handle.scheme_verifications(),
            proof_checks: handle.proof_check_counts(),
            storage_file_bytes,
            storage_connect_writes: self
                .storage_connect_writes
                .as_ref()
                .map(ConnectWriteDurations::snapshot),
        })
    }

    /// Serves the JSON-RPC API on `listener`, for the node of this process on the network
    /// `params` describes. The API runs until the returned server is stopped or dropped.
    ///
    /// # Errors
    ///
    /// The listener could not be handed to the server.
    pub fn serve_api(&self, params: &ChainParams, listener: TcpListener) -> io::Result<ApiServer> {
        self.serve_api_with_limits(params, listener, ApiLimits::default())
    }

    fn serve_api_with_limits(
        &self,
        params: &ChainParams,
        listener: TcpListener,
        limits: ApiLimits,
    ) -> io::Result<ApiServer> {
        starknet_pq_api::api_server::serve(
            listener,
            self.handle().clone(),
            api_network_info(self.network, params, &self.genesis_accounts),
            params.upgrades,
            limits,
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

/// A retention that deletes bodies, or a database an earlier run deleted bodies from, on a
/// node with a proof verifier or one that replaces proven signatures: both read the
/// transaction lists of old blocks.
#[derive(Debug, PartialEq, Eq)]
pub struct PrunedBodiesWithProofs;

impl PrunedBodiesWithProofs {
    /// Checks that the node of `config` never deletes a transaction list it reads: one with a
    /// proof verifier, or that replaces proven signatures, keeps every body.
    ///
    /// # Errors
    ///
    /// When the retention of `config` deletes bodies and its node reads the lists of old
    /// blocks.
    pub fn check(config: &DevnetConfig) -> Result<(), Self> {
        if config.retention.bodies() != BlocksKept::All && Self::reads_old_lists(config) {
            return Err(Self);
        }
        Ok(())
    }

    /// Checks that the node of `config` on `storage` holds every transaction list it reads:
    /// no earlier run, of another retention, deleted one.
    ///
    /// # Errors
    ///
    /// When the bodies' floor of `storage` is past its start and the node of `config` reads
    /// the lists of old blocks.
    fn check_stored<S: Storage>(storage: &S, config: &DevnetConfig) -> Result<(), Self> {
        if storage.prune_floors().bodies != PruneFloors::default().bodies
            && Self::reads_old_lists(config)
        {
            return Err(Self);
        }
        Ok(())
    }

    /// Whether the node of `config` reads the transaction lists of old blocks: for its proven
    /// chain with a proof verifier, and for the ranges it stored where it replaces proven
    /// signatures.
    fn reads_old_lists(config: &DevnetConfig) -> bool {
        config.proof_format.is_some() || config.replace_proven_signatures
    }
}

impl fmt::Display for PrunedBodiesWithProofs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a node that deletes bodies, or whose database an earlier run deleted bodies \
             from, must have no proof verifier and must not replace proven signatures: \
             either reads the transaction lists of old blocks"
        )
    }
}

impl std::error::Error for PrunedBodiesWithProofs {}

/// Launches the real producer's node with the devnet's configuration and rules, and the genesis
/// accounts of `config.network`: the preset's for [`NetworkChoice::Testnet`], deriving no key,
/// else the funded accounts of `config.params`.
///
/// # Errors
///
/// A testnet node whose settings give another genesis hash than the preset's, or whose `params`
/// are not [`TESTNET_PARAMS`] ([`NotTestnetParams`]), or a retention that deletes bodies beside
/// a proof verifier or the replacing of proven signatures ([`PrunedBodiesWithProofs`]), all
/// before any storage is opened; a data directory bound to another network, or one an earlier
/// run deleted bodies from beside either ([`PrunedBodiesWithProofs`]); or a node launch
/// failure.
pub async fn launch(config: &DevnetConfig) -> Result<DevnetProducer, RunError> {
    PrunedBodiesWithProofs::check(config).map_err(|error| RunError::Io(io::Error::other(error)))?;
    let (network, params) = (config.network, config.params);
    let genesis_accounts: Arc<[(Address, Amount)]> =
        tokio::task::spawn_blocking(move || network.genesis_accounts(&params))
            .await
            .map_err(|error| RunError::Io(io::Error::other(error)))?
            .into();
    let producer = config.produce_blocks.then(|| params.producer_config());
    let mut node_config =
        config
            .params
            .node_config(genesis_accounts.to_vec(), config.relay_txs, producer);
    node_config.replace_proven_signatures = config.replace_proven_signatures;
    node_config.max_pool_bytes = config.max_pool_bytes;
    node_config.pool_tx_ttl_secs = config.pool_tx_ttl_secs;
    node_config.inbound_tx_wait_secs = config.inbound_tx_wait_secs;
    node_config.retention = config.retention;
    node_config.prune_batch_txs = config.prune_batch_txs;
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
    let (producer, storage_connect_writes) = match &config.data_dir {
        None => (
            launch_node(config, node_config, MemoryStorage::new()).await?,
            None,
        ),
        Some(data_dir) => {
            let (producer, connect_writes) = launch_on_disk(config, node_config, data_dir).await?;
            (producer, Some(connect_writes))
        }
    };
    Ok(DevnetProducer {
        producer,
        network,
        genesis_accounts,
        storage_path: config
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.join(DATABASE_NAME)),
        storage_connect_writes,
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

/// Launches the node of `config` on the database in `data_dir`. Also returns the durations of the
/// database's writes, whose reader is taken before the node has the storage.
///
/// # Errors
///
/// Those of [`open_storage`]; a database an earlier run deleted bodies from beside a proof verifier
/// or the replacing of proven signatures ([`PrunedBodiesWithProofs`]); or a node launch failure.
async fn launch_on_disk(
    config: &DevnetConfig,
    node_config: NodeConfig,
    data_dir: &Path,
) -> Result<(RunningProducer, ConnectWriteDurations), RunError> {
    let difficulty_adjustment = config.params.difficulty_adjustment();
    let storage = open_storage(data_dir, &node_config, difficulty_adjustment)?;
    PrunedBodiesWithProofs::check_stored(&storage, config)
        .map_err(|error| RunError::Io(io::Error::other(error)))?;
    let connect_writes = storage.connect_write_durations();
    let producer = launch_node(config, node_config, storage).await?;
    Ok((producer, connect_writes))
}

/// Launches the node of `config` on `storage`, with the devnet's rules and its proof verifier.
async fn launch_node<S: Storage + Send + 'static>(
    config: &DevnetConfig,
    node_config: NodeConfig,
    storage: S,
) -> Result<RunningProducer, RunError> {
    let run = RunConfig {
        listen: config.listen,
        peers: config.peers.clone(),
        peer_names: config.peer_names.clone(),
        seeds: config.seeds.clone(),
        address_book_file: config
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.join(ADDRESS_BOOK_FILE_NAME)),
        anchors_file: config
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.join(ANCHORS_FILE_NAME)),
        discovery: config.discovery,
    };
    let verifier = config
        .proof_format
        .map(|format| Box::new(FormatVerifier::new(format)) as _);
    launch_on_storage(node_config, storage, config.params.rules(), verifier, &run).await
}

/// Opens the database in `data_dir`, creating the directory and the database on the first run.
///
/// # Errors
///
/// The directory or the database could not be created or opened, another process holds the
/// database, or it belongs to another chain. The genesis hash covers `--chain-id`,
/// `--genesis-timestamp`, the target from `--difficulty`, the price bounds, delay parameters and
/// block limits. Storage also records the difficulty adjustment (`--block-interval-secs` with an
/// adjustment, `--fixed-difficulty` without).
fn open_storage(
    data_dir: &Path,
    node_config: &NodeConfig,
    difficulty_adjustment: Option<DifficultyAdjustment>,
) -> io::Result<DiskStorage<RocksDatabase>> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(DATABASE_NAME);
    let mut storage = DiskStorage::open(&path)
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

/// The size of all files of the database directory at `path`.
fn storage_bytes(path: &Path) -> io::Result<u64> {
    let mut num_bytes = 0;
    for file in std::fs::read_dir(path)? {
        match file?.metadata() {
            Ok(metadata) => num_bytes += metadata.len(),
            // The node goes on meanwhile, and RocksDB deletes files it no longer needs.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(num_bytes)
}

/// The commit the binary was built from, when the build named one in `SPQ_NODE_COMMIT` (the
/// image build does: see the `Dockerfile`).
pub const NODE_COMMIT: Option<&str> = option_env!("SPQ_NODE_COMMIT");

/// The file of a node's address book in its data directory.
const ADDRESS_BOOK_FILE_NAME: &str = "address_book";
/// The file of a node's anchors in its data directory.
const ANCHORS_FILE_NAME: &str = "anchors";

const TX_VERSIONS: &[u8] = &[TransactionVersion::V1.number()];

/// The fixed part of what the API's `spq_getNetwork` answers for the `network` that `params`
/// describe, whose genesis funds `genesis_accounts`. Only a devnet counts them: anyone can derive
/// the keys of its accounts.
pub fn api_network_info(
    network: NetworkChoice,
    params: &ChainParams,
    genesis_accounts: &[(Address, Amount)],
) -> NetworkInfo {
    NetworkInfo {
        api_version: API_VERSION,
        chain_id: params.chain_id,
        genesis_hash: params.genesis_header(genesis_accounts.to_vec()).hash(),
        tx_versions: TX_VERSIONS,
        block_interval_seconds: DecimalU64(params.block_interval_secs),
        max_future_timestamp_seconds: DecimalU64(MAX_FUTURE_TIMESTAMP_SECS),
        funded_accounts: match network {
            NetworkChoice::Testnet => None,
            NetworkChoice::Devnet => Some(DecimalU64(
                u64::try_from(genesis_accounts.len())
                    .expect("the number of genesis accounts fits in u64"),
            )),
        },
        // An empty value is a build that was given no commit.
        node_commit: NODE_COMMIT.filter(|commit| !commit.is_empty()),
        fee_params: params.fee_params,
        delay_params: params.delay_params,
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

/// The line of a node's connections that follows a status line: `connections: none`, or each
/// connection as [`ConnectionSummary`] shows it, in the order they were made.
fn connections_line(connections: &[ConnectionSummary]) -> String {
    if connections.is_empty() {
        return "connections: none".to_string();
    }
    let shown: Vec<String> = connections.iter().map(ToString::to_string).collect();
    format!("connections: {}", shown.join(", "))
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
        Some(api_listen) => Some((
            TcpListener::bind(api_listen.address).await?,
            ApiLimits {
                idle_timeout: api_listen.idle_timeout,
                ..ApiLimits::default()
            },
        )),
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
        Some((listener, limits)) => {
            match producer.serve_api_with_limits(&config.params, listener, limits) {
                Ok(api_server) => Some(api_server),
                Err(error) => {
                    if let Some(extra_task) = extra_task {
                        extra_task.abort();
                    }
                    producer.shutdown().await;
                    return Err(error.into());
                }
            }
        }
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
                    if config.log_connections {
                        let connections = producer.handle().connections().await?;
                        writeln!(out, "{}", connections_line(&connections))?;
                    }
                }
                scrape = next_scrape(metrics_listener.as_ref()) => match scrape {
                    Ok(stream) => {
                        // Beyond the slots the connection is dropped: the scraper asks again.
                        if let Ok(slot) = Arc::clone(&scrape_slots).try_acquire_owned() {
                            let mut metrics = render(&info, &producer.metrics_snapshot().await?);
                            if let Some(api_server) = &api_server {
                                metrics.push_str(&render_api(&api_server.counts()));
                            }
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
        if config.log_connections {
            let connections = producer.handle().connections().await?;
            writeln!(out, "{}", connections_line(&connections))?;
        }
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
        chain_id: config.params.chain_id,
        role: Role::Node,
        difficulty: config.params.difficulty,
        block_interval_secs: config.params.block_interval_secs,
        block_gas_limit: config.params.block_gas_limit,
        max_pool_bytes: config.max_pool_bytes,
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

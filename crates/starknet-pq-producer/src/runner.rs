//! One block producer as a process: the service with its peers and the chain watch, with the
//! status that sums them up. The consensus rules and the `NodeConfig` (genesis included) are the
//! caller's. A producer mines nothing: its block candidates go to the miners that ask for them.

use core::fmt;
use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_discovery::AddressPolicy;
use starknet_pq_net::service::{NodeEvent, NodeHandle, ServiceConfig, ServiceStopped, start};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::config::NodeConfig;
use starknet_pq_p2p::hash::{Address, BlockHash};
use starknet_pq_p2p::node::Node;
use starknet_pq_p2p::rules::ConsensusRules;
use starknet_pq_p2p::storage::{MemoryStorage, Storage};
use starknet_pq_p2p::units::Height;
use tokio::sync::Mutex;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::chain_watch::{ChainBlock, ChainWatch};

/// Where the producer listens and whom it dials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunConfig {
    pub listen: SocketAddr,
    /// Peers to dial. The node also dials addresses it hears of from its peers, if its
    /// network's address policy takes them (design §1.1, §1.5).
    pub peers: Vec<SocketAddr>,
    /// Peers to dial by `host:port` name. A name is resolved again every few seconds, so a peer
    /// whose address changes (a restarted pod) is found again.
    pub peer_names: Vec<String>,
    /// The node's seeds (design §1.1): `host:port` names, or `ip:port` addresses, which the
    /// node asks for the addresses of nodes when its address book is empty or leads it to
    /// too few peers. Unlike a peer, a seed is not dialed for being named.
    pub seeds: Vec<String>,
    /// The file the node keeps its address book in over a restart (design §1.5). `None`: the
    /// book starts empty and is stored nowhere.
    pub address_book_file: Option<PathBuf>,
    /// The file the node keeps its anchors in over a restart (design §1.5). `None`: it keeps
    /// none.
    pub anchors_file: Option<PathBuf>,
    /// What the caller changes of the node's peer discovery.
    pub discovery: DiscoveryOverrides,
}

/// What a caller changes of its node's peer discovery (design §1.1, §1.5), for a network that
/// is not on the internet or a test that cannot wait a day. The default changes nothing: the
/// node keeps the addresses the internet routes, at the service's intervals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryOverrides {
    /// Which addresses of other nodes the node keeps, tells its peers and dials.
    pub address_policy: AddressPolicy,
    /// The service's `address_forward_interval`; `None` for the service's own.
    pub address_forward_interval: Option<Duration>,
    /// The service's `self_announcement_interval`; `None` for the service's own.
    pub self_announcement_interval: Option<Duration>,
    /// The service's `feeler_interval`; `None` for the service's own.
    pub feeler_interval: Option<Duration>,
}

impl Default for DiscoveryOverrides {
    fn default() -> Self {
        Self {
            address_policy: AddressPolicy::Internet,
            address_forward_interval: None,
            self_announcement_interval: None,
            feeler_interval: None,
        }
    }
}

impl DiscoveryOverrides {
    /// Makes the changes to `service_config`.
    fn apply_to(self, service_config: &mut ServiceConfig) {
        let Self {
            address_policy,
            address_forward_interval,
            self_announcement_interval,
            feeler_interval,
        } = self;
        service_config.address_policy = address_policy;
        for (interval, given_interval) in [
            (
                &mut service_config.address_forward_interval,
                address_forward_interval,
            ),
            (
                &mut service_config.self_announcement_interval,
                self_announcement_interval,
            ),
            (&mut service_config.feeler_interval, feeler_interval),
        ] {
            if let Some(given_interval) = given_interval {
                *interval = given_interval;
            }
        }
    }
}

/// How often a peer's name is resolved again.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(5);
/// A warning for a name that does not resolve is repeated every this many attempts.
const RESOLVE_WARN_EVERY: u32 = 12;

/// A launched producer and the tasks around it.
pub struct RunningProducer {
    pub handle: NodeHandle,
    chain_watch: Arc<Mutex<ChainWatch>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningProducer {
    /// The producer's figures now.
    ///
    /// # Errors
    ///
    /// The service stopped.
    pub async fn status(&self) -> Result<Status, ServiceStopped> {
        let num_peers = self.handle.num_peers().await?;
        let pool_size = self.handle.pool_size().await?;
        let metrics = self.handle.metrics().await?;
        let proven_head = self.handle.proven_head().await?;
        let chain_watch = self.chain_watch.lock().await;
        let head = chain_watch.head();
        Ok(Status {
            height: chain_watch.height(),
            head: head.hash,
            num_peers,
            pool_size,
            own_in_chain: chain_watch.own_blocks(),
            num_reorgs: chain_watch.num_reorgs(),
            max_reorg_depth: chain_watch.max_reorg_depth(),
            blocks_with_txs: chain_watch.blocks_with_txs(),
            txs_pooled: metrics.txs_pooled,
            proven_height: proven_head.end_height,
        })
    }

    /// The main chain as the producer reported it; held while the guard lives, so keep it short.
    pub async fn chain_watch(&self) -> tokio::sync::MutexGuard<'_, ChainWatch> {
        self.chain_watch.lock().await
    }

    /// Stops the service and everything around it. When it returns, the storage is closed, so
    /// a producer can be launched on the same storage file right away.
    pub async fn shutdown(self) {
        let _ = self.handle.shutdown().await;
        let mut tasks = self.tasks.into_iter();
        // The first task is the service, which owns the node and its storage: they are dropped
        // when it ends, not when it is told to.
        if let Some(service_task) = tasks.next() {
            let _ = service_task.await;
        }
        for task in tasks {
            task.abort();
        }
    }
}

/// The figures of a running producer at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub height: Height,
    pub head: BlockHash,
    pub num_peers: usize,
    /// Transactions in the pool, waiting for a block.
    pub pool_size: usize,
    /// Main-chain blocks this node stored from proofs handed in to it since it started.
    pub own_in_chain: u64,
    pub num_reorgs: u64,
    pub max_reorg_depth: u64,
    pub blocks_with_txs: u64,
    /// Transactions that entered the pool.
    pub txs_pooled: u64,
    /// The height of the last block of the node's proven chain (design §8.4); genesis while
    /// it has none.
    pub proven_height: Height,
}

impl fmt::Display for Status {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let head = self.head.to_string();
        write!(
            formatter,
            "h={} head={} peers={} pool={} in-chain={} reorgs={} (max depth {}) \
             blocks-with-txs={} txs-pooled={} proven={}",
            self.height,
            &head[..12],
            self.num_peers,
            self.pool_size,
            self.own_in_chain,
            self.num_reorgs,
            self.max_reorg_depth,
            self.blocks_with_txs,
            self.txs_pooled,
            self.proven_height,
        )
    }
}

/// Why a producer could not be launched or stopped early.
#[derive(Debug)]
pub enum RunError {
    /// Storage, network or runtime setup failed, or the status could not be written.
    Io(io::Error),
    /// The producer service stopped on its own.
    Stopped,
}

impl fmt::Display for RunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Stopped => write!(formatter, "{ServiceStopped}"),
        }
    }
}

impl std::error::Error for RunError {}

impl From<io::Error> for RunError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ServiceStopped> for RunError {
    fn from(ServiceStopped: ServiceStopped) -> Self {
        Self::Stopped
    }
}

/// [`launch_on_storage`] on a new [`MemoryStorage`] and without a proof verifier: a producer
/// that starts from genesis and keeps nothing when it stops.
///
/// # Errors
///
/// See [`launch_on_storage`].
pub async fn launch<R>(
    config: NodeConfig,
    rules: R,
    run: &RunConfig,
) -> Result<RunningProducer, RunError>
where
    R: ConsensusRules + Clone + Send + 'static,
{
    launch_on_storage(config, MemoryStorage::new(), rules, None, run).await
}

/// Starts the service on `run.listen` with a producer of `config` on `storage`, dials
/// `run.peers`, and starts the chain watch. A `storage` that already holds a chain is continued
/// from its head and state. The node has `proof_verifier` from the start; with `None` it
/// verifies no proofs and syncs by signatures (design §8.5).
///
/// # Errors
///
/// The stored chain is inconsistent or follows other upgrades than `config` has, the listen
/// socket could not be bound, or the service stopped before the peers were offered to it.
pub async fn launch_on_storage<S, R>(
    config: NodeConfig,
    storage: S,
    rules: R,
    proof_verifier: Option<Box<dyn ProofVerifier + Send + Sync>>,
    run: &RunConfig,
) -> Result<RunningProducer, RunError>
where
    S: Storage + Send + 'static,
    R: ConsensusRules + Clone + Send + 'static,
{
    let produces = config.producer.is_some();
    let chain_id = config.chain_id;
    let mut node = Node::new(config, storage, rules, now_secs())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // Before the service starts: a handshake handled without the verifier syncs by signatures.
    if let Some(verifier) = proof_verifier {
        node.set_proof_verifier(verifier);
    }
    // Read before the service starts: where the storage left the chain, nothing synced yet.
    // The watch starts on that chain, so the status is right before the first new block.
    let start_head = node.head();
    let chain = node.chain();
    let stored_chain = (0..=start_head.height.0).map(|height| {
        let hash = chain
            .main_chain_at(Height(height))
            .expect("the main chain has a block at every height up to the head");
        let header = chain
            .get(hash)
            .expect("a main-chain block is stored")
            .header;
        ChainBlock {
            hash,
            reward_address: header.reward_address,
            gas_used: header.gas_used,
            timestamp: header.timestamp,
            // A node remembers its own blocks only from when it started.
            own: false,
        }
    });
    let chain_watch = Arc::new(Mutex::new(ChainWatch::from_main_chain(stored_chain)));
    let mut service_config = ServiceConfig::new(chain_id, Some(run.listen));
    service_config
        .address_book_file
        .clone_from(&run.address_book_file);
    service_config.anchors_file.clone_from(&run.anchors_file);
    service_config.seeds.clone_from(&run.seeds);
    run.discovery.apply_to(&mut service_config);
    let (handle, service_task) = start(node, service_config).await?;
    for peer in &run.peers {
        handle.add_static_peer(*peer).await?;
    }
    let mut tasks = vec![
        service_task,
        spawn_event_log(handle.clone(), Arc::clone(&chain_watch)),
    ];
    if !run.peer_names.is_empty() {
        tasks.push(spawn_peer_resolver(handle.clone(), run));
    }
    let listen = handle
        .local_addr()
        .map_or_else(|| "none".to_string(), |addr| addr.to_string());
    if produces {
        info!(
            target: "producer::runner",
            %listen,
            chain_id = %chain_id,
            height = start_head.height.0,
            head = %short(start_head.hash),
            "block producer started"
        );
    } else {
        info!(
            target: "producer::runner",
            %listen,
            chain_id = %chain_id,
            height = start_head.height.0,
            head = %short(start_head.hash),
            "started without producing blocks"
        );
    }
    Ok(RunningProducer {
        handle,
        chain_watch,
        tasks,
    })
}

/// Keeps dialing fixed peers and the last successful addresses of each peer name.
fn spawn_peer_resolver(handle: NodeHandle, run: &RunConfig) -> JoinHandle<()> {
    let names = run.peer_names.clone();
    let fixed_peers = run.peers.clone();
    tokio::spawn(async move {
        let mut resolved = vec![BTreeSet::new(); names.len()];
        let mut failures = vec![0u32; names.len()];
        let mut ticker = tokio::time::interval(RESOLVE_INTERVAL);
        loop {
            ticker.tick().await;
            let mut answers = Vec::with_capacity(names.len());
            for (index, name) in names.iter().enumerate() {
                let now: BTreeSet<SocketAddr> = match tokio::net::lookup_host(name.as_str()).await {
                    Ok(addrs) => addrs.collect(),
                    Err(error) => {
                        failures[index] += 1;
                        if failures[index] == 1
                            || failures[index].is_multiple_of(RESOLVE_WARN_EVERY)
                        {
                            warn!(target: "producer::peers", %name, %error, attempts = failures[index], "peer name not resolved");
                        }
                        answers.push(None);
                        continue;
                    }
                };
                failures[index] = 0;
                for addr in now.difference(&resolved[index]) {
                    info!(target: "producer::peers", %name, %addr, "peer name resolved");
                }
                answers.push(Some(now));
            }
            let changes = refresh_peers(&fixed_peers, &mut resolved, answers);
            for addr in changes.removed {
                if handle.remove_static_peer(addr).await.is_err() {
                    return;
                }
            }
            for addr in changes.added {
                if handle.add_static_peer(addr).await.is_err() {
                    return;
                }
            }
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
struct PeerChanges {
    added: Vec<SocketAddr>,
    removed: Vec<SocketAddr>,
}

/// Retain the last successful addresses for names whose lookup failed.
fn refresh_peers(
    fixed_peers: &[SocketAddr],
    resolved: &mut [BTreeSet<SocketAddr>],
    answers: Vec<Option<BTreeSet<SocketAddr>>>,
) -> PeerChanges {
    let previous = peer_addresses(fixed_peers, resolved);
    for (addresses, answer) in resolved.iter_mut().zip(answers) {
        if let Some(peers) = answer {
            *addresses = peers;
        }
    }
    let current = peer_addresses(fixed_peers, resolved);
    PeerChanges {
        added: current.difference(&previous).copied().collect(),
        removed: previous.difference(&current).copied().collect(),
    }
}

fn peer_addresses(
    fixed_peers: &[SocketAddr],
    resolved: &[BTreeSet<SocketAddr>],
) -> BTreeSet<SocketAddr> {
    fixed_peers
        .iter()
        .chain(resolved.iter().flatten())
        .copied()
        .collect()
}

/// The first 12 hex digits of a hash or an address, as the status line shows a head.
fn short(hash: impl fmt::Display) -> String {
    let mut text = hash.to_string();
    text.truncate(12);
    text
}

/// An address with its two ends, since a devnet reward address differs only at its end.
fn short_address(address: Address) -> String {
    let text = address.to_string();
    format!("{}..{}", &text[..6], &text[text.len() - 6..])
}

fn spawn_event_log(handle: NodeHandle, chain_watch: Arc<Mutex<ChainWatch>>) -> JoinHandle<()> {
    let events = handle.subscribe();
    tokio::spawn(async move {
        let _ = log_events(
            events,
            || log_head(&handle, &chain_watch),
            || handle.num_peers(),
        )
        .await;
    })
}

// The node may have advanced before subscription or while the logger was behind.
// Treat notifications as wakeups so a buffered head can never undo a refresh.
async fn log_events<Refresh, Peers>(
    mut events: Receiver<NodeEvent>,
    mut refresh_head: impl FnMut() -> Refresh,
    num_peers: impl Fn() -> Peers,
) -> Result<(), ServiceStopped>
where
    Refresh: Future<Output = Result<(), ServiceStopped>>,
    Peers: Future<Output = Result<usize, ServiceStopped>>,
{
    refresh_head().await?;
    loop {
        match events.recv().await {
            Ok(NodeEvent::HeadChanged(_)) => refresh_head().await?,
            Ok(NodeEvent::PeerConnected {
                peer,
                addr,
                direction,
                session_value,
            }) => {
                let peers = num_peers().await?;
                info!(target: "producer::peers", %peer, %addr, ?direction, session = %session_value, peers, "peer connected");
            }
            Ok(NodeEvent::PeerDisconnected { peer, addr }) => {
                let peers = num_peers().await?;
                info!(target: "producer::peers", %peer, %addr, peers, "peer disconnected");
            }
            Err(RecvError::Lagged(missed)) => {
                warn!(target: "producer::chain", missed, "event log fell behind");
                refresh_head().await?;
            }
            Err(RecvError::Closed) => return Ok(()),
        }
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "only the logger moves the chain watch and the header service never locks it"
)]
async fn log_head(
    handle: &NodeHandle,
    chain_watch: &Mutex<ChainWatch>,
) -> Result<(), ServiceStopped> {
    let head = handle.head().await?;
    let mut watch = chain_watch.lock().await;
    if watch.head().hash == head.hash {
        return Ok(());
    }
    let switch = watch
        .head_changed(head, |hash| async move {
            let header = handle.header(hash).await.ok()??;
            let own = handle.is_own_block(hash).await.ok()?;
            Some((header, own))
        })
        .await;
    let new_head = watch.head();
    drop(watch);
    let switch = match switch {
        Ok(switch) => switch,
        Err(error) => {
            warn!(target: "producer::chain", %error, "head not followed");
            return Ok(());
        }
    };
    let reward_address = short_address(new_head.reward_address);
    let own = new_head.own;
    let (height, head, added) = (switch.height.0, short(head.hash), switch.added);
    if switch.dropped > 0 {
        info!(
            target: "producer::chain",
            height, %head, dropped = switch.dropped, added, own, %reward_address, "reorg"
        );
    } else {
        info!(target: "producer::chain", height, %head, added, own, %reward_address, "new head");
    }
    Ok(())
}

#[cfg(test)]
#[path = "runner_test.rs"]
mod runner_test;

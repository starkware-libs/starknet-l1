//! Command-line parsing of `spq-devnet`, and of the node flags that processes built on the
//! devnet share with it.

use core::fmt;
use core::num::IntErrorKind;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use starknet_pq_api::api_server::ApiLimits;
use starknet_pq_discovery::AddressPolicy;
use starknet_pq_ledger_core::{ChainId, InvalidChainIdError};
use starknet_pq_ledger_core::{FeeParams, GasPrice, MAX_BLOCK_TIMESTAMP, PriceBoundsError};
use starknet_pq_p2p::pruning::{PruneBatchError, PruneBatchTxs};
use starknet_pq_p2p::retention::{BlocksKept, FINALITY_DEPTH_BLOCKS, Retention, RetentionError};
use starknet_pq_producer::runner::DiscoveryOverrides;
use starknet_pq_proof_verifier::ProofFormat;

use crate::chain_params::{
    DEVNET_PARAMS, INBOUND_TX_WAIT_SECS, MAX_BLOCK_INTERVAL_SECS, MIN_DIFFICULTY, POOL_MAX_BYTES,
    POOL_TX_TTL_SECS,
};
use crate::devnet_producer::{ApiListen, DevnetConfig};
use crate::mining_rpc_config::{MiningFlags, MiningFlagsError, MiningPassword};
use crate::testnet_preset::{NetworkChoice, TESTNET_PARAMS};

pub const DEFAULT_STATUS_SECS: u64 = 5;
pub const MAX_STATUS_SECS: u64 = 3_600;
const MAX_API_IDLE_TIMEOUT_SECS: u64 = 3_600;

/// The bytes of a MiB, the unit of `--max-pool-mib`.
const MIB_BYTES: usize = 1 << 20;
/// The longest wait `--inbound-tx-wait-secs` takes.
const MAX_INBOUND_TX_WAIT_SECS: u64 = 3_600;
/// The value of `--keep-signature-blocks`, `--keep-undo-blocks` and `--keep-body-blocks` for
/// a node that never deletes that kind of data.
const KEEP_ALL_BLOCKS: &str = "all";

/// The flags that set a rule of the network, which a command line takes only with `--devnet`.
/// Every flag [`parse_flags`] writes to the devnet's parameters is here: one left out would be
/// ignored without `--devnet`, not refused.
const NETWORK_RULE_FLAGS: [&str; 7] = [
    "--chain-id",
    "--genesis-timestamp",
    "--difficulty",
    "--fixed-difficulty",
    "--block-interval-secs",
    "--min-price",
    "--max-price",
];

/// The flags that change a node's peer discovery, for testing it on a development network: a
/// command line takes them only with `--devnet`, so that no node of the testnet runs discovery
/// other than as it ships.
const DISCOVERY_TEST_FLAGS: [&str; 4] = [
    "--address-policy",
    "--address-forward-secs",
    "--self-announcement-secs",
    "--feeler-secs",
];
/// The value of `--address-policy` for the addresses the internet routes, the default.
const INTERNET_ADDRESS_POLICY: &str = "internet";
/// The value of `--address-policy` for every address that can be dialed.
const PRIVATE_ADDRESS_POLICY: &str = "private";
/// The longest interval `--address-forward-secs`, `--self-announcement-secs` and
/// `--feeler-secs` take: a day, the service's own longest.
const MAX_DISCOVERY_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// The flags every node takes first: where it listens and whom it dials.
#[macro_export]
macro_rules! listen_and_peer_flags {
    () => {
        "  --listen ADDR         address to accept peers on (default 0.0.0.0:9000 for `spq-devnet run`,
                        as Bitcoin Core listens on 8333; 127.0.0.1:0, a port the OS picks,
                        for a process built on the devnet's node)
  --peer ADDR           a peer to dial, as ip:port or as host:port (a name is resolved again
                        every few seconds, so a peer whose address changes is found again);
                        repeatable. A peer that is not up yet is dialed again until it is
  --dns-seed ADDR       a seed, as host:port or as ip:port: a name whose addresses, at that
                        port, are of nodes of the network. The node asks it for them when its
                        address book is empty or leads it to fewer than 2 peers, and dials
                        the addresses as it does those it hears of from peers, so it keeps only
                        those the internet routes; repeatable
"
    };
}

/// The flags of a node's chain, store and endpoints, which every process of a network but the
/// miner takes.
#[macro_export]
macro_rules! node_flags {
    () => {
        "  --data-dir DIR        keep the chain and the state in DIR and continue from them on the
                        next run; without it they are in memory and every run starts from
                        genesis. One directory per process
  --devnet              join a development network, whose rules --chain-id, --genesis-timestamp,
                        --block-interval-secs, --min-price, --max-price, --difficulty and
                        --fixed-difficulty set; without one of them a rule keeps its default.
                        Without --devnet the node joins the testnet, whose rules are fixed,
                        and takes none of these flags
  --block-interval-secs N
                        the block interval, 1 to 86400 (default 20). The difficulty holds the
                        chain to one block per interval since the genesis block: it halves for
                        every 60 intervals the chain is behind and doubles for every 60 it is
                        ahead. The timeouts are multiples of the interval
  --min-price N         minimum bid in base units per gas (default 100000000000)
  --max-price N         maximum transfer and policy bid (default 1300000000000000)
  --difficulty N        expected hashes per block at the start, 2 or more (default 36000000).
                        A value near miners x hash rate x block interval starts at the right
                        pace; one twice too high leaves the chain 60 blocks behind its schedule,
                        at the right pace
  --fixed-difficulty    keep the difficulty at --difficulty: no adjustment. The block interval
                        is then what the hash rate gives, and --block-interval-secs should
                        be set to it
  --chain-id ID         devnet ID, 1 to 32 uppercase letters, digits or underscores
                        (default SNL1_DEVNET)
  --address-policy NAME with --devnet, which addresses of other nodes the node keeps, tells its
                        peers and dials: internet (default), those the internet routes, so a
                        network on loopback or private addresses discovers nothing; or private,
                        every address that can be dialed, for testing discovery on such a
                        network. A node does not start on a stored address book that holds an
                        address its policy refuses
  --address-forward-secs N, --self-announcement-secs N, --feeler-secs N
                        with --devnet, the mean seconds, 1 to 86400, between two Addr messages
                        of forwarded addresses to a peer (default 30), between two
                        announcements of the node's own address to a peer (default 86400), and
                        between two feeler connections (default 120), which a node opens only
                        while its outbound slots are all taken: shorter ones let a test see in
                        minutes what takes a day
  --max-pool-mib N      the size of the pool, the transactions that wait for a block, in MiB,
                        1 or more (default 256). Once it is full, the lowest bids make room
                        for higher ones
  --pool-tx-ttl-secs N  seconds a transaction waits in the pool before the node drops it, 1 or
                        more (default 3600); it can be submitted again
  --inbound-tx-wait-secs N
                        seconds a new inbound peer waits before the node asks it for the
                        transactions it announces, 0 to 3600 (default 20); 0 for no wait
  --genesis-timestamp N the genesis block's timestamp, in seconds since the Unix epoch: when
                        the network starts, from which the difficulty counts the blocks that
                        are due (default 1762000000). A new network sets it to the time now:
                        one that starts on the default mines at almost no difficulty for weeks
  --metrics-listen ADDR answer GET /metrics on ADDR (ip:port) with the process's figures in
                        the Prometheus text format; without it there is no metrics endpoint.
                        Not authenticated: keep it inside the deployment
  --api-listen ADDR     serve the JSON-RPC API for wallets on ADDR (ip:port): POST /v0, and
                        GET /health for a load balancer; without it there is no API. Not
                        authenticated, and any web page may call it: give it a public
                        address only behind a load balancer that ends TLS and limits clients
  --api-idle-timeout-secs N
                        with --api-listen, how long the API waits for a next request (1 to
                        3600, default 30). Set above the load balancer's backend keepalive
                        timeout
"
    };
}

/// The flags of a node's run, logs and proofs.
#[macro_export]
macro_rules! run_and_proof_flags {
    () => {
        "  --status-secs N       seconds between status lines, 1 to 3600 (default 5)
  --run-secs N          stop after N seconds; 0 runs until Ctrl-C (default 0)
  --verbose             log at debug level
  --log-connections     after each status line, write the node's connections: each one's
                        address, inbound or outbound, and what an outbound one is for (given,
                        full_relay, blocks_only or feeler)
  --no-proofs           give the node no proof verifier: it accepts no proof and asks its
                        peers for none. By default a node that keeps every body (--archive,
                        --full-archive) verifies proofs of the standard format and asks its
                        peers for proven ranges (design section 8), and a node that deletes
                        bodies, as a pruned node does, has no verifier
  --keep-signatures     keep the signatures of the transactions a verified chain proof
                        covers, for a node that syncs by signatures. By default a node drops
                        them, about 7.9 KB each, and keeps their bodies (design section
                        8.7); a node with --no-proofs has no proof to drop them for
  --pruned | --archive | --full-archive
                        what the node keeps of the blocks behind its head, at
                        most one of the three; with none the node is pruned. --pruned deletes
                        signatures, bodies, indexes and undo records once their block is
                        final, and has no proof verifier.
                        --archive keeps bodies and indexes, deletes a signature once it is
                        final and proven, and keeps the undo records of the newest 129600
                        blocks, 30 days of 20-second blocks, or of the finality depth where
                        that is more. --full-archive deletes nothing, a proven signature
                        included
  --keep-signature-blocks N|all
  --keep-undo-blocks N|all
  --keep-body-blocks N|all
                        keep the signatures, the undo records, or the bodies
                        with their indexes, of the newest N blocks only, 1 or more, or of
                        all; each replaces that number of the preset. The node refuses
                        numbers that do not go together, and names the rule
  --wait-for-proof      delete a signature only once its block is past
                        --keep-signature-blocks and a proof covers it, not at the first of
                        the two; needs every body kept
  --finality-depth N    the number of blocks after which a block is taken as
                        final, 1 or more (default 180); the presets keep that many, but for
                        the undo records of --archive, and no undo record or signature may
                        be kept for fewer
  --prune-batch-txs N   the most transactions the node deletes in one batch of
                        its pruning by depth. A node that prunes by depth deletes
                        one batch a second, so N is both the most rows one stop of
                        the node deletes and the most transactions it deletes a
                        second (default 384, a stop of some milliseconds, or what
                        the network's full blocks add a second where that is
                        more). The node refuses fewer than its network's full
                        blocks add a second: it could never keep up"
    };
}

/// What every process of a network must agree on, and where its output goes.
#[macro_export]
macro_rules! network_rule {
    () => {
        "\
A process joins the testnet unless it is given --devnet. Every process of a development
network must be started with --devnet and the same --chain-id, --genesis-timestamp,
--block-interval-secs, --difficulty, --fixed-difficulty, --min-price and --max-price.
Logs go to stderr, status lines to stdout. Ctrl-C or SIGTERM stops the process.
"
    };
}

/// The usage text of `spq-devnet`.
pub const USAGE: &str = concat!(
    "\
usage: spq-devnet run [--listen ADDR] [--peer ADDR]... [--dns-seed ADDR]... [--data-dir DIR]
                      [--devnet] [--block-interval-secs N] [--difficulty N] [--fixed-difficulty]
                      [--min-price N] [--max-price N] [--chain-id ID] [--genesis-timestamp N]
                      [--address-policy NAME] [--address-forward-secs N]
                      [--self-announcement-secs N] [--feeler-secs N]
                      [--metrics-listen ADDR] [--api-listen ADDR] [--api-idle-timeout-secs N]
                      [--max-pool-mib N] [--pool-tx-ttl-secs N] [--status-secs N]
                      [--mining-listen ADDR] [--mining-user USER --mining-password PW]
                      [--mining-auth ENTRY]... [--mining-cookie-file PATH] [--mining-no-auth]
                      [--mining-target-name NAME]
                      [--run-secs N] [--verbose] [--log-connections] [--no-proofs]
                      [--keep-signatures]
                      [--pruned | --archive | --full-archive] [--keep-signature-blocks N|all]
                      [--keep-undo-blocks N|all] [--keep-body-blocks N|all] [--wait-for-proof]
                      [--finality-depth N] [--prune-batch-txs N]

`run` runs one Starknet L1 node: the real producer (relay, sync, templates, signature
verification, execution). Every node produces blocks, and does no proof of work: it hands
block candidates to the miners that call its mining RPC, and has a block once one of them
hands in a proof of work for one. A node with
a data directory serves the mining calls on 127.0.0.1:9550 with no flag, to callers that read
its cookie file, as Bitcoin Core and Dogecoin Core serve their RPC. A network without a miner
makes no blocks.

The miner is its own binary, `spq-miner` (`spq-miner --help`), and so is the transaction
simulator, `spq-tx-simulator` (`spq-tx-simulator --help`).

",
    crate::network_rule!(),
    "\n",
    crate::listen_and_peer_flags!(),
    crate::node_flags!(),
    "  --mining-listen ADDR  serve the mining calls for pool software on ADDR (ip:port) in place
                        of 127.0.0.1:9550: POST /, behind HTTP basic authentication. With
                        none of the three credentials below, the cookie file is written in
                        the data directory. Without --data-dir and every mining flag there
                        is no such port
  --mining-user USER    with --mining-password, a user the mining calls accept. The
  --mining-password PW  password is on the command line, where other users of the machine
                        can read it: prefer --mining-auth or the cookie file. PW is the
                        next argument and does not start with --
  --mining-auth ENTRY   a user with a salted hash of its password, user:salt$hash as
                        Bitcoin Core's rpcauth and its rpcauth.py write it; may be repeated
  --mining-cookie-file PATH
                        write the cookie file at PATH: one line __cookie__:PASSWORD
                        with a password new at every start, readable by its owner alone
                        and removed at exit (default: .cookie in the data directory, when
                        there is no other credential). The path is this process's own:
                        two processes on one path replace each other's cookie
  --mining-target-name NAME
                        the name createauxblock answers the full target under: target
                        (default), or _target, the name Namecoin Core answers and some pool
                        software reads in its place
  --mining-no-auth      serve the mining calls to every caller, with no credential
",
    crate::run_and_proof_flags!(),
);

/// A parsed command line, which runs a process of configuration `C`: `spq-devnet run`'s node by
/// default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command<C = DevnetConfig> {
    /// Run the process.
    Run(Box<C>),
    /// Print the usage text.
    Help,
}

/// Why a command line was not understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliError {
    /// No command was given.
    MissingCommand,
    /// The chain ID is malformed.
    InvalidChainId(InvalidChainIdError),
    /// The devnet names a public chain.
    ReservedChainId(ChainId),
    /// The minimum is zero or exceeds the maximum.
    PriceBounds(PriceBoundsError),
    /// The price exceeds the largest encodable bid.
    PriceOverflow { flag: String },
    /// The command is not one `spq-devnet` has.
    UnknownCommand(String),
    /// The flag is not one the command takes.
    UnknownFlag(String),
    /// The flag is the last argument, with no value after it.
    MissingValue { flag: String },
    /// The flag's value is not a whole number.
    NotAWholeNumber { flag: String, value: String },
    /// The flag's value, `value` as given, is a whole number outside `min..=max`, possibly
    /// one too large for a `u64`.
    OutOfRange {
        flag: String,
        min: u64,
        max: u64,
        value: String,
    },
    /// The flag's value is not an `ip:port` socket address, nor, for `--peer`, a `host:port`
    /// name.
    NotAnAddress { flag: String, value: String },
    /// A flag that sets a rule of the network, on a command line without `--devnet`: a node
    /// without it joins the testnet, whose rules are fixed. `flag` is the first such flag.
    NeedsDevnet { flag: String },
    /// A flag that changes the node's peer discovery, on a command line without `--devnet`.
    /// `flag` is the first such flag.
    DiscoveryFlagNeedsDevnet { flag: String },
    /// The value of `--address-policy` is not a policy's name.
    UnknownAddressPolicy(String),
    /// `--api-idle-timeout-secs` without `--api-listen`: the node would serve no API whose
    /// connections could be idle.
    ApiIdleTimeoutWithoutApi,
    /// Two of `--pruned`, `--archive` and `--full-archive`, in the order given.
    TwoRetentionPresets {
        first: &'static str,
        second: &'static str,
    },
    /// What the retention flags ask for together breaks this rule.
    Retention(RetentionError),
    /// A retention that deletes bodies on a node with a proof verifier, whose proven chain
    /// reads the transaction lists of old blocks: a prover's node, since `spq-devnet run`
    /// gives a node that deletes bodies no verifier.
    PrunedBodiesWithProofs,
    /// `--prune-batch-txs` is below what the network's full blocks add each second.
    PruneBatch(PruneBatchError),
    /// An argument is not valid UTF-8; `lossy` shows it with replacement characters.
    NotUnicode { lossy: String },
    /// The value of `--mining-password` is not valid UTF-8. It is not shown.
    MiningPasswordNotUnicode,
    /// The password is written as `--mining-password=VALUE`, which no flag here is. It is
    /// not shown.
    MiningPasswordInline,
    /// The flags of the mining calls' port do not go together.
    Mining(MiningFlagsError),
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PriceBounds(_) => formatter.write_str("require 0 < --min-price <= --max-price"),
            Self::PriceOverflow { flag } => {
                write!(formatter, "`{flag}` cannot exceed {}", u128::MAX)
            }
            Self::InvalidChainId(error) => write!(formatter, "`--chain-id`: {error}"),
            Self::ReservedChainId(id) => write!(formatter, "`{id}` is reserved for a public chain"),
            Self::MissingCommand => write!(formatter, "missing command"),
            Self::UnknownCommand(command) => write!(formatter, "unknown command `{command}`"),
            Self::UnknownFlag(flag) => write!(formatter, "unknown flag `{flag}`"),
            Self::MissingValue { flag } => write!(formatter, "`{flag}` needs a value"),
            Self::NotAWholeNumber { flag, value } => {
                write!(formatter, "`{flag}` needs a whole number, got `{value}`")
            }
            Self::OutOfRange {
                flag,
                min,
                max,
                value,
            } => write!(
                formatter,
                "`{flag}` must be between {min} and {max}, got {value}"
            ),
            Self::NotAnAddress { flag, value } => {
                let forms = if flag == "--peer" || flag == "--dns-seed" {
                    "ip:port or host:port"
                } else {
                    "ip:port"
                };
                write!(
                    formatter,
                    "`{flag}` needs an {forms} address, got `{value}`"
                )
            }
            Self::NeedsDevnet { flag } => write!(
                formatter,
                "`{flag}` sets a rule of the network, which only a development network \
                 (--devnet) lets you choose"
            ),
            Self::DiscoveryFlagNeedsDevnet { flag } => write!(
                formatter,
                "`{flag}` changes the node's peer discovery, which only a development network \
                 (--devnet) lets you do"
            ),
            Self::UnknownAddressPolicy(name) => write!(
                formatter,
                "unknown address policy `{name}`; the policies: {INTERNET_ADDRESS_POLICY} \
                 {PRIVATE_ADDRESS_POLICY}"
            ),
            Self::ApiIdleTimeoutWithoutApi => write!(
                formatter,
                "`--api-idle-timeout-secs` needs the API, which `--api-listen` turns on"
            ),
            Self::TwoRetentionPresets { first, second } => write!(
                formatter,
                "`{first}` and `{second}` are two presets of what the node keeps: give one"
            ),
            Self::Retention(rule) => write!(
                formatter,
                "the node cannot keep what the retention flags ask for: {rule}"
            ),
            Self::PruneBatch(error) => write!(
                formatter,
                "`--prune-batch-txs`: {error}, and a node that prunes by depth deletes one batch a second"
            ),
            Self::PrunedBodiesWithProofs => write!(
                formatter,
                "a node that deletes bodies, as a pruned node does, takes no proof verifier: \
                 with one it reads the transaction lists of old blocks for its proven chain"
            ),
            Self::NotUnicode { lossy } => write!(formatter, "argument `{lossy}` is not UTF-8"),
            Self::MiningPasswordNotUnicode => {
                write!(formatter, "the value of `--mining-password` is not UTF-8")
            }
            Self::MiningPasswordInline => write!(
                formatter,
                "`--mining-password` takes its value as the next argument, not after `=`"
            ),
            Self::Mining(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for CliError {}

/// Where `spq-devnet run` accepts peers when no `--listen` moves it: every interface, on a port
/// of the network's own, as Bitcoin Core listens on 8333.
pub const DEFAULT_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 9000));

/// Where a process built on the devnet's node accepts peers when no `--listen` moves it: on
/// localhost, on a port the OS picks, so that it takes no port a node on the machine uses.
pub const NON_PRODUCER_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

/// The configuration of `run` with no flag: a pruned node, which has no proof verifier.
pub fn default_config() -> DevnetConfig {
    DevnetConfig {
        listen: DEFAULT_LISTEN,
        peers: Vec::new(),
        peer_names: Vec::new(),
        seeds: Vec::new(),
        params: TESTNET_PARAMS,
        network: NetworkChoice::Testnet,
        relay_txs: true,
        produce_blocks: true,
        data_dir: None,
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(DEFAULT_STATUS_SECS),
        run_for: None,
        verbose: false,
        // A pruned node deletes the bodies a verifier reads, so it has none.
        proof_format: None,
        replace_proven_signatures: false,
        max_pool_bytes: POOL_MAX_BYTES,
        pool_tx_ttl_secs: POOL_TX_TTL_SECS,
        inbound_tx_wait_secs: INBOUND_TX_WAIT_SECS,
        discovery: DiscoveryOverrides::default(),
        log_connections: false,
        retention: Retention::pruned(FINALITY_DEPTH_BLOCKS),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// Parses the arguments of `spq-devnet` after the program name, as the operating system passed
/// them. The miner and the transaction simulator are other binaries, whose command lines
/// [`crate::rpc_miner_config::parse_rpc_miner_args`] and `parse_tx_simulator_args` of the
/// `starknet-pq-tx-simulator` crate read.
///
/// # Errors
///
/// The first argument that is not UTF-8, or the first that is missing, unknown, malformed or
/// out of range; or else the first flag that sets a network rule without `--devnet`.
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let args = unicode_args(args)?;
    let Some((command, flags)) = args.split_first() else {
        return Err(CliError::MissingCommand);
    };
    match command.as_str() {
        "run" => parse_flags(NodeFlags::WithProducer, flags),
        "help" | "--help" | "-h" => Ok(Command::Help),
        other => Err(CliError::UnknownCommand(other.to_string())),
    }
}

/// Parses the flags of a node that produces no blocks, as a process built on the devnet runs
/// one once it has taken its own flags out: those of `spq-devnet run` but the flags of the
/// mining calls, which are unknown here.
///
/// # Errors
///
/// As [`parse_args`], for a flag.
pub fn parse_non_producer_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Command, CliError> {
    parse_flags(NodeFlags::WithoutProducer, &unicode_args(args)?)
}

/// `args` as strings, once no error can show a mining password.
///
/// # Errors
///
/// What [`check_mining_password_placement`] refuses, then [`CliError::NotUnicode`] for the
/// first argument that is not UTF-8.
fn unicode_args(args: impl IntoIterator<Item = OsString>) -> Result<Vec<String>, CliError> {
    let args: Vec<OsString> = args.into_iter().collect();
    // Before any other error, which may show an argument.
    check_mining_password_placement(&args)?;
    args.into_iter()
        .map(|arg| {
            arg.into_string().map_err(|arg| CliError::NotUnicode {
                lossy: arg.to_string_lossy().into_owned(),
            })
        })
        .collect()
}

/// Parses the flags of a node, the words after its command if it has one, with the producer's
/// flags if `node_flags` says so.
fn parse_flags(node_flags: NodeFlags, flags: &[String]) -> Result<Command, CliError> {
    let mut config = default_config();
    let mut is_devnet = false;
    let mut first_rule_flag = None;
    let mut first_discovery_flag = None;
    // The rules of the network the command line asks for, if it is a development network's.
    let mut devnet_params = DEVNET_PARAMS;
    let mut min_price = devnet_params.fee_params.min_price();
    let mut max_price = devnet_params.fee_params.max_price();
    let mut mining_flags = MiningFlags::default();
    let mut api_address = None;
    let mut api_idle_timeout = None;
    let mut keep_signatures = false;
    let mut no_proofs = false;
    let mut retention_flags = RetentionFlags::default();
    let mut prune_batch_txs = None;
    let producer = node_flags == NodeFlags::WithProducer;
    if !producer {
        config.listen = NON_PRODUCER_LISTEN;
    }
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        if flag == "--help" || flag == "-h" {
            return Ok(Command::Help);
        }
        if NETWORK_RULE_FLAGS.contains(&flag.as_str()) {
            first_rule_flag.get_or_insert(flag);
        }
        if DISCOVERY_TEST_FLAGS.contains(&flag.as_str()) {
            first_discovery_flag.get_or_insert(flag);
        }
        if flag == "--devnet" {
            is_devnet = true;
            continue;
        }
        if flag == "--verbose" {
            config.verbose = true;
            continue;
        }
        if flag == "--log-connections" {
            config.log_connections = true;
            continue;
        }
        if flag == "--no-proofs" {
            no_proofs = true;
            continue;
        }
        if flag == "--keep-signatures" {
            keep_signatures = true;
            continue;
        }
        if flag == "--wait-for-proof" {
            retention_flags.wait_for_proof = true;
            continue;
        }
        if let Some(preset) = RetentionPreset::of_flag(flag) {
            retention_flags.set_preset(preset)?;
            continue;
        }
        if producer && flag == "--mining-no-auth" {
            mining_flags.no_auth = true;
            continue;
        }
        if flag == "--fixed-difficulty" {
            devnet_params.difficulty_half_life_blocks = None;
            continue;
        }
        // The flag is recognized before its value is read, so a stray word or an unknown
        // flag in the last position is reported as unknown, not as missing a value.
        let run_flag = match flag.as_str() {
            "--listen" => RunFlag::Listen,
            "--peer" => RunFlag::Peer,
            "--dns-seed" => RunFlag::DnsSeed,
            "--data-dir" => RunFlag::DataDir,
            "--difficulty" => RunFlag::Difficulty,
            "--min-price" => RunFlag::MinPrice,
            "--max-price" => RunFlag::MaxPrice,
            "--api-listen" => RunFlag::ApiListen,
            "--api-idle-timeout-secs" => RunFlag::ApiIdleTimeoutSecs,
            "--chain-id" => RunFlag::ChainId,
            "--genesis-timestamp" => RunFlag::GenesisTimestamp,
            "--block-interval-secs" => RunFlag::BlockIntervalSecs,
            "--metrics-listen" => RunFlag::MetricsListen,
            "--mining-listen" if producer => RunFlag::MiningListen,
            "--mining-user" if producer => RunFlag::MiningUser,
            "--mining-password" if producer => RunFlag::MiningPassword,
            "--mining-auth" if producer => RunFlag::MiningAuth,
            "--mining-cookie-file" if producer => RunFlag::MiningCookieFile,
            "--mining-target-name" if producer => RunFlag::MiningTargetName,
            "--max-pool-mib" => RunFlag::MaxPoolMib,
            "--pool-tx-ttl-secs" => RunFlag::PoolTxTtlSecs,
            "--inbound-tx-wait-secs" => RunFlag::InboundTxWaitSecs,
            "--address-policy" => RunFlag::AddressPolicy,
            "--address-forward-secs" => RunFlag::AddressForwardSecs,
            "--self-announcement-secs" => RunFlag::SelfAnnouncementSecs,
            "--feeler-secs" => RunFlag::FeelerSecs,
            "--keep-signature-blocks" => RunFlag::KeepSignatureBlocks,
            "--keep-undo-blocks" => RunFlag::KeepUndoBlocks,
            "--keep-body-blocks" => RunFlag::KeepBodyBlocks,
            "--finality-depth" => RunFlag::FinalityDepth,
            "--prune-batch-txs" => RunFlag::PruneBatchTxs,
            "--status-secs" => RunFlag::StatusSecs,
            "--run-secs" => RunFlag::RunSecs,
            other => return Err(CliError::UnknownFlag(other.to_string())),
        };
        // A flag that takes `--mining-password` for its value would leave the password to
        // be read as a flag, and shown as an unknown one.
        let value = flags
            .next()
            .filter(|value| *value != "--mining-password")
            .ok_or_else(|| CliError::MissingValue { flag: flag.clone() })?;
        match run_flag {
            RunFlag::Listen => config.listen = parse_addr(flag, value)?,
            RunFlag::Peer => match parse_addr(flag, value) {
                Ok(addr) => config.peers.push(addr),
                Err(_) if is_host_and_port(value) => config.peer_names.push(value.clone()),
                Err(error) => return Err(error),
            },
            RunFlag::DnsSeed => {
                if parse_addr(flag, value).is_err() && !is_host_and_port(value) {
                    return Err(CliError::NotAnAddress {
                        flag: flag.clone(),
                        value: value.clone(),
                    });
                }
                config.seeds.push(value.clone());
            }
            RunFlag::DataDir => config.data_dir = Some(PathBuf::from(value)),
            RunFlag::MinPrice | RunFlag::MaxPrice => {
                let price =
                    GasPrice(value.parse::<u128>().map_err(|error| match error.kind() {
                        IntErrorKind::PosOverflow => CliError::PriceOverflow { flag: flag.clone() },
                        _ => CliError::NotAWholeNumber {
                            flag: flag.clone(),
                            value: value.clone(),
                        },
                    })?);
                if matches!(run_flag, RunFlag::MinPrice) {
                    min_price = price;
                } else {
                    max_price = price;
                }
            }
            RunFlag::Difficulty => {
                devnet_params.difficulty = parse_in_range(flag, value, MIN_DIFFICULTY, u64::MAX)?;
            }
            RunFlag::ApiListen => api_address = Some(parse_addr(flag, value)?),
            RunFlag::ApiIdleTimeoutSecs => {
                let idle_secs = parse_in_range(flag, value, 1, MAX_API_IDLE_TIMEOUT_SECS)?;
                api_idle_timeout = Some(Duration::from_secs(idle_secs));
            }
            RunFlag::BlockIntervalSecs => {
                devnet_params.block_interval_secs =
                    parse_in_range(flag, value, 1, MAX_BLOCK_INTERVAL_SECS)?;
            }
            RunFlag::ChainId => {
                let id = value.parse().map_err(CliError::InvalidChainId)?;
                if matches!(id, ChainId::MAINNET | ChainId::TESTNET) {
                    return Err(CliError::ReservedChainId(id));
                }
                devnet_params.chain_id = id;
            }
            RunFlag::GenesisTimestamp => {
                devnet_params.genesis_timestamp =
                    parse_in_range(flag, value, 0, MAX_BLOCK_TIMESTAMP)?;
            }
            RunFlag::MetricsListen => config.metrics_listen = Some(parse_addr(flag, value)?),
            RunFlag::MiningListen => mining_flags.listen = Some(parse_addr(flag, value)?),
            RunFlag::MiningUser => mining_flags.user = Some(value.clone()),
            RunFlag::MiningPassword => mining_flags.password = Some(MiningPassword::new(value)),
            RunFlag::MiningAuth => mining_flags.salted_hashes.push(value.clone()),
            RunFlag::MiningCookieFile => mining_flags.cookie_file = Some(PathBuf::from(value)),
            RunFlag::MiningTargetName => mining_flags.target_name = Some(value.clone()),
            RunFlag::MaxPoolMib => {
                config.max_pool_bytes =
                    parse_usize_in_range(flag, value, 1, usize::MAX / MIB_BYTES)?
                        .checked_mul(MIB_BYTES)
                        .expect("within the flag's bound");
            }
            RunFlag::PoolTxTtlSecs => {
                config.pool_tx_ttl_secs = parse_in_range(flag, value, 1, u64::MAX)?;
            }
            RunFlag::InboundTxWaitSecs => {
                config.inbound_tx_wait_secs =
                    parse_in_range(flag, value, 0, MAX_INBOUND_TX_WAIT_SECS)?;
            }
            RunFlag::AddressPolicy => {
                config.discovery.address_policy = match value.as_str() {
                    INTERNET_ADDRESS_POLICY => AddressPolicy::Internet,
                    PRIVATE_ADDRESS_POLICY => AddressPolicy::PrivateNetwork,
                    _ => return Err(CliError::UnknownAddressPolicy(value.clone())),
                };
            }
            RunFlag::AddressForwardSecs => {
                config.discovery.address_forward_interval =
                    Some(parse_discovery_interval(flag, value)?);
            }
            RunFlag::SelfAnnouncementSecs => {
                config.discovery.self_announcement_interval =
                    Some(parse_discovery_interval(flag, value)?);
            }
            RunFlag::FeelerSecs => {
                config.discovery.feeler_interval = Some(parse_discovery_interval(flag, value)?);
            }
            RunFlag::KeepSignatureBlocks => {
                retention_flags.signatures = Some(parse_blocks_kept(flag, value)?);
            }
            RunFlag::KeepUndoBlocks => {
                retention_flags.undo = Some(parse_blocks_kept(flag, value)?);
            }
            RunFlag::KeepBodyBlocks => {
                retention_flags.bodies = Some(parse_blocks_kept(flag, value)?);
            }
            RunFlag::FinalityDepth => {
                retention_flags.finality_depth = Some(parse_in_range(flag, value, 1, u64::MAX)?);
            }
            RunFlag::PruneBatchTxs => {
                prune_batch_txs = Some(parse_usize_in_range(flag, value, 0, usize::MAX)?);
            }
            RunFlag::StatusSecs => {
                config.status_interval =
                    Duration::from_secs(parse_in_range(flag, value, 1, MAX_STATUS_SECS)?);
            }
            RunFlag::RunSecs => {
                let run_secs = parse_in_range(flag, value, 0, u64::MAX)?;
                config.run_for = (run_secs > 0).then(|| Duration::from_secs(run_secs));
            }
        }
    }
    // After every flag: `--api-listen` may follow on the command line.
    if api_address.is_none() && api_idle_timeout.is_some() {
        return Err(CliError::ApiIdleTimeoutWithoutApi);
    }
    config.api_listen = api_address.map(|address| ApiListen {
        address,
        idle_timeout: api_idle_timeout.unwrap_or(ApiLimits::default().idle_timeout),
    });
    // After every flag: `--devnet` may follow the rules it allows. Without it the config keeps
    // the testnet's rules, which it starts with.
    if is_devnet {
        devnet_params.fee_params =
            FeeParams::new(min_price, max_price).map_err(CliError::PriceBounds)?;
        config.params = devnet_params;
        config.network = NetworkChoice::Devnet;
    } else if let Some(flag) = first_rule_flag {
        return Err(CliError::NeedsDevnet { flag: flag.clone() });
    } else if let Some(flag) = first_discovery_flag {
        return Err(CliError::DiscoveryFlagNeedsDevnet { flag: flag.clone() });
    }
    // After every flag: the data directory may follow on the command line. A node that
    // produces no blocks serves no mining calls, and takes none of their flags.
    config.produce_blocks = producer;
    if producer {
        config.mining_rpc = mining_flags
            .into_config(config.data_dir.as_deref())
            .map_err(CliError::Mining)?;
    }
    // After every flag: a number may come before the preset it replaces a value of.
    config.retention = retention_flags.into_retention()?;
    // After every flag: `--no-proofs` may follow on the command line. Without it, a node that
    // keeps every body verifies the standard format and replaces the signatures it proves. A
    // node that deletes bodies, which a verifier reads, has none.
    config.proof_format = (!no_proofs && config.retention.bodies() == BlocksKept::All)
        .then_some(ProofFormat::Standard);
    // A node with no verifier holds no proof to drop a signature for.
    config.replace_proven_signatures = config.proof_format.is_some() && !keep_signatures;
    // After every flag: the block interval may follow the batch it sets the least of. The
    // batch is checked on every node, one that deletes nothing by depth included, which never
    // reads it.
    let max_txs_per_block = config.params.max_txs_per_block;
    let block_interval_secs = config.params.block_interval_secs;
    config.prune_batch_txs = match prune_batch_txs {
        Some(num_txs) => PruneBatchTxs::new(num_txs, max_txs_per_block, block_interval_secs)
            .map_err(CliError::PruneBatch)?,
        None => PruneBatchTxs::default_for(max_txs_per_block, block_interval_secs),
    };
    Ok(Command::Run(Box::new(config)))
}

/// The flags of the presets of what a node keeps of the blocks behind its head, of which a
/// command line gives at most one. With none a node is pruned, so a process built on the
/// devnet's node that must keep more looks for them and gives one itself.
pub const RETENTION_PRESET_FLAGS: [&str; 3] = [
    RetentionPreset::Pruned.flag(),
    RetentionPreset::Archive.flag(),
    RetentionPreset::FullArchive.flag(),
];

/// A preset of what a node keeps of the blocks behind its head.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RetentionPreset {
    Pruned,
    Archive,
    FullArchive,
}

impl RetentionPreset {
    /// The preset `flag` asks for, if it is the flag of one.
    fn of_flag(flag: &str) -> Option<Self> {
        [Self::Pruned, Self::Archive, Self::FullArchive]
            .into_iter()
            .find(|preset| preset.flag() == flag)
    }

    const fn flag(self) -> &'static str {
        match self {
            Self::Pruned => "--pruned",
            Self::Archive => "--archive",
            Self::FullArchive => "--full-archive",
        }
    }

    /// The preset's retention on a network whose blocks are final `finality_depth` deep.
    const fn retention(self, finality_depth: u64) -> Retention {
        match self {
            Self::Pruned => Retention::pruned(finality_depth),
            Self::Archive => Retention::archive(finality_depth),
            Self::FullArchive => Retention::full_archive(),
        }
    }
}

/// The retention flags of a command line, in whatever order they came.
#[derive(Default)]
struct RetentionFlags {
    preset: Option<RetentionPreset>,
    /// `--keep-signature-blocks`, `--keep-undo-blocks` and `--keep-body-blocks`: each replaces
    /// that number of the preset.
    signatures: Option<BlocksKept>,
    undo: Option<BlocksKept>,
    bodies: Option<BlocksKept>,
    /// `--wait-for-proof`: on top of a preset that does not wait.
    wait_for_proof: bool,
    /// `--finality-depth`; `None` for [`FINALITY_DEPTH_BLOCKS`].
    finality_depth: Option<u64>,
}

impl RetentionFlags {
    /// Takes the flag of `preset`. The same preset again changes nothing.
    ///
    /// # Errors
    ///
    /// [`CliError::TwoRetentionPresets`] if the command line already gave another.
    fn set_preset(&mut self, preset: RetentionPreset) -> Result<(), CliError> {
        match self.preset.replace(preset) {
            Some(first) if first != preset => Err(CliError::TwoRetentionPresets {
                first: first.flag(),
                second: preset.flag(),
            }),
            _ => Ok(()),
        }
    }

    /// What the flags ask the node to keep: the values of the preset, `--pruned` with none
    /// given, each replaced by the number given for it.
    ///
    /// # Errors
    ///
    /// [`CliError::Retention`] with the rule the values break together.
    fn into_retention(self) -> Result<Retention, CliError> {
        let Self {
            preset,
            signatures,
            undo,
            bodies,
            wait_for_proof,
            finality_depth,
        } = self;
        let finality_depth = finality_depth.unwrap_or(FINALITY_DEPTH_BLOCKS);
        let preset = preset
            .unwrap_or(RetentionPreset::Pruned)
            .retention(finality_depth);
        Retention::new(
            signatures.unwrap_or(preset.signatures()),
            wait_for_proof || preset.wait_for_proof(),
            undo.unwrap_or(preset.undo()),
            bodies.unwrap_or(preset.bodies()),
            finality_depth,
        )
        .map_err(CliError::Retention)
    }
}

/// Whether a node produces blocks, and so takes the flags of the mining calls.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeFlags {
    /// `spq-devnet run`'s.
    WithProducer,
    /// A node built on the devnet that produces no blocks, such as the transaction simulator's.
    WithoutProducer,
}

/// The start of a password written in one argument with its flag.
const INLINE_MINING_PASSWORD: &str = "--mining-password=";

/// Refuses a command line on which an error could show a mining password, before anything
/// else reads `args`, the arguments of a process wherever they stand, the command included:
/// one that starts with `--mining-password=`, and one after `--mining-password` that is not
/// UTF-8 or starts with `--`, which is a flag in the place of the password and would leave
/// the password to be read as something else. So a password does not start with `--`.
///
/// # Errors
///
/// [`CliError::MiningPasswordInline`], [`CliError::MiningPasswordNotUnicode`], or
/// [`CliError::MissingValue`] of `--mining-password`. None shows any of the arguments.
pub fn check_mining_password_placement(args: &[OsString]) -> Result<(), CliError> {
    let mut after_mining_password = false;
    for arg in args {
        let lossy = arg.to_string_lossy();
        let is_unicode = arg.to_str().is_some();
        if lossy.starts_with(INLINE_MINING_PASSWORD) {
            return Err(if is_unicode {
                CliError::MiningPasswordInline
            } else {
                CliError::MiningPasswordNotUnicode
            });
        }
        if after_mining_password {
            if !is_unicode {
                return Err(CliError::MiningPasswordNotUnicode);
            }
            if lossy.starts_with("--") {
                return Err(CliError::MissingValue {
                    flag: "--mining-password".to_string(),
                });
            }
        }
        after_mining_password = lossy == "--mining-password";
    }
    Ok(())
}

/// The flags the commands take with a value.
enum RunFlag {
    Listen,
    Peer,
    DnsSeed,
    DataDir,
    Difficulty,
    MinPrice,
    MaxPrice,
    ApiListen,
    ApiIdleTimeoutSecs,
    ChainId,
    GenesisTimestamp,
    BlockIntervalSecs,
    MetricsListen,
    MiningListen,
    MiningUser,
    MiningPassword,
    MiningAuth,
    MiningCookieFile,
    MiningTargetName,
    MaxPoolMib,
    PoolTxTtlSecs,
    InboundTxWaitSecs,
    AddressPolicy,
    AddressForwardSecs,
    SelfAnnouncementSecs,
    FeelerSecs,
    KeepSignatureBlocks,
    KeepUndoBlocks,
    KeepBodyBlocks,
    FinalityDepth,
    PruneBatchTxs,
    StatusSecs,
    RunSecs,
}

/// The interval of peer discovery that `value` of `flag` gives, in seconds: a whole number
/// from 1 to [`MAX_DISCOVERY_INTERVAL_SECS`].
fn parse_discovery_interval(flag: &str, value: &str) -> Result<Duration, CliError> {
    parse_in_range(flag, value, 1, MAX_DISCOVERY_INTERVAL_SECS).map(Duration::from_secs)
}

/// For how many of the newest blocks a node keeps a kind of data that `value` of `flag` gives:
/// a whole number of blocks, 1 or more, or [`KEEP_ALL_BLOCKS`] for a node that keeps it for
/// every block.
fn parse_blocks_kept(flag: &str, value: &str) -> Result<BlocksKept, CliError> {
    if value == KEEP_ALL_BLOCKS {
        return Ok(BlocksKept::All);
    }
    parse_in_range(flag, value, 1, u64::MAX).map(BlocksKept::Newest)
}

/// The `ip:port` socket address `value` of `flag`.
pub(crate) fn parse_addr(flag: &str, value: &str) -> Result<SocketAddr, CliError> {
    value.parse().map_err(|_| CliError::NotAnAddress {
        flag: flag.to_string(),
        value: value.to_string(),
    })
}

/// Whether `value` is a `host:port` name: a host without spaces or colons, and a port.
fn is_host_and_port(value: &str) -> bool {
    value.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && !host.contains([':', ' ', '/'])
            && port.parse::<u16>().is_ok_and(|port| port > 0)
    })
}

/// Parses `value`, the value of `flag`, as a whole number in `min..=max`. A whole number too
/// large for a `u64` is out of range, not malformed. Public for the parsers of processes built
/// on the devnet, such as a prover's, so that their flags fail as the devnet's do.
///
/// # Errors
///
/// [`CliError::NotAWholeNumber`] for a value that is not a whole number;
/// [`CliError::OutOfRange`] for one outside `min..=max`.
pub fn parse_in_range(flag: &str, value: &str, min: u64, max: u64) -> Result<u64, CliError> {
    let out_of_range = || CliError::OutOfRange {
        flag: flag.to_string(),
        min,
        max,
        value: value.to_string(),
    };
    let number = value.parse::<u64>().map_err(|error| match error.kind() {
        IntErrorKind::PosOverflow => out_of_range(),
        _ => CliError::NotAWholeNumber {
            flag: flag.to_string(),
            value: value.to_string(),
        },
    })?;
    if !(min..=max).contains(&number) {
        return Err(out_of_range());
    }
    Ok(number)
}

/// As [`parse_in_range`], for a count the process holds as a `usize`.
///
/// # Errors
///
/// Those of [`parse_in_range`].
pub fn parse_usize_in_range(
    flag: &str,
    value: &str,
    min: usize,
    max: usize,
) -> Result<usize, CliError> {
    let [min, max] = [min, max].map(|bound| u64::try_from(bound).expect("a usize fits a u64"));
    let number = parse_in_range(flag, value, min, max)?;
    Ok(usize::try_from(number).expect("at most `max`, a usize"))
}

#[cfg(test)]
#[path = "cli_test.rs"]
mod cli_test;

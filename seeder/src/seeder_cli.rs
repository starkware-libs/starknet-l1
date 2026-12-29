//! The command line of `spq-seeder`.

use core::fmt;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroUsize};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_p2p::units::{ChainId, ProtocolVersion};
use starknet_pq_pow::work::Work;

use crate::crawler::CrawlerConfig;
use crate::node_table::ServingRules;
use crate::probe::VisitTimeouts;
use crate::seed_zone::{DomainName, SeedZone};
use crate::seeder::{DnsConfig, SeederConfig};

const SEED: &str = "--seed";
const CHAIN_ID: &str = "--chain-id";
const NODE_PORT: &str = "--node-port";
const MIN_WORK: &str = "--min-work";
const MAX_PER_GROUP: &str = "--max-per-group";
const PRIVATE_NETWORK: &str = "--private-network";
const STATE_FILE: &str = "--state-file";
const DNS_LISTEN: &str = "--dns-listen";
const SEED_NAME: &str = "--seed-name";
const SERVER_NAME: &str = "--server-name";
const CONTACT: &str = "--contact";

/// The port nodes listen on unless told otherwise (`spq-devnet run --listen`).
const DEFAULT_NODE_PORT: NonZeroU16 = NonZeroU16::new(9000).expect("9000 is not 0");

/// The help text of `spq-seeder`.
pub const SEEDER_USAGE: &str = "\
Crawls a Starknet L1 network and answers DNS queries with the addresses of nodes that are up

Usage: spq-seeder --seed HOST:PORT [--seed HOST:PORT]... [--chain-id NAME] [--node-port PORT]
                  [--min-work HASHES] [--max-per-group N] [--private-network]
                  [--state-file PATH]
                  [--dns-listen ADDR --seed-name NAME --server-name NAME --contact NAME]

  --seed HOST:PORT    a node to crawl from; a name is looked up again every 10 minutes
  --chain-id NAME     the network's chain ID (default SNL1_TESTNET)
  --node-port PORT    the network's default port (default 9000). A DNS answer holds no port, so
                      only nodes on this one are served
  --min-work HASHES   serve only nodes that claim a chain of at least this much work (default 0)
  --max-per-group N   choose at most N nodes of one network group (an IPv4 /16, an IPv6 /32) for
                      the answers, at least 1 (default 1). More helps a small network whose nodes
                      are in few groups, and lets one party that runs many nodes in one group be
                      more of the answers
  --private-network   take addresses the internet does not route, each a network group of its
                      own: for a devnet on one machine or in one cluster
  --state-file PATH   keep the nodes found in this file across restarts
  --dns-listen ADDR   answer DNS queries on ADDR (ip:port), over UDP and TCP. Without it the
                      seeder only crawls. It needs the next three
  --seed-name NAME    the name to answer for, such as seed.example.com
  --server-name NAME  the name of this host, to which the parent zone delegates the seed name;
                      not the seed name or a name under it
  --contact NAME      the operator's mail address with a dot for its @, such as
                      hostmaster.example.com
  --help              print this

RUST_LOG sets what is logged, a list of LEVEL or TARGET=LEVEL. The default is info. No level logs
a query or who sent it.";

/// What the command line asks for.
#[derive(Debug)]
pub enum SeederCommand {
    Help,
    Run(Box<SeederConfig>),
}

/// Reads the arguments after the program's name.
///
/// # Errors
///
/// See [`SeederCliError`].
pub fn parse_seeder_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<SeederCommand, SeederCliError> {
    let mut seeds = Vec::new();
    let mut chain_id = ChainId::TESTNET;
    let mut node_port = DEFAULT_NODE_PORT;
    let mut min_work = 0_u128;
    let mut max_per_group = NonZeroUsize::MIN;
    let mut policy = AddressPolicy::Internet;
    let mut state_path = None;
    let mut dns_listen = None;
    let mut seed_name = None;
    let mut server_name = None;
    let mut contact = None;
    let mut args = args
        .into_iter()
        .map(|arg| arg.into_string().map_err(|_| SeederCliError::NotUnicode));
    while let Some(arg) = args.next().transpose()? {
        let mut value_of = |flag| {
            args.next()
                .unwrap_or(Err(SeederCliError::MissingValue { flag }))
        };
        match arg.as_str() {
            "--help" | "-h" => return Ok(SeederCommand::Help),
            PRIVATE_NETWORK => policy = AddressPolicy::PrivateNetwork,
            SEED => seeds.push(seed_address(value_of(SEED)?)?),
            CHAIN_ID => chain_id = parse_value(CHAIN_ID, &value_of(CHAIN_ID)?)?,
            NODE_PORT => node_port = parse_value(NODE_PORT, &value_of(NODE_PORT)?)?,
            MIN_WORK => min_work = parse_value(MIN_WORK, &value_of(MIN_WORK)?)?,
            MAX_PER_GROUP => {
                max_per_group = parse_value(MAX_PER_GROUP, &value_of(MAX_PER_GROUP)?)?;
            }
            STATE_FILE => state_path = Some(PathBuf::from(value_of(STATE_FILE)?)),
            DNS_LISTEN => dns_listen = Some(parse_value(DNS_LISTEN, &value_of(DNS_LISTEN)?)?),
            SEED_NAME => seed_name = Some(parse_value(SEED_NAME, &value_of(SEED_NAME)?)?),
            SERVER_NAME => server_name = Some(parse_value(SERVER_NAME, &value_of(SERVER_NAME)?)?),
            CONTACT => contact = Some(parse_value(CONTACT, &value_of(CONTACT)?)?),
            _ => return Err(SeederCliError::UnknownArgument { argument: arg }),
        }
    }
    if seeds.is_empty() {
        return Err(SeederCliError::MissingFlag { flag: SEED });
    }
    Ok(SeederCommand::Run(Box::new(SeederConfig {
        seeds,
        policy,
        crawler: CrawlerConfig {
            chain_id,
            serving_rules: ServingRules {
                port: node_port.get(),
                min_version: ProtocolVersion::V1,
                min_work: Work::from(min_work),
            },
            visit_timeouts: VisitTimeouts {
                dial: Duration::from_secs(5),
                handshake: Duration::from_secs(5),
                answer: Duration::from_secs(10),
            },
            max_visits: 64,
            tick_interval: Duration::from_secs(1),
            choice_interval: Duration::from_secs(30),
            max_per_group,
            state_path,
            save_interval: Duration::from_secs(5 * 60),
        },
        dns: dns_config(dns_listen, seed_name, server_name, contact)?,
    })))
}

/// The DNS server the four flags ask for: all of them, or none.
fn dns_config(
    listen: Option<SocketAddr>,
    seed_name: Option<DomainName>,
    server_name: Option<DomainName>,
    contact: Option<DomainName>,
) -> Result<Option<DnsConfig>, SeederCliError> {
    if listen.is_none() && seed_name.is_none() && server_name.is_none() && contact.is_none() {
        return Ok(None);
    }
    let missing = |flag| SeederCliError::MissingFlag { flag };
    let listen = listen.ok_or(missing(DNS_LISTEN))?;
    let zone = SeedZone {
        seed_name: seed_name.ok_or(missing(SEED_NAME))?,
        server_name: server_name.ok_or(missing(SERVER_NAME))?,
        contact: contact.ok_or(missing(CONTACT))?,
    };
    // The zone has one name, so it would answer that its own server's name does not exist.
    if zone.server_name.ends_with(&zone.seed_name) {
        return Err(SeederCliError::InvalidValue { flag: SERVER_NAME });
    }
    Ok(Some(DnsConfig { listen, zone }))
}

/// `seed` if it is a name or an IP address, an IPv6 one in brackets, and a port that can be dialed,
/// so that a typo is refused at the start and not logged as a name that is not found.
fn seed_address(seed: String) -> Result<String, SeederCliError> {
    let invalid_seed = SeederCliError::InvalidValue { flag: SEED };
    let Some((host, port)) = seed.rsplit_once(':') else {
        return Err(invalid_seed);
    };
    let is_dialable = port.parse::<NonZeroU16>().is_ok();
    if is_dialable && (is_host_name(host) || seed.parse::<SocketAddr>().is_ok()) {
        Ok(seed)
    } else {
        Err(invalid_seed)
    }
}

/// Whether `host` can be the name of a host. One that ends in a number is an IPv4 address or a typo
/// of one, since no top-level domain is a number. Underscores are not of host names by the
/// standard, but container networks use them.
fn is_host_name(host: &str) -> bool {
    let labels = || host.strip_suffix('.').unwrap_or(host).split('.');
    let is_label = |label: &str| {
        !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    let ends_in_number = labels()
        .next_back()
        .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()));
    // The parse checks the lengths, and that no label is empty.
    host.parse::<DomainName>().is_ok() && labels().all(is_label) && !ends_in_number
}

fn parse_value<T: FromStr>(flag: &'static str, text: &str) -> Result<T, SeederCliError> {
    text.parse()
        .map_err(|_| SeederCliError::InvalidValue { flag })
}

/// Why the command line is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeederCliError {
    /// A flag that is needed, always or beside the others given, is not there.
    MissingFlag {
        flag: &'static str,
    },
    /// The flag is the last argument, with no value after it.
    MissingValue {
        flag: &'static str,
    },
    InvalidValue {
        flag: &'static str,
    },
    UnknownArgument {
        argument: String,
    },
    /// An argument is not valid UTF-8.
    NotUnicode,
}

impl fmt::Display for SeederCliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFlag { flag } => write!(formatter, "`{flag}` is required"),
            Self::MissingValue { flag } => write!(formatter, "`{flag}` needs a value"),
            Self::InvalidValue { flag } => {
                write!(formatter, "`{flag}` does not take the value given")
            }
            Self::UnknownArgument { argument } => {
                write!(formatter, "`{argument}` is not a flag of spq-seeder")
            }
            Self::NotUnicode => formatter.write_str("an argument is not valid UTF-8"),
        }
    }
}

impl std::error::Error for SeederCliError {}

#[cfg(test)]
#[path = "seeder_cli_test.rs"]
mod seeder_cli_test;

//! A seeder from its configuration to its stop: the state read, the seeds looked up, the crawler
//! and the DNS server started.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::{AddressPolicy, PeerAddress};
use tokio::net::lookup_host;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::crawler::{Crawler, CrawlerConfig};
use crate::dns_server::DnsServer;
use crate::node_table::NodeTable;
use crate::seed_zone::SeedZone;
use crate::served_addresses::ServedAddresses;
use crate::state_file::{StateFileError, read_state};

/// How often the names of the seeds are looked up again.
const SEED_LOOKUP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Where the DNS server listens and what it answers for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsConfig {
    pub listen: SocketAddr,
    pub zone: SeedZone,
}

/// What a seeder does.
#[derive(Clone, Debug)]
pub struct SeederConfig {
    /// The nodes to crawl from, each `host:port`.
    pub seeds: Vec<String>,
    pub policy: AddressPolicy,
    pub crawler: CrawlerConfig,
    /// `None` to crawl without answering.
    pub dns: Option<DnsConfig>,
}

/// Why a seeder did not start.
#[derive(Debug)]
pub enum SeederError {
    State(StateFileError),
    /// The DNS server's address could not be bound.
    Bind(io::Error),
}

impl fmt::Display for SeederError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => write!(formatter, "{error}"),
            Self::Bind(error) => write!(formatter, "the DNS address could not be bound: {error}"),
        }
    }
}

impl std::error::Error for SeederError {}

/// A seeder at work.
#[derive(Debug)]
pub struct RunningSeeder {
    /// Where the DNS server listens, if there is one.
    pub dns_addr: Option<SocketAddr>,
    seed_lookup: JoinHandle<()>,
    crawler: JoinHandle<()>,
    dns_server: Option<JoinHandle<()>>,
}

impl RunningSeeder {
    /// Reads the state file, binds the DNS server and starts to crawl.
    ///
    /// # Errors
    ///
    /// See [`SeederError`].
    pub async fn start(config: SeederConfig) -> Result<Self, SeederError> {
        let SeederConfig {
            seeds,
            policy,
            crawler,
            dns,
        } = config;
        let mut table = NodeTable::new(policy);
        if let Some(path) = &crawler.state_path {
            read_state(path, crawler.chain_id, &mut table).map_err(SeederError::State)?;
            info!(target: "seeder", num_nodes = table.num_nodes(), "read the state file");
        }
        let (served_sender, served) = watch::channel(ServedAddresses::default());
        let (dns_addr, dns_server) = match dns {
            Some(DnsConfig { listen, zone }) => {
                let server = DnsServer::bind(listen, zone, served)
                    .await
                    .map_err(SeederError::Bind)?;
                let dns_addr = server.local_addr().map_err(SeederError::Bind)?;
                info!(target: "seeder", %dns_addr, "answering DNS queries");
                (Some(dns_addr), Some(tokio::spawn(server.run())))
            }
            None => (None, None),
        };
        let (seed_sender, seed_receiver) = mpsc::channel(1);
        Ok(Self {
            dns_addr,
            seed_lookup: tokio::spawn(look_up_seeds(seeds, seed_sender)),
            crawler: tokio::spawn(Crawler::new(crawler, table, served_sender).run(seed_receiver)),
            dns_server,
        })
    }

    /// Returns once the crawler or the DNS server has ended. Before [`Self::stop`] neither does
    /// but by a panic, and a seeder without one of them is of no use: whoever runs it is to start
    /// it anew. The seeder is not to be stopped after this returns.
    pub async fn failed(&mut self) {
        let Self {
            dns_addr: _,
            seed_lookup: _,
            crawler,
            dns_server,
        } = self;
        let dns_server_ended = async {
            match dns_server {
                Some(dns_server) => drop(dns_server.await),
                None => pending().await,
            }
        };
        tokio::select! {
            _ = crawler => {}
            () = dns_server_ended => {}
        }
    }

    /// Stops the seeder, once the crawler has stored its nodes.
    pub async fn stop(self) {
        let Self {
            dns_addr: _,
            seed_lookup,
            crawler,
            dns_server,
        } = self;
        // The crawler stops when the lookup, which holds the sender of its seeds, is gone.
        seed_lookup.abort();
        if let Err(error) = crawler.await {
            warn!(target: "seeder", %error, "the crawler panicked");
        }
        if let Some(dns_server) = dns_server {
            dns_server.abort();
        }
    }
}

/// Looks up `seeds` now and then, and sends the crawler every address they have, once per round, so
/// that an address that moves from one name to another is a seed all along. A name that is not
/// found keeps the addresses it had.
async fn look_up_seeds(seeds: Vec<String>, seed_sender: mpsc::Sender<BTreeSet<PeerAddress>>) {
    let mut addresses_by_seed = BTreeMap::new();
    loop {
        for seed in &seeds {
            match lookup_host(seed).await {
                Ok(addresses) => {
                    let addresses: Vec<_> = addresses.map(PeerAddress::new).collect();
                    addresses_by_seed.insert(seed, addresses);
                }
                Err(error) => {
                    warn!(target: "seeder", seed, %error, "a seed's name was not found");
                }
            }
        }
        let addresses = addresses_by_seed.values().flatten().copied().collect();
        if seed_sender.send(addresses).await.is_err() {
            return;
        }
        tokio::time::sleep(SEED_LOOKUP_INTERVAL).await;
    }
}

#[cfg(test)]
#[path = "seeder_test.rs"]
mod seeder_test;

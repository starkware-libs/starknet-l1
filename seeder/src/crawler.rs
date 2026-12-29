//! The loop that visits the nodes of a network, one task that owns the node table: the visits run
//! as tasks of their own and report to it, and the DNS server reads what it publishes.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use starknet_pq_discovery::{PeerAddress, SeenAddress, is_last_seen_believed};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::units::ChainId;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, error, info, warn};

use crate::node_table::{NodeTable, ServingRules};
use crate::probe::{NodeReport, VisitError, VisitTimeouts, visit};
use crate::served_addresses::ServedAddresses;
use crate::state_file::write_state;

/// An address last seen longer ago than this is not visited, in seconds: 30 days, after which a
/// node's address book gives it up too.
const MAX_HEARD_AGE_SECS: u64 = 30 * 24 * 60 * 60;

/// How the crawler visits nodes and what it publishes.
#[derive(Clone, Debug)]
pub struct CrawlerConfig {
    pub chain_id: ChainId,
    pub serving_rules: ServingRules,
    pub visit_timeouts: VisitTimeouts,
    /// The most visits under way at once.
    pub max_visits: usize,
    /// How often the crawler looks for nodes that are due.
    pub tick_interval: Duration,
    /// How often it chooses the addresses to serve anew.
    pub choice_interval: Duration,
    /// The most addresses of one network group and IP version in a choice.
    pub max_per_group: NonZeroUsize,
    /// Where it keeps the nodes across restarts, if anywhere.
    pub state_path: Option<PathBuf>,
    pub save_interval: Duration,
}

/// The crawler of one network.
#[derive(Debug)]
pub struct Crawler {
    config: CrawlerConfig,
    table: NodeTable,
    visits: JoinSet<(PeerAddress, Result<NodeReport, VisitError>)>,
    served: watch::Sender<ServedAddresses>,
}

impl Crawler {
    /// A crawler of the nodes in `table`, which publishes the addresses to serve in `served`.
    pub fn new(
        config: CrawlerConfig,
        table: NodeTable,
        served: watch::Sender<ServedAddresses>,
    ) -> Self {
        Self {
            config,
            table,
            visits: JoinSet::new(),
            served,
        }
    }

    /// Crawls from the nodes that come in `seeds`, each set in place of the one before, until the
    /// sender of `seeds` is dropped, then stores the nodes once more.
    pub async fn run(mut self, mut seeds: mpsc::Receiver<BTreeSet<PeerAddress>>) {
        let mut tick = interval(self.config.tick_interval);
        let mut choice = interval(self.config.choice_interval);
        let mut save = interval(self.config.save_interval);
        for timer in [&mut tick, &mut choice, &mut save] {
            timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        }
        loop {
            // Each branch waits on something that loses nothing when another is taken: a timer, a
            // channel or a `JoinSet`.
            tokio::select! {
                new_seeds = seeds.recv() => match new_seeds {
                    Some(addresses) => self.table.set_seeds(addresses),
                    None => break,
                },
                Some(finished) = self.visits.join_next() => match finished {
                    Ok((address, outcome)) => {
                        self.record_visit(address, outcome);
                        // The next visit takes the place of this one without waiting for the tick,
                        // which would hold a large network to `max_visits` visits per tick.
                        self.start_visits();
                    }
                    // The node is due again in a while, as if it had not been visited.
                    Err(error) => error!(target: "seeder::crawler", %error, "a visit panicked"),
                },
                _ = tick.tick() => self.start_visits(),
                _ = choice.tick() => self.publish_choice(),
                _ = save.tick() => self.save(),
            }
        }
        self.save();
    }

    fn start_visits(&mut self) {
        let num_free = self.config.max_visits.saturating_sub(self.visits.len());
        for address in self.table.take_due(num_free, now_secs()) {
            let CrawlerConfig {
                chain_id,
                visit_timeouts,
                ..
            } = self.config;
            self.visits.spawn(async move {
                let outcome = visit(address.socket_addr(), chain_id, visit_timeouts).await;
                (address, outcome)
            });
        }
    }

    fn record_visit(&mut self, address: PeerAddress, outcome: Result<NodeReport, VisitError>) {
        let now = now_secs();
        let report = match outcome {
            Ok(report) => report,
            Err(error) => {
                debug!(target: "seeder::crawler", address = %address.socket_addr(), %error, "visit failed");
                self.table.record_failure(address, now);
                return;
            }
        };
        self.table.record_success(address, report.claims, now);
        // The first good node is served at once: a new node whose seeds have no address for it
        // does not ask them again until it restarts.
        if self.served.borrow().is_empty() && !self.good_nodes().is_empty() {
            self.publish_choice();
        }
        let num_added = report
            .addresses
            .iter()
            .filter(|seen| is_recent(seen, now) && self.table.add_heard(seen.address, address))
            .count();
        debug!(target: "seeder::crawler", address = %address.socket_addr(), num_told = report.addresses.len(), num_added, "visited");
    }

    fn good_nodes(&self) -> Vec<PeerAddress> {
        self.table.served_nodes(&self.config.serving_rules)
    }

    /// Chooses the addresses to serve anew. With no good node left it keeps the last ones: every
    /// node of a network going down at once is less likely than the seeder's own connection
    /// failing.
    fn publish_choice(&self) {
        let good_nodes = self.good_nodes();
        let num_good = good_nodes.len();
        let chosen = ServedAddresses::choose(
            good_nodes,
            self.table.policy(),
            self.config.max_per_group,
            &mut rand::rng(),
        );
        if chosen.is_empty() && !self.served.borrow().is_empty() {
            warn!(target: "seeder::crawler", "no node is good: still answering with the last ones");
            return;
        }
        info!(target: "seeder::crawler", num_known = self.table.num_nodes(), num_good, num_ipv4 = chosen.ipv4.len(), num_ipv6 = chosen.ipv6.len(), "chose the addresses to serve");
        self.served.send_replace(chosen);
    }

    fn save(&self) {
        let Some(path) = &self.config.state_path else {
            return;
        };
        if let Err(error) = write_state(path, self.config.chain_id, &self.table) {
            error!(target: "seeder::crawler", %error, "the known nodes were not stored");
        }
    }
}

/// Whether an address told at `now` was seen recently enough to visit.
const fn is_recent(seen: &SeenAddress, now: u64) -> bool {
    is_last_seen_believed(seen.last_seen, now)
        && now.saturating_sub(seen.last_seen) <= MAX_HEARD_AGE_SECS
}

#[cfg(test)]
#[path = "crawler_test.rs"]
mod crawler_test;

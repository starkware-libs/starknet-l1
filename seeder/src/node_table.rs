//! The nodes the seeder knows: when each is next visited, and which are good enough to send
//! others to.
//!
//! Unlike a node's address book (`starknet-pq-discovery`), which keeps a bounded sample that no
//! party can steer, the seeder wants every node of the network. So the table is large, and what
//! bounds one party is a cap per network group: on the addresses heard from it that never
//! answered, and on the nodes it runs.

use std::collections::{BTreeSet, HashMap};
use std::mem;

use starknet_pq_discovery::{AddressPolicy, NetGroup, PeerAddress};
use starknet_pq_p2p::units::ProtocolVersion;
use starknet_pq_pow::work::Work;

use crate::reliability::Reliability;

/// The most nodes in the table, beside the seeds.
pub const MAX_NODES: usize = 100_000;
/// The most addresses in the table that never answered and were heard from one network group: two
/// full answers.
pub const MAX_UNPROVEN_PER_SOURCE_GROUP: usize = 2_000;
/// The most nodes in the table that answered and are of one network group. Without it one host
/// that listens on every port would fill the table. The seeds count too, and may take a group over
/// it.
pub const MAX_PROVEN_PER_GROUP: usize = 1_000;
/// How long after a visit that found a node up the next one is, in seconds.
pub const REVISIT_SECS: u64 = 10 * 60;
/// Each failed visit in a row doubles the wait for the next one, at most this many times: to about
/// 11 hours.
const MAX_REVISIT_DOUBLINGS: u32 = 6;
/// An address that never answered is forgotten after this many visits.
const MAX_UNPROVEN_FAILURES: u32 = 3;
/// A node that answered once is forgotten when it has not for this long, in seconds: 30 days.
const FORGET_AFTER_SECS: u64 = 30 * 24 * 60 * 60;

/// What a node must be, beside up, for the seeder to send others to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServingRules {
    /// The port a node must listen on: a DNS answer holds no port, so whoever reads it dials the
    /// network's default one.
    pub port: u16,
    /// The oldest protocol version to serve.
    pub min_version: ProtocolVersion,
    /// The least total work a node must claim in its handshake. It keeps out honest nodes that are
    /// far behind; a node can claim any work.
    pub min_work: Work,
}

/// What a node said of itself in its last handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeClaims {
    pub version: ProtocolVersion,
    pub work: Work,
}

/// The visits to a node that answered at least once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenNode {
    pub reliability: Reliability,
    /// When the node last answered, in seconds since the Unix epoch.
    pub last_success: u64,
    /// When the node was last visited, in seconds since the Unix epoch.
    pub last_visit: u64,
    num_failures_in_row: u32,
    /// `None` until this process has reached the node: a node read from the state file is served
    /// only once it answers again.
    claims: Option<NodeClaims>,
}

impl ProvenNode {
    /// A node as an earlier process left it.
    pub const fn restored(reliability: Reliability, last_success: u64, last_visit: u64) -> Self {
        Self {
            reliability,
            last_success,
            last_visit,
            num_failures_in_row: 0,
            claims: None,
        }
    }

    /// Whether to send others to the node, its address aside: its last visit found it up, it is up
    /// often enough, and it claims what `rules` asks for.
    fn is_served(&self, rules: &ServingRules) -> bool {
        self.num_failures_in_row == 0
            && self.reliability.is_good()
            && self.claims.is_some_and(|claims| {
                claims.version >= rules.min_version && claims.work >= rules.min_work
            })
    }
}

#[derive(Debug)]
enum NodeRecord {
    /// It never answered.
    Unproven {
        /// The group of the node that told of it; `None` for a seed.
        source_group: Option<NetGroup>,
        num_failures: u32,
    },
    Proven(ProvenNode),
}

#[derive(Debug)]
struct TrackedNode {
    record: NodeRecord,
    /// In seconds since the Unix epoch.
    next_visit: u64,
}

/// The nodes the seeder knows.
#[derive(Debug)]
pub struct NodeTable {
    policy: AddressPolicy,
    nodes: HashMap<PeerAddress, TrackedNode>,
    /// The nodes the operator named: visited at the same pace however often they fail, and not
    /// forgotten while they are seeds.
    seeds: BTreeSet<PeerAddress>,
    /// Whether the next visit is a turn of the nodes that never answered (see
    /// [`Self::take_due`]).
    is_turn_of_unproven: bool,
    /// How many unproven nodes were heard from each group. No entry is 0.
    num_unproven_by_source: HashMap<NetGroup, usize>,
    /// How many proven nodes are of each group, the seeds included. No entry is 0.
    num_proven_by_group: HashMap<NetGroup, usize>,
}

impl NodeTable {
    /// An empty table of a network whose addresses follow `policy`.
    pub fn new(policy: AddressPolicy) -> Self {
        Self {
            policy,
            nodes: HashMap::new(),
            seeds: BTreeSet::new(),
            is_turn_of_unproven: false,
            num_unproven_by_source: HashMap::new(),
            num_proven_by_group: HashMap::new(),
        }
    }

    pub fn num_nodes(&self) -> usize {
        self.nodes.len()
    }

    pub const fn policy(&self) -> AddressPolicy {
        self.policy
    }

    /// The nodes that answered at least once, to store.
    pub fn proven_nodes(&self) -> impl Iterator<Item = (PeerAddress, &ProvenNode)> {
        self.nodes
            .iter()
            .filter_map(|(address, node)| match &node.record {
                NodeRecord::Proven(proven) => Some((*address, proven)),
                NodeRecord::Unproven { .. } => None,
            })
    }

    /// Makes `seeds` the nodes the operator named, those that are new due at once. They need not
    /// follow the network's address policy, so that a seeder can crawl from a node on its own
    /// private network; such a node is never served.
    ///
    /// A node that is no seed any more stays only if it has answered and the table then has room
    /// for it, by the rules of a stored node.
    pub fn set_seeds(&mut self, seeds: BTreeSet<PeerAddress>) {
        for address in &seeds {
            self.nodes.entry(*address).or_insert(TrackedNode {
                record: NodeRecord::Unproven {
                    source_group: None,
                    num_failures: 0,
                },
                next_visit: 0,
            });
        }
        let earlier_seeds = mem::replace(&mut self.seeds, seeds);
        // All leave before any comes back, so that none is refused for want of the room of another
        // that goes too.
        let former_seeds: Vec<_> = earlier_seeds.difference(&self.seeds).copied().collect();
        let former_seeds: Vec<_> = former_seeds
            .into_iter()
            .filter_map(|address| Some((address, self.forget(address)?)))
            .collect();
        for (address, record) in former_seeds {
            if let NodeRecord::Proven(node) = record {
                self.restore(address, node);
            }
        }
    }

    /// Adds `address`, which the node at `source` told of, due at once. Returns whether it was
    /// added: not if it is known, if the policy refuses it, or if the table or the share of
    /// `source`'s group is full.
    pub fn add_heard(&mut self, address: PeerAddress, source: PeerAddress) -> bool {
        if !self.policy.accepts(address)
            || self.nodes.contains_key(&address)
            || self.nodes.len() >= MAX_NODES
        {
            return false;
        }
        let source_group = self.policy.group(source);
        if !count_up(
            &mut self.num_unproven_by_source,
            source_group,
            MAX_UNPROVEN_PER_SOURCE_GROUP,
        ) {
            return false;
        }
        self.nodes.insert(
            address,
            TrackedNode {
                record: NodeRecord::Unproven {
                    source_group: Some(source_group),
                    num_failures: 0,
                },
                next_visit: 0,
            },
        );
        true
    }

    /// Adds a node an earlier process stored, due at once. Returns whether it was added, by the
    /// rules of a node that answered.
    pub fn restore(&mut self, address: PeerAddress, node: ProvenNode) -> bool {
        if !self.policy.accepts(address)
            || self.nodes.contains_key(&address)
            || self.nodes.len() >= MAX_NODES
            || !count_up(
                &mut self.num_proven_by_group,
                self.policy.group(address),
                MAX_PROVEN_PER_GROUP,
            )
        {
            return false;
        }
        self.nodes.insert(
            address,
            TrackedNode {
                record: NodeRecord::Proven(node),
                next_visit: 0,
            },
        );
        true
    }

    /// At most `max_nodes` of the nodes due a visit at `now`, the longest due first, each put off
    /// so that it is not due again while it is visited. Nodes that answered before and nodes that
    /// never did take turns, from one call to the next too, so that a flood of made-up addresses
    /// does not hold up the visits that keep the answers right, nor those visits the new nodes.
    pub fn take_due(&mut self, max_nodes: usize, now: u64) -> Vec<PeerAddress> {
        let (mut proven, mut unproven): (Vec<_>, Vec<_>) = self
            .nodes
            .iter()
            .filter(|(_, node)| node.next_visit <= now)
            .map(|(address, node)| (node, node.next_visit, *address))
            .partition(|(node, ..)| matches!(node.record, NodeRecord::Proven(_)));
        proven.sort_unstable_by_key(|(_, next_visit, address)| (*next_visit, *address));
        unproven.sort_unstable_by_key(|(_, next_visit, address)| (*next_visit, *address));
        let mut proven = proven.into_iter();
        let mut unproven = unproven.into_iter();
        let mut due_nodes = Vec::new();
        while due_nodes.len() < max_nodes {
            let (in_turn, other) = if self.is_turn_of_unproven {
                (&mut unproven, &mut proven)
            } else {
                (&mut proven, &mut unproven)
            };
            // With none of the kind whose turn it is, the other kind has the visit.
            let Some((.., address)) = in_turn.next().or_else(|| other.next()) else {
                break;
            };
            due_nodes.push(address);
            self.is_turn_of_unproven = !self.is_turn_of_unproven;
        }
        for address in &due_nodes {
            if let Some(node) = self.nodes.get_mut(address) {
                node.next_visit = later(now, REVISIT_SECS);
            }
        }
        due_nodes
    }

    /// Records that the node at `address` answered at `now`, with what it claimed.
    pub fn record_success(&mut self, address: PeerAddress, claims: NodeClaims, now: u64) {
        let Some(node) = self.nodes.get_mut(&address) else {
            return;
        };
        node.next_visit = later(now, REVISIT_SECS);
        match &mut node.record {
            NodeRecord::Proven(proven) => {
                proven
                    .reliability
                    .record_visit(true, secs_between(proven.last_visit, now));
                proven.last_success = now;
                proven.last_visit = now;
                proven.num_failures_in_row = 0;
                proven.claims = Some(claims);
            }
            NodeRecord::Unproven { source_group, .. } => {
                let source_group = *source_group;
                // Its earlier failures, if any, are not held against it: they may be from before
                // it started.
                let mut reliability = Reliability::default();
                reliability.record_visit(true, 0);
                node.record = NodeRecord::Proven(ProvenNode {
                    reliability,
                    last_success: now,
                    last_visit: now,
                    num_failures_in_row: 0,
                    claims: Some(claims),
                });
                if let Some(source_group) = source_group {
                    count_down(&mut self.num_unproven_by_source, source_group);
                }
                // A seed counts too, but is kept whatever the count.
                let max_count = if self.seeds.contains(&address) {
                    usize::MAX
                } else {
                    MAX_PROVEN_PER_GROUP
                };
                let has_room = count_up(
                    &mut self.num_proven_by_group,
                    self.policy.group(address),
                    max_count,
                );
                if !has_room {
                    self.nodes.remove(&address);
                }
            }
        }
    }

    /// Records that the node at `address` did not answer at `now`. Forgets it if it has failed too
    /// often or for too long.
    pub fn record_failure(&mut self, address: PeerAddress, now: u64) {
        let is_seed = self.seeds.contains(&address);
        let Some(node) = self.nodes.get_mut(&address) else {
            return;
        };
        let (num_failures, is_forgotten) = match &mut node.record {
            NodeRecord::Unproven { num_failures, .. } => {
                // A counter compared with small numbers, as `num_failures_in_row` is.
                *num_failures = num_failures.saturating_add(1);
                (*num_failures, *num_failures >= MAX_UNPROVEN_FAILURES)
            }
            NodeRecord::Proven(proven) => {
                proven
                    .reliability
                    .record_visit(false, secs_between(proven.last_visit, now));
                proven.last_visit = now;
                proven.num_failures_in_row = proven.num_failures_in_row.saturating_add(1);
                (
                    proven.num_failures_in_row,
                    secs_between(proven.last_success, now) > FORGET_AFTER_SECS,
                )
            }
        };
        let num_doublings = if is_seed {
            0
        } else {
            num_failures.min(MAX_REVISIT_DOUBLINGS)
        };
        node.next_visit = later(now, REVISIT_SECS << num_doublings);
        if is_forgotten && !is_seed {
            self.forget(address);
        }
    }

    /// The addresses to send others to, by `rules`.
    pub fn served_nodes(&self, rules: &ServingRules) -> Vec<PeerAddress> {
        self.proven_nodes()
            .filter(|(address, node)| {
                address.socket_addr().port() == rules.port
                    && self.policy.accepts(*address)
                    && node.is_served(rules)
            })
            .map(|(address, _)| address)
            .collect()
    }

    /// Takes the node at `address` out of the table and its counts.
    fn forget(&mut self, address: PeerAddress) -> Option<NodeRecord> {
        let record = self.nodes.remove(&address)?.record;
        match &record {
            NodeRecord::Unproven { source_group, .. } => {
                if let Some(source_group) = source_group {
                    count_down(&mut self.num_unproven_by_source, *source_group);
                }
            }
            NodeRecord::Proven(_) => {
                count_down(&mut self.num_proven_by_group, self.policy.group(address));
            }
        }
        Some(record)
    }
}

/// Counts one more of `group`, unless it has `max_count`. Returns whether it was counted.
pub(crate) fn count_up(
    counts: &mut HashMap<NetGroup, usize>,
    group: NetGroup,
    max_count: usize,
) -> bool {
    let count = counts.entry(group).or_default();
    let has_room = *count < max_count;
    if has_room {
        *count = count.checked_add(1).expect("below max_count");
    }
    has_room
}

/// Counts one less of `group`, which was counted when the node that now leaves came in.
fn count_down(counts: &mut HashMap<NetGroup, usize>, group: NetGroup) {
    let count = counts
        .get_mut(&group)
        .expect("a node that leaves was counted");
    *count = count.checked_sub(1).expect("no entry is 0");
    if *count == 0 {
        counts.remove(&group);
    }
}

/// The time from `earlier` to `later`, in seconds: a local timer, 0 if the clock was set back.
const fn secs_between(earlier: u64, later: u64) -> u64 {
    later.saturating_sub(earlier)
}

/// `delay_secs` after `now`: a local timer, which never comes past the end of time.
const fn later(now: u64, delay_secs: u64) -> u64 {
    now.saturating_add(delay_secs)
}

#[cfg(test)]
#[path = "node_table_test.rs"]
mod node_table_test;

//! The limit on the queries one client gets answers to. A UDP query's source can be forged, so a
//! server without one can be made to send its larger answers to a victim.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// The most queries of one client answered in a [`COUNTING_PERIOD`], as many as the Zcash
/// Foundation's seeder answers.
pub const MAX_QUERIES_PER_CLIENT: u32 = 10;
/// The most clients counted in a [`COUNTING_PERIOD`]. More are over the limit from their first
/// query: a UDP client past the cap is told to ask over TCP, as one over its own limit is.
pub const MAX_CLIENTS: usize = 50_000;
pub const COUNTING_PERIOD: Duration = Duration::from_secs(1);

/// Counts the queries of each client in the current period.
#[derive(Debug)]
pub struct QueryLimit {
    period_start: Instant,
    /// By an IPv4 address, or the /64 of an IPv6 one, all of whose addresses one client has.
    num_queries: HashMap<IpAddr, u32>,
}

impl QueryLimit {
    pub fn new(now: Instant) -> Self {
        Self {
            period_start: now,
            num_queries: HashMap::new(),
        }
    }

    /// Counts a query from `client` at `now`. Returns whether to answer it; a UDP client is
    /// otherwise told to ask over TCP.
    pub fn allow(&mut self, client: IpAddr, now: Instant) -> bool {
        if now.saturating_duration_since(self.period_start) >= COUNTING_PERIOD {
            self.period_start = now;
            self.num_queries.clear();
        }
        let client = client_key(client);
        if self.num_queries.len() >= MAX_CLIENTS && !self.num_queries.contains_key(&client) {
            return false;
        }
        let num_queries = self.num_queries.entry(client).or_default();
        if *num_queries >= MAX_QUERIES_PER_CLIENT {
            return false;
        }
        *num_queries = num_queries
            .checked_add(1)
            .expect("below MAX_QUERIES_PER_CLIENT");
        true
    }
}

fn client_key(client: IpAddr) -> IpAddr {
    match client.to_canonical() {
        IpAddr::V4(ip) => IpAddr::V4(ip),
        IpAddr::V6(ip) => IpAddr::V6((ip.to_bits() >> 64 << 64).into()),
    }
}

#[cfg(test)]
#[path = "query_limit_test.rs"]
mod query_limit_test;

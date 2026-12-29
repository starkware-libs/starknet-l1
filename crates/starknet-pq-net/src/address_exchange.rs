//! What a node asks one peer about addresses, takes from it and forwards to it, and when it
//! announces its own address to it (design §1.5), by Bitcoin Core's rules.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use starknet_pq_discovery::{PeerAddress, SeenAddress, is_last_seen_believed};
use starknet_pq_p2p::message::MAX_ADDRESSES_PER_MESSAGE;
use starknet_pq_p2p::peer::Direction;

/// How long a peer waits to have one more address taken: Bitcoin Core's rate of 0.1 a second.
pub(crate) const ADDRESS_ALLOWANCE_INTERVAL: Duration = Duration::from_secs(10);
/// The allowance of a peer at which the passing of time adds no more to it.
pub(crate) const MAX_ADDRESS_ALLOWANCE: usize = MAX_ADDRESSES_PER_MESSAGE;
/// How long a relayed address is aged by when it is recorded (Bitcoin Core's two hours), so
/// that it never looks fresher than one the node heard of directly.
pub(crate) const RELAYED_ADDRESS_PENALTY_SECS: u64 = 2 * 60 * 60;
/// The most addresses of an `Addr` a peer sends whose addresses are news, to forward (Bitcoin
/// Core's 10): a longer one is a peer's answer or its book.
pub(crate) const MAX_NEWS_ADDRESSES_PER_MESSAGE: usize = 10;
/// An address is forwarded if it was last seen within this long of now (Bitcoin Core's 10
/// minutes).
pub(crate) const FORWARDED_ADDRESS_WINDOW_SECS: u64 = 10 * 60;
/// How many addresses the node remembers that one peer knows (the size of Bitcoin Core's
/// filter).
pub(crate) const MAX_KNOWN_ADDRESSES: usize = 5_000;

/// The state of the exchange of addresses with one peer.
#[derive(Debug)]
pub(crate) struct AddressExchange {
    direction: Direction,
    /// Whether the connection carries no addresses ([`Self::without_addresses`]).
    carries_no_addresses: bool,
    /// Whether the node sent the peer its `GetAddr`.
    is_asked: bool,
    /// Whether the peer sent a `GetAddr` that the node answered.
    is_answered: bool,
    /// How many addresses the node still takes from the peer.
    address_allowance: usize,
    /// The time up to which the passing of time is counted in `address_allowance`.
    allowance_counted_to: Instant,
    /// Whether the next `Addr` of the peer may be its answer to the node's `GetAddr`.
    is_answer_awaited: bool,
    /// Whether the node forwards addresses to the peer: one that dialed the node gets none
    /// until it sends a `GetAddr` or an `Addr`, as in Bitcoin Core, since it may keep no book.
    is_forwarded_to: bool,
    /// The addresses the peer told the node or the node told it.
    known_addresses: KnownAddresses,
    /// The addresses to forward to the peer in the next `Addr`, at most
    /// [`MAX_ADDRESSES_PER_MESSAGE`].
    addresses_to_forward: Vec<SeenAddress>,
    /// When the next `Addr` of forwarded addresses goes to the peer.
    next_forward_at: Instant,
    /// When the node next announces its own address to the peer.
    next_announcement_at: Instant,
    /// Whether the node has announced its own address to the peer.
    is_announced_to: bool,
}

impl AddressExchange {
    /// The exchange with a peer connected at `now`, which may tell one address unasked.
    pub(crate) fn new(direction: Direction, now: Instant) -> Self {
        Self {
            direction,
            carries_no_addresses: false,
            is_asked: false,
            is_answered: false,
            address_allowance: 1,
            allowance_counted_to: now,
            is_answer_awaited: false,
            is_forwarded_to: matches!(direction, Direction::Outbound),
            known_addresses: KnownAddresses::default(),
            addresses_to_forward: Vec::new(),
            next_forward_at: now,
            next_announcement_at: now,
            is_announced_to: false,
        }
    }

    /// The exchange with a peer the node dialed at `now` for blocks alone (design §1.1), which
    /// carries no addresses: the node asks the peer for none, takes none it tells, answers no
    /// `GetAddr` of it, and forwards and announces none to it. So no address passes on the
    /// connection, which is then hard to find by watching address gossip.
    pub(crate) fn without_addresses(now: Instant) -> Self {
        Self {
            carries_no_addresses: true,
            address_allowance: 0,
            is_forwarded_to: false,
            ..Self::new(Direction::Outbound, now)
        }
    }

    /// Whether to send the peer a `GetAddr` now, which is so once, of a peer the node dialed:
    /// one that dialed the node may be there to fill its book. The peer's answer is allowed
    /// for: a message of the most addresses. A connection for blocks alone asks nothing.
    pub(crate) fn take_question(&mut self) -> bool {
        if self.carries_no_addresses || self.direction == Direction::Inbound || self.is_asked {
            return false;
        }
        self.is_asked = true;
        self.is_answer_awaited = true;
        self.address_allowance = self
            .address_allowance
            .checked_add(MAX_ADDRESSES_PER_MESSAGE)
            .expect("added once, to an allowance of at most MAX_ADDRESS_ALLOWANCE");
        true
    }

    /// Whether to answer a `GetAddr` of the peer now, which is so once, of a peer that dialed
    /// the node. A peer the node dialed is not answered, as in Bitcoin Core: it could tell the
    /// node addresses of its own making and know the node again by them in an answer. One
    /// answer a connection keeps a peer from reading the book through many. A peer that asks
    /// is forwarded addresses from then on.
    pub(crate) fn take_answer(&mut self) -> bool {
        if self.carries_no_addresses {
            return false;
        }
        self.is_forwarded_to = true;
        if self.direction == Direction::Outbound || self.is_answered {
            return false;
        }
        self.is_answered = true;
        true
    }

    /// How many of `num_addresses` the peer sent at `now` the node takes, the first of them:
    /// as many as the peer's allowance, which the call uses up. The allowance grows by one
    /// address every [`ADDRESS_ALLOWANCE_INTERVAL`] while it is under
    /// [`MAX_ADDRESS_ALLOWANCE`].
    pub(crate) fn take_addresses(&mut self, num_addresses: usize, now: Instant) -> usize {
        if self.carries_no_addresses {
            return 0;
        }
        let intervals = now
            .saturating_duration_since(self.allowance_counted_to)
            .as_secs()
            / ADDRESS_ALLOWANCE_INTERVAL.as_secs();
        if let Some(room) = MAX_ADDRESS_ALLOWANCE.checked_sub(self.address_allowance) {
            // A local bound on what a peer may send: more intervals than fit add the room.
            let added = usize::try_from(intervals).map_or(room, |intervals| intervals.min(room));
            self.address_allowance = self
                .address_allowance
                .checked_add(added)
                .expect("added is at most the room under MAX_ADDRESS_ALLOWANCE");
        }
        // The part of an interval that has passed counts toward the next address. A local
        // timer: when the counted time cannot be represented, the mark moves to `now`.
        if let Some(counted_to) = u32::try_from(intervals)
            .ok()
            .and_then(|intervals| ADDRESS_ALLOWANCE_INTERVAL.checked_mul(intervals))
            .and_then(|counted| self.allowance_counted_to.checked_add(counted))
        {
            self.allowance_counted_to = counted_to;
        } else {
            self.allowance_counted_to = now;
        }
        let num_taken = num_addresses.min(self.address_allowance);
        self.address_allowance = self
            .address_allowance
            .checked_sub(num_taken)
            .expect("num_taken is at most the allowance");
        num_taken
    }

    /// Records that the peer told the node `addresses`, all those of one `Addr`, whether the
    /// node takes them or not: the peer knows each. Returns whether to forward the fresh ones
    /// the node takes to other peers, which is so of a message of at most
    /// [`MAX_NEWS_ADDRESSES_PER_MESSAGE`] that is no answer to the node's `GetAddr`. The
    /// first `Addr` of fewer than the most addresses after the question ends the wait for the
    /// answer, as in Bitcoin Core, where a full one may be followed by more of the answer.
    /// On a connection for blocks alone nothing is noted and none is news.
    pub(crate) fn note_addresses_told(&mut self, addresses: &[SeenAddress]) -> bool {
        if self.carries_no_addresses {
            return false;
        }
        self.is_forwarded_to = true;
        for seen in addresses {
            self.known_addresses.insert(seen.address);
        }
        let is_news = !self.is_answer_awaited && addresses.len() <= MAX_NEWS_ADDRESSES_PER_MESSAGE;
        if addresses.len() < MAX_ADDRESSES_PER_MESSAGE {
            self.is_answer_awaited = false;
        }
        is_news
    }

    /// Records that the node told the peer `addresses`, in its answer to the peer's `GetAddr`.
    pub(crate) fn note_addresses_answered(&mut self, addresses: &[SeenAddress]) {
        for seen in addresses {
            self.known_addresses.insert(seen.address);
        }
    }

    /// Whether the node forwards addresses to the peer.
    pub(crate) const fn is_forwarded_to(&self) -> bool {
        self.is_forwarded_to
    }

    /// Queues `seen` to forward to the peer, unless the peer is forwarded nothing or knows
    /// the address. An address already queued stays queued once, with the later of the two
    /// times: the peer forwards only what was seen lately. When the queue is full, `seen`
    /// takes the place `random` chooses. Returns whether the address is queued.
    pub(crate) fn queue_to_forward(&mut self, seen: SeenAddress, random: u64) -> bool {
        if !self.is_forwarded_to || self.known_addresses.contains(seen.address) {
            return false;
        }
        // A scan of at most `MAX_ADDRESSES_PER_MESSAGE` queued addresses: one queued twice
        // would take the place of another in a full queue, and go once.
        if let Some(queued) = self
            .addresses_to_forward
            .iter_mut()
            .find(|queued| queued.address == seen.address)
        {
            queued.last_seen = queued.last_seen.max(seen.last_seen);
            return true;
        }
        if self.addresses_to_forward.len() < MAX_ADDRESSES_PER_MESSAGE {
            self.addresses_to_forward.push(seen);
            return true;
        }
        let num_queued = u64::try_from(self.addresses_to_forward.len())
            .expect("a queue of at most MAX_ADDRESSES_PER_MESSAGE");
        let replacement_index =
            usize::try_from(random % num_queued).expect("below the queue's length");
        self.addresses_to_forward[replacement_index] = seen;
        true
    }

    /// Whether the node is to announce its own address to the peer at `now`: the first time
    /// as soon as the peer is forwarded addresses, and then when the time set by the last
    /// announcement has come.
    pub(crate) fn is_announcement_due(&self, now: Instant) -> bool {
        self.is_forwarded_to && now >= self.next_announcement_at
    }

    /// Records that the node announces its own address to the peer at `now`, with the next
    /// announcement due `delay_to_next` later. From the second announcement on, the node
    /// forgets which addresses the peer knows, as Bitcoin Core does once a day, so that the
    /// peer is told again what it may have forgotten, the node's own address among it.
    pub(crate) fn note_announcement(&mut self, now: Instant, delay_to_next: Duration) {
        if self.is_announced_to {
            self.known_addresses = KnownAddresses::default();
        }
        self.is_announced_to = true;
        self.put_off_announcement(now, delay_to_next);
    }

    /// Makes the next announcement due `delay_to_next` after `now` without one now: the node
    /// has no address to announce to the peer, which keeps what it knows.
    pub(crate) fn put_off_announcement(&mut self, now: Instant, delay_to_next: Duration) {
        // A local timer: a time that cannot be represented leaves the next announcement due
        // at once.
        self.next_announcement_at = now.checked_add(delay_to_next).unwrap_or(now);
    }

    /// Whether the peer's next `Addr` of forwarded addresses is due at `now`.
    pub(crate) fn is_forward_due(&self, now: Instant) -> bool {
        now >= self.next_forward_at
    }

    /// The addresses to forward to the peer at `now`, in the order of their places in the
    /// queue, where one queued when it was full took the place of another: those queued that
    /// the peer does not know, each once, which it knows from now on. The next are due
    /// `delay_to_next` later.
    pub(crate) fn take_addresses_to_forward(
        &mut self,
        now: Instant,
        delay_to_next: Duration,
    ) -> Vec<SeenAddress> {
        // A local timer: a time that cannot be represented leaves the next `Addr` due at once.
        self.next_forward_at = now.checked_add(delay_to_next).unwrap_or(now);
        let mut addresses = std::mem::take(&mut self.addresses_to_forward);
        // All are checked before any is recorded: recording one may make the set forget
        // another of them that the peer told the node since it was queued.
        addresses.retain(|seen| !self.known_addresses.contains(seen.address));
        for seen in &addresses {
            self.known_addresses.insert(seen.address);
        }
        addresses
    }
}

/// Whether an address last seen at `last_seen` is news at `now`, to forward: seen less than
/// [`FORWARDED_ADDRESS_WINDOW_SECS`] ago, and at a time the node believes.
pub(crate) const fn is_fresh_to_forward(last_seen: u64, now: u64) -> bool {
    is_last_seen_believed(last_seen, now)
        && now.saturating_sub(last_seen) < FORWARDED_ADDRESS_WINDOW_SECS
}

/// The natural logarithm of 2, in millionths.
const LN_2_MILLIONTHS: u128 = 693_147;
const NANOS_PER_SEC: u128 = 1_000_000_000;

/// The wait before a peer's next `Addr` of forwarded addresses, and before the node's next
/// announcement of its own address to a peer: a time close to the exponential distribution
/// with mean `mean_delay`, which `random` draws (Bitcoin Core's Poisson timer), so that when
/// an address leaves a node says little of when it arrived.
///
/// Without floating point: `random` is read as a fraction of one, `(1 + f) / 2^(z + 1)` for its
/// `z` leading zeros and the `f` its next 32 bits give, and the wait is `mean_delay` times
/// `ln 2 * (z + 1 - f)`, which is the fraction's negated logarithm with `ln(1 + f)` taken as
/// `f * ln 2`. That is at most 0.06 off, and makes the mean wait 4% longer than `mean_delay`.
/// The longest wait is 65 times `ln 2`, about 45 times `mean_delay`.
pub(crate) fn forward_delay(mean_delay: Duration, random: u64) -> Duration {
    let num_leading_zeros = random.leading_zeros();
    // The bits after the leading one, from the top; none if that one is the last bit.
    let after_leading_one = random
        .checked_shl(num_leading_zeros.saturating_add(1))
        .unwrap_or(0);
    let fraction_bits = u128::from(after_leading_one >> 32);
    // `z + 1 - f`, in units of 2^-32: at least 1, since `f` is below one.
    let num_halvings = (u128::from(num_leading_zeros) + 1)
        .checked_mul(1 << 32)
        .and_then(|whole| whole.checked_sub(fraction_bits))
        .expect("at most 65 times 2^32, less a fraction below 2^32");
    // A local timer: a wait that cannot be represented is the mean.
    mean_delay
        .as_nanos()
        .checked_mul(LN_2_MILLIONTHS)
        .and_then(|scaled| scaled.checked_mul(num_halvings))
        .map(|scaled| scaled / (1_000_000 << 32))
        .and_then(|delay_nanos| {
            let secs = u64::try_from(delay_nanos / NANOS_PER_SEC).ok()?;
            let subsec_nanos = u32::try_from(delay_nanos % NANOS_PER_SEC).ok()?;
            Some(Duration::new(secs, subsec_nanos))
        })
        .unwrap_or(mean_delay)
}

/// The last [`MAX_KNOWN_ADDRESSES`] addresses recorded: the oldest is forgotten for a new one
/// (Bitcoin Core's rolling filter, which also forgets the oldest).
#[derive(Debug, Default)]
struct KnownAddresses {
    addresses: HashSet<PeerAddress>,
    /// The addresses, oldest first.
    oldest_first: VecDeque<PeerAddress>,
}

impl KnownAddresses {
    fn contains(&self, address: PeerAddress) -> bool {
        self.addresses.contains(&address)
    }

    /// Records `address`. Returns whether it was not recorded before.
    fn insert(&mut self, address: PeerAddress) -> bool {
        if !self.addresses.insert(address) {
            return false;
        }
        self.oldest_first.push_back(address);
        if self.oldest_first.len() > MAX_KNOWN_ADDRESSES
            && let Some(oldest_address) = self.oldest_first.pop_front()
        {
            self.addresses.remove(&oldest_address);
        }
        true
    }
}

#[cfg(test)]
#[path = "address_exchange_test.rs"]
mod address_exchange_test;

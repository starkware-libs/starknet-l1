//! A node's address book, after Bitcoin Core's address manager (`addrman.cpp` at version
//! 28.0), whose constants and rules these are.
//!
//! The book has two tables. The *new* table holds addresses the node has heard of; the
//! *tried* table holds addresses it has connected to. A table is an array of buckets of
//! [`BUCKET_SLOTS`] slots, and where an address goes is a hash keyed with the node's
//! [`BookKey`]:
//!
//! - New bucket: from the group of the address and the group of the peer that reported it.
//!   The addresses one source group reports reach at most [`NEW_BUCKETS_PER_SOURCE_GROUP`]
//!   buckets.
//! - Tried bucket: from the address and its group. The addresses of one group reach at most
//!   [`TRIED_BUCKETS_PER_GROUP`] buckets.
//! - Slot: from the bucket and the address, so an address has one slot in a bucket and
//!   reporting it again changes nothing.
//!
//! An address reported by several sources is held in up to [`MAX_NEW_BUCKETS_PER_ADDRESS`]
//! new buckets. Times are seconds since the Unix epoch, and the book takes the `now` of each
//! call to be no earlier than that of the call before.
//!
//! A connection that works moves an address to the tried table. When its slot there is taken,
//! the occupant is to be tested before it is evicted: the book remembers the newcomer
//! ([`AddressBook::mark_good`]), the node dials the occupant
//! ([`AddressBook::select_tried_collision`]), and [`AddressBook::resolve_collisions`] keeps the
//! occupant if it answered in the last 4 hours, replaces it if a try of it failed and counted
//! against it since the newcomer answered, and otherwise replaces it untested once the newcomer's own last answer is over 40
//! minutes old.
//!
//! The book draws no randomness of its own: its caller passes uniformly random numbers.

use std::collections::HashMap;
use std::mem;

use starknet_pq_primitives::{
    Decode, DecodeError, DomainTag, Encode, LedgerHash, LedgerHasher, Reader, decode_option,
    encode_len, encode_option,
};
use zeroize::Zeroizing;

use crate::address_policy::AddressPolicy;
use crate::book_key::BookKey;
use crate::net_group::NetGroup;
use crate::peer_address::PeerAddress;
use crate::seen_address::{SeenAddress, is_last_seen_believed};

/// Buckets of the new table.
pub const NUM_NEW_BUCKETS: usize = 1 << 10;
/// Buckets of the tried table.
pub const NUM_TRIED_BUCKETS: usize = 1 << 8;
/// Slots of a bucket, in either table.
pub const BUCKET_SLOTS: usize = 1 << 6;
/// The new buckets the addresses reported by one source group are spread over.
pub const NEW_BUCKETS_PER_SOURCE_GROUP: u64 = 64;
/// The tried buckets the addresses of one group are spread over.
pub const TRIED_BUCKETS_PER_GROUP: u64 = 8;
/// The most new buckets that hold one address.
pub const MAX_NEW_BUCKETS_PER_ADDRESS: usize = 8;
/// The peers a node forwards an address it hears of to (Bitcoin Core's 2).
pub const NUM_FORWARD_PEERS: usize = 2;

const HOUR_SECS: u64 = 60 * 60;
const DAY_SECS: u64 = 24 * HOUR_SECS;
/// An address last seen more than this long ago is terrible: another address may take its
/// slot.
const HORIZON_SECS: u64 = 30 * DAY_SECS;
/// An address tried within this time is never judged terrible.
const RECENT_TRY_SECS: u64 = 60;
/// Failed attempts after which an address that never answered is terrible: another address
/// may take its slot.
const MAX_ATTEMPTS_WITHOUT_SUCCESS: u32 = 3;
/// Failed attempts in a row after which an address is terrible, if its last success is more
/// than [`MIN_FAIL_SECS`] ago.
const MAX_FAILURES: u32 = 10;
const MIN_FAIL_SECS: u64 = 7 * DAY_SECS;
/// The most addresses that wait for the occupant of their tried slot to be tested.
const MAX_TRIED_COLLISIONS: usize = 10;
/// An occupant of a tried slot whose last recorded answer is within this time keeps its slot.
const REPLACEMENT_SECS: u64 = 4 * HOUR_SECS;
/// How long an address waits for the occupant of its tried slot to be tested before it takes
/// the slot untested.
const TEST_WINDOW_SECS: u64 = 40 * 60;
/// An address tried within this time is a hundred times less likely to be selected.
const RECENT_ATTEMPT_SECS: u64 = 10 * 60;
/// The failed attempts that lower the chance of selection: each multiplies it by 0.66, and
/// those past this many no longer do.
const MAX_ATTEMPTS_THAT_LOWER_CHANCE: u32 = 8;
/// Certainty, as a chance of selection: chances are in units of 2^-30, since production code
/// has no floating point.
const CHANCE_ONE: u128 = 1 << 30;
/// The age given to a report whose last-seen time is not believed.
const UNBELIEVED_REPORT_AGE_SECS: u64 = 5 * DAY_SECS;
/// The most counted attempts of an address a stored book may hold. A book counts one attempt
/// at most between two connections that work, so it leaves room for every count to come.
const MAX_STORED_ATTEMPTS: u32 = 1 << 31;
/// The most bytes [`AddressBook::encode`] writes for one address: two addresses of at most 19
/// bytes each, the last-seen time, three optional times, the attempts, the table, and the
/// count and indexes of [`MAX_NEW_BUCKETS_PER_ADDRESS`] slots.
const MAX_ENCODED_ENTRY_BYTES: usize =
    2 * PeerAddress::MAX_ENCODED_BYTES + 8 + 3 * 9 + 4 + 1 + 4 + 4 * MAX_NEW_BUCKETS_PER_ADDRESS;
/// The bytes [`AddressBook::encode`] writes beside the addresses: the key, the optional time
/// an address last answered, the count of addresses, and the count and addresses, of at most
/// 19 bytes each, of those that wait for a tried slot.
const ENCODED_FRAME_BYTES: usize =
    BookKey::BYTES + 9 + 4 + 4 + PeerAddress::MAX_ENCODED_BYTES * MAX_TRIED_COLLISIONS;
/// The slots of both tables, which is the most addresses a book holds.
const NUM_SLOTS: usize = (NUM_NEW_BUCKETS + NUM_TRIED_BUCKETS) * BUCKET_SLOTS;
/// The tags of the table an encoded address is in.
const TRIED_TABLE_TAG: u8 = 0;
const NEW_TABLE_TAG: u8 = 1;
/// The name of the book in decoding errors.
const BOOK_NAME: &str = "AddressBook";
/// Room for the longest preimage of a keyed hash: the key, then two groups of at most 20
/// bytes each, or a bucket and an address of at most 19 bytes, or an address, a day and a
/// peer's number.
const MAX_PREIMAGE_BYTES: usize = BookKey::BYTES + 2 * 20;

const NEW_BUCKET_OF_GROUPS_TAG: DomainTag =
    DomainTag::new("SNPQ/ADDRESS-BOOK/NEW-BUCKET-OF-GROUPS");
const NEW_BUCKET_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/NEW-BUCKET");
const TRIED_BUCKET_OF_ADDRESS_TAG: DomainTag =
    DomainTag::new("SNPQ/ADDRESS-BOOK/TRIED-BUCKET-OF-ADDRESS");
const TRIED_BUCKET_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/TRIED-BUCKET");
const NEW_SLOT_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/NEW-SLOT");
const TRIED_SLOT_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/TRIED-SLOT");
const FORWARD_DAY_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/FORWARD-DAY");
const GROUP_PLACE_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/GROUP-PLACE");
const FORWARD_RANK_TAG: DomainTag = DomainTag::new("SNPQ/ADDRESS-BOOK/FORWARD-RANK");

/// What a peer says of an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressReport {
    pub address: PeerAddress,
    /// When the address was last seen, in seconds since the Unix epoch.
    pub last_seen: u64,
    /// The peer that reported the address.
    pub source: PeerAddress,
    /// Taken off `last_seen`, so that an address a peer relays never looks fresher than one a
    /// node heard directly. An address reporting itself (`address == source`) is not aged.
    pub time_penalty_secs: u64,
}

/// What [`AddressBook::mark_good`] did with an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoodOutcome {
    /// The book does not hold the address: no address and no table changed. The call still
    /// counts as a connection that worked, after which a failed attempt counts again.
    Unknown,
    /// The address left the new table for the tried table.
    MovedToTried,
    /// The address was in the tried table already.
    AlreadyTried,
    /// The address's slot in the tried table holds `occupant`, so the address stays in the
    /// new table. The book remembers it for [`AddressBook::resolve_collisions`], unless
    /// it already remembers as many as it holds.
    TriedSlotTaken { occupant: PeerAddress },
}

/// The tables [`AddressBook::select`] take an address from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectFrom {
    /// The new table alone. Its addresses are those the node heard of, and those that
    /// answered and have no slot of the tried table: one that waits for a slot, and one that
    /// gave its slot to another.
    NewTable,
    /// Either table, with equal chance when both hold addresses.
    EitherTable,
}

/// How an attempt to connect to an address ended, for [`AddressBook::mark_attempt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The address did not answer, which counts against it.
    Failed,
    /// The attempt says nothing of the address, such as one the node gave up for a reason
    /// of its own.
    Inconclusive,
}

/// The addresses a node knows, in the new and the tried table.
pub struct AddressBook {
    key: BookKey,
    policy: AddressPolicy,
    entries: HashMap<PeerAddress, Entry>,
    /// The new table: [`NUM_NEW_BUCKETS`] buckets of [`BUCKET_SLOTS`] slots, bucket after
    /// bucket.
    new_slots: Vec<Option<PeerAddress>>,
    /// The tried table: [`NUM_TRIED_BUCKETS`] buckets of [`BUCKET_SLOTS`] slots, bucket after
    /// bucket.
    tried_slots: Vec<Option<PeerAddress>>,
    num_tried: usize,
    /// When an address last counted as having answered: the last call of
    /// [`Self::mark_good`], for any address, or the last time
    /// [`Self::resolve_collisions`] gave a waiting address its slot. `None` before the first.
    /// A failed attempt counts once between two such times.
    last_good: Option<u64>,
    /// Addresses of the new table that a connection worked to and whose tried slot is taken:
    /// at most [`MAX_TRIED_COLLISIONS`], each once. One no longer waits when it leaves the new
    /// table, for the tried table or for good, or when [`Self::resolve_collisions`] finds that
    /// the occupant of its slot answered.
    tried_collisions: Vec<PeerAddress>,
}

impl AddressBook {
    /// The most bytes [`Self::encode`] gives: every slot of both tables holding an address
    /// of its own. A node reads no more of a stored book than this.
    pub const MAX_ENCODED_BYTES: usize = ENCODED_FRAME_BYTES + NUM_SLOTS * MAX_ENCODED_ENTRY_BYTES;

    /// An empty book that places addresses under `key` and takes those `policy` accepts.
    pub fn new(key: BookKey, policy: AddressPolicy) -> Self {
        Self {
            key,
            policy,
            entries: HashMap::new(),
            new_slots: vec![None; NUM_NEW_BUCKETS * BUCKET_SLOTS],
            tried_slots: vec![None; NUM_TRIED_BUCKETS * BUCKET_SLOTS],
            num_tried: 0,
            last_good: None,
            tried_collisions: Vec::new(),
        }
    }

    /// Addresses in the new table, each counted once however many buckets hold it.
    pub fn num_new(&self) -> usize {
        self.entries
            .len()
            .checked_sub(self.num_tried)
            .expect("every tried address has an entry")
    }

    /// Addresses in the tried table.
    pub const fn num_tried(&self) -> usize {
        self.num_tried
    }

    /// Addresses that wait for the occupant of a tried slot to be tested
    /// ([`Self::resolve_collisions`]).
    pub const fn num_waiting(&self) -> usize {
        self.tried_collisions.len()
    }

    pub fn contains(&self, address: PeerAddress) -> bool {
        self.entries.contains_key(&address)
    }

    /// Whether the book holds `address` and a connection to it was tried in the 10 minutes
    /// before `now`, whether or not it answered. [`Self::select`] takes such an address 100
    /// times less often but, in a book of few addresses, still takes it: as Bitcoin Core
    /// does in its first tries, a caller that fills a slot passes over it.
    pub fn was_tried_recently(&self, address: PeerAddress, now: u64) -> bool {
        self.entries
            .get(&address)
            .is_some_and(|entry| entry.was_tried_recently(now))
    }

    /// Records `report`, received at `now`. Returns whether the address took a slot of the new
    /// table: its first, or one more.
    ///
    /// `random` is a uniformly random number, which decides whether an address already in the
    /// table gets one more bucket: each bucket it holds halves the chance.
    ///
    /// A `last_seen` more than ten minutes ahead of `now` is not believed: the report counts
    /// as five days old, as in Bitcoin Core.
    ///
    /// The address takes no slot when the policy refuses it, when it is in the tried table,
    /// when it holds [`MAX_NEW_BUCKETS_PER_ADDRESS`] buckets, and when `last_seen`, before the
    /// penalty, is no later than the time the book holds. Nor does it when its slot holds
    /// another address, unless that one is terrible, or is in several buckets while this
    /// address is in none.
    pub fn add(&mut self, report: AddressReport, now: u64, random: u64) -> bool {
        let AddressReport {
            address,
            last_seen,
            source,
            time_penalty_secs,
        } = report;
        if !self.policy.accepts(address) {
            return false;
        }
        let time_penalty_secs = if address == source {
            0
        } else {
            time_penalty_secs
        };
        // Checked where it enters, so that no entry holds a time the node does not believe:
        // until the clock reaches a stored time, no honest report is later than it.
        let last_seen = if is_last_seen_believed(last_seen, now) {
            last_seen
        } else {
            now.saturating_sub(UNBELIEVED_REPORT_AGE_SECS)
        };
        // A report older than the penalty is as old as a time can be.
        let aged_last_seen = last_seen.saturating_sub(time_penalty_secs);
        let num_buckets_held = match self.entries.get_mut(&address) {
            Some(entry) => {
                // The stored time follows the reports in steps, an hour for an address
                // reported as seen today and a day for an older one. A time ahead of the
                // clock is seen today.
                let update_interval_secs = if now.saturating_sub(last_seen) < DAY_SECS {
                    HOUR_SECS
                } else {
                    DAY_SECS
                };
                // A step that reaches before the epoch moves no stored time.
                if entry.last_seen < aged_last_seen.saturating_sub(update_interval_secs) {
                    entry.last_seen = aged_last_seen;
                }
                // On the time as reported, before the penalty, as in Bitcoin Core: a relayed
                // report still as late as the stored time is one more source of the address.
                if last_seen <= entry.last_seen {
                    return false;
                }
                let Placement::New { slot_indexes } = &entry.placement else {
                    return false;
                };
                let num_buckets_held = slot_indexes.len();
                if num_buckets_held == MAX_NEW_BUCKETS_PER_ADDRESS
                    || !random.is_multiple_of(1 << num_buckets_held)
                {
                    return false;
                }
                num_buckets_held
            }
            None => 0,
        };
        let slot_index = self.new_slot_index(address, self.policy.group(source));
        match self.new_slots[slot_index] {
            Some(occupant) if occupant == address => return false,
            Some(occupant) => {
                let occupant_entry = self.entry(occupant);
                // An address with other buckets gives one up to an address with none.
                let gives_way = occupant_entry.is_terrible(now)
                    || (occupant_entry.num_new_buckets() > 1 && num_buckets_held == 0);
                if !gives_way {
                    return false;
                }
                self.clear_new_slot(slot_index);
            }
            None => {}
        }
        self.new_slots[slot_index] = Some(address);
        self.entries
            .entry(address)
            .or_insert(Entry {
                source,
                last_seen: aged_last_seen,
                last_try: None,
                last_counted_attempt: None,
                last_success: None,
                num_attempts: 0,
                placement: Placement::New {
                    slot_indexes: Vec::new(),
                },
            })
            .push_new_slot(slot_index);
        true
    }

    /// Records that a connection to `address` worked at `now`: its failed attempts are
    /// forgotten, and it moves to the tried table if its slot there is free. If the slot is
    /// taken the occupant stays until it is tested (see [`Self::resolve_collisions`]).
    pub fn mark_good(&mut self, address: PeerAddress, now: u64) -> GoodOutcome {
        self.last_good = Some(now);
        let Some(entry) = self.entries.get_mut(&address) else {
            return GoodOutcome::Unknown;
        };
        entry.record_success(now);
        if entry.placement == Placement::Tried {
            return GoodOutcome::AlreadyTried;
        }
        let tried_slot_index = self.tried_slot_index(address);
        if let Some(occupant) = self.tried_slots[tried_slot_index] {
            if self.tried_collisions.len() < MAX_TRIED_COLLISIONS
                && !self.tried_collisions.contains(&address)
            {
                self.tried_collisions.push(address);
            }
            return GoodOutcome::TriedSlotTaken { occupant };
        }
        self.move_to_tried(address);
        GoodOutcome::MovedToTried
    }

    /// Records that the node tried to connect to `address` at `now`. An attempt that
    /// [`AttemptOutcome::Failed`] counts against the address, unless one already counted
    /// since an address last counted as having answered ([`Self::mark_good`], or a waiting
    /// address given its slot by [`Self::resolve_collisions`]): a node that is offline fails
    /// every dial, which says nothing of the addresses. "Since" compares seconds, and the
    /// second of that answer is part of it: an attempt counted in that second stands for the
    /// later ones. An address the book does not hold is
    /// ignored.
    pub fn mark_attempt(&mut self, address: PeerAddress, outcome: AttemptOutcome, now: u64) {
        let last_good = self.last_good;
        let Some(entry) = self.entries.get_mut(&address) else {
            return;
        };
        entry.last_try = Some(now);
        let counted_since_last_good = match (entry.last_counted_attempt, last_good) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(last_counted_attempt), Some(last_good)) => last_counted_attempt >= last_good,
        };
        if outcome == AttemptOutcome::Failed && !counted_since_last_good {
            entry.last_counted_attempt = Some(now);
            entry.num_attempts = entry
                .num_attempts
                .checked_add(1)
                .expect("at most 2^31 when loaded, and a node counts far fewer than 2^31 more");
        }
    }

    /// An address to dial, from the tables `from` names. `None` if they hold no address.
    ///
    /// Within the table, every bucket that holds an address is as likely to be drawn as
    /// another, whatever it holds. An address met is taken with a chance that a try in the
    /// last ten minutes divides by 100 and each failed attempt, up to 8, multiplies by 0.66,
    /// so the addresses taken are not spread as evenly as the draws. `random` gives uniformly
    /// random numbers; the selection takes a bounded number of them.
    pub fn select(
        &self,
        from: SelectFrom,
        now: u64,
        random: &mut impl FnMut() -> u64,
    ) -> Option<PeerAddress> {
        let num_new = self.num_new();
        let from_tried = match from {
            SelectFrom::NewTable => false,
            SelectFrom::EitherTable => {
                self.num_tried > 0 && (num_new == 0 || random().is_multiple_of(2))
            }
        };
        let table = if from_tried {
            &self.tried_slots
        } else {
            &self.new_slots
        };
        let occupied_buckets: Vec<&[Option<PeerAddress>; BUCKET_SLOTS]> = table
            .as_chunks()
            .0
            .iter()
            .filter(|bucket| bucket.iter().any(Option::is_some))
            .collect();
        if occupied_buckets.is_empty() {
            return None;
        }
        // Each address passed over makes the next one likelier to be taken, by a fifth, so
        // that a book of unlikely addresses still gives one.
        let mut chance_factor = CHANCE_ONE;
        loop {
            let bucket = occupied_buckets[pick(random(), occupied_buckets.len())];
            let first_slot = pick(random(), BUCKET_SLOTS);
            let address = (0..BUCKET_SLOTS)
                .find_map(|offset| {
                    let slot = first_slot
                        .checked_add(offset)
                        .expect("a slot and an offset are each below 64");
                    bucket[slot % BUCKET_SLOTS]
                })
                .expect("the bucket is one of those that hold an address");
            let chance = chance_factor
                .checked_mul(self.entry(address).selection_chance(now))
                .expect("a factor below 2^43 times a chance of at most 2^30");
            // The 30 high bits of the number, in the units of the product of two chances.
            let draw = u128::from(random() >> 34) << 30;
            if draw < chance {
                return Some(address);
            }
            chance_factor = chance_factor
                .checked_mul(6)
                .expect("the factor stays below 2^43: every draw is below a larger one")
                / 5;
        }
    }

    /// The addresses to tell a peer that asks for some (Core's `GetAddr_`): a uniformly
    /// random choice among the addresses of both tables, each with its stored last-seen
    /// time, of at most `max_addresses` and at most the share of the book its policy allows
    /// ([`AddressPolicy::max_shared_percent`], of every address the book holds, rounded
    /// down). A terrible address is left out. Takes at most one number of `random` for each
    /// address the book holds.
    pub fn addresses_to_share(
        &self,
        max_addresses: usize,
        now: u64,
        random: &mut impl FnMut() -> u64,
    ) -> Vec<SeenAddress> {
        // Each address once, in the order of the tables: an address of several new buckets
        // is taken at the first slot it was given.
        let mut candidates: Vec<PeerAddress> = self
            .new_slots
            .iter()
            .enumerate()
            .filter_map(|(slot_index, slot)| {
                let address = (*slot)?;
                match &self.entry(address).placement {
                    Placement::New { slot_indexes } => {
                        (slot_indexes.first() == Some(&slot_index)).then_some(address)
                    }
                    Placement::Tried => None,
                }
            })
            .chain(self.tried_slots.iter().flatten().copied())
            .collect();
        let max_shared = candidates
            .len()
            .checked_mul(self.policy.max_shared_percent())
            .expect("the slots of both tables times a percentage")
            / 100;
        let num_to_share = max_addresses.min(max_shared);
        let mut shared_addresses = Vec::with_capacity(num_to_share);
        // A shuffle that stops when it has given enough: each position takes one of the
        // addresses not yet taken, with equal chance.
        for position in 0..candidates.len() {
            if shared_addresses.len() == num_to_share {
                break;
            }
            let num_not_taken = candidates
                .len()
                .checked_sub(position)
                .expect("a position is below the number of candidates");
            let chosen = position
                .checked_add(pick(random(), num_not_taken))
                .expect("an index below the number of candidates");
            candidates.swap(position, chosen);
            let address = candidates[position];
            let entry = self.entry(address);
            if !entry.is_terrible(now) {
                shared_addresses.push(SeenAddress {
                    address,
                    last_seen: entry.last_seen,
                });
            }
        }
        shared_addresses
    }

    /// The peers, of those numbered `peer_numbers`, to forward `address` to at `now` (Core's
    /// `RelayAddress`): the [`NUM_FORWARD_PEERS`] the book's key ranks highest for the address,
    /// or all of them if they are no more, highest first. The ranks hold for a day, so that a
    /// node that hears of an address many times in one tells the same peers, and an address
    /// spreads no faster for being repeated. No peers for an address the book's policy refuses. A
    /// peer's number is one its connection keeps.
    pub fn peers_to_forward_to(
        &self,
        address: PeerAddress,
        now: u64,
        peer_numbers: impl IntoIterator<Item = u64>,
    ) -> Vec<u64> {
        if !self.policy.accepts(address) {
            return Vec::new();
        }
        let day = self.forwarding_day(address, now);
        let mut ranked_peers: Vec<(u64, u64)> = peer_numbers
            .into_iter()
            .map(|peer_number| {
                let rank = self.keyed_hash(FORWARD_RANK_TAG, |preimage| {
                    address.encode_to(preimage);
                    day.encode_to(preimage);
                    peer_number.encode_to(preimage);
                });
                (rank, peer_number)
            })
            .collect();
        ranked_peers.sort_unstable_by(|left, right| right.cmp(left));
        ranked_peers.truncate(NUM_FORWARD_PEERS);
        ranked_peers
            .into_iter()
            .map(|(_, peer_number)| peer_number)
            .collect()
    }

    /// The day of `now` as the forwarding of `address` counts days: from the second of the
    /// day at which the address's day starts.
    fn forwarding_day(&self, address: PeerAddress, now: u64) -> u64 {
        let has_day_started_today =
            u64::from(now % DAY_SECS >= self.forwarding_day_start_secs(address));
        (now / DAY_SECS)
            .checked_add(has_day_started_today)
            .expect("a count of days in a u64 of seconds, and one more")
    }

    /// The second of the day, below [`DAY_SECS`], at which the forwarding day of `address`
    /// starts. The book's key gives each address its own, so that the peers of every address
    /// do not change at once (Core adds the address's hash to the time).
    fn forwarding_day_start_secs(&self, address: PeerAddress) -> u64 {
        self.keyed_hash(FORWARD_DAY_TAG, |preimage| {
            address.encode_to(preimage);
        }) % DAY_SECS
    }

    /// The place of the network group of `address` in an order of the groups that the book's
    /// key decides, so that no peer can compute it: equal for two addresses of one group. A
    /// node protects from eviction the 4 inbound connections whose groups place highest
    /// (Core's `nKeyedNetGroup`).
    pub fn group_place(&self, address: PeerAddress) -> u64 {
        let group = self.policy.group(address);
        self.keyed_hash(GROUP_PLACE_TAG, |preimage| group.encode_to(preimage))
    }

    /// The occupant of a tried slot that an address of the new table waits for, for the node
    /// to dial as a test, or `None` if no address waits. `random` chooses among those that
    /// wait.
    pub fn select_tried_collision(&self, random: u64) -> Option<PeerAddress> {
        if self.tried_collisions.is_empty() {
            return None;
        }
        let candidate = self.tried_collisions[pick(random, self.tried_collisions.len())];
        let occupant = self.tried_slots[self.tried_slot_index(candidate)]
            .expect("no address leaves a tried slot but to the one that waited for it");
        Some(occupant)
    }

    /// The occupants of the tried slots that addresses of the new table wait for, one for
    /// each address that waits.
    pub fn awaited_occupants(&self) -> impl Iterator<Item = PeerAddress> + '_ {
        self.tried_collisions.iter().map(|candidate| {
            self.tried_slots[self.tried_slot_index(*candidate)]
                .expect("no address leaves a tried slot but to the one that waited for it")
        })
    }

    /// Settles the addresses that wait for a tried slot, at `now`, by the first of these that
    /// holds:
    ///
    /// 1. The occupant answered within the last 4 hours: it keeps the slot, and the address
    ///    stays in the new table and no longer waits.
    /// 2. A try of the occupant failed no earlier than the address's own last answer, and
    ///    counted against the occupant ([`Self::mark_attempt`]): the address takes the slot.
    ///    A try that was [`AttemptOutcome::Inconclusive`] is no test. A failed one that came
    ///    before that answer counts against the occupant and is no test either.
    /// 3. Otherwise no try tested the occupant since the address answered: the address takes
    ///    the slot untested once its own last answer, which a renewed connection to it moves,
    ///    is over 40 minutes old, and waits until then.
    ///
    /// An address that takes a slot counts as having answered at `now`, as in Bitcoin Core:
    /// another address that waits for the same slot then finds an occupant that answered, and
    /// by rule 1 no longer waits.
    pub fn resolve_collisions(&mut self, now: u64) {
        for candidate in mem::take(&mut self.tried_collisions) {
            // An address settled earlier in this pass may have sent an occupant back to the
            // slot the candidate held in the new table: the book forgot the candidate.
            let Some(candidate_entry) = self.entries.get(&candidate) else {
                continue;
            };
            let candidate_last_success = candidate_entry
                .last_success
                .expect("an address that waits for a tried slot answered");
            let occupant = self.tried_slots[self.tried_slot_index(candidate)]
                .expect("no address leaves a tried slot but to the one that waited for it");
            let occupant_entry = self.entry(occupant);
            let occupant_last_success = occupant_entry
                .last_success
                .expect("an address in the tried table answered");
            if secs_since(occupant_last_success, now) < REPLACEMENT_SECS {
                continue;
            }
            // The test is a failed try that counted against the occupant, no earlier than
            // the candidate's last answer. A try the node gave up on for its own reasons says
            // nothing of the occupant. A failure from before the candidate answered counts
            // against the occupant and is still no test: it may be the first of a time the
            // node was offline. After a counted failure, a later one counts only once an
            // address answered again, so the last counted one is the one to look at.
            let occupant_failed_its_test = occupant_entry
                .last_counted_attempt
                .is_some_and(|failed| failed >= candidate_last_success);
            if occupant_failed_its_test
                || secs_since(candidate_last_success, now) > TEST_WINDOW_SECS
            {
                self.replace_in_tried(candidate, now);
            } else {
                self.tried_collisions.push(candidate);
            }
        }
    }

    /// The book as bytes, for a node to store and to load with [`Self::decode`] when it
    /// starts again. The bytes begin with the book's key, so they are as secret as the key
    /// and are wiped when dropped.
    ///
    /// After the key come the time an address last counted as having answered, the addresses
    /// in ascending order, each with what the book knows of it and its table (for the new
    /// table its slots, in ascending order), and the addresses that wait for a tried slot, in
    /// the order the book holds them. A tried slot is not written: the key gives it.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        // Room for everything, so that the key is never moved to a larger buffer that would
        // leave it behind unwiped.
        let capacity = self
            .entries
            .len()
            .checked_mul(MAX_ENCODED_ENTRY_BYTES)
            .and_then(|entries_bytes| entries_bytes.checked_add(ENCODED_FRAME_BYTES))
            .expect("at most 81,920 addresses of at most 114 bytes each");
        let mut out = Zeroizing::new(Vec::with_capacity(capacity));
        out.extend_from_slice(self.key.as_bytes());
        encode_option(self.last_good.as_ref(), &mut out);
        let mut addresses: Vec<PeerAddress> = self.entries.keys().copied().collect();
        addresses.sort_unstable();
        encode_len(addresses.len(), &mut out);
        for address in addresses {
            let Entry {
                source,
                last_seen,
                last_try,
                last_counted_attempt,
                last_success,
                num_attempts,
                placement,
            } = self.entry(address);
            address.encode_to(&mut out);
            source.encode_to(&mut out);
            last_seen.encode_to(&mut out);
            encode_option(last_try.as_ref(), &mut out);
            encode_option(last_counted_attempt.as_ref(), &mut out);
            encode_option(last_success.as_ref(), &mut out);
            num_attempts.encode_to(&mut out);
            match placement {
                Placement::Tried => out.push(TRIED_TABLE_TAG),
                Placement::New { slot_indexes } => {
                    out.push(NEW_TABLE_TAG);
                    let mut slot_indexes = slot_indexes.clone();
                    slot_indexes.sort_unstable();
                    encode_len(slot_indexes.len(), &mut out);
                    for slot_index in slot_indexes {
                        u32::try_from(slot_index)
                            .expect("a slot index is below 2^16")
                            .encode_to(&mut out);
                    }
                }
            }
        }
        encode_len(self.tried_collisions.len(), &mut out);
        for waiting in &self.tried_collisions {
            waiting.encode_to(&mut out);
        }
        debug_assert!(out.len() <= capacity);
        out
    }

    /// The book that [`Self::encode`] wrote as `bytes`, for a network of `policy`, which must
    /// be the policy of the book that was encoded: it decides the slot of a tried address.
    ///
    /// Refused unless the bytes are what a book of `policy` could encode to: every address is
    /// one the policy takes, the addresses ascend, a tried address answered at least once
    /// and its slot is its alone, an address of the new table holds one to eight slots, in
    /// ascending order, one a bucket and none shared, each the slot the key gives the
    /// address in its bucket, and an address that waits for a tried slot is in the new
    /// table, answered at least once and waits once, for a slot that is taken. What the book
    /// knows of an address agrees with itself: one that answered was tried, one with a
    /// counted attempt was tried and has the time of the last, and the book has the time an
    /// address last answered if any did. Which buckets of the new table an address is in is
    /// not checked: each depends on the peer that reported the address when it took that
    /// slot, and the book keeps only the first.
    pub fn decode(bytes: &[u8], policy: AddressPolicy) -> Result<Self, DecodeError> {
        let invalid = |reason| DecodeError::Invalid {
            type_name: BOOK_NAME,
            reason,
        };
        let mut reader = Reader::new(bytes);
        let key_bytes = Zeroizing::new(reader.take_array::<{ BookKey::BYTES }>()?);
        let mut book = Self::new(BookKey::new(*key_bytes), policy);
        book.last_good = decode_option(&mut reader, "AddressBook.last_good")?;
        let num_entries = reader.read_len("AddressBook.entries", NUM_SLOTS)?;
        let mut previous_address = None;
        for _ in 0..num_entries {
            let address = PeerAddress::decode_from(&mut reader)?;
            if previous_address.is_some_and(|previous| previous >= address) {
                return Err(invalid("the addresses do not ascend"));
            }
            previous_address = Some(address);
            if !policy.accepts(address) {
                return Err(invalid("an address the policy refuses"));
            }
            let source = PeerAddress::decode_from(&mut reader)?;
            let last_seen = reader.read_u64()?;
            let last_try = decode_option(&mut reader, "AddressBook.last_try")?;
            let last_counted_attempt =
                decode_option(&mut reader, "AddressBook.last_counted_attempt")?;
            let last_success: Option<u64> = decode_option(&mut reader, "AddressBook.last_success")?;
            let num_attempts = reader.read_u32()?;
            if num_attempts > MAX_STORED_ATTEMPTS {
                return Err(invalid("more attempts than a book counts"));
            }
            if last_try.is_none() && (last_success.is_some() || last_counted_attempt.is_some()) {
                return Err(invalid(
                    "an address that answered or failed was never tried",
                ));
            }
            if num_attempts > 0 && last_counted_attempt.is_none() {
                return Err(invalid("counted attempts without the time of the last"));
            }
            if last_success.is_some() && book.last_good.is_none() {
                return Err(invalid(
                    "an address answered and the book has no time one did",
                ));
            }
            let placement = match reader.read_u8()? {
                TRIED_TABLE_TAG => {
                    if last_success.is_none() {
                        return Err(invalid("a tried address that never answered"));
                    }
                    let slot_index = book.tried_slot_index(address);
                    let slot = &mut book.tried_slots[slot_index];
                    if slot.is_some() {
                        return Err(invalid("two addresses in one tried slot"));
                    }
                    *slot = Some(address);
                    book.num_tried = book
                        .num_tried
                        .checked_add(1)
                        .expect("the tried table has 2^14 slots");
                    Placement::Tried
                }
                NEW_TABLE_TAG => {
                    let num_slots =
                        reader.read_len("AddressBook.new_slots", MAX_NEW_BUCKETS_PER_ADDRESS)?;
                    if num_slots == 0 {
                        return Err(DecodeError::Empty {
                            type_name: "AddressBook.new_slots",
                        });
                    }
                    let mut slot_indexes = Vec::with_capacity(num_slots);
                    let mut previous_bucket = None;
                    for _ in 0..num_slots {
                        let slot_index = usize::try_from(reader.read_u32()?)
                            .ok()
                            .filter(|slot_index| *slot_index < book.new_slots.len())
                            .ok_or_else(|| invalid("a slot past the new table"))?;
                        // Ascending slots, one a bucket: ascending buckets.
                        let bucket = slot_index / BUCKET_SLOTS;
                        if previous_bucket.is_some_and(|previous| previous >= bucket) {
                            return Err(invalid("the buckets of an address do not ascend"));
                        }
                        previous_bucket = Some(bucket);
                        if book.slot_index(NEW_SLOT_TAG, to_u64(bucket), address) != slot_index {
                            return Err(invalid("not the slot of the address in its bucket"));
                        }
                        let slot = &mut book.new_slots[slot_index];
                        if slot.is_some() {
                            return Err(invalid("two addresses in one new slot"));
                        }
                        *slot = Some(address);
                        slot_indexes.push(slot_index);
                    }
                    Placement::New { slot_indexes }
                }
                tag => {
                    return Err(DecodeError::UnknownTag {
                        type_name: "AddressBook.table",
                        tag,
                    });
                }
            };
            book.entries.insert(
                address,
                Entry {
                    source,
                    last_seen,
                    last_try,
                    last_counted_attempt,
                    last_success,
                    num_attempts,
                    placement,
                },
            );
        }
        let num_waiting = reader.read_len("AddressBook.tried_collisions", MAX_TRIED_COLLISIONS)?;
        for _ in 0..num_waiting {
            let waiting_address = PeerAddress::decode_from(&mut reader)?;
            let is_answered_and_new = book.entries.get(&waiting_address).is_some_and(|entry| {
                entry.last_success.is_some() && entry.placement != Placement::Tried
            });
            if !is_answered_and_new {
                return Err(invalid(
                    "an address that waits for a tried slot is not in the new table or never answered",
                ));
            }
            if book.tried_slots[book.tried_slot_index(waiting_address)].is_none() {
                return Err(invalid("an address waits for a tried slot that is free"));
            }
            if book.tried_collisions.contains(&waiting_address) {
                return Err(invalid("an address waits twice for a tried slot"));
            }
            book.tried_collisions.push(waiting_address);
        }
        reader.finish()?;
        Ok(book)
    }

    /// Moves `address`, which waited for its slot of the tried table, into it at `now`.
    fn replace_in_tried(&mut self, address: PeerAddress, now: u64) {
        self.last_good = Some(now);
        self.entries
            .get_mut(&address)
            .expect("the caller found the address in the book")
            .record_success(now);
        self.move_to_tried(address);
    }

    /// Moves `address` from the new table to its slot of the tried table. An occupant of that
    /// slot goes back to the new table, to the slot its first source gives it, whose own
    /// occupant gives way.
    fn move_to_tried(&mut self, address: PeerAddress) {
        let tried_slot_index = self.tried_slot_index(address);
        let entry = self
            .entries
            .get_mut(&address)
            .expect("the caller found the address in the book");
        let Placement::New { slot_indexes } = mem::replace(&mut entry.placement, Placement::Tried)
        else {
            unreachable!("the caller found the address in the new table");
        };
        for slot_index in slot_indexes {
            self.new_slots[slot_index] = None;
        }
        if let Some(occupant) = self.tried_slots[tried_slot_index] {
            let new_slot_index =
                self.new_slot_index(occupant, self.policy.group(self.entry(occupant).source));
            self.clear_new_slot(new_slot_index);
            self.new_slots[new_slot_index] = Some(occupant);
            self.entries
                .get_mut(&occupant)
                .expect("an address in a slot has an entry")
                .placement = Placement::New {
                slot_indexes: vec![new_slot_index],
            };
            self.num_tried = self
                .num_tried
                .checked_sub(1)
                .expect("an occupant of the tried table is counted");
        }
        self.tried_slots[tried_slot_index] = Some(address);
        self.num_tried = self
            .num_tried
            .checked_add(1)
            .expect("the tried table has 2^14 slots");
    }

    /// The entry of an address found in a slot or among those that wait for one.
    fn entry(&self, address: PeerAddress) -> &Entry {
        self.entries
            .get(&address)
            .expect("an address the book places has an entry")
    }

    /// Empties a slot of the new table, and forgets its address if that was its last slot.
    fn clear_new_slot(&mut self, slot_index: usize) {
        let Some(occupant) = self.new_slots[slot_index].take() else {
            return;
        };
        let entry = self
            .entries
            .get_mut(&occupant)
            .expect("an address in a slot has an entry");
        let Placement::New { slot_indexes } = &mut entry.placement else {
            unreachable!("an address in the new table is placed in it");
        };
        slot_indexes.retain(|held| *held != slot_index);
        if slot_indexes.is_empty() {
            self.entries.remove(&occupant);
            self.tried_collisions.retain(|waiting| *waiting != occupant);
        }
    }

    /// The index in [`Self::new_slots`] of the slot `address` takes when a peer of
    /// `source_group` reports it.
    fn new_slot_index(&self, address: PeerAddress, source_group: NetGroup) -> usize {
        let of_groups = self.keyed_hash(NEW_BUCKET_OF_GROUPS_TAG, |preimage| {
            self.policy.group(address).encode_to(preimage);
            source_group.encode_to(preimage);
        });
        let bucket = self.keyed_hash(NEW_BUCKET_TAG, |preimage| {
            source_group.encode_to(preimage);
            (of_groups % NEW_BUCKETS_PER_SOURCE_GROUP).encode_to(preimage);
        }) % to_u64(NUM_NEW_BUCKETS);
        self.slot_index(NEW_SLOT_TAG, bucket, address)
    }

    /// The index in [`Self::tried_slots`] of the slot of `address`.
    fn tried_slot_index(&self, address: PeerAddress) -> usize {
        let of_address = self.keyed_hash(TRIED_BUCKET_OF_ADDRESS_TAG, |preimage| {
            address.encode_to(preimage);
        });
        let bucket = self.keyed_hash(TRIED_BUCKET_TAG, |preimage| {
            self.policy.group(address).encode_to(preimage);
            (of_address % TRIED_BUCKETS_PER_GROUP).encode_to(preimage);
        }) % to_u64(NUM_TRIED_BUCKETS);
        self.slot_index(TRIED_SLOT_TAG, bucket, address)
    }

    /// The index of the slot of `address` in bucket `bucket` of the table of `slot_tag`.
    fn slot_index(&self, slot_tag: DomainTag, bucket: u64, address: PeerAddress) -> usize {
        let slot = self.keyed_hash(slot_tag, |preimage| {
            bucket.encode_to(preimage);
            address.encode_to(preimage);
        }) % to_u64(BUCKET_SLOTS);
        let slot_index = bucket
            .checked_mul(to_u64(BUCKET_SLOTS))
            .and_then(|first_of_bucket| first_of_bucket.checked_add(slot))
            .expect("a bucket and a slot are below their counts, whose product is at most 2^16");
        usize::try_from(slot_index).expect("a slot index is below 2^16")
    }

    /// The first eight bytes, little-endian, of the hash under `domain` of the book's key
    /// followed by what `write_fields` writes. The key has a fixed length and every field an
    /// unambiguous encoding, so different fields give different preimages.
    fn keyed_hash(&self, domain: DomainTag, write_fields: impl FnOnce(&mut Vec<u8>)) -> u64 {
        // The preimage holds the key, so it is wiped, and it has room for every field, so the
        // key is never moved to a larger buffer that would leave it behind unwiped.
        let mut preimage = Zeroizing::new(Vec::with_capacity(MAX_PREIMAGE_BYTES));
        preimage.extend_from_slice(self.key.as_bytes());
        write_fields(&mut preimage);
        debug_assert!(preimage.len() <= MAX_PREIMAGE_BYTES);
        let digest = LedgerHasher::hash(domain, &preimage);
        let [b0, b1, b2, b3, b4, b5, b6, b7, ..] = digest.0;
        u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
    }
}

/// A count of this module as the integer a hash or a random number is reduced by.
fn to_u64(count: usize) -> u64 {
    u64::try_from(count).expect("a count of this module is at most the 81,920 slots of both tables")
}

/// The seconds from `then` to `now`. A clock that went back reads as no time passed: these
/// are local timers, which decide which address a node dials and keeps, and no state of the
/// chain.
const fn secs_since(then: u64, now: u64) -> u64 {
    now.saturating_sub(then)
}

/// One of `count` indexes, chosen by the uniformly random `random`. The bias of the
/// remainder is below 2^-47 for the counts of this module, all at most the 81,920 slots of
/// both tables.
fn pick(random: u64, count: usize) -> usize {
    usize::try_from(random % to_u64(count)).expect("a remainder below a `usize`")
}

/// Where the book holds an address.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Placement {
    /// In the new table, in these slots: at least one and at most
    /// [`MAX_NEW_BUCKETS_PER_ADDRESS`], each in another bucket.
    New { slot_indexes: Vec<usize> },
    /// In its one slot of the tried table.
    Tried,
}

/// What the book knows of one address.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    /// The peer that first reported the address.
    source: PeerAddress,
    /// The stored last-seen time: that of a report, or five days before it arrived if its
    /// time was not believed, less the time penalty. Later reports move it in steps of an
    /// hour or a day.
    last_seen: u64,
    /// When the node last tried to connect to it. `None`: never.
    last_try: Option<u64>,
    /// The last attempt that counted in `num_attempts`. `None`: none did.
    last_counted_attempt: Option<u64>,
    /// When a connection to it last worked. `None`: never.
    last_success: Option<u64>,
    /// Counted attempts since the last success.
    num_attempts: u32,
    placement: Placement,
}

impl Entry {
    /// Whether the address is not worth its slot: reported as seen at a time the node does
    /// not believe at `now` or not seen for more than [`HORIZON_SECS`], or
    /// tried too often without success. Never within [`RECENT_TRY_SECS`] of a try, so an
    /// address being dialed is not dropped.
    fn is_terrible(&self, now: u64) -> bool {
        if self
            .last_try
            .is_some_and(|last_try| now <= last_try.saturating_add(RECENT_TRY_SECS))
        {
            return false;
        }
        // An address seen ahead of the clock has age zero here; the first test refuses one
        // too far ahead.
        if !is_last_seen_believed(self.last_seen, now)
            || now.saturating_sub(self.last_seen) > HORIZON_SECS
        {
            return true;
        }
        match self.last_success {
            None => self.num_attempts >= MAX_ATTEMPTS_WITHOUT_SUCCESS,
            Some(last_success) => {
                now.saturating_sub(last_success) > MIN_FAIL_SECS
                    && self.num_attempts >= MAX_FAILURES
            }
        }
    }

    /// Records that the address answered at `now`: its failed attempts are forgotten. The
    /// last-seen time stays: an address a node is connected to would otherwise show in what
    /// the node tells its peers.
    const fn record_success(&mut self, now: u64) {
        self.last_success = Some(now);
        self.last_try = Some(now);
        self.num_attempts = 0;
    }

    /// Whether a connection to the address was tried in the [`RECENT_ATTEMPT_SECS`] before
    /// `now`.
    fn was_tried_recently(&self, now: u64) -> bool {
        self.last_try
            .is_some_and(|last_try| secs_since(last_try, now) < RECENT_ATTEMPT_SECS)
    }

    /// The chance that a selection that meets the address takes it, in units of 2^-30
    /// (Bitcoin Core's `GetChance`).
    fn selection_chance(&self, now: u64) -> u128 {
        let mut chance = CHANCE_ONE;
        if self.was_tried_recently(now) {
            chance /= 100;
        }
        for _ in 0..self.num_attempts.min(MAX_ATTEMPTS_THAT_LOWER_CHANCE) {
            chance = chance.checked_mul(66).expect("a chance is at most 2^30") / 100;
        }
        chance
    }

    /// The new buckets that hold the address: none for one in the tried table.
    fn num_new_buckets(&self) -> usize {
        match &self.placement {
            Placement::New { slot_indexes } => slot_indexes.len(),
            Placement::Tried => 0,
        }
    }

    fn push_new_slot(&mut self, slot_index: usize) {
        let Placement::New { slot_indexes } = &mut self.placement else {
            unreachable!("only an address in the new table takes a slot of it");
        };
        slot_indexes.push(slot_index);
    }
}

#[cfg(test)]
#[path = "address_book_test.rs"]
mod address_book_test;

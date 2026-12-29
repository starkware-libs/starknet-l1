//! Finality windows (design §4.10): the blocks a node decided never to leave, and the rules
//! that decide them from the times its headers arrived.
//!
//! The node handles one window at a time. `B` is the last decided block and `F` is `B` with
//! the synced headers held on top of it through synced headers alone. A *child of `F`* is a
//! live header whose parent is in `F`. With `a` the time the first child of `F` arrived, the
//! window starts at `s = a + D`, pins at `m = s + L` and ends at `e = m + L`. A window that
//! starts with no child of `F` whose block the node validated halts the windows.
//!
//! A node that was stopped did not hear what competed with its blocks meanwhile. So at a start
//! the headers above the last final block become synced ones, and the pins that were pending
//! are dropped. Their blocks stay decided, and are final or locked with the block the next
//! window pins, which only a block heard live after the start opens: that window counts every
//! chain from the last final block. A halted node opens no window, so there they stay pending,
//! or locked if a block was locked before.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

use starknet_pq_pow::work::Work;

use crate::chain::ChainIndex;
use crate::hash::BlockHash;
use crate::storage::{ArrivalSource, BlockStatus, StoredHeader};
use crate::units::Height;

/// The most seconds either length of a window may be: about 136 years, which keeps a
/// window's times within `u64` on any clock in seconds since the Unix epoch.
pub(crate) const MAX_WINDOW_SECS: u64 = 1 << 32;

/// The lengths of a finality window (design §4.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FinalityParams {
    delay_secs: u64,
    half_window_secs: u64,
}

/// Why a pair of window lengths is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalityParamsError {
    /// A window whose two halves take no time decides before a competing header can arrive.
    ZeroHalfWindow,
    /// A length above 2^32 seconds.
    TooLong,
}

impl FinalityParams {
    /// `delay_secs` is `D`, from the arrival of the first child to the start of the window;
    /// `half_window_secs` is `L`, from the start to the pin and from the pin to the end. It
    /// must be more than twice `d`, the time within which a header one node holds reaches
    /// every node, and a chain one node validated is validated by every node on which it has
    /// at least the work of the current chain (design §4.10).
    ///
    /// # Errors
    ///
    /// `half_window_secs` is zero, or either length is above 2^32 seconds.
    pub const fn new(delay_secs: u64, half_window_secs: u64) -> Result<Self, FinalityParamsError> {
        if half_window_secs == 0 {
            return Err(FinalityParamsError::ZeroHalfWindow);
        }
        if delay_secs > MAX_WINDOW_SECS || half_window_secs > MAX_WINDOW_SECS {
            return Err(FinalityParamsError::TooLong);
        }
        Ok(Self {
            delay_secs,
            half_window_secs,
        })
    }

    /// The time finality takes: `D + 2L`, from the arrival of a block's header to the end of
    /// the window that decides it, when each window opens on time.
    pub const fn secs_to_final(self) -> u64 {
        self.half_window_secs
            .checked_mul(2)
            .expect("a length is at most 2^32 seconds")
            .checked_add(self.delay_secs)
            .expect("three lengths of at most 2^32 seconds")
    }

    /// `s`: when the window starts whose first child of `F` arrived at `first_child_secs`.
    fn start_secs(self, first_child_secs: u64) -> u64 {
        first_child_secs
            .checked_add(self.delay_secs)
            .expect("a clock in seconds since the Unix epoch leaves room for a window")
    }

    /// `m`: when the window that starts at `start_secs` pins.
    fn pin_secs(self, start_secs: u64) -> u64 {
        start_secs
            .checked_add(self.half_window_secs)
            .expect("a clock in seconds since the Unix epoch leaves room for a window")
    }

    /// `e`: when the window that starts at `start_secs` ends.
    fn end_secs(self, start_secs: u64) -> u64 {
        self.pin_secs(self.pin_secs(start_secs))
    }
}

/// A pinned block whose window has not ended: it is pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPin {
    /// The block the window counts the chains against `pinned` from: `B` when it pinned if a
    /// pin was pending then, and the last final block if none was. With no pin pending the
    /// last final block is `B`, except in two cases: after a start that dropped the pins up
    /// to `B`, and once a block is locked, where no root is read.
    pub root: BlockHash,
    /// The block the window pinned.
    pub pinned: BlockHash,
    /// `s`, in seconds since the Unix epoch.
    pub start_secs: u64,
}

/// Why a window left its block locked (design §4.10 step 2). It is what this node saw: another
/// node can have locked the same block for another reason, or made it final.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockReason {
    /// The block the node stood on at the pin was not the candidate: `candidate` had the most
    /// validated work at the window's start.
    PinnedIsNotCandidate { candidate: BlockHash },
    /// No child the node had validated at the window's start is held as valid any more, so
    /// there is no candidate: the one the window started on was found invalid since.
    NoValidatedCandidate,
    /// At the window's end the chain on `rival`, another child of the window's root, had by
    /// the headers held as much work as the node had validated on the candidate at the start.
    RivalWork { rival: BlockHash },
    /// As `RivalWork`, for a chain of synced headers on the window's root with no live one.
    SyncedRivalWork,
}

/// The pinned block of the first window that locked, and why it locked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstLock {
    pub block: BlockHash,
    pub reason: LockReason,
}

/// What a node's finality windows decided, as stored: the row `finality` of table
/// `chain_meta` (design §5.1). The decided blocks are on the current chain, and the node
/// follows no chain that leaves the last of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalityState {
    /// `B`, the last decided block: pending, locked or final.
    pub decided: BlockHash,
    /// The highest final block. Every block of the current chain up to it is final.
    pub last_final: BlockHash,
    /// The pinned block of the first window that locked, if one did. From then on no block
    /// becomes final: every decided block above the last final one is locked, but for the
    /// pending ones. That holds of the blocks below this one, which its window decided with
    /// it, and of the blocks whose pins a start dropped after it locked (design §4.10 step
    /// 5).
    pub first_locked: Option<FirstLock>,
    /// The pending pins, lowest first. A start of a node with finality windows drops them.
    /// While it is empty and no block is locked, the decided blocks above the last final one
    /// are pending all the same: the next window that pins decides them too.
    pub pending_pins: VecDeque<PendingPin>,
    /// `s` of the window of `decided`, if the node had validated no child of `F` by then: the
    /// windows are halted. Nothing more is pinned, until a person looks into it.
    pub halted_start_secs: Option<u64>,
}

impl FinalityState {
    /// The state of a node that decided nothing: genesis is final.
    pub fn at_genesis(genesis: BlockHash) -> Self {
        Self {
            decided: genesis,
            last_final: genesis,
            first_locked: None,
            pending_pins: VecDeque::new(),
            halted_start_secs: None,
        }
    }
}

/// The most windows one call of [`Finality::advance`] decides. A node whose process was
/// suspended has as many to decide as ended meanwhile, and each decision walks the headers
/// held on top of its window's root: the rest wait for the next call. A decision made late is
/// made with the window's own times, so it is the same.
pub(crate) const MAX_DECISIONS_PER_ADVANCE: usize = 32;

/// A node's finality windows: what they decided and the one that is open.
#[derive(Debug)]
pub(crate) struct Finality {
    params: FinalityParams,
    state: FinalityState,
    /// `a` of the open window: the least arrival time of a child of `F`. `None` while `F` has
    /// no child. Not stored: the headers' arrivals give it back.
    first_child_secs: Option<u64>,
    /// `F` of the open window but for the decided block: the synced headers held on top of
    /// it through synced headers alone. A header stored on one of them, or on the decided
    /// block, is in `F` or a child of `F` by its own arrival, with no walk down to the
    /// decided block. Not stored: the headers' arrivals give it back.
    synced_in_f: HashSet<BlockHash>,
    /// The block of the current chain up to which the last look found no live block above the
    /// decided one, so the next look starts above it.
    no_live_block_through: Option<(Height, BlockHash)>,
    /// `s` of the open window once it was found to start with a validated child of `F`, so
    /// the children are looked through once a window.
    started_with_a_valid_child_at: Option<u64>,
}

impl Finality {
    /// The windows of a node that starts from `state`, on the headers `chain` holds. The caller
    /// dropped the pending pins of a stored state, and made the headers above its last final
    /// block synced ([`ChainIndex::make_synced_above`]).
    pub(crate) fn new(params: FinalityParams, state: FinalityState, chain: &ChainIndex) -> Self {
        let (synced_in_f, first_child_secs) = f_and_least_child_arrival_secs(chain, state.decided);
        Self {
            params,
            state,
            first_child_secs,
            synced_in_f,
            no_live_block_through: None,
            started_with_a_valid_child_at: None,
        }
    }

    pub(crate) fn state(&self) -> &FinalityState {
        &self.state
    }

    /// Takes note of `block_hash`, a header `chain` just began to hold, whose parent's header
    /// it was told of before. A synced header on `F` joins `F`. A live one is a child of `F`
    /// and opens the window, at the least arrival time of them. A child that arrives later
    /// can have an earlier time, since the clock a node is given can step back, and a start
    /// finds the least ([`f_and_least_child_arrival_secs`]). It walks nothing.
    pub(crate) fn header_stored(&mut self, chain: &ChainIndex, block_hash: BlockHash) {
        let stored = chain
            .get(block_hash)
            .expect("the caller put the header in the chain index first");
        let parent_hash = stored.header.parent_hash;
        if parent_hash != self.state.decided && !self.synced_in_f.contains(&parent_hash) {
            return;
        }
        match stored.arrival.source {
            ArrivalSource::Synced => {
                self.synced_in_f.insert(block_hash);
            }
            ArrivalSource::Live => {
                let arrival_secs = stored.arrival.time_secs;
                self.first_child_secs = Some(
                    self.first_child_secs
                        .map_or(arrival_secs, |secs| secs.min(arrival_secs)),
                );
            }
        }
    }

    /// Does what is due at `now`: halts at an `s` reached with no validated child of `F`,
    /// pins at each `m` reached, and decides the windows whose `e` is reached, at most
    /// [`MAX_DECISIONS_PER_ADVANCE`] of them. Once halted it pins no more, and still decides
    /// the windows that pinned before, while the node runs: a start drops their pins, and
    /// with no window to pin their blocks stay pending, or locked if a block was locked
    /// before. Every pin that is due is
    /// made: a pin keeps the node on its chain, and one left for later would let the node
    /// leave a block it was to pin. Returns whether the state changed, for the caller to
    /// store it and to move the floor of `chain` to the last decided block.
    ///
    /// A window pins the child of `F` the node is on: the first live block of the current
    /// chain above `B`. Fork choice chose it, among validated blocks alone, so a node never
    /// pins a block it did not validate. The window opens with a header, whose block the node
    /// may not hold, and the current chain can run on synced blocks alone, as it can after a
    /// sync: while it holds no live block above `B`, the pin waits.
    pub(crate) fn advance(&mut self, chain: &ChainIndex, now: u64) -> bool {
        let mut changed = false;
        while self.state.halted_start_secs.is_none()
            && let Some(first_child_secs) = self.first_child_secs
        {
            let start_secs = self.params.start_secs(first_child_secs);
            if now < start_secs {
                break;
            }
            if self.started_with_a_valid_child_at != Some(start_secs) {
                if !self.has_child_validated_by(chain, start_secs) {
                    // A header came and `D` later the node holds no valid block on `B`: the
                    // block may be withheld, and what to do is a person's decision.
                    self.state.halted_start_secs = Some(start_secs);
                    changed = true;
                    break;
                }
                self.started_with_a_valid_child_at = Some(start_secs);
            }
            if now < self.params.pin_secs(start_secs) {
                break;
            }
            let Some(pinned) = self.first_live_block_above_decided(chain) else {
                break;
            };
            // With no pin pending the decided block is the last final one, but after a start
            // that dropped pins: their blocks are decided with this one, so the chains that
            // leave them count too. Once a block is locked no root is read.
            let root = if self.state.pending_pins.is_empty() {
                self.state.last_final
            } else {
                self.state.decided
            };
            self.state.pending_pins.push_back(PendingPin {
                root,
                pinned,
                start_secs,
            });
            self.state.decided = pinned;
            self.started_with_a_valid_child_at = None;
            (self.synced_in_f, self.first_child_secs) =
                f_and_least_child_arrival_secs(chain, pinned);
            changed = true;
        }
        let mut num_decided = 0;
        while num_decided < MAX_DECISIONS_PER_ADVANCE
            && let Some(pin) = self.state.pending_pins.front().copied()
            && self.params.end_secs(pin.start_secs) <= now
        {
            num_decided += 1;
            self.state.pending_pins.pop_front();
            let end_secs = self.params.end_secs(pin.start_secs);
            if self.state.first_locked.is_none() {
                match window_lock_reason(chain, &pin, end_secs) {
                    None => self.state.last_final = pin.pinned,
                    Some(reason) => {
                        self.state.first_locked = Some(FirstLock {
                            block: pin.pinned,
                            reason,
                        });
                    }
                }
            }
            changed = true;
        }
        changed
    }

    /// Whether the node had validated by `secs` the block of a child of `F`, and holds it as
    /// valid. It looks at the children of every header in `F`.
    fn has_child_validated_by(&self, chain: &ChainIndex, secs: u64) -> bool {
        std::iter::once(&self.state.decided)
            .chain(&self.synced_in_f)
            .flat_map(|in_f| chain.children(*in_f))
            .map(|child| chain.get(*child).expect("a child is a header held"))
            .any(|stored| {
                stored.arrival.source == ArrivalSource::Live && validated_by(stored, secs)
            })
    }

    /// The child of `F` on the current chain: its first live block above the decided one.
    /// The block up to which there is none is kept, and the next call looks above it alone if
    /// it is still on the current chain.
    pub(crate) fn first_live_block_above_decided(
        &mut self,
        chain: &ChainIndex,
    ) -> Option<BlockHash> {
        let decided_height = chain
            .get(self.state.decided)
            .expect("the decided block is on the current chain, which the index holds")
            .height;
        let looked_through = self
            .no_live_block_through
            .filter(|(height, hash)| {
                *height > decided_height && chain.main_chain_at(*height) == Some(*hash)
            })
            .map_or(decided_height, |(height, _)| height);
        let head = chain.head();
        let first_height = looked_through
            .0
            .checked_add(1)
            .expect("a height is below the number of blocks a chain can hold");
        let found = (first_height..=head.height.0)
            .filter_map(|height| chain.main_chain_at(Height(height)))
            .find(|hash| {
                chain
                    .get(*hash)
                    .expect("a block of the current chain")
                    .arrival
                    .source
                    == ArrivalSource::Live
            });
        self.no_live_block_through = match found {
            Some(hash) => {
                let header = &chain
                    .get(hash)
                    .expect("a block of the current chain")
                    .header;
                let below = header.height.minus(1).expect("above the decided block");
                Some((below, header.parent_hash))
            }
            None => Some((head.height, head.hash)),
        };
        found
    }
}

/// The `F` of the decided block `decided` but for that block, the synced headers held on top
/// of it through synced headers alone, and when its window opens: the least arrival time of
/// a child of `F`, a live header whose parent is in `F`. The node need not hold the child's
/// block: a header reaches every node whatever becomes of its transactions, so the nodes
/// open their windows close to each other. It walks `F`.
fn f_and_least_child_arrival_secs(
    chain: &ChainIndex,
    decided: BlockHash,
) -> (HashSet<BlockHash>, Option<u64>) {
    let mut synced_in_f = HashSet::new();
    let mut least: Option<u64> = None;
    let mut to_visit = vec![decided];
    while let Some(block_hash) = to_visit.pop() {
        for &child in chain.children(block_hash) {
            let stored = chain.get(child).expect("a child is a header held");
            match stored.arrival.source {
                ArrivalSource::Synced => {
                    synced_in_f.insert(child);
                    to_visit.push(child);
                }
                ArrivalSource::Live => {
                    let arrival_secs = stored.arrival.time_secs;
                    least = Some(least.map_or(arrival_secs, |secs| secs.min(arrival_secs)));
                }
            }
        }
    }
    (synced_in_f, least)
}

/// Whether the node had validated the block of `stored` by `secs` and holds it as valid.
fn validated_by(stored: &StoredHeader, secs: u64) -> bool {
    stored.status == BlockStatus::Stored
        && stored
            .validated_secs
            .is_some_and(|validated_secs| validated_secs <= secs)
}

/// What a window knows of one child of `F`.
struct ChildWork {
    /// The work on it by the blocks validated at the start, each on validated ones down to
    /// it, if it was validated itself.
    validated_at_start: Option<Work>,
    /// The work on it by the headers held at the end.
    headers_at_end: Work,
}

/// Why the window of `pin`, which ends at `end_secs`, leaves its block locked; `None` when it
/// leaves it final (design §4.10 step 2):
/// - the candidate `C`, the child of `F` with the most validated work on it at the start, is
///   the pinned block; and
/// - at the end no chain from `B` that does not pass through `C` has, by the headers held,
///   as much work as the node had validated on `C` at the start, `W`. Equal work is enough to
///   lock: a node that stood on the other chain pinned that one, since fork choice stays
///   where it is on a tie.
///
/// The two sides are measured differently. `W` counts validated blocks alone: it says how
/// much work on `C` another node can follow, and a node follows only what it validated, so a
/// header on `C` whose block nobody holds must not raise it. A chain against `C` counts by
/// its headers, whether or not the node holds the transactions of those blocks or found them
/// valid: each cost its proof of work, and another node may stand on it. A chain of synced
/// headers with no live one counts against `C` too. It walks every header held above
/// `pin.root`.
fn window_lock_reason(chain: &ChainIndex, pin: &PendingPin, end_secs: u64) -> Option<LockReason> {
    let mut children_of_f: HashMap<BlockHash, ChildWork> = HashMap::new();
    let mut synced_work = Work::ZERO;
    // Each header to visit, with the child of `F` it is on top of, if it is not in `F`, and
    // whether every block from that child up to it was validated at the start.
    let mut to_visit: Vec<(BlockHash, Option<BlockHash>, bool)> = vec![(pin.root, None, true)];
    while let Some((block_hash, on_child, parent_validated)) = to_visit.pop() {
        for &child in chain.children(block_hash) {
            let stored = chain.get(child).expect("a child is a header held");
            // A header arrives no earlier than its parent: nothing on top of this one counts.
            if stored.arrival.time_secs > end_secs {
                continue;
            }
            let on_child = match (on_child, stored.arrival.source) {
                (Some(child_of_f), _) => Some(child_of_f),
                (None, ArrivalSource::Live) => Some(child),
                (None, ArrivalSource::Synced) => None,
            };
            let mut validated = true;
            match on_child {
                None => synced_work = synced_work.max(stored.total_work),
                Some(child_of_f) => {
                    let work = stored.total_work;
                    let most = |held: Option<Work>| Some(held.map_or(work, |held| held.max(work)));
                    validated = parent_validated && validated_by(stored, pin.start_secs);
                    let on_it = children_of_f.entry(child_of_f).or_insert(ChildWork {
                        validated_at_start: None,
                        headers_at_end: work,
                    });
                    on_it.headers_at_end = on_it.headers_at_end.max(work);
                    if validated {
                        on_it.validated_at_start = most(on_it.validated_at_start);
                    }
                }
            }
            to_visit.push((child, on_child, validated));
        }
    }
    // Among children with the same validated work at the start the one with the least hash
    // is the candidate: the others had that work at the end too, so the window locks
    // whichever it is, and the choice only names the reason. A window starts on a validated
    // child, which can have been found invalid since.
    let Some((candidate, validated_work)) = children_of_f
        .iter()
        .filter_map(|(hash, on_it)| Some((*hash, on_it.validated_at_start?)))
        .max_by_key(|(hash, validated_work)| (*validated_work, Reverse(*hash)))
    else {
        return Some(LockReason::NoValidatedCandidate);
    };
    if candidate != pin.pinned {
        return Some(LockReason::PinnedIsNotCandidate { candidate });
    }
    // Of several rivals with the work, the one with the most is named, and among equals the
    // one with the least hash, so that the reason does not turn on the order of a hash map.
    let rival = children_of_f
        .iter()
        .filter(|(hash, on_it)| **hash != candidate && on_it.headers_at_end >= validated_work)
        .max_by_key(|(hash, on_it)| (on_it.headers_at_end, Reverse(**hash)))
        .map(|(hash, _)| *hash);
    match rival {
        Some(rival) => Some(LockReason::RivalWork { rival }),
        None if synced_work >= validated_work => Some(LockReason::SyncedRivalWork),
        None => None,
    }
}

#[cfg(test)]
#[path = "finality_test.rs"]
mod finality_test;

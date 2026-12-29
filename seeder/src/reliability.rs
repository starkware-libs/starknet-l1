//! How often a node was up when visited, as exponentially weighted averages over several windows.
//!
//! The windows, their thresholds and the average are those of `dnsseedrs` (see
//! `THIRD_PARTY_NOTICES.md`), which has them from Bitcoin's first seeder. Two things differ. The
//! scores are in fixed point, since this repository's production code uses no floating point.
//! And until its visits fill a window, a node's score there is the plain mean of them: there the
//! first visit alone sets the score, so one success would keep a node that is mostly down good
//! for weeks.

use serde::{Deserialize, Serialize};

/// A score of one, in the scores' fixed point: a node that was up at every visit.
const ONE: u64 = 1 << 32;
/// One, in the fixed point of the decay factors.
const DECAY_ONE: u128 = 1 << 64;
/// Up to this many visits a node is good if at least half of them found it up. A new network, or a
/// seeder just started, has no node with more.
const MAX_EARLY_VISITS: u32 = 3;

/// One averaging window, and what a node needs in it to be good.
struct Window {
    /// `e^(-1/window)` for the window in seconds, times 2^64, rounded down: the weight a score
    /// keeps after one second.
    decay_per_sec: u64,
    /// The score, in percent, above which the node is good.
    min_percent: u128,
    /// The number of visits above which the window counts.
    min_visits: u32,
}

/// 2 hours, 8 hours, 1 day, 7 days and 30 days.
const WINDOWS: [Window; 5] = [
    Window {
        decay_per_sec: 18_444_182_203_833_284_928,
        min_percent: 85,
        min_visits: 2,
    },
    Window {
        decay_per_sec: 18_446_103_572_882_418_189,
        min_percent: 70,
        min_visits: 4,
    },
    Window {
        decay_per_sec: 18_446_530_570_962_767_701,
        min_percent: 55,
        min_visits: 8,
    },
    Window {
        decay_per_sec: 18_446_713_573_165_862_076,
        min_percent: 45,
        min_visits: 16,
    },
    Window {
        decay_per_sec: 18_446_736_956_911_513_301,
        min_percent: 35,
        min_visits: 32,
    },
];

/// The record of the visits to one node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StoredReliability")]
pub struct Reliability {
    /// The score in each of [`WINDOWS`], from 0 to [`ONE`].
    scores: [u64; WINDOWS.len()],
    num_visits: u32,
    /// At most `num_visits`.
    num_successes: u32,
}

impl Reliability {
    /// Records a visit that found the node up or not, `secs_since_last` seconds after the one
    /// before. The first visit sets the scores, whatever `secs_since_last`.
    pub fn record_visit(&mut self, was_up: bool, secs_since_last: u64) {
        // Counters that the rules compare with small numbers: past the largest they stay there.
        self.num_visits = self.num_visits.saturating_add(1);
        if was_up {
            self.num_successes = self.num_successes.saturating_add(1);
        }
        let outcome = if was_up { ONE } else { 0 };
        // The weight of the scores in a plain mean of all the visits.
        let mean_weight = DECAY_ONE
            .checked_sub(DECAY_ONE / u128::from(self.num_visits))
            .expect("a share of one is at most one");
        for (score, window) in self.scores.iter_mut().zip(&WINDOWS) {
            let old_weight = decay(window.decay_per_sec, secs_since_last).min(mean_weight);
            *score = weighted_average(*score, outcome, old_weight);
        }
    }

    /// Whether the node is up often enough to send others to it.
    pub fn is_good(&self) -> bool {
        if self.num_visits == 0 {
            return false;
        }
        if self.num_visits <= MAX_EARLY_VISITS {
            return self.num_successes >= self.num_visits.div_ceil(2);
        }
        self.scores.iter().zip(&WINDOWS).any(|(score, window)| {
            self.num_visits > window.min_visits && percent_of_one(*score) > window.min_percent
        })
    }
}

/// `score`, at most [`ONE`], in whole percents rounded up: it is above a whole number of percents
/// exactly when the score is.
fn percent_of_one(score: u64) -> u128 {
    u128::from(score)
        .checked_mul(100)
        .expect("a score is a u64")
        .div_ceil(u128::from(ONE))
}

/// `old` and `new`, scores of at most [`ONE`], averaged with the weights `old_weight` and one less
/// it, in units of [`DECAY_ONE`].
fn weighted_average(old: u64, new: u64, old_weight: u128) -> u64 {
    let new_weight = DECAY_ONE
        .checked_sub(old_weight)
        .expect("a decay factor is at most one");
    let sum = u128::from(old)
        .checked_mul(old_weight)
        .zip(u128::from(new).checked_mul(new_weight))
        .and_then(|(old_part, new_part)| old_part.checked_add(new_part))
        .expect("scores of at most 2^32 times weights that add up to 2^64");
    u64::try_from(sum >> 64).expect("an average of two scores is at most the larger")
}

/// `decay_per_sec` to the power of `secs`, in units of [`DECAY_ONE`], by repeated squaring.
fn decay(decay_per_sec: u64, secs: u64) -> u128 {
    let multiply = |left: u128, right: u128| {
        left.checked_mul(right)
            .expect("one factor is at most 2^64 and the other below it")
            >> 64
    };
    let mut product = DECAY_ONE;
    let mut power = u128::from(decay_per_sec);
    let mut remaining_secs = secs;
    while remaining_secs > 0 {
        if remaining_secs & 1 == 1 {
            product = multiply(product, power);
        }
        power = multiply(power, power);
        remaining_secs >>= 1;
    }
    product
}

/// A [`Reliability`] as the state file holds it, before its values are checked.
#[derive(Deserialize)]
struct StoredReliability {
    scores: [u64; WINDOWS.len()],
    num_visits: u32,
    num_successes: u32,
}

impl TryFrom<StoredReliability> for Reliability {
    type Error = &'static str;

    fn try_from(stored: StoredReliability) -> Result<Self, Self::Error> {
        let StoredReliability {
            scores,
            num_visits,
            num_successes,
        } = stored;
        if scores.iter().any(|score| *score > ONE) {
            return Err("a reliability score above one");
        }
        if num_successes > num_visits {
            return Err("more successful visits than visits");
        }
        Ok(Self {
            scores,
            num_visits,
            num_successes,
        })
    }
}

#[cfg(test)]
#[path = "reliability_test.rs"]
mod reliability_test;

//! Same-sender, same-nonce replacement for configurable accounts.
//! This is local pool policy. It does not determine block ordering.

use core::cmp::Ordering;
use core::fmt;

use starknet_pq_ledger_core::{Delay, GasPrice};

/// An action resolved against the policy in force. Delays exclude watcher effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolAction {
    /// Transfer under its selected triplet.
    Transfer(Delay),
    /// Alert regardless of the proposed level.
    Alert,
    /// Change under its selected triplet.
    ChangePolicy(Delay),
}

impl PoolAction {
    /// Compare action and base delay. A tie goes to the price comparison.
    fn priority_against(self, old: Self) -> Ordering {
        match (self, old) {
            (Self::Transfer(new), Self::Transfer(old))
            | (Self::ChangePolicy(new), Self::ChangePolicy(old)) => old.cmp(&new),
            (Self::Alert, Self::Alert) => Ordering::Equal,
            (Self::ChangePolicy(_), _) | (Self::Alert, Self::Transfer(_)) => Ordering::Greater,
            (Self::Transfer(_), _) | (Self::Alert, Self::ChangePolicy(_)) => Ordering::Less,
        }
    }
}

/// Fields used to compare two otherwise valid transactions at one head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplacementBid {
    /// The action and its base delay at this head.
    pub action: PoolAction,
    /// Bid price per gas unit.
    pub price: GasPrice,
}

impl ReplacementBid {
    /// Compare a new bid with a valid pooled bid of the same sender and nonce.
    /// Recheck the old bid at the same timestamp before calling. A stale bid
    /// does not compete.
    ///
    /// # Errors
    ///
    /// Returns [`ReplacementRefusal::NotAllowed`] for lower priority or an impossible
    /// price bump, and [`ReplacementRefusal::Underpriced`] if the bid falls short.
    pub fn replaces(
        self,
        old: Self,
        bump_percent: u64,
        max_price: GasPrice,
    ) -> Result<(), ReplacementRefusal> {
        match self.action.priority_against(old.action) {
            Ordering::Greater => return Ok(()),
            Ordering::Less => return Err(ReplacementRefusal::NotAllowed),
            Ordering::Equal => {}
        }
        let required = minimum_bump(old.price, bump_percent)
            .filter(|price| self.action == PoolAction::Alert || *price <= max_price)
            .ok_or(ReplacementRefusal::NotAllowed)?;
        if self.price < required {
            return Err(ReplacementRefusal::Underpriced);
        }
        Ok(())
    }
}

/// Why a competing bid cannot take the existing bid's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacementRefusal {
    /// Lower action rank, longer delay, or an unattainable price bump.
    NotAllowed,
    /// A required increase was possible but the new bid fell short.
    Underpriced,
}

impl fmt::Display for ReplacementRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed => formatter.write_str("replacement is not allowed"),
            Self::Underpriced => formatter.write_str("replacement price increase is insufficient"),
        }
    }
}

impl std::error::Error for ReplacementRefusal {}

/// Smallest strictly higher bid meeting the percentage, or `None` when no
/// `u128` can reach it. Divide first to avoid overflowing a representable
/// minimum. Only the remainder term can have a fraction.
pub(crate) fn minimum_bump(old: GasPrice, bump_percent: u64) -> Option<GasPrice> {
    let percent = u128::from(bump_percent);
    let whole = (old.0 / 100).checked_mul(percent)?;
    let rest = (old.0 % 100 * percent).div_ceil(100);
    let increase = whole.checked_add(rest)?.max(1);
    old.0.checked_add(increase).map(GasPrice)
}

#[cfg(test)]
#[path = "pool_replacement_test.rs"]
mod pool_replacement_test;

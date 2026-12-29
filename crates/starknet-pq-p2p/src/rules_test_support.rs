use super::*;

/// Rules for tests: the genesis target, a reward of a million.
pub(crate) fn rules() -> FixedTargetRules {
    FixedTargetRules {
        reward: Amount(1_000_000),
    }
}

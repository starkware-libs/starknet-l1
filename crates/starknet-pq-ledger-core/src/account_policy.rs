//! A complete account policy, validated independently of the state it will replace.
//! See the account design, part 1.

use core::fmt;
use std::collections::BTreeSet;

use crate::{
    Address, Amount, BoundedVec, DIGEST_BYTES, Decode, DecodeError, Delay, Encode, LogicalKey,
    MAX_LOGICAL_KEYS, MAX_TRIPLETS, PublicKey, Reader, Triplet, UNIT_DECIMALS, WatcherAlert,
    decode_option, encode_option, transaction::AMOUNT_BYTES,
};

/// Maximum number of distinct watchtower addresses in an account policy.
pub const MAX_WATCHERS: u16 = 6;

/// A guardian can use any of its logical keys but signs with at most six of them.
pub const MAX_GUARDIAN_SIGNATURES: u16 = 6;

/// The `delayed_fee_cap` to give a policy whose owner chose none: 10,000 STRK.
pub const DEFAULT_DELAYED_FEE_CAP: Amount = Amount(10_000 * 10_u128.pow(UNIT_DECIMALS));

/// The order of keys is canonical. The order of the two triplet lists and of each key's
/// slots belongs to the policy, so construction never sorts them.
///
/// As JSON, its fields by name.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct AccountPolicy {
    keys: BoundedVec<LogicalKey, MAX_LOGICAL_KEYS>,
    transfer_triplets: BoundedVec<Triplet, MAX_TRIPLETS>,
    change_policy_triplets: BoundedVec<Triplet, MAX_TRIPLETS>,
    guardian: Option<Address>,
    watchers: BoundedVec<Address, MAX_WATCHERS>,
    threshold_as_guardian: Option<u8>,
    threshold_as_watcher: Option<u8>,
    delayed_fee_cap: Amount,
}

impl AccountPolicy {
    /// Keys (two tagged public keys per logical key), both lists of triplets,
    /// an optional guardian, watcher addresses, both optional thresholds and the fee cap.
    pub const MAX_ENCODED_BYTES: usize = Self::encoded_size(
        MAX_LOGICAL_KEYS as usize,
        MAX_LOGICAL_KEYS as usize * 2,
        MAX_TRIPLETS as usize * 2,
        1 + MAX_WATCHERS as usize,
        2,
    );

    /// Exact wire size for body limits and gas, without serializing the proposal.
    pub fn encoded_len(&self) -> usize {
        Self::encoded_size(
            self.keys.len(),
            self.keys().iter().map(|key| key.slots().count()).sum(),
            self.transfer_triplets.len() + self.change_policy_triplets.len(),
            usize::from(self.guardian.is_some()) + self.watchers.len(),
            usize::from(self.threshold_as_guardian.is_some())
                + usize::from(self.threshold_as_watcher.is_some()),
        )
    }

    const fn encoded_size(
        num_keys: usize,
        num_slots: usize,
        num_triplets: usize,
        num_addresses: usize,
        num_thresholds: usize,
    ) -> usize {
        // Four list counts, three option flags, one slot count per logical key and the fee cap.
        4 + 3
            + AMOUNT_BYTES
            + num_keys
            + num_slots * (1 + DIGEST_BYTES)
            + num_triplets * 3
            + num_addresses * DIGEST_BYTES
            + num_thresholds
    }

    /// One key with the initial transfer and change rules and no watcher authority.
    pub fn single_key(key: PublicKey) -> Self {
        let key = LogicalKey::new(key, None).expect("one slot");
        Self::new(
            BoundedVec::new(vec![key]).expect("one key"),
            BoundedVec::new(vec![Triplet::INITIAL]).expect("one transfer triplet"),
            BoundedVec::new(vec![Triplet::INITIAL]).expect("one change triplet"),
            None,
            BoundedVec::new(vec![]).expect("no watchers"),
            Some(1),
            None,
        )
        .expect("initial policy with one key")
    }

    /// Replace all logical keys in a complete proposal with one new key.
    ///
    /// # Errors
    ///
    /// Rejects thresholds that the replacement key cannot meet alone.
    pub fn with_single_key(&self, key: PublicKey) -> Result<Self, PolicyError> {
        Self::new(
            BoundedVec::new(vec![LogicalKey::new(key, None).expect("one slot")]).expect("one key"),
            self.transfer_triplets.clone(),
            self.change_policy_triplets.clone(),
            self.guardian,
            self.watchers.clone(),
            self.threshold_as_guardian,
            self.threshold_as_watcher,
        )
        .and_then(|policy| policy.with_delayed_fee_cap(self.delayed_fee_cap))
    }

    /// This policy with `delayed_fee_cap` in base units.
    ///
    /// # Errors
    ///
    /// Rejects zero if a transfer can wait: a transfer triplet has a delay, or a watcher's alert
    /// can delay one that has none. A zero cap would refuse every such transfer.
    pub fn with_delayed_fee_cap(self, delayed_fee_cap: Amount) -> Result<Self, PolicyError> {
        let can_delay_a_transfer = !self.watchers.is_empty()
            || self
                .transfer_triplets
                .as_slice()
                .iter()
                .any(|row| row.delay() != Delay::Zero);
        if delayed_fee_cap == Amount(0) && can_delay_a_transfer {
            return Err(PolicyError::ZeroDelayedFeeCap);
        }
        Ok(Self {
            delayed_fee_cap,
            ..self
        })
    }

    /// Checks the proposal's own fields. `None` disables the corresponding signing role. The fee
    /// cap is [`DEFAULT_DELAYED_FEE_CAP`]; [`Self::with_delayed_fee_cap`] sets another.
    /// Call [`Self::check_for_account`] when installing a policy on an account.
    ///
    /// # Errors
    ///
    /// Rejects an empty key or triplet list, ambiguous keys, repeated or unordered
    /// entries, a forbidden delay, or requirements the proposed keys or roles cannot meet.
    pub fn new(
        keys: BoundedVec<LogicalKey, MAX_LOGICAL_KEYS>,
        transfer_triplets: BoundedVec<Triplet, MAX_TRIPLETS>,
        change_policy_triplets: BoundedVec<Triplet, MAX_TRIPLETS>,
        guardian: Option<Address>,
        watchers: BoundedVec<Address, MAX_WATCHERS>,
        threshold_as_guardian: Option<u8>,
        threshold_as_watcher: Option<u8>,
    ) -> Result<Self, PolicyError> {
        if keys.is_empty() {
            return Err(PolicyError::NoKeys);
        }
        if !keys
            .as_slice()
            .is_sorted_by(|left, right| left.first_slot() < right.first_slot())
        {
            return Err(PolicyError::KeyOrder);
        }
        let mut seen = BTreeSet::new();
        for slot in keys.as_slice().iter().flat_map(LogicalKey::slots) {
            if !seen.insert(slot) {
                return Err(PolicyError::RepeatedSlot);
            }
        }
        for list in [&transfer_triplets, &change_policy_triplets] {
            if list.is_empty() {
                return Err(PolicyError::NoTriplets);
            }
            let rows = list.as_slice();
            for (index, &row) in rows.iter().enumerate() {
                if rows[..index].contains(&row) {
                    return Err(PolicyError::RepeatedTriplet);
                }
                if usize::from(row.owner_threshold()) > keys.len() {
                    return Err(PolicyError::OwnerThreshold {
                        threshold: row.owner_threshold(),
                        num_keys: keys.len(),
                    });
                }
                if row.guardian_required() && guardian.is_none() {
                    return Err(PolicyError::MissingGuardian);
                }
            }
        }
        if transfer_triplets
            .as_slice()
            .iter()
            .any(|row| !row.delay().is_transfer_delay())
        {
            return Err(PolicyError::TransferDelay);
        }
        if !watchers.as_slice().is_sorted_by(|left, right| left < right) {
            return Err(PolicyError::WatcherOrder);
        }
        if threshold_as_guardian.is_some_and(|count| u16::from(count) > MAX_GUARDIAN_SIGNATURES) {
            return Err(PolicyError::GuardianThresholdTooHigh);
        }
        for threshold in [threshold_as_guardian, threshold_as_watcher]
            .into_iter()
            .flatten()
        {
            if threshold == 0 || usize::from(threshold) > keys.len() {
                return Err(PolicyError::RoleThreshold {
                    threshold,
                    num_keys: keys.len(),
                });
            }
        }
        Ok(Self {
            keys,
            transfer_triplets,
            change_policy_triplets,
            guardian,
            watchers,
            threshold_as_guardian,
            threshold_as_watcher,
            delayed_fee_cap: DEFAULT_DELAYED_FEE_CAP,
        })
    }

    /// Checks a proposal against its sender.
    ///
    /// # Errors
    ///
    /// Refuses a self-guardian. The sender can list itself as a watchtower.
    pub fn check_for_account(&self, sender: Address) -> Result<(), PolicyError> {
        if self.guardian == Some(sender) {
            return Err(PolicyError::SelfGuardian);
        }
        Ok(())
    }

    /// All logical keys, in the signed order.
    pub fn keys(&self) -> &[LogicalKey] {
        self.keys.as_slice()
    }

    /// The most, in base units, that the account's waiting transfers may have paid in fees
    /// together. Zero only if the policy can delay no transfer.
    pub const fn delayed_fee_cap(&self) -> Amount {
        self.delayed_fee_cap
    }
}

impl Encode for AccountPolicy {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self {
            keys,
            transfer_triplets,
            change_policy_triplets,
            guardian,
            watchers,
            threshold_as_guardian,
            threshold_as_watcher,
            delayed_fee_cap,
        } = self;
        keys.encode_to(out);
        transfer_triplets.encode_to(out);
        change_policy_triplets.encode_to(out);
        encode_option(guardian.as_ref(), out);
        watchers.encode_to(out);
        encode_option(threshold_as_guardian.as_ref(), out);
        encode_option(threshold_as_watcher.as_ref(), out);
        delayed_fee_cap.encode_to(out);
    }
}

impl Decode for AccountPolicy {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let invalid_policy = |error: PolicyError| DecodeError::Invalid {
            type_name: "AccountPolicy",
            reason: error.reason(),
        };
        let policy = Self::new(
            BoundedVec::decode_named(reader, "AccountPolicy.keys")?,
            BoundedVec::decode_named(reader, "AccountPolicy.transfer_triplets")?,
            BoundedVec::decode_named(reader, "AccountPolicy.change_policy_triplets")?,
            decode_option(reader, "AccountPolicy.guardian")?,
            BoundedVec::decode_named(reader, "AccountPolicy.watchers")?,
            decode_option(reader, "AccountPolicy.threshold_as_guardian")?,
            decode_option(reader, "AccountPolicy.threshold_as_watcher")?,
        )
        .map_err(invalid_policy)?;
        policy
            .with_delayed_fee_cap(Amount::decode_from(reader)?)
            .map_err(invalid_policy)
    }
}

/// The policy at one point in a block. Only an account with no stored policy row uses the
/// initial policy. Its key is established by the signer's address, so it has no stored key list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyRef<'a> {
    /// No policy has taken effect. The signing key must derive the address.
    Initial,
    /// A validated policy replaces every initial rule.
    Stored(&'a AccountPolicy),
}

impl<'a> PolicyRef<'a> {
    /// Authorization rows for transfers, indexed in signed order.
    pub fn transfer_triplets(self) -> &'a [Triplet] {
        match self {
            Self::Initial => &[Triplet::INITIAL],
            Self::Stored(policy) => policy.transfer_triplets.as_slice(),
        }
    }

    /// Authorization rows for policy changes, indexed in signed order.
    pub fn change_policy_triplets(self) -> &'a [Triplet] {
        match self {
            Self::Initial => &[Triplet::INITIAL],
            Self::Stored(policy) => policy.change_policy_triplets.as_slice(),
        }
    }

    /// The account named as guardian, if any.
    pub fn guardian(self) -> Option<Address> {
        match self {
            Self::Initial => None,
            Self::Stored(policy) => policy.guardian,
        }
    }

    /// Watchtower addresses whose alerts apply to this account.
    pub fn watchers(self) -> &'a [Address] {
        match self {
            Self::Initial => &[],
            Self::Stored(policy) => policy.watchers.as_slice(),
        }
    }

    /// Longest current alert among this policy's watchers. A cleared alert has no delay.
    pub fn watcher_delay(
        self,
        mut current_alert: impl FnMut(Address) -> Option<WatcherAlert>,
    ) -> Delay {
        self.watchers()
            .iter()
            .filter_map(|&address| current_alert(address).map(|alert| alert.level()))
            .max()
            .unwrap_or(Delay::Zero)
    }

    /// How many signatures this account must supply as a guardian. None disables the role.
    pub fn threshold_as_guardian(self) -> Option<u8> {
        match self {
            Self::Initial => Some(1),
            Self::Stored(policy) => policy.threshold_as_guardian,
        }
    }

    /// How many signatures authorize this account to publish an alert. None disables alerts.
    pub fn threshold_as_watcher(self) -> Option<u8> {
        match self {
            Self::Initial => None,
            Self::Stored(policy) => policy.threshold_as_watcher,
        }
    }
}

/// Why the proposed account policy cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyError {
    /// The proposal has no logical keys.
    NoKeys,
    /// First slots are out of order or repeated.
    KeyOrder,
    /// Two logical keys share a slot.
    RepeatedSlot,
    /// An action has no authorization rule.
    NoTriplets,
    /// One action lists the same row twice.
    RepeatedTriplet,
    /// A row requires more owners than the policy contains.
    OwnerThreshold { threshold: u8, num_keys: usize },
    /// A row requires a guardian but the policy names none.
    MissingGuardian,
    /// A transfer has a base delay above one week.
    TransferDelay,
    /// Watchtower addresses are out of order or repeated.
    WatcherOrder,
    /// A role requires zero signatures or more keys than the policy contains.
    RoleThreshold { threshold: u8, num_keys: usize },
    /// The guardian threshold exceeds the limit even if the policy has more keys.
    GuardianThresholdTooHigh,
    /// The delayed fee cap is zero in a policy that can delay a transfer.
    ZeroDelayedFeeCap,
    /// The sender would be its own guardian.
    SelfGuardian,
}

impl PolicyError {
    /// The same explanation for a rejected proposal and a malformed stored policy.
    fn reason(self) -> &'static str {
        match self {
            Self::NoKeys => "a policy requires a logical key",
            Self::KeyOrder => "first slots must be strictly increasing",
            Self::RepeatedSlot => "a public key occurs in two logical keys",
            Self::NoTriplets => "each action needs a triplet",
            Self::RepeatedTriplet => "a triplet occurs twice for the same action",
            Self::OwnerThreshold { .. } => "owner count exceeds the number of logical keys",
            Self::MissingGuardian => "a triplet requires a guardian but none is configured",
            Self::TransferDelay => "transfer delay exceeds one week",
            Self::WatcherOrder => "watcher addresses must be strictly increasing",
            Self::RoleThreshold { .. } => {
                "role threshold is zero or exceeds the number of logical keys"
            }
            Self::GuardianThresholdTooHigh => "a guardian may require at most six signatures",
            Self::ZeroDelayedFeeCap => {
                "the delayed fee cap is zero but a transfer rule or a watcher can delay a transfer"
            }
            Self::SelfGuardian => "an account cannot guard itself",
        }
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OwnerThreshold {
                threshold,
                num_keys,
            } => write!(
                formatter,
                "owner threshold {threshold} exceeds the {num_keys} configured logical keys"
            ),
            Self::RoleThreshold {
                threshold,
                num_keys,
            } => write!(
                formatter,
                "role threshold {threshold} is outside 1..={num_keys}"
            ),
            _ => formatter.write_str(self.reason()),
        }
    }
}

impl std::error::Error for PolicyError {}

#[cfg(test)]
#[path = "account_policy_test.rs"]
mod account_policy_test;

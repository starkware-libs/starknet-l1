//! Sender and guardian entries always travel in this order. A signed transaction carries
//! the signatures, a block commits the same lists of public keys (account design, part 1).

use core::cmp::Ordering;
use core::fmt;

use crate::{
    Address, Authorization, BoundedVec, Decode, DecodeError, Delay, Encode,
    MAX_GUARDIAN_SIGNATURES, MAX_LOGICAL_KEYS, PolicyAction, PolicyRef, PublicKey, Reader,
    SchemeSet, SignatureScheme, SignerError, TxHash,
};

/// Maximum combined number of signatures on one transaction.
pub const MAX_SIGNATURES: u16 = MAX_LOGICAL_KEYS + MAX_GUARDIAN_SIGNATURES;

pub(crate) const INVALID_ROLE_LIST: DecodeError = DecodeError::Invalid {
    type_name: "RoleLists",
    reason: "public keys must increase strictly within each role",
};

/// Up to twelve sender and six guardian entries. An alert has sender entries only.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RoleLists<T> {
    sender: BoundedVec<T, MAX_LOGICAL_KEYS>,
    guardian: BoundedVec<T, MAX_GUARDIAN_SIGNATURES>,
}

impl<T> RoleLists<T> {
    /// Construct one entry per participating role. Use `new` for larger thresholds.
    pub fn from_single_signers(sender: Option<T>, guardian: Option<T>) -> Self {
        fn list<T, const MAX: u16>(entry: Option<T>) -> BoundedVec<T, MAX> {
            BoundedVec::new(entry.into_iter().collect()).expect("a role list can hold one entry")
        }
        Self {
            sender: list(sender),
            guardian: list(guardian),
        }
    }

    /// The owner or watcher entries, in canonical order.
    pub fn sender(&self) -> &[T] {
        self.sender.as_slice()
    }

    /// The guardian entries, in canonical order.
    pub fn guardian(&self) -> &[T] {
        self.guardian.as_slice()
    }

    /// Transaction order for verification and proof inputs. Keeps shared keys in both roles.
    pub fn entries(&self) -> impl Iterator<Item = (SignaturePosition, &T)> {
        self.sender()
            .iter()
            .enumerate()
            .map(|(index, entry)| (SignaturePosition::Sender(index), entry))
            .chain(
                self.guardian()
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| (SignaturePosition::Guardian(index), entry)),
            )
    }
}

impl<T: AsRef<PublicKey>> RoleLists<T> {
    /// Checks each role independently. A public key may occur once in each role.
    ///
    /// # Errors
    ///
    /// Rejects a list out of order, including duplicate public keys.
    /// The active policy determines the exact counts, even for two empty lists.
    pub fn new(
        sender: BoundedVec<T, MAX_LOGICAL_KEYS>,
        guardian: BoundedVec<T, MAX_GUARDIAN_SIGNATURES>,
    ) -> Result<Self, RoleListError> {
        Self::check_order(sender.as_slice(), SignaturePosition::Sender)?;
        Self::check_order(guardian.as_slice(), SignaturePosition::Guardian)?;
        Ok(Self { sender, guardian })
    }

    /// Check adjacent public keys without using signature bytes to break ties.
    fn check_order(
        list: &[T],
        position: fn(usize) -> SignaturePosition,
    ) -> Result<(), RoleListError> {
        for (index, pair) in list.windows(2).enumerate() {
            match pair[0].as_ref().cmp(pair[1].as_ref()) {
                Ordering::Less => {}
                Ordering::Equal => return Err(RoleListError::DuplicateSigner(position(index + 1))),
                Ordering::Greater => return Err(RoleListError::InvalidOrder(position(index + 1))),
            }
        }
        Ok(())
    }
}

impl RoleLists<Authorization> {
    /// Reports the position of the first signature using a scheme outside `enabled`.
    pub fn check_schemes(&self, enabled: SchemeSet) -> Result<(), RoleListError> {
        for (position, entry) in self.entries() {
            if !enabled.contains(entry.scheme()) {
                return Err(RoleListError::DisabledScheme(position));
            }
        }
        Ok(())
    }

    /// Verify both roles' signatures over `tx_hash`, senders first.
    /// A disabled scheme takes precedence over an invalid signature.
    pub fn verify_signatures(
        &self,
        tx_hash: &TxHash,
        enabled: SchemeSet,
    ) -> Result<(), RoleListError> {
        self.check_schemes(enabled)?;
        for (position, entry) in self.entries() {
            if !entry.is_valid_signature(tx_hash) {
                return Err(RoleListError::InvalidSignature(position));
            }
        }
        Ok(())
    }

    /// The public keys a block commits, in the same order and roles.
    pub fn signers(&self) -> RoleLists<PublicKey> {
        fn keys<const MAX: u16>(entries: &[Authorization]) -> BoundedVec<PublicKey, MAX> {
            BoundedVec::new(
                entries
                    .iter()
                    .map(|entry| entry.public_key().clone())
                    .collect(),
            )
            .expect("one public key per bounded signature")
        }
        RoleLists {
            sender: keys(self.sender()),
            guardian: keys(self.guardian()),
        }
    }
}

impl RoleLists<PublicKey> {
    /// Checks authority after cryptographic verification. Read the named guardian's
    /// account when the row requires it, including an explicit initial policy for an
    /// unconfigured guardian. The return value is the base delay before watcher effects.
    ///
    /// # Errors
    ///
    /// Rejects an absent row, a disabled role, a wrong count or any ineligible signer.
    pub fn authorize<'a>(
        &self,
        action: PolicyAction,
        sender: (Address, PolicyRef<'_>),
        guardian: impl FnOnce() -> Option<(Address, PolicyRef<'a>)>,
        enabled: SchemeSet,
        unsafe_schemes: &[SignatureScheme],
    ) -> Result<Delay, SignerError> {
        let policy = sender.1;
        let Some(row) = action.triplet(policy)? else {
            let required = policy
                .threshold_as_watcher()
                .ok_or(SignerError::WatcherDisabled)?;
            self.check_counts(required, 0)?;
            check_role(
                self.sender(),
                SignaturePosition::Sender,
                sender,
                enabled,
                unsafe_schemes,
            )?;
            return Ok(Delay::Zero);
        };
        if row.guardian_required() {
            let account = guardian().ok_or(SignerError::WrongGuardian)?;
            if Some(account.0) != policy.guardian() || account.0 == sender.0 {
                return Err(SignerError::WrongGuardian);
            }
            let required = account
                .1
                .threshold_as_guardian()
                .ok_or(SignerError::GuardianDisabled)?;
            self.check_counts(row.owner_threshold(), required)?;
            check_role(
                self.guardian(),
                SignaturePosition::Guardian,
                account,
                enabled,
                unsafe_schemes,
            )?;
        } else {
            self.check_counts(row.owner_threshold(), 0)?;
        }
        check_role(
            self.sender(),
            SignaturePosition::Sender,
            sender,
            enabled,
            unsafe_schemes,
        )?;
        Ok(row.delay())
    }

    /// A surplus in either role cannot substitute for a missing signature in the other.
    fn check_counts(&self, sender_count: u8, guardian_count: u8) -> Result<(), SignerError> {
        if self.sender().len() != usize::from(sender_count) {
            return Err(SignerError::SenderCount {
                expected: sender_count,
                actual: self.sender().len(),
            });
        }
        if self.guardian().len() != usize::from(guardian_count) {
            return Err(SignerError::GuardianCount {
                expected: guardian_count,
                actual: self.guardian().len(),
            });
        }
        Ok(())
    }
}

impl<T: Encode> Encode for RoleLists<T> {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.sender.encode_to(out);
        self.guardian.encode_to(out);
    }
}

impl<T: Decode + AsRef<PublicKey>> RoleLists<T> {
    pub(crate) fn decode_with<E: From<DecodeError>>(
        reader: &mut Reader<'_>,
        map_role_list_error: impl FnOnce(RoleListError) -> E,
    ) -> Result<Self, E> {
        Self::new(
            BoundedVec::decode_named(reader, "RoleLists.sender")?,
            BoundedVec::decode_named(reader, "RoleLists.guardian")?,
        )
        .map_err(map_role_list_error)
    }
}

impl<T: Decode + AsRef<PublicKey>> Decode for RoleLists<T> {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::decode_with(reader, |_| INVALID_ROLE_LIST)
    }
}

/// Zero-based position in a role list. The sender acts as a watcher for alerts
/// and as an owner for the other actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignaturePosition {
    /// Index in the first list.
    Sender(usize),
    /// Index in the second list, independent of the sender count.
    Guardian(usize),
}

impl fmt::Display for SignaturePosition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sender(index) => write!(formatter, "sender signature {index}"),
            Self::Guardian(index) => write!(formatter, "guardian signature {index}"),
        }
    }
}

/// Invalid before looking up any account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleListError {
    /// The indicated entry repeats the previous key.
    DuplicateSigner(SignaturePosition),
    /// The indicated entry sorts before the previous key.
    InvalidOrder(SignaturePosition),
    /// The network does not accept the signature's scheme.
    DisabledScheme(SignaturePosition),
    /// Verification failed at this position.
    InvalidSignature(SignaturePosition),
}

impl fmt::Display for RoleListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateSigner(at) => write!(formatter, "duplicate signer at {at}"),
            Self::InvalidOrder(at) => write!(formatter, "out-of-order key at {at}"),
            Self::DisabledScheme(at) => write!(formatter, "disabled signature scheme at {at}"),
            Self::InvalidSignature(at) => write!(formatter, "invalid {at}"),
        }
    }
}

impl std::error::Error for RoleListError {}

/// The set of counted keys belongs to this signing account alone. Check selection before counting the
/// key, even if a different scheme for the same logical key also has a valid signature.
fn check_role(
    entries: &[PublicKey],
    position: fn(usize) -> SignaturePosition,
    (address, policy): (Address, PolicyRef<'_>),
    enabled: SchemeSet,
    unsafe_schemes: &[SignatureScheme],
) -> Result<(), SignerError> {
    let mut counted = [false; MAX_LOGICAL_KEYS as usize];
    for (offset, key) in entries.iter().enumerate() {
        let at = position(offset);
        if !enabled.contains(key.scheme()) {
            return Err(SignerError::WrongScheme(at));
        }
        let index = match policy {
            PolicyRef::Initial => {
                if key.address() != address {
                    return Err(SignerError::UnauthorizedKey(at));
                }
                0
            }
            PolicyRef::Stored(active) => {
                let (index, logical) = active
                    .keys()
                    .iter()
                    .enumerate()
                    .find(|(_, logical)| logical.slots().any(|slot| slot == key))
                    .ok_or(SignerError::UnauthorizedKey(at))?;
                if logical.select(enabled, unsafe_schemes) != Some(key) {
                    return Err(SignerError::WrongScheme(at));
                }
                index
            }
        };
        // A checked policy has at most MAX_LOGICAL_KEYS non-overlapping logical keys.
        if counted[index] {
            return Err(SignerError::RepeatedKey(at));
        }
        counted[index] = true;
    }
    Ok(())
}

#[cfg(test)]
#[path = "role_lists_test.rs"]
mod role_lists_test;

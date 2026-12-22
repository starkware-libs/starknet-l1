//! Check the public keys committed by a transaction against the accounts in force at
//! its position in the block. Both native and proof-backed verification need this check.

use core::fmt;

use crate::{PolicyRef, SignaturePosition, Triplet, TripletIndex};

/// The signed choice of authorization rule. Alerts use the sender's watcher threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyAction {
    /// A row in the transfer list.
    Transfer(TripletIndex),
    /// A row in the policy change list.
    ChangePolicy(TripletIndex),
    /// A watchtower signs using its own threshold.
    Alert,
}

impl PolicyAction {
    /// The selected row, or `None` for alerts, which use a threshold.
    ///
    /// # Errors
    ///
    /// The selected row is absent from `policy`.
    pub fn triplet(self, policy: PolicyRef<'_>) -> Result<Option<Triplet>, SignerError> {
        let (rows, index) = match self {
            Self::Transfer(index) => (policy.transfer_triplets(), index),
            Self::ChangePolicy(index) => (policy.change_policy_triplets(), index),
            Self::Alert => return Ok(None),
        };
        let row = rows
            .get(usize::from(index.get()))
            .ok_or(SignerError::MissingTriplet {
                index: index.get(),
                num_rows: rows.len(),
            })?;
        Ok(Some(*row))
    }
}

impl fmt::Display for PolicyAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transfer(index) => write!(formatter, "transfer with triplet {}", index.get()),
            Self::ChangePolicy(index) => {
                write!(formatter, "policy change with triplet {}", index.get())
            }
            Self::Alert => formatter.write_str("watcher alert"),
        }
    }
}

/// Why the committed signers cannot authorize the action in the current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignerError {
    /// The signed index has no row for the chosen action.
    MissingTriplet { index: u8, num_rows: usize },
    /// The sender cannot issue an alert.
    WatcherDisabled,
    /// The required guardian account was absent, different or the sender itself.
    WrongGuardian,
    /// The guardian's own policy prevents it from signing for another account.
    GuardianDisabled,
    /// The sender list does not have the required length.
    SenderCount { expected: u8, actual: usize },
    /// The guardian list does not have the required length.
    GuardianCount { expected: u8, actual: usize },
    /// The public key is absent or fails to derive the initial address.
    UnauthorizedKey(SignaturePosition),
    /// The scheme is disabled or another slot is selected for this logical key.
    WrongScheme(SignaturePosition),
    /// A preceding signature already counted for the same logical key.
    RepeatedKey(SignaturePosition),
}

impl fmt::Display for SignerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTriplet { index, num_rows } => write!(
                formatter,
                "triplet index {index} is out of range for {num_rows} rows"
            ),
            Self::WatcherDisabled => formatter.write_str("sender cannot issue alerts"),
            Self::WrongGuardian => formatter.write_str("missing or incorrect guardian account"),
            Self::GuardianDisabled => formatter.write_str("guardian has disabled this role"),
            Self::SenderCount { expected, actual } => write!(
                formatter,
                "expected {expected} sender signatures, got {actual}"
            ),
            Self::GuardianCount { expected, actual } => write!(
                formatter,
                "expected {expected} guardian signatures, got {actual}"
            ),
            Self::UnauthorizedKey(at) => write!(formatter, "unauthorized key at {at}"),
            Self::WrongScheme(at) => write!(formatter, "wrong scheme at {at}"),
            Self::RepeatedKey(at) => write!(formatter, "logical key already counted at {at}"),
        }
    }
}

impl std::error::Error for SignerError {}

#[cfg(test)]
#[path = "policy_authorization_test.rs"]
mod policy_authorization_test;

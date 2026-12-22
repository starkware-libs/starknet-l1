//! One signed account transaction format, and the values a transaction is made of: addresses,
//! hashes, amounts, nonces and transfers. See ACCOUNT_TX_DESIGN.md, part 1.

use core::cmp::Ordering;
use core::fmt;
use core::ops::{Deref, DerefMut};
#[cfg(feature = "serde")]
use serde::{Serialize, Serializer};

use crate::decimal_string_json::decimal_string_json;
use crate::domain_tags::TX_HASH_TAG;
use crate::encoding::BoundedVec;
use crate::hash::Digest;
use crate::impl_digest_newtype;
use crate::quantities::GAS_PRICE_BYTES;
use crate::role_lists::INVALID_ROLE_LIST;
use crate::{
    AccountPolicy, Authorization, DIGEST_BYTES, Decode, DecodeError, Delay, Encode, GasPrice,
    LedgerHash, LedgerHasher, MAX_AUTHORIZATION_BYTES, MAX_SIGNATURES, METADATA_BYTES, Metadata,
    PolicyAction, PolicyError, PolicyRef, PublicKey, Reader, RoleListError, RoleLists, SchemeSet,
    SignatureScheme, SignerError, TripletIndex, decode_option, encode_option,
};

/// The version of a transaction's format: what its body's fields are and how they encode. Every
/// body carries it as its first field, so it is the first byte of the encoding and part of the
/// hash that is signed: a signature on a body of one version never authorizes a body of
/// another. A node rejects a version it does not know. A later format adds a variant here; the
/// hash tags keep their `v0`.
///
/// Encoded as one byte, the version's number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum TransactionVersion {
    /// The format with a signed triplet index and two lists of signatures.
    #[default]
    V1 = 1,
}

impl TransactionVersion {
    /// The version's number, its encoding.
    pub const fn number(self) -> u8 {
        self as u8
    }

    /// The version with that number; `None` for a version this code does not know.
    pub const fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::V1),
            _ => None,
        }
    }
}

impl fmt::Display for TransactionVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.number().fmt(formatter)
    }
}

impl Encode for TransactionVersion {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.push(self.number());
    }
}

impl Decode for TransactionVersion {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let tag = reader.read_u8()?;
        Self::from_number(tag).ok_or(DecodeError::UnknownTag {
            type_name: "TransactionVersion",
            tag,
        })
    }
}

#[cfg(feature = "serde")]
/// The version's number.
impl Serialize for TransactionVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.number())
    }
}

/// Network context for signing, verification and peer handshakes. The caller
/// supplies it when hashing. The encoded transaction contains no network ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NetworkId(pub u64);

impl Encode for NetworkId {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for NetworkId {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

decimal_string_json!(NetworkId);

/// Maximum encoded transaction body. A full policy is larger than sixteen payments.
pub const MAX_TX_BODY_BYTES: usize = 1
    + DIGEST_BYTES
    + NONCE_BYTES
    + GAS_PRICE_BYTES
    + 2
    + AccountPolicy::MAX_ENCODED_BYTES
    + 1
    + METADATA_BYTES;

/// The operation requested by a transaction. Transfers and policy changes select a policy row.
///
/// As JSON, flattened into its body: `action` names the variant in snake case, beside the
/// variant's fields.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize),
    serde(tag = "action", rename_all = "snake_case")
)]
pub enum Action {
    /// Pay the listed recipients as one batch. The list may be empty.
    Transfer {
        /// The transfer row of the policy in force that authorizes it.
        triplet_index: TripletIndex,
        transfers: Transfers,
    },
    /// Propose a complete replacement policy.
    ChangePolicy {
        /// The change row of the policy in force that authorizes it.
        triplet_index: TripletIndex,
        proposed_policy: AccountPolicy,
    },
    /// Change the alert immediately. Zero clears it.
    Alert { level: Delay },
}

impl Action {
    const TRANSFER_TAG: u8 = 0;
    const CHANGE_POLICY_TAG: u8 = 1;
    const ALERT_TAG: u8 = 2;

    /// The action to authorize and its policy row, if applicable.
    pub const fn policy_action(&self) -> PolicyAction {
        match self {
            Self::Transfer { triplet_index, .. } => PolicyAction::Transfer(*triplet_index),
            Self::ChangePolicy { triplet_index, .. } => PolicyAction::ChangePolicy(*triplet_index),
            Self::Alert { .. } => PolicyAction::Alert,
        }
    }
}

impl Encode for Action {
    fn encode_to(&self, out: &mut Vec<u8>) {
        match self {
            Self::Transfer {
                triplet_index,
                transfers,
            } => {
                out.push(Self::TRANSFER_TAG);
                triplet_index.encode_to(out);
                transfers.encode_to(out);
            }
            Self::ChangePolicy {
                triplet_index,
                proposed_policy,
            } => {
                out.push(Self::CHANGE_POLICY_TAG);
                triplet_index.encode_to(out);
                proposed_policy.encode_to(out);
            }
            Self::Alert { level } => {
                out.push(Self::ALERT_TAG);
                level.encode_to(out);
            }
        }
    }
}

impl Decode for Action {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.read_u8()? {
            Self::TRANSFER_TAG => Ok(Self::Transfer {
                triplet_index: TripletIndex::decode_from(reader)?,
                transfers: Transfers::decode_named(reader, "Action.transfers")?,
            }),
            Self::CHANGE_POLICY_TAG => Ok(Self::ChangePolicy {
                triplet_index: TripletIndex::decode_from(reader)?,
                proposed_policy: AccountPolicy::decode_from(reader)?,
            }),
            // Known durations outside the watcher range fail validation, not decoding.
            Self::ALERT_TAG => Ok(Self::Alert {
                level: Delay::decode_from(reader)?,
            }),
            tag => Err(DecodeError::UnknownTag {
                type_name: "Action",
                tag,
            }),
        }
    }
}

/// The bytes signed by both roles after prefixing the network ID.
///
/// As JSON, its fields by name, with the action's fields beside them (see [`Action`]) and
/// `metadata` `null` for none.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct TxBody {
    /// The first byte of the signed body.
    pub version: TransactionVersion,
    /// The account whose nonce and balance are charged.
    pub sender: Address,
    /// The sender's expected nonce at inclusion.
    pub nonce: Nonce,
    /// Price paid per unit of gas.
    pub price: GasPrice,
    /// The action and any selected triplet index.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub action: Action,
    /// Optional signed bytes with no execution effect. All zeros differs from absence.
    pub metadata: Option<Metadata>,
}

impl TxBody {
    /// Largest body including the action and optional metadata, in bytes.
    pub const MAX_ENCODED_BYTES: usize = MAX_TX_BODY_BYTES;

    /// The encoded size used for gas and peer limits.
    pub fn encoded_len(&self) -> usize {
        let action_bytes = match &self.action {
            Action::Transfer { transfers, .. } => 1 + 1 + transfers.len() * TRANSFER_BYTES,
            Action::ChangePolicy {
                proposed_policy: policy,
                ..
            } => 1 + policy.encoded_len(),
            Action::Alert { .. } => 1,
        };
        1 + DIGEST_BYTES
            + NONCE_BYTES
            + GAS_PRICE_BYTES
            + 1
            + action_bytes
            + 1
            + self.metadata.map_or(0, |_| METADATA_BYTES)
    }

    /// Validates the action under the network's enabled signature schemes.
    ///
    /// # Errors
    ///
    /// Returns the first invalid recipient or policy constraint.
    pub fn check(&self, enabled: SchemeSet) -> Result<(), TxBodyError> {
        match &self.action {
            Action::Transfer { transfers, .. } => {
                if !have_positive_amounts(transfers.as_slice()) {
                    return Err(TxBodyError::ZeroTransferAmount);
                }
                check_recipients(self.sender, transfers)
            }
            Action::Alert { level } if !level.is_alert_level() => {
                Err(TxBodyError::InvalidAlertLevel)
            }
            Action::ChangePolicy {
                proposed_policy: policy,
                ..
            } => policy
                .check_for_account(self.sender, enabled)
                .map_err(TxBodyError::InvalidPolicy),
            Action::Alert { .. } => Ok(()),
        }
    }

    /// Authorize the committed signers using the policies in force at this block position.
    /// Resolve due changes in the lookup and return the initial policy for an unconfigured account.
    /// Only a row requiring a guardian reads that account. The returned delay excludes alerts.
    ///
    /// # Errors
    ///
    /// Rejects a missing row, a disabled role, a wrong count or an ineligible key.
    pub fn authorize<'a>(
        &self,
        signers: &RoleLists<PublicKey>,
        mut policy_at: impl FnMut(Address) -> PolicyRef<'a>,
        enabled: SchemeSet,
        unsafe_schemes: &[SignatureScheme],
    ) -> Result<Delay, SignerError> {
        let sender = policy_at(self.sender);
        signers.authorize(
            self.action.policy_action(),
            (self.sender, sender),
            || {
                sender
                    .guardian()
                    .map(|address| (address, policy_at(address)))
            },
            enabled,
            unsafe_schemes,
        )
    }

    /// The transaction ID and signing digest. The network comes from the caller.
    pub fn tx_hash(&self, network: NetworkId) -> TxHash {
        let mut input = network.encode();
        self.encode_to(&mut input);
        TxHash(LedgerHasher::hash(TX_HASH_TAG, &input))
    }
}

impl Encode for TxBody {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.version.encode_to(out);
        self.sender.encode_to(out);
        self.nonce.encode_to(out);
        self.price.encode_to(out);
        self.action.encode_to(out);
        encode_option(self.metadata.as_ref(), out);
    }
}

impl Decode for TxBody {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: TransactionVersion::decode_from(reader)?,
            sender: Address::decode_from(reader)?,
            nonce: Nonce::decode_from(reader)?,
            price: GasPrice::decode_from(reader)?,
            action: Action::decode_from(reader)?,
            metadata: decode_option(reader, "TxBody.metadata")?,
        })
    }
}

/// Check the signed recipient order without changing the payment the sender approved.
///
/// # Errors
///
/// Reject the sender anywhere in the list, then the first equal or descending pair.
pub fn check_recipients(sender: Address, transfers: &Transfers) -> Result<(), TxBodyError> {
    let entries = transfers.as_slice();
    if entries.iter().any(|entry| entry.recipient == sender) {
        return Err(TxBodyError::SelfTransfer);
    }
    for [left, right] in entries.array_windows() {
        match left.recipient.cmp(&right.recipient) {
            Ordering::Equal => return Err(TxBodyError::DuplicateRecipient),
            Ordering::Greater => return Err(TxBodyError::InvalidRecipientOrder),
            Ordering::Less => {}
        }
    }
    Ok(())
}

/// A decoded body that cannot be included under the network's rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxBodyError {
    /// At least one listed recipient would receive zero units.
    ZeroTransferAmount,
    /// The sender appears among the recipients.
    SelfTransfer,
    /// Two adjacent entries have the same recipient.
    DuplicateRecipient,
    /// A recipient address precedes its predecessor in byte order.
    InvalidRecipientOrder,
    /// An alert must be zero or a delay from two hours through two weeks inclusive.
    InvalidAlertLevel,
    /// The proposed policy fails a rule for the sender or the network.
    InvalidPolicy(PolicyError),
}

impl fmt::Display for TxBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroTransferAmount => {
                formatter.write_str("every transfer amount must be positive")
            }
            Self::SelfTransfer => formatter.write_str("the sender cannot be a recipient"),
            Self::DuplicateRecipient => formatter.write_str("duplicate recipient"),
            Self::InvalidRecipientOrder => formatter.write_str("recipient addresses must increase"),
            Self::InvalidAlertLevel => formatter.write_str("invalid watcher alert level"),
            Self::InvalidPolicy(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TxBodyError {}

/// A transaction body followed by its authorization, without framing.
///
/// Use [`Self::decode_exact`] for the action, role and index of a signer error.
/// Generic decoding reports only that the signer list is invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// The signed fields that determine the transaction ID.
    pub body: TxBody,
    /// Sender entries followed by guardian entries. Neither list enters the ID.
    pub authorization: RoleLists<Authorization>,
}

impl Transaction {
    /// Largest signed transaction in bytes, including one count byte per role.
    pub const MAX_ENCODED_BYTES: usize =
        MAX_TX_BODY_BYTES + 2 + MAX_SIGNATURES as usize * MAX_AUTHORIZATION_BYTES;

    /// Decode a complete signed transaction, identifying the role and entry of a signer list error.
    ///
    /// # Errors
    ///
    /// Rejects malformed fields, duplicate or out-of-order signers and trailing bytes.
    pub fn decode_exact(bytes: &[u8]) -> Result<Self, TransactionDecodeError> {
        let mut reader = Reader::new(bytes);
        let transaction = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(transaction)
    }

    /// Only the body enters the signing digest.
    pub fn tx_hash(&self, network: NetworkId) -> TxHash {
        self.body.tx_hash(network)
    }

    /// Body and both counted signature lists, in bytes.
    pub fn encoded_len(&self) -> usize {
        self.body.encoded_len()
            + 2
            + self
                .authorization
                .entries()
                .map(|(_, entry)| entry.encoded_len())
                .sum::<usize>()
    }

    pub const fn sender(&self) -> Address {
        self.body.sender
    }

    pub const fn nonce(&self) -> Nonce {
        self.body.nonce
    }

    pub fn num_signatures(&self) -> usize {
        self.authorization.sender().len() + self.authorization.guardian().len()
    }

    /// Only single-signature copies can use the single-signature proof path.
    pub fn sole_signature(&self) -> Option<&Authorization> {
        match (self.authorization.sender(), self.authorization.guardian()) {
            ([entry], []) | ([], [entry]) => Some(entry),
            _ => None,
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, TransactionDecodeError> {
        let body = TxBody::decode_from(reader)?;
        let authorization =
            RoleLists::decode_with(reader, |error| TransactionDecodeError::InvalidSignatures {
                action: body.action.policy_action(),
                error,
            })?;
        Ok(Self {
            body,
            authorization,
        })
    }
}

impl Encode for Transaction {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.body.encode_to(out);
        self.authorization.encode_to(out);
    }
}

impl Decode for Transaction {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::read(reader).map_err(|error| match error {
            TransactionDecodeError::Encoding(error) => error,
            TransactionDecodeError::InvalidSignatures { .. } => INVALID_ROLE_LIST,
        })
    }
}

/// Why a signed transaction could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionDecodeError {
    /// A malformed field, truncated input or trailing bytes.
    Encoding(DecodeError),
    /// The action distinguishes a watcher from an owner in the sender list.
    InvalidSignatures {
        action: PolicyAction,
        error: RoleListError,
    },
}

impl From<DecodeError> for TransactionDecodeError {
    fn from(error: DecodeError) -> Self {
        Self::Encoding(error)
    }
}

impl fmt::Display for TransactionDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encoding(error) => error.fmt(formatter),
            Self::InvalidSignatures { action, error } => write!(formatter, "{error} for {action}"),
        }
    }
}

impl std::error::Error for TransactionDecodeError {}

/// Most transfers in one transaction: a body holds 0 to 16, and longer lists are rejected when
/// built or decoded. The value is a placeholder (`docs/agents/WORKING_DESIGN.md`, item 33,
/// "Bounds on a transaction").
pub const MAX_RECIPIENTS: usize = Transfers::MAX_LEN;
/// Bytes of an encoded [`Amount`].
pub const AMOUNT_BYTES: usize = 16;
/// Bytes of an encoded [`Nonce`].
pub const NONCE_BYTES: usize = 8;
/// Bytes of an encoded [`Transfer`]: the recipient, then the amount.
pub const TRANSFER_BYTES: usize = DIGEST_BYTES + AMOUNT_BYTES;

/// An account address. Under the default policy it is the hash of the account's public
/// key (see the `authorization` module).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct Address(pub Digest);

impl_digest_newtype!(Address);

/// A transaction hash. In type names here, `Tx` abbreviates "transaction".
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct TxHash(pub Digest);

impl_digest_newtype!(TxHash);

/// Hash of a public key and its signature scheme.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct KeyHash(pub Digest);

impl_digest_newtype!(KeyHash);

/// The decimals of the unit: one STRK is 10^`UNIT_DECIMALS` base units, as STRK has on
/// Starknet. No rule of the ledger reads it: only what says an amount in another unit than
/// the base one does.
pub const UNIT_DECIMALS: u32 = 18;

/// An amount of STRK in base units. As JSON, a decimal string: a `u128` does not fit a JSON
/// number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Amount(pub u128);

impl Amount {
    /// `self + other`, or `None` if the sum does not fit a `u128`.
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }

    /// `self - other`, or `None` if `other` is above `self`.
    pub const fn checked_sub(self, other: Self) -> Option<Self> {
        match self.0.checked_sub(other.0) {
            Some(difference) => Some(Self(difference)),
            None => None,
        }
    }
}

impl Deref for Amount {
    type Target = u128;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Amount {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl fmt::Display for Amount {
    /// The amount in base units, as a plain integer.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl Encode for Amount {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0.to_le_bytes());
    }
}

impl Decode for Amount {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u128().map(Self)
    }
}

decimal_string_json!(Amount);

/// An account's sequence number. It starts at zero and advances by one with every
/// transaction of the account that executes; a transaction carries the nonce it expects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Nonce(pub u64);

impl Deref for Nonce {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for Nonce {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl Encode for Nonce {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0.to_le_bytes());
    }
}

impl Decode for Nonce {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

decimal_string_json!(Nonce);

/// One transfer of a transaction: `amount` to `recipient`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Transfer {
    pub recipient: Address,
    pub amount: Amount,
}

impl Encode for Transfer {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.recipient.encode_to(out);
        self.amount.encode_to(out);
    }
}

impl Decode for Transfer {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            recipient: Address::decode_from(reader)?,
            amount: Amount::decode_from(reader)?,
        })
    }
}

/// The transfers of one transaction, at most [`MAX_RECIPIENTS`].
pub type Transfers = BoundedVec<Transfer, 16>;

/// Whether every one of `transfers` moves a positive amount (the Amount rule); true of no
/// transfers. A zero amount would move nothing and create an empty record, which the state
/// cannot tell from no record.
pub fn have_positive_amounts(transfers: &[Transfer]) -> bool {
    transfers.iter().all(|transfer| *transfer.amount > 0)
}

/// The sum of the amounts of `transfers`, or `None` if it overflows a `u128`: what they take
/// from the sender's balance.
pub fn total_amount(transfers: &[Transfer]) -> Option<Amount> {
    transfers.iter().try_fold(Amount(0), |total, transfer| {
        total.checked_add(transfer.amount)
    })
}

#[cfg(test)]
#[path = "transaction_test.rs"]
mod transaction_test;

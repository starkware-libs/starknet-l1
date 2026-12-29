//! A wallet request names the action and which lists sign it (its signing mode). The signed
//! body selects a policy row. Each key signs the same network-bound hash and joins its role's
//! list, one key at a time.

use std::fmt;

use serde::{Deserialize, Serialize};
use starknet_pq_ledger_core::transaction::{
    MAX_RECIPIENTS, Transaction, TxBodyError, check_recipients, total_amount,
};
use starknet_pq_ledger_core::{
    Action, Address, Amount, BalanceError, BoundedVec, ChainId, Delay, Encode, GasPrice,
    MAX_GUARDIAN_SIGNATURES, MAX_LOGICAL_KEYS, Metadata, Nonce, OverCapError, PolicyRef, PublicKey,
    RoleListError, RoleLists, SigningKey, TokenId, TransactionVersion, Transfer, Transfers,
    TripletIndex, TxBody, balance_after, decode_exact, inclusion_gas, num_new_recipients,
};

use crate::decimal_amount::{AmountError, parse_amount};
use crate::hex_bytes::{HexError, parse_address, parse_digest, to_hex};
use crate::policy_fields::{PolicyFieldError, policy_from_view, public_key};
use crate::transaction_view::{KeyView, PolicyView};

fn deserialize_chain_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<ChainId, D::Error> {
    let name = String::deserialize(input)?;
    name.parse().map_err(serde::de::Error::custom)
}

/// An action to sign. Amounts and the price per gas are decimal strings in base units.
/// Addresses use `0x` hex.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActionRequest {
    /// The id of the network the transaction is for, as `spq_getNetwork` gives it. It is part
    /// of what is signed: a node of another network never includes the transaction.
    #[serde(deserialize_with = "deserialize_chain_id")]
    pub chain_id: ChainId,
    /// The nonce the sender's account is at: the transaction uses it.
    pub nonce: u64,
    /// The signed bid per gas.
    pub price: String,
    /// Who signs: the owner alone, the owner and the guardian, or the guardian alone.
    pub signing_mode: SigningMode,
    /// The account that sends and pays. Absent for the signing key's own account, which is
    /// the sender of every action but a recovery: the guardian signs that for the account it
    /// guards, so a recovery names its sender.
    #[serde(default)]
    pub sender: Option<String>,
    pub action: ActionKindRequest,
    /// The transaction's metadata, `0x` and 64 hex digits; absent for none.
    #[serde(default)]
    pub metadata: Option<String>,
}

/// Which lists of signatures an action carries: the owner's, both, or the guardian's alone.
/// The body carries the triplet index.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SigningMode {
    Owner,
    Both,
    Guardian,
}

/// The list of a transaction's signatures a key signs in: the sender list for the account's
/// own keys, the guardian list for its guardian's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignerRole {
    Owner,
    Guardian,
}

impl SignerRole {
    /// The most keys that sign in this role's list: [`MAX_LOGICAL_KEYS`] of the account's,
    /// [`MAX_GUARDIAN_SIGNATURES`] of its guardian's.
    pub const fn max_signatures(self) -> u16 {
        match self {
            Self::Owner => MAX_LOGICAL_KEYS,
            Self::Guardian => MAX_GUARDIAN_SIGNATURES,
        }
    }
}

impl fmt::Display for SignerRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Owner => "owner",
            Self::Guardian => "guardian",
        })
    }
}

/// What an [`ActionRequest`] does, named by its `kind`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ActionKindRequest {
    /// Pay up to `MAX_RECIPIENTS` recipients in order.
    Transfers {
        triplet_index: u8,
        transfers: Vec<TransferLine>,
        /// Exercise the node's rejection of a zero amount with checks off.
        #[serde(default)]
        allow_zero_amounts: bool,
        /// Exercise the node's rejection of a self-payment with checks off.
        #[serde(default)]
        allow_self_transfer: bool,
    },
    /// The selected authorization row and full proposed policy.
    ChangePolicy {
        triplet_index: u8,
        /// Whether the change cancels the sender's waiting transfers and blocks new ones
        /// until the proposed policy is in force.
        stop_actions: bool,
        proposed_policy: PolicyView,
    },
    /// A watcher sets or clears its own level.
    Alert { level: u8 },
}

/// One recipient of an action of transfers and the amount it gets.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferLine {
    /// The recipient's address, `0x` and 64 hex digits.
    pub recipient: String,
    /// The amount, a decimal string: positive, or `0` when the action allows zero amounts
    /// (`allow_zero_amounts`).
    pub amount: String,
}

/// Why an [`ActionRequest`] gives no action, or an action cannot be priced or signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// An amount, balance or price is malformed.
    Amount { field: String, error: AmountError },
    /// The sender is not an address.
    Sender(HexError),
    /// A recovery, which the guardian signs for the account it guards, names no sender.
    RecoveryWithoutSender,
    /// The recipient of transfer `index` is not an address.
    Recipient { index: usize, error: HexError },
    /// The metadata is not `0x` and 64 hex digits.
    Metadata(HexError),
    /// A new recipient to price for is not an address.
    NewRecipient(HexError),
    /// The context lists `num_new_recipients` new recipients, above the 16 a body can pay.
    TooManyNewRecipients { num_new_recipients: usize },
    /// The body's sender is not the signing key's own account, and the context does not give
    /// its policy: a recovery is priced by the policy of the account it recovers.
    NoSenderPolicy,
    /// The signed recipient list violates a body rule.
    Recipients(TxBodyError),
    /// The request has `num_transfers` transfers, above the 16 a body holds.
    TooManyTransfers { num_transfers: usize },
    /// Transfer `index` moves nothing (the Amount rule), and the request does not allow it.
    ZeroAmount { index: usize },
    /// An index above the protocol limit.
    InvalidTripletIndex,
    /// The unchecked policy test did not produce a policy decoding error.
    NotInvalidPolicy,
    /// An invalid alert level.
    AlertLevel { level: u8 },
    /// A field of the active or proposed policy, or a signing key, is malformed.
    Policy(PolicyFieldError),
    /// The transfer total, maximum fee or estimated debit exceeds a `u128`.
    Overflow,
    /// The preview counts `count` signatures in the list of `role`, a list the signing mode
    /// names: none, or more than [`SignerRole::max_signatures`].
    SignatureCount { role: SignerRole, count: u8 },
    /// A signing role did not supply the expected number of public keys.
    MissingKeys { role: SignerRole, count: u8 },
    /// A signing list has repeated keys.
    Signers(RoleListError),
    /// A read count exceeds the protocol limit.
    Reads(OverCapError),
    /// The list of `role` already holds its most signatures.
    TooManySignatures { role: SignerRole },
    /// The list of `role` already holds this key's signature.
    DuplicateSigner { role: SignerRole },
}

impl fmt::Display for ActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amount { field, error } => write!(formatter, "{field}: {error}"),
            Self::Sender(error) => write!(formatter, "sender: {error}"),
            Self::RecoveryWithoutSender => write!(
                formatter,
                "a recovery names the account it recovers as its sender"
            ),
            Self::Recipient { index, error } => {
                write!(formatter, "recipient of transfer {index}: {error}")
            }
            Self::Metadata(error) => write!(formatter, "metadata: {error}"),
            Self::NewRecipient(error) => write!(formatter, "new recipient: {error}"),
            Self::TooManyNewRecipients { num_new_recipients } => write!(
                formatter,
                "{num_new_recipients} new recipients, above the {MAX_RECIPIENTS} a transaction pays"
            ),
            Self::NoSenderPolicy => write!(
                formatter,
                "the sender's policy is needed: the sender is not this key's account"
            ),
            Self::Recipients(error) => error.fmt(formatter),
            Self::TooManyTransfers { num_transfers } => write!(
                formatter,
                "{num_transfers} transfers, above the {MAX_RECIPIENTS} a transaction holds"
            ),
            Self::ZeroAmount { index } => write!(formatter, "transfer {index} moves nothing"),
            Self::InvalidTripletIndex => formatter.write_str("invalid triplet index"),
            Self::NotInvalidPolicy => formatter.write_str("expected an invalid policy change"),
            Self::AlertLevel { level } => write!(formatter, "invalid alert level {level}"),
            Self::Policy(error) => write!(formatter, "{error}"),
            Self::Overflow => write!(formatter, "an amount or a fee does not fit 128 bits"),
            Self::SignatureCount { role, count } => write!(
                formatter,
                "{count} {role} signatures: a list that signs holds 1 to {}",
                role.max_signatures()
            ),
            Self::MissingKeys { role, count } => {
                write!(
                    formatter,
                    "a preview needs exactly {count} {role} signing keys"
                )
            }
            Self::TooManySignatures { role } => write!(
                formatter,
                "the {role} list already holds its {} signatures",
                role.max_signatures()
            ),
            Self::DuplicateSigner { role } => {
                write!(formatter, "the {role} list already holds this key")
            }
            Self::Signers(error) => error.fmt(formatter),
            Self::Reads(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ActionError {}

/// The body of the action `request` asks for. The sender is the request's, or else the
/// signing account at `own_address`.
///
/// # Errors
///
/// An [`ActionError`] for the first field that gives no valid body.
pub fn tx_body(own_address: Address, request: &ActionRequest) -> Result<TxBody, ActionError> {
    let sender = match &request.sender {
        Some(text) => parse_address(text).map_err(ActionError::Sender)?,
        None if request.signing_mode == SigningMode::Guardian => {
            return Err(ActionError::RecoveryWithoutSender);
        }
        None => own_address,
    };
    let metadata = request
        .metadata
        .as_deref()
        .map(|text| parse_digest(text).map(|digest| Metadata(digest.0)))
        .transpose()
        .map_err(ActionError::Metadata)?;
    Ok(TxBody {
        version: TransactionVersion::V1,
        sender,
        nonce: Nonce(request.nonce),
        price: GasPrice(amount_field("price", &request.price)?),
        action: action(sender, &request.action)?,
        metadata,
    })
}

fn action(sender: Address, request: &ActionKindRequest) -> Result<Action, ActionError> {
    let row = |index| TripletIndex::new(index).ok_or(ActionError::InvalidTripletIndex);
    Ok(match request {
        ActionKindRequest::Transfers {
            triplet_index,
            transfers,
            allow_zero_amounts,
            allow_self_transfer,
        } => {
            let index = row(*triplet_index)?;
            let payments = transfer_list(transfers, *allow_zero_amounts)?;
            match check_recipients(sender, &payments) {
                Ok(()) => {}
                Err(TxBodyError::SelfTransfer) if *allow_self_transfer => {}
                Err(error) => return Err(ActionError::Recipients(error)),
            }
            Action::Transfer {
                triplet_index: index,
                token_id: TokenId::Strk,
                transfers: payments,
            }
        }
        ActionKindRequest::ChangePolicy {
            triplet_index,
            stop_actions,
            proposed_policy,
        } => Action::ChangePolicy {
            triplet_index: row(*triplet_index)?,
            stop_actions: *stop_actions,
            proposed_policy: policy_from_view(proposed_policy).map_err(ActionError::Policy)?,
        },
        ActionKindRequest::Alert { level } => {
            let invalid = ActionError::AlertLevel { level: *level };
            let value = decode_exact::<Delay>(&[*level]).map_err(|_| invalid.clone())?;
            if !value.is_alert_level() {
                return Err(invalid);
            }
            Action::Alert { level: value }
        }
    })
}

fn transfer_list(
    lines: &[TransferLine],
    allow_zero_amounts: bool,
) -> Result<Transfers, ActionError> {
    // The cap before any line is parsed, so a long list from the page costs no parsing.
    if lines.len() > MAX_RECIPIENTS {
        return Err(ActionError::TooManyTransfers {
            num_transfers: lines.len(),
        });
    }
    let mut transfers = Vec::with_capacity(lines.len());
    let mut total_amount = 0u128;
    for (index, line) in lines.iter().enumerate() {
        let recipient = parse_address(&line.recipient)
            .map_err(|error| ActionError::Recipient { index, error })?;
        let amount = amount_field(&format!("amount of transfer {index}"), &line.amount)?;
        if amount == 0 && !allow_zero_amounts {
            return Err(ActionError::ZeroAmount { index });
        }
        total_amount = total_amount
            .checked_add(amount)
            .ok_or(ActionError::Overflow)?;
        transfers.push(Transfer {
            recipient,
            amount: Amount(amount),
        });
    }
    Ok(Transfers::new(transfers).expect("at most MAX_RECIPIENTS transfers, checked above"))
}

pub(crate) fn amount_field(field: &str, text: &str) -> Result<u128, ActionError> {
    parse_amount(text).map_err(|error| ActionError::Amount {
        field: field.to_owned(),
        error,
    })
}

/// What the node's state says about an action's cost, as the page reads it from the node API:
/// what an action's gas depends on beyond its body.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewContext {
    /// The sender's policy in force (`spq_getAccount`'s `policy_state.in_force`). Absent, the
    /// signing account defaults to its initial single-key policy.
    #[serde(default)]
    pub policy: Option<PolicyView>,
    /// The recipients with no account record yet; every other one has a record.
    #[serde(default)]
    pub new_recipients: Vec<String>,
    /// Whether the transfers wait, and pay for their row of the queue: the account's transfer
    /// delay, or an active alert of one of its watchtowers, is above zero. Absent: whether the
    /// sender's policy has a transfer delay, which leaves out the alerts, which only the
    /// page reads.
    #[serde(default)]
    pub waits: Option<bool>,
    /// The sender's balance, a decimal string.
    pub balance: String,
    /// How many of the account's keys sign when the signing mode has the owner sign: the
    /// owner threshold of the rule, or the watcher threshold of an alert. One when absent.
    #[serde(default = "one_signature")]
    pub num_owner_signatures: u8,
    /// How many of the guardian's keys sign when the signing mode has the guardian sign: its
    /// threshold as a guardian. One when absent.
    #[serde(default = "one_signature")]
    pub num_guardian_signatures: u8,
    /// Owner public keys. Omitted means empty, which gives [`ActionError::MissingKeys`]
    /// when the owner signs.
    #[serde(default)]
    pub owner_keys: Vec<KeyView>,
    /// Guardian public keys. Omitted means empty, which gives [`ActionError::MissingKeys`]
    /// when the guardian signs.
    #[serde(default)]
    pub guardian_keys: Vec<KeyView>,
    /// Distinct watchtowers needed for delay and history checks across both roles.
    /// Omission prices zero reads in the estimate. The maximum still covers all reads.
    #[serde(default)]
    pub num_watchers: usize,
}

const fn one_signature() -> u8 {
    1
}

/// What an action costs and leaves, as the node computes it. Amounts are decimal strings.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActionPreview {
    /// Whether it was priced as transfers that wait for their release: `context.waits`, or the
    /// sender's transfer delay. Always `false` for a change or an alert.
    pub waits: bool,
    /// Bytes of the encoded body.
    pub body_bytes: usize,
    /// Inclusion gas at the selected head with the supplied signers.
    pub gas: u64,
    /// Portion of the estimate for creating recipient accounts.
    pub new_account_gas: u64,
    /// Upper bound across states for the selected keys.
    pub max_gas: u64,
    /// The sum of the amounts; "0" for an action that is not one of transfers.
    pub total_amount: String,
    /// Estimated fee in STRK base units, equal to the estimated gas times the signed price.
    pub estimated_fee: String,
    /// Maximum fee in STRK base units for the applicable upper bound.
    pub max_fee: String,
    /// Balance after the estimated fee and any immediate payments.
    pub balance_after: Option<String>,
}

/// The cost of sending `body` in the state `context` describes, where the sender's
/// policy defaults to the initial policy only for the signing account.
///
/// # Errors
///
/// [`ActionError::Signers`] for duplicate keys, [`ActionError::Reads`] for excess reads,
/// [`ActionError::SignatureCount`] for a count of none or above its list's cap in a list the
/// signing mode names, [`ActionError::MissingKeys`] for a different number of public keys,
/// [`ActionError::Policy`] for a malformed policy or signing key,
/// [`ActionError::NoSenderPolicy`] for a sender other than `own_address`
/// and a context without its policy, [`ActionError::TooManyNewRecipients`] for more new
/// recipients than a body holds transfers,
/// [`ActionError::Amount`] or [`ActionError::NewRecipient`] for a malformed field
/// of the context, and [`ActionError::Overflow`] if the transfer total, maximum fee or
/// estimated debit does not fit a `u128`.
pub fn preview_action(
    own_address: Address,
    body: &TxBody,
    signing_mode: SigningMode,
    context: &PreviewContext,
) -> Result<ActionPreview, ActionError> {
    let policy = context
        .policy
        .as_ref()
        .map(policy_from_view)
        .transpose()
        .map_err(ActionError::Policy)?;
    if body.sender != own_address && policy.is_none() {
        return Err(ActionError::NoSenderPolicy);
    }
    let active = policy
        .as_ref()
        .map_or(PolicyRef::Initial, PolicyRef::Stored);
    let signers = preview_signers(signing_mode, context)?;
    let num_listed = context.new_recipients.len();
    if num_listed > MAX_RECIPIENTS {
        return Err(ActionError::TooManyNewRecipients {
            num_new_recipients: num_listed,
        });
    }
    let new_recipients = context
        .new_recipients
        .iter()
        .map(|text| parse_address(text).map_err(ActionError::NewRecipient))
        .collect::<Result<Vec<_>, _>>()?;
    let record_exists = |recipient: &Address| !new_recipients.contains(recipient);
    let waits = match &body.action {
        Action::Transfer {
            triplet_index: index,
            ..
        } => context.waits.unwrap_or_else(|| {
            active
                .transfer_triplets()
                .get(usize::from(index.get()))
                .is_some_and(|row| row.delay() != Delay::Zero)
        }),
        _ => false,
    };
    let num_new_recipients = match &body.action {
        Action::Transfer { transfers, .. } => {
            num_new_recipients(transfers.as_slice(), record_exists)
        }
        Action::ChangePolicy { .. } | Action::Alert { .. } => 0,
    };
    let state = inclusion_gas::InclusionGasContext {
        active_policy: active,
        num_watchers: context.num_watchers,
        num_new_recipients,
        delayed: waits,
    };
    let gas = inclusion_gas::calculate(body, &signers, state).map_err(ActionError::Reads)?;
    let max_gas = inclusion_gas::upper_bound_with_signers(body, &signers);
    let balance = amount_field("balance", &context.balance)?;
    let fee = gas.checked_mul(body.price).ok_or(ActionError::Overflow)?;
    let max_fee = max_gas
        .checked_mul(body.price)
        .ok_or(ActionError::Overflow)?;
    let amount = match &body.action {
        Action::Transfer { transfers, .. } => {
            total_amount(transfers.as_slice()).ok_or(ActionError::Overflow)?
        }
        _ => Amount(0),
    };
    let due_now = if waits { Amount(0) } else { amount };
    let remaining = match balance_after(Amount(balance), due_now, fee) {
        Ok(left) => Some(left.to_string()),
        Err(BalanceError::NotCovered) => None,
        Err(BalanceError::Overflow) => return Err(ActionError::Overflow),
    };
    Ok(ActionPreview {
        waits,
        body_bytes: body.encoded_len(),
        gas: gas.0,
        new_account_gas: inclusion_gas::NEW_ACCOUNT
            .0
            .checked_mul(u64::try_from(num_new_recipients).expect("at most 16 transfers"))
            .expect("creating at most 16 accounts fits in u64 gas"),
        max_gas: max_gas.0,
        total_amount: amount.to_string(),
        estimated_fee: fee.to_string(),
        max_fee: max_fee.to_string(),
        balance_after: remaining,
    })
}

/// Return the ordered public keys for every signing role.
fn preview_signers(
    mode: SigningMode,
    context: &PreviewContext,
) -> Result<RoleLists<PublicKey>, ActionError> {
    fn keys<const MAX: u16>(
        role: SignerRole,
        signs: bool,
        count: u8,
        slots: &[KeyView],
    ) -> Result<BoundedVec<PublicKey, MAX>, ActionError> {
        if !signs {
            return Ok(BoundedVec::new(vec![]).expect("an empty role fits"));
        }
        if count == 0 || u16::from(count) > MAX {
            return Err(ActionError::SignatureCount { role, count });
        }
        if slots.len() != usize::from(count) {
            return Err(ActionError::MissingKeys { role, count });
        }
        let mut keys = slots
            .iter()
            .map(public_key)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ActionError::Policy)?;
        keys.sort_unstable();
        Ok(BoundedVec::new(keys).expect("signature count checked above"))
    }
    let owner_signs = mode != SigningMode::Guardian;
    let guardian_signs = mode != SigningMode::Owner;
    let owners = keys(
        SignerRole::Owner,
        owner_signs,
        context.num_owner_signatures,
        &context.owner_keys,
    )?;
    let guardians = keys(
        SignerRole::Guardian,
        guardian_signs,
        context.num_guardian_signatures,
        &context.guardian_keys,
    )?;
    RoleLists::new(owners, guardians).map_err(ActionError::Signers)
}

/// A signed transaction, ready for `spq_submitTransaction`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SignedAction {
    /// The transaction's hash, `0x` hex: the hash of the chain ID and its body, under the transaction hash's tag.
    pub hash: String,
    /// The transaction's canonical encoding, `0x` hex: the body, then the authorization.
    pub raw: String,
    /// Bytes of the encoded body.
    pub body_bytes: usize,
    /// Bytes of the whole encoded transaction.
    pub transaction_bytes: usize,
}

/// The transaction of `body` with no signature: what a wallet adds each key's signature to
/// ([`add_signature`]), and what it asks a guardian in another wallet to sign.
pub fn unsigned_transaction(body: TxBody) -> Transaction {
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(None, None),
    }
}

/// `transaction` with the signature of `key` over its hash on `chain_id` added to the list of
/// `role`, where the ledger's order of public keys puts it, so that the lists are in the order a
/// node requires whatever order the keys sign in. The signatures it already carries are kept
/// as they are: whether they are valid, and whether the keys may sign for the account, is for
/// the caller and the node to check.
///
/// # Errors
///
/// [`ActionError::TooManySignatures`] when the list of `role` is full, and
/// [`ActionError::DuplicateSigner`] when it already holds this key (found before the key
/// signs).
pub fn add_signature(
    transaction: Transaction,
    chain_id: ChainId,
    role: SignerRole,
    key: &SigningKey,
) -> Result<Transaction, ActionError> {
    let Transaction {
        body,
        authorization,
    } = transaction;
    let mut sender = authorization.sender().to_vec();
    let mut guardian = authorization.guardian().to_vec();
    let list = match role {
        SignerRole::Owner => &mut sender,
        SignerRole::Guardian => &mut guardian,
    };
    if list.len() >= usize::from(role.max_signatures()) {
        return Err(ActionError::TooManySignatures { role });
    }
    let Err(position) = list.binary_search_by(|entry| entry.public_key().cmp(key.public_key()))
    else {
        return Err(ActionError::DuplicateSigner { role });
    };
    list.insert(position, key.authorize_tx(&body.tx_hash(chain_id)));
    let authorization = RoleLists::new(
        BoundedVec::new(sender).expect(
            "the owner list: as the transaction held it, or below its cap before one was added",
        ),
        BoundedVec::new(guardian).expect(
            "the guardian list: as the transaction held it, or below its cap before one was added",
        ),
    )
    .expect("each list was in order, and the new key goes where it sorts and is not in its list");
    Ok(Transaction {
        body,
        authorization,
    })
}

/// The encoding of `transaction`, with its hash on `chain_id`: what a wallet submits, or shares
/// with a guardian in another wallet.
pub fn encode_action(transaction: &Transaction, chain_id: ChainId) -> SignedAction {
    let raw = transaction.encode();
    SignedAction {
        hash: to_hex(transaction.body.tx_hash(chain_id).as_bytes()),
        raw: to_hex(&raw),
        body_bytes: transaction.body.encoded_len(),
        transaction_bytes: raw.len(),
    }
}

#[cfg(test)]
#[path = "action_test.rs"]
mod action_test;

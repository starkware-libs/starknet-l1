//! Decode the signed transaction with the network selected by the wallet.

use serde::{Deserialize, Serialize};
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Authorization, ChainId, PolicyRef, Transaction, TransactionDecodeError,
    Triplet,
};

use crate::hex_bytes::to_hex;

/// Decoded signed transaction for the wallet inspector, including byte counts and verification.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TransactionView {
    pub hash: String,
    pub version: u8,
    pub sender: String,
    pub nonce: u64,
    pub price: String,
    pub action: &'static str,
    pub triplet_index: Option<u8>,
    pub token_id: Option<u16>,
    pub transfers: Vec<TransferView>,
    /// Whether a policy change cancels the sender's transfers. Absent for other actions.
    pub stop_actions: Option<bool>,
    pub proposed_policy: Option<PolicyView>,
    /// Alert delay tag, with zero to clear. Absent for other actions.
    pub alert_level: Option<u8>,
    pub metadata: Option<String>,
    pub sender_signers: Vec<SignerView>,
    pub guardian_signers: Vec<SignerView>,
    /// Whether all signatures verify for the selected network. Account rules are checked by the node.
    pub signatures_verify: bool,
    pub body_bytes: usize,
    pub transaction_bytes: usize,
}

/// One transfer destination with a decimal amount.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TransferView {
    pub recipient: String,
    pub amount: String,
}

/// Complete proposed policy in the order the wallet signs and displays.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PolicyView {
    pub keys: Vec<LogicalKeyView>,
    pub transfer_triplets: Vec<TripletView>,
    pub change_policy_triplets: Vec<TripletView>,
    pub guardian: Option<String>,
    pub watchers: Vec<String>,
    pub threshold_as_guardian: Option<u8>,
    pub threshold_as_watcher: Option<u8>,
    /// The most the account's waiting transfers may have paid in fees together, in base units.
    pub delayed_fee_cap: String,
}

/// One logical key with its scheme slots in protocol selection order.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LogicalKeyView {
    pub slots: Vec<KeyView>,
}

/// One signature scheme and its full public key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyView {
    /// Numeric tag of the signature scheme on the wire.
    pub scheme_type: u8,
    pub public_key: String,
}

/// Signature requirements and base delay for one transfer or policy change row.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TripletView {
    pub guardian_required: bool,
    pub owner_threshold: u8,
    /// Base delay as the protocol delay tag, with zero for immediate execution.
    pub delay_level: u8,
}

/// One signer in the authorization, with the encoded signature length.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SignerView {
    pub scheme: &'static str,
    pub public_key: String,
    pub key_hash: String,
    pub signature_bytes: usize,
}

/// Decode on the selected network and check each signature against the resulting hash.
///
/// # Errors
///
/// Reports malformed or trailing bytes and the position of a duplicate or out-of-order signer.
pub fn view_transaction(
    raw: &[u8],
    chain_id: ChainId,
) -> Result<TransactionView, TransactionDecodeError> {
    let tx = Transaction::decode_exact(raw)?;
    let hash = tx.tx_hash(chain_id);
    let body = &tx.body;
    let auth = &tx.authorization;
    let (action, triplet_index, token_id, transfers, stop_actions, proposed_policy, alert_level) =
        match &body.action {
            Action::Transfer {
                triplet_index: index,
                token_id: token,
                transfers: items,
            } => (
                "transfer",
                Some(index.get()),
                Some(token.number()),
                items
                    .as_slice()
                    .iter()
                    .map(|line| TransferView {
                        recipient: to_hex(line.recipient.as_bytes()),
                        amount: line.amount.to_string(),
                    })
                    .collect(),
                None,
                None,
                None,
            ),
            Action::ChangePolicy {
                triplet_index: index,
                stop_actions,
                proposed_policy: proposal,
            } => (
                "change_policy",
                Some(index.get()),
                None,
                Vec::new(),
                Some(*stop_actions),
                Some(policy_view(proposal)),
                None,
            ),
            Action::Alert { level } => (
                "alert",
                None,
                None,
                Vec::new(),
                None,
                None,
                Some(level.tag()),
            ),
        };
    Ok(TransactionView {
        hash: to_hex(hash.as_bytes()),
        version: body.version.number(),
        sender: to_hex(body.sender.as_bytes()),
        nonce: *body.nonce,
        price: body.price.to_string(),
        action,
        triplet_index,
        token_id,
        transfers,
        stop_actions,
        proposed_policy,
        alert_level,
        metadata: body.metadata.as_ref().map(|data| to_hex(data.as_bytes())),
        sender_signers: auth.sender().iter().map(signer_view).collect(),
        guardian_signers: auth.guardian().iter().map(signer_view).collect(),
        signatures_verify: tx.num_signatures() > 0
            && auth.entries().all(|(_, sig)| sig.is_valid_signature(&hash)),
        body_bytes: body.encoded_len(),
        transaction_bytes: raw.len(),
    })
}

/// Export a ledger policy without changing the order of keys, slots, triplets or watchers.
pub fn policy_view(policy: &AccountPolicy) -> PolicyView {
    let active = PolicyRef::Stored(policy);
    let rows = |items: &[Triplet]| {
        items
            .iter()
            .map(|row| TripletView {
                guardian_required: row.guardian_required(),
                owner_threshold: row.owner_threshold(),
                delay_level: row.delay().tag(),
            })
            .collect()
    };
    PolicyView {
        keys: policy
            .keys()
            .iter()
            .map(|key| LogicalKeyView {
                slots: key
                    .slots()
                    .map(|slot| KeyView {
                        scheme_type: slot.scheme().tag(),
                        public_key: to_hex(slot.as_bytes()),
                    })
                    .collect(),
            })
            .collect(),
        transfer_triplets: rows(active.transfer_triplets()),
        change_policy_triplets: rows(active.change_policy_triplets()),
        guardian: active.guardian().map(|id| to_hex(id.as_bytes())),
        watchers: active
            .watchers()
            .iter()
            .map(|id| to_hex(id.as_bytes()))
            .collect(),
        threshold_as_guardian: active.threshold_as_guardian(),
        threshold_as_watcher: active.threshold_as_watcher(),
        delayed_fee_cap: policy.delayed_fee_cap().0.to_string(),
    }
}

fn signer_view(authorization: &Authorization) -> SignerView {
    SignerView {
        scheme: authorization.scheme().name(),
        public_key: to_hex(authorization.public_key().as_bytes()),
        key_hash: to_hex(authorization.public_key().key_hash().as_bytes()),
        signature_bytes: authorization.signature().as_bytes().len(),
    }
}

#[cfg(test)]
#[path = "transaction_view_test.rs"]
mod transaction_view_test;

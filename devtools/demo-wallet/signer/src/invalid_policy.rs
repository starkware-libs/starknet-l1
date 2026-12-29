//! Checks-off policy tests only. The RPC decodes a policy before reading the authorization.
//! Keep these bytes out of the transaction, signing, pricing and guardian approval paths.

use starknet_pq_ledger_core::{
    Authorization, DecodeError, Encode, GasPrice, MAX_LOGICAL_KEYS, MAX_TRIPLETS, MAX_WATCHERS,
    Nonce, RoleLists, Transaction, TransactionVersion, TripletIndex, decode_exact, encode_option,
};

use crate::action::{ActionError, ActionKindRequest, ActionRequest, amount_field};
use crate::hex_bytes::parse_address;
use crate::policy_fields::{PolicyFieldError, delayed_fee_cap, public_key};
use crate::transaction_view::{PolicyView, TripletView};

/// Action::ChangePolicy in the V1 body. A parity test compares the complete encoding.
const CHANGE_POLICY_TAG: u8 = 1;

pub(crate) fn invalid_policy_bytes(
    request: &ActionRequest,
) -> Result<(Vec<u8>, &'static str), ActionError> {
    let raw = draft_bytes(request)?;
    match decode_exact::<Transaction>(&raw) {
        Err(DecodeError::Invalid {
            type_name: "AccountPolicy" | "LogicalKey" | "Triplet",
            ..
        }) => Ok((raw, "INVALID_ACCOUNT_POLICY")),
        Err(DecodeError::LengthOverCap {
            type_name:
                "AccountPolicy.keys"
                | "AccountPolicy.transfer_triplets"
                | "AccountPolicy.change_policy_triplets"
                | "AccountPolicy.watchers",
            ..
        }) => Ok((raw, "MALFORMED_TRANSACTION")),
        _ => Err(ActionError::NotInvalidPolicy),
    }
}

fn draft_bytes(request: &ActionRequest) -> Result<Vec<u8>, ActionError> {
    let ActionKindRequest::ChangePolicy {
        triplet_index,
        stop_actions,
        proposed_policy,
    } = &request.action
    else {
        return Err(ActionError::NotInvalidPolicy);
    };
    let Some(sender) = request.sender.as_deref() else {
        return Err(ActionError::NotInvalidPolicy);
    };
    if request.metadata.is_some() {
        return Err(ActionError::NotInvalidPolicy);
    }
    let mut out = TransactionVersion::V1.encode();
    out.push(0); // Reserved flags.
    parse_address(sender)
        .map_err(ActionError::Sender)?
        .encode_to(&mut out);
    Nonce(request.nonce).encode_to(&mut out);
    GasPrice(amount_field("price", &request.price)?).encode_to(&mut out);
    out.push(CHANGE_POLICY_TAG);
    TripletIndex::new(*triplet_index)
        .ok_or(ActionError::InvalidTripletIndex)?
        .encode_to(&mut out);
    out.push(u8::from(*stop_actions));
    encode_fields(proposed_policy, &mut out).map_err(ActionError::Policy)?;
    0_u16.encode_to(&mut out); // No metadata.
    RoleLists::<Authorization>::from_single_signers(None, None).encode_to(&mut out);
    Ok(out)
}

// Policy list counts are single bytes. The editor can go one past each list limit.
fn count(len: usize, cap: u16, field: &'static str) -> Result<u8, PolicyFieldError> {
    u8::try_from(len)
        .ok()
        .filter(|&value| u16::from(value) <= cap)
        .ok_or(PolicyFieldError::TooMany(field))
}

fn encode_fields(view: &PolicyView, out: &mut Vec<u8>) -> Result<(), PolicyFieldError> {
    out.push(count(view.keys.len(), MAX_LOGICAL_KEYS + 1, "keys")?);
    for key in &view.keys {
        if !matches!(key.slots.len(), 1 | 2) {
            return Err(PolicyFieldError::InvalidSlots);
        }
        out.push(count(key.slots.len(), 2, "slots")?);
        for slot in &key.slots {
            public_key(slot)?.encode_to(out);
        }
    }
    for rows in [&view.transfer_triplets, &view.change_policy_triplets] {
        out.push(count(rows.len(), MAX_TRIPLETS + 1, "triplets")?);
        for &TripletView {
            guardian_required,
            owner_threshold,
            delay_level,
        } in rows
        {
            out.extend_from_slice(&[u8::from(guardian_required), owner_threshold, delay_level]);
        }
    }
    let guardian = view
        .guardian
        .as_deref()
        .map(parse_address)
        .transpose()
        .map_err(PolicyFieldError::InvalidHex)?;
    encode_option(guardian.as_ref(), out);
    out.push(count(view.watchers.len(), MAX_WATCHERS + 1, "watchers")?);
    for watcher in &view.watchers {
        parse_address(watcher)
            .map_err(PolicyFieldError::InvalidHex)?
            .encode_to(out);
    }
    encode_option(view.threshold_as_guardian.as_ref(), out);
    encode_option(view.threshold_as_watcher.as_ref(), out);
    delayed_fee_cap(view)?.encode_to(out);
    Ok(())
}

#[cfg(test)]
#[path = "invalid_policy_test.rs"]
mod invalid_policy_test;

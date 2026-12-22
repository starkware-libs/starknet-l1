//! What JavaScript calls: a key type, and free functions that take and return JSON strings.
//! Each is a thin wrapper over the crate's Rust functions, which the native tests cover.

use starknet_pq_ledger_core::{NetworkId, SignatureScheme, Transaction};
use wasm_bindgen::prelude::*;

use crate::action::{
    ActionRequest, PreviewContext, SignerRole, add_signature, encode_action, preview_action,
    tx_body, unsigned_transaction,
};
use crate::hex_bytes::{from_hex_capped, to_hex};
use crate::invalid_policy::invalid_policy_bytes;
use crate::policy_fields::policy_from_view;
use crate::transaction_view::{PolicyView, policy_view, view_transaction};
use crate::wallet_account::WalletAccount;

/// A devnet account's signing key with the account it signs for, held in the browser's memory.
/// This type gives JavaScript the address and the public key and not the signing key, but
/// JavaScript made the key from a seed it holds (or from a funded account's public seed), so
/// the key is no secret from the page. The signer worker keeps every key it loads until the
/// worker ends, so it never calls `free()`; a caller that drops a key early frees it with
/// `free()`.
#[wasm_bindgen]
pub struct WalletKey {
    account: WalletAccount,
}

#[wasm_bindgen]
impl WalletKey {
    /// Funded account `index` of the devnet with network id `network` and signature
    /// schemes in the order reported by the node.
    ///
    /// # Errors
    ///
    /// Reject an empty, unordered or unknown scheme list.
    pub fn funded(
        network: u64,
        index: u32,
        scheme_names: Vec<String>,
    ) -> Result<WalletKey, JsError> {
        let schemes = scheme_names
            .iter()
            .map(|name| scheme_named(name))
            .collect::<Result<Vec<_>, _>>()?;
        if schemes.is_empty() || !schemes.is_sorted_by(|left, right| left.tag() < right.tag()) {
            return Err(JsError::new(
                "expected signature schemes in increasing tag order",
            ));
        }
        Ok(Self {
            account: WalletAccount::funded(network, u64::from(index), &schemes),
        })
    }

    /// The account of the key that `seed_hex` (`0x` and the scheme's seed length in hex, drawn
    /// at random by the browser) gives under the scheme named `scheme_name`: an account made
    /// in the wallet, a single-key account derived from its key.
    #[wasm_bindgen(js_name = fromSeed)]
    pub fn from_seed(scheme_name: &str, seed_hex: &str) -> Result<WalletKey, JsError> {
        let scheme = scheme_named(scheme_name)?;
        let account = WalletAccount::from_seed_hex(scheme, seed_hex).map_err(to_js_error)?;
        Ok(Self { account })
    }

    /// The account's address, `0x` and 64 hex digits.
    #[wasm_bindgen(getter)]
    pub fn address(&self) -> String {
        to_hex(self.account.address().as_bytes())
    }

    /// The requested guardian, `0x` hex, which co-signs its transfers; `undefined` for none.
    #[wasm_bindgen(getter)]
    pub fn guardian(&self) -> Option<String> {
        self.account
            .guardian()
            .map(|guardian| to_hex(guardian.as_bytes()))
    }

    /// Owner-signed setup for a fresh guarded account, in the changePolicy wire format.
    #[wasm_bindgen(js_name = setupChange)]
    pub fn setup_change(&self) -> Result<String, JsError> {
        to_json(&policy_view(self.account.policy()))
    }

    /// The public key, `0x` hex.
    #[wasm_bindgen(getter, js_name = publicKey)]
    pub fn public_key(&self) -> String {
        to_hex(self.account.signing_key().public_key().as_bytes())
    }

    /// The signature scheme, as its standard names it.
    #[wasm_bindgen(getter)]
    pub fn scheme(&self) -> String {
        self.account.signing_key().scheme().name().to_owned()
    }

    /// The action `request_json` (an `ActionRequest`) asks for, with no signature: a
    /// `SignedAction` as JSON. The body's sender is the request's, or else this key's own
    /// account. A wallet adds each key's signature to it ([`Self::add_signature`]), or shares
    /// it with a guardian in another wallet.
    #[wasm_bindgen(js_name = unsignedAction)]
    pub fn unsigned_action(&self, request_json: &str) -> Result<String, JsError> {
        let request = parse_json::<ActionRequest>(request_json)?;
        let body = tx_body(self.account.address(), &request).map_err(to_js_error)?;
        let network = NetworkId(request.network);
        to_json(&encode_action(&unsigned_transaction(body), network))
    }

    /// The transaction `raw_hex` encodes, with this key's signature over its hash on the network
    /// with id `network` added to the list of `role` (`owner` or `guardian`), in the order the
    /// ledger requires: a `SignedAction` as JSON. The signatures it carries are kept as they
    /// are; the page checks an approval it imports before adding to it.
    #[wasm_bindgen(js_name = addSignature)]
    pub fn add_signature(
        &self,
        raw_hex: &str,
        network: u64,
        role: &str,
    ) -> Result<String, JsError> {
        let role = match role {
            "owner" => SignerRole::Owner,
            "guardian" => SignerRole::Guardian,
            other => return Err(JsError::new(&format!("no signer role is named {other}"))),
        };
        let raw = from_hex_capped(raw_hex, Transaction::MAX_ENCODED_BYTES).map_err(to_js_error)?;
        let transaction = Transaction::decode_exact(&raw).map_err(to_js_error)?;
        let network = NetworkId(network);
        let signed = add_signature(transaction, network, role, self.account.signing_key())
            .map_err(to_js_error)?;
        to_json(&encode_action(&signed, network))
    }

    /// The cost of the action `request_json` (an `ActionRequest`) asks for, in the state
    /// `context_json` (a `PreviewContext`) describes: an `ActionPreview` as JSON. Amounts are
    /// decimal strings.
    #[wasm_bindgen(js_name = previewAction)]
    pub fn preview_action(
        &self,
        request_json: &str,
        context_json: &str,
    ) -> Result<String, JsError> {
        let request = parse_json::<ActionRequest>(request_json)?;
        let context = parse_json::<PreviewContext>(context_json)?;
        let address = self.account.address();
        let body = tx_body(address, &request).map_err(to_js_error)?;
        let preview =
            preview_action(address, &body, request.signing_mode, &context).map_err(to_js_error)?;
        to_json(&preview)
    }
}

/// Check a draft with the ledger constructors before building a transaction. Return the reason
/// a policy cannot be constructed, or `None` for a well-formed policy. Account and network checks
/// still belong to the node.
///
/// # Errors
///
/// Returns an error if `policy_json` cannot be read as a wallet policy.
#[wasm_bindgen(js_name = checkPolicy)]
pub fn check_policy(policy_json: &str) -> Result<Option<String>, JsError> {
    let proposal = parse_json::<PolicyView>(policy_json)?;
    Ok(policy_from_view(&proposal)
        .err()
        .map(|error| error.to_string()))
}

/// An unsigned negative test for the node's policy decoder. No signing key is involved.
///
/// # Errors
///
/// Rejects a malformed request, a decodable transaction or a failure unrelated to policy decoding.
#[wasm_bindgen(js_name = encodeInvalidPolicy)]
pub fn encode_invalid_policy(request_json: &str) -> Result<String, JsError> {
    let request = parse_json::<ActionRequest>(request_json)?;
    let (bytes, expected) = invalid_policy_bytes(&request).map_err(to_js_error)?;
    to_json(&serde_json::json!({ "raw": to_hex(&bytes), "expected": expected }))
}

/// The transaction `raw_hex` encodes, as a `TransactionView` in JSON.
#[wasm_bindgen(js_name = decodeTransaction)]
pub fn decode_transaction_json(raw_hex: &str, network: u64) -> Result<String, JsError> {
    let raw = from_hex_capped(raw_hex, Transaction::MAX_ENCODED_BYTES).map_err(to_js_error)?;
    let view = view_transaction(&raw, NetworkId(network)).map_err(to_js_error)?;
    to_json(&view)
}

/// How many bytes a seed of the scheme named `scheme_name` has: what the browser draws for a
/// new account.
#[wasm_bindgen(js_name = seedLength)]
pub fn seed_length(scheme_name: &str) -> Result<usize, JsError> {
    Ok(scheme_named(scheme_name)?.seed_bytes())
}

/// The most gas one block may use (`starknet_pq_ledger_core::BLOCK_GAS_LIMIT`): what the chain
/// panel measures a block's fill against, since the API does not report it.
#[wasm_bindgen(js_name = blockGasLimit)]
pub fn block_gas_limit() -> u64 {
    starknet_pq_ledger_core::BLOCK_GAS_LIMIT.0
}

fn scheme_named(name: &str) -> Result<SignatureScheme, JsError> {
    SignatureScheme::ALL
        .into_iter()
        .find(|scheme| scheme.name() == name)
        .ok_or_else(|| JsError::new(&format!("no signature scheme is named {name}")))
}

fn parse_json<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, JsError> {
    serde_json::from_str(json).map_err(|error| JsError::new(&error.to_string()))
}

fn to_json(value: &impl serde::Serialize) -> Result<String, JsError> {
    serde_json::to_string(value).map_err(|error| JsError::new(&error.to_string()))
}

fn to_js_error(error: impl std::error::Error) -> JsError {
    JsError::new(&error.to_string())
}

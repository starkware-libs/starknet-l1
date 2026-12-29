use serde_json::{Value, json};
use starknet_pq_ledger_core::{
    BlockHash, ChainId, Digest, GasPrice, SignatureScheme, SigningKey, to_prefixed_hex,
};

use super::*;
use crate::{FaucetHead, MAX_PAYOUTS_PER_CLIENT, NextStep, Payer, SubmitAnswer};

const CHAIN_ID: ChainId = ChainId::from_static("DEV_7");
const FAUCET: Address = Address(Digest([0xfa; 32]));

fn hex(byte: u8) -> String {
    to_prefixed_hex(&[byte; 32])
}

fn desk() -> Arc<Mutex<PayoutDesk>> {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let key = SigningKey::from_seed(scheme, &vec![1; scheme.seed_bytes()]).unwrap();
    let payer = Payer::new(key, CHAIN_ID, GasPrice(1));
    Arc::new(Mutex::new(PayoutDesk::new(FAUCET, payer)))
}

/// The `result` or the `error` of `method`, called by `client`.
async fn call(
    desk: &Arc<Mutex<PayoutDesk>>,
    client: ClientAddress,
    method: &str,
    params: Value,
) -> Value {
    let mut module = faucet_methods(FAUCET, Arc::clone(desk)).unwrap();
    module.extensions_mut().insert(client);
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let (answer, _) = module
        .raw_json_request(&request.to_string(), 1)
        .await
        .unwrap();
    let mut answer: Value = serde_json::from_str(answer.get()).unwrap();
    let field = if answer.get("error").is_some() {
        "error"
    } else {
        "result"
    };
    answer[field].take()
}

fn client() -> ClientAddress {
    ClientAddress::Known("192.0.2.1".parse().unwrap())
}

#[tokio::test]
async fn info_names_the_account_and_the_payout() {
    let desk = desk();
    for params in [json!({}), json!([])] {
        assert_eq!(
            call(&desk, client(), "faucet_getInfo", params).await,
            json!({
                "address": hex(0xfa),
                "payout": "10000000000000000000",
                "payout_interval_seconds": "86400",
            })
        );
    }
}

#[tokio::test]
async fn a_payout_is_queued_then_sent_then_included() {
    let desk = desk();
    let address = json!({"address": hex(1)});
    let get = || call(&desk, client(), "faucet_getPayout", address.clone());
    let request = || call(&desk, client(), "faucet_requestPayout", address.clone());
    assert_eq!(get().await, Value::Null);

    let queued = json!({"state": "queued", "hash": null, "nonce": null});
    assert_eq!(request().await, queued);
    assert_eq!(get().await, queued);

    let head = |byte, nonce| FaucetHead {
        hash: BlockHash(Digest([byte; 32])),
        nonce: Nonce(nonce),
    };
    let NextStep::Submit(transaction) = desk.lock().await.next_step(head(1, 0)) else {
        panic!("a queued payout is submitted");
    };
    let tx_hash = transaction.tx_hash(CHAIN_ID);
    let hash = to_prefixed_hex(tx_hash.as_bytes());
    let sent = json!({"state": "sent", "hash": hash, "nonce": "0"});
    assert_eq!(request().await, sent);
    assert_eq!(get().await, sent);

    {
        let mut desk = desk.lock().await;
        desk.record_submit_answer(tx_hash, SubmitAnswer::Accepted, head(1, 0).hash);
        desk.next_step(head(2, 1));
        desk.record_inclusion_answer(tx_hash, Some(1), head(2, 1).hash);
    }
    let included = json!({"state": "included", "hash": hash, "nonce": "0"});
    assert_eq!(request().await, included);
    assert_eq!(get().await, included);
}

#[tokio::test]
async fn a_refusal_has_a_code_and_a_name() {
    let desk = desk();
    let request = async |client, address| {
        let params = json!({"address": address});
        call(&desk, client, "faucet_requestPayout", params).await
    };
    let own_address = json!({"code": 1, "message": "FAUCET_ADDRESS"});
    assert_eq!(request(client(), hex(0xfa)).await, own_address);
    let unknown = json!({"code": 4, "message": "CLIENT_UNKNOWN"});
    assert_eq!(request(ClientAddress::Unknown, hex(1)).await, unknown);

    for number in 1..=MAX_PAYOUTS_PER_CLIENT {
        let result = request(client(), hex(u8::try_from(number).unwrap())).await;
        assert_eq!(result["state"], "queued");
    }
    let limited = json!({"code": 3, "message": "CLIENT_LIMIT"});
    assert_eq!(request(client(), hex(0xee)).await, limited);
}

#[test]
fn a_full_queue_has_a_code_and_a_name() {
    let error = ErrorObjectOwned::from(RequestRefusal::Queue(PayoutRefusal::QueueFull));
    assert_eq!((error.code(), error.message()), (2, "QUEUE_FULL"));
}

#[tokio::test]
async fn malformed_parameters_are_refused_before_anything_else() {
    let desk = desk();
    for method in ["faucet_requestPayout", "faucet_getPayout"] {
        for params in [
            json!({}),
            json!({"address": 1}),
            json!({"address": "0x12"}),
            json!({"address": hex(0xfa).to_uppercase()}),
            json!({"address": &hex(1)[2..]}),
            json!({"address": hex(1), "amount": "1"}),
        ] {
            let error = call(&desk, ClientAddress::Unknown, method, params.clone()).await;
            assert_eq!(error["code"], -32602, "{method} {params}: {error}");
        }
    }
    let error = call(
        &desk,
        client(),
        "faucet_getInfo",
        json!({"address": hex(1)}),
    )
    .await;
    assert_eq!(error["code"], -32602);
}

use starknet_pq_api::api_error::{ApiError, Role};
use starknet_pq_api::method_results::HeadRef;
use starknet_pq_ledger_core::{
    Action, Height, RoleLists, TokenId, TransactionVersion, Transfers, TripletIndex, TxBody,
};

use super::*;
use crate::node_stub::{NodeStub, StubRequest, error_answer, http_answer, result_answer};

const CHAIN_ID: ChainId = ChainId::from_static("DEV_7");

fn digest(byte: u8) -> Digest {
    Digest([byte; 32])
}

fn hex(byte: u8) -> String {
    to_prefixed_hex(&[byte; 32])
}

/// A stub that gives `answer` to every request, and its client.
async fn stub_and_client(answer: Option<String>) -> (NodeStub, NodeClient) {
    let stub = NodeStub::serve(move |_| answer.clone()).await;
    let client = NodeClient::new(&stub.url).unwrap();
    (stub, client)
}

async fn client_answered(answer: String) -> NodeClient {
    stub_and_client(Some(answer)).await.1
}

/// A transaction without signatures, which the stub does not check.
fn transaction() -> Transaction {
    Transaction {
        body: TxBody {
            version: TransactionVersion::V1,
            sender: Address(digest(1)),
            nonce: Nonce(0),
            price: GasPrice(1),
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                token_id: TokenId::Strk,
                transfers: Transfers::new(vec![]).unwrap(),
            },
            metadata: None,
        },
        authorization: RoleLists::from_single_signers(None, None),
    }
}

/// How the client reads `answer` to a submission.
async fn submission_answered(answer: Option<String>) -> Result<(), NodeCallError> {
    let transaction = transaction();
    let (_stub, client) = stub_and_client(answer).await;
    client
        .submit(&transaction, transaction.tx_hash(CHAIN_ID))
        .await
}

fn network_result() -> Value {
    json!({
        "api_version": "0.1.0",
        "chain_id": CHAIN_ID.as_str(),
        "genesis_hash": hex(9),
        "block_interval_seconds": "20",
        "fee_params": {"min_price": "3", "max_price": "340282366920938463463374607431768211455"},
    })
}

fn account_result() -> Value {
    json!({
        "head": {"hash": hex(2), "height": "5"},
        "address": hex(1),
        "balance": "10000000000000000000000000000",
        "nonce": "4",
    })
}

fn status_result(inclusion: Value) -> Value {
    json!({"head": {"hash": hex(2), "height": "5"}, "inclusion": inclusion})
}

#[test]
fn takes_the_url_of_the_methods_alone() {
    let error = |url| NodeClient::new(url).err();
    assert_eq!(error("http://localhost:9545/v0"), None);
    for url in [
        "http://localhost:9545",
        "http://localhost:9545/v0/",
        "http://localhost:9545/v0/submit",
    ] {
        assert_eq!(error(url), Some(NodeUrlError::NotTheMethodsPath), "{url}");
    }
    assert_eq!(
        error("https://localhost:9545/v0"),
        Some(NodeUrlError::Url(EndpointError::NotHttp))
    );
}

#[tokio::test]
async fn reads_the_network() {
    let (stub, client) = stub_and_client(Some(result_answer(&network_result()))).await;
    assert_eq!(
        client.network().await,
        Ok(NodeNetwork {
            chain_id: CHAIN_ID,
            genesis_hash: BlockHash(digest(9)),
            block_interval_secs: 20,
            fee_params: FeeParams::new(GasPrice(3), GasPrice(u128::MAX)).unwrap(),
        })
    );
    assert_eq!(
        stub.requests(),
        [StubRequest {
            path: "/v0".to_owned(),
            method: "spq_getNetwork".to_owned(),
            params: json!({}),
        }]
    );
}

#[tokio::test]
async fn refuses_a_network_out_of_range() {
    for (field, value) in [
        ("chain_id", json!("A".repeat(33))),
        ("chain_id", json!(7)),
        ("chain_id", json!("DEV-7")),
        ("genesis_hash", json!("0x09")),
        ("block_interval_seconds", json!("0")),
        ("fee_params", json!({"min_price": "0", "max_price": "1"})),
        ("fee_params", json!({"min_price": "2", "max_price": "1"})),
        ("fee_params", Value::Null),
    ] {
        let mut result = network_result();
        result[field] = value;
        let client = client_answered(result_answer(&result)).await;
        assert_eq!(
            client.network().await,
            Err(NodeCallError::MalformedAnswer),
            "{result}"
        );
    }
}

#[tokio::test]
async fn reads_the_account_with_its_head() {
    let (stub, client) = stub_and_client(Some(result_answer(&account_result()))).await;
    assert_eq!(
        client.account(&Address(digest(1))).await,
        Ok(FaucetAccount {
            head: FaucetHead {
                hash: BlockHash(digest(2)),
                nonce: Nonce(4),
            },
            balance: Amount(10_000_000_000_000_000_000_000_000_000),
        })
    );
    assert_eq!(
        stub.requests(),
        [StubRequest {
            path: "/v0".to_owned(),
            method: "spq_getAccount".to_owned(),
            params: json!({"address": hex(1)}),
        }]
    );
}

#[tokio::test]
async fn an_account_without_a_field_is_malformed() {
    for field in ["head", "balance", "nonce"] {
        let mut result = account_result();
        result.as_object_mut().unwrap().remove(field);
        let client = client_answered(result_answer(&result)).await;
        assert_eq!(
            client.account(&Address(digest(1))).await,
            Err(NodeCallError::MalformedAnswer),
            "without {field}"
        );
    }
}

#[tokio::test]
async fn reads_the_depth_of_an_included_transaction() {
    let inclusion = json!({"hash": hex(3), "height": "4", "depth": "2", "position": 0});
    let (stub, client) = stub_and_client(Some(result_answer(&status_result(inclusion)))).await;
    assert_eq!(
        client
            .inclusion_depth(TxHash(digest(8)), BlockHash(digest(2)))
            .await,
        Ok(Some(2))
    );
    assert_eq!(
        stub.requests(),
        [StubRequest {
            path: "/v0".to_owned(),
            method: "spq_getTransactionStatus".to_owned(),
            params: json!({"hash": hex(8), "at": hex(2)}),
        }]
    );
}

#[tokio::test]
async fn only_a_null_inclusion_at_the_head_asked_for_means_not_included() {
    let depth_answered = async |answer: String| {
        client_answered(answer)
            .await
            .inclusion_depth(TxHash(digest(8)), BlockHash(digest(2)))
            .await
    };
    assert_eq!(
        depth_answered(result_answer(&status_result(Value::Null))).await,
        Ok(None)
    );

    let mut without_inclusion = status_result(Value::Null);
    without_inclusion
        .as_object_mut()
        .unwrap()
        .remove("inclusion");
    let mut at_another_head = status_result(Value::Null);
    at_another_head["head"]["hash"] = json!(hex(3));
    for result in [
        without_inclusion,
        at_another_head,
        json!({"inclusion": null}),
        Value::Null,
        status_result(json!({})),
        status_result(json!({"depth": "0"})),
        status_result(json!({"depth": 1})),
    ] {
        assert_eq!(
            depth_answered(result_answer(&result)).await,
            Err(NodeCallError::MalformedAnswer),
            "{result}"
        );
    }

    let head_moved = depth_answered(error_answer(28)).await.unwrap_err();
    assert!(head_moved.is_head_moved());
    let internal = depth_answered(error_answer(-32603)).await.unwrap_err();
    assert!(!internal.is_head_moved());
}

#[tokio::test]
async fn a_submission_goes_to_its_own_path_as_hex() {
    let transaction = transaction();
    let tx_hash = transaction.tx_hash(CHAIN_ID);
    for status in ["pool", "included"] {
        let (stub, client) = stub_and_client(Some(result_answer(
            &json!({"hash": tx_hash, "status": status}),
        )))
        .await;
        assert_eq!(client.submit(&transaction, tx_hash).await, Ok(()));
        assert_eq!(
            stub.requests(),
            [StubRequest {
                path: "/v0/submit".to_owned(),
                method: "spq_submitTransaction".to_owned(),
                params: json!({"transaction": to_prefixed_hex(&transaction.encode())}),
            }]
        );
    }
}

/// The classification of every error of the API, and of the codes it does not have.
#[test]
fn only_the_codes_that_refuse_a_transaction_are_refusals() {
    let role = Role::Owner;
    let signature_index = 0;
    let expected_nonce = Nonce(1);
    let pool_tx_hash = TxHash(digest(1));
    let refusals = [
        ApiError::MalformedTransaction,
        ApiError::InvalidSignature {
            role,
            signature_index,
        },
        ApiError::DuplicateSigner {
            role,
            signature_index,
        },
        ApiError::InvalidSignatureOrder {
            role,
            signature_index,
        },
        ApiError::SignatureCountMismatch {
            role,
            expected: 1,
            actual: 0,
        },
        ApiError::UnauthorizedKey {
            role,
            signature_index,
        },
        ApiError::WrongSignatureScheme {
            role,
            signature_index,
        },
        ApiError::RoleDisabled { role },
        ApiError::InvalidTripletIndex,
        ApiError::NonceTooLow { expected_nonce },
        ApiError::NonceTooHigh { expected_nonce },
        ApiError::InsufficientFunds,
        ApiError::PriceAboveMaximum,
        ApiError::ArithmeticOverflow,
        ApiError::ZeroTransferAmount,
        ApiError::TransferBlocked,
        ApiError::InvalidAccountPolicy,
        ApiError::ChangeDelayLongerThanPending,
        ApiError::ChangeReplacementTooEarly {
            replacement_allowed_at: 0,
        },
        ApiError::InvalidAlertLevel,
        ApiError::AlertLevelUnchanged,
        ApiError::AlertLoweringTooEarly {
            lowering_allowed_at: 0,
        },
        ApiError::PoolFull,
        ApiError::ReplacementUnderpriced { pool_tx_hash },
        ApiError::ReplacementNotAllowed { pool_tx_hash },
        ApiError::SelfTransfer,
        ApiError::DuplicateRecipient,
        ApiError::InvalidRecipientOrder,
        ApiError::PriceBelowMinimum,
    ]
    .map(|error| i64::from(error.code()));
    let head = HeadRef {
        hash: BlockHash(digest(1)),
        height: Height(1),
    };
    let others = [
        ApiError::HeadMoved { head },
        ApiError::WrongPath { path: "/v0" },
        ApiError::SubmissionBatch,
        ApiError::Internal {
            reason: String::new(),
        },
    ]
    .map(|error| i64::from(error.code()));
    assert_eq!(others[0], HEAD_MOVED);
    for code in (-33_000..=100).chain([i64::MIN, i64::MAX]) {
        let is_refusal = refusals.contains(&code);
        assert!(!(is_refusal && others.contains(&code)), "code {code}");
        let expected = if is_refusal {
            SubmitAnswer::Refused
        } else {
            SubmitAnswer::Unconfirmed
        };
        assert_eq!(
            NodeCallError::Rpc { code }.submit_answer(),
            expected,
            "code {code}"
        );
    }
}

#[tokio::test]
async fn a_submission_without_a_refusal_is_unconfirmed() {
    let tx_hash = transaction().tx_hash(CHAIN_ID);
    let held = json!({"hash": tx_hash, "status": "pool"});
    let refusal = json!({"code": 12, "message": "INSUFFICIENT_FUNDS"});
    let ok_answers = [
        ("not JSON", "<html></html>".to_owned()),
        ("no object", "[]".to_owned()),
        (
            "an answer to another request",
            json!({"id": 2, "error": refusal}).to_string(),
        ),
        (
            "an answer to no request",
            json!({"id": null, "error": refusal}).to_string(),
        ),
        (
            "neither a result nor an error",
            json!({"id": 1}).to_string(),
        ),
        (
            "a result and an error",
            json!({"id": 1, "result": held, "error": refusal}).to_string(),
        ),
        (
            "an error without a code",
            json!({"id": 1, "error": {}}).to_string(),
        ),
        (
            "a code that is no integer",
            json!({"id": 1, "error": {"code": "12"}}).to_string(),
        ),
        (
            "a refusal in a longer body than is read",
            json!({"id": 1, "error": refusal}).to_string() + &" ".repeat(MAX_RESPONSE_BYTES),
        ),
        (
            "another transaction's hash",
            json!({"id": 1, "result": {"hash": hex(1), "status": "pool"}}).to_string(),
        ),
        (
            "an unknown status",
            json!({"id": 1, "result": {"hash": tx_hash, "status": "queued"}}).to_string(),
        ),
    ]
    .map(|(what, body)| {
        (
            what,
            http_answer(200, &body),
            NodeCallError::MalformedAnswer,
        )
    });
    let refusal_with_status_502 = http_answer(502, &json!({"id": 1, "error": refusal}).to_string());
    let other_answers = [
        (
            "another status",
            refusal_with_status_502,
            NodeCallError::HttpStatus(502),
        ),
        (
            "an internal error",
            error_answer(-32603),
            NodeCallError::Rpc { code: -32603 },
        ),
    ];
    for (what, answer, expected) in ok_answers.into_iter().chain(other_answers) {
        let error = submission_answered(Some(answer)).await.unwrap_err();
        assert_eq!(error, expected, "{what}");
        assert_eq!(error.submit_answer(), SubmitAnswer::Unconfirmed, "{what}");
    }

    // The connection closes without an answer.
    let error = submission_answered(Some(String::new())).await.unwrap_err();
    assert!(
        matches!(
            error,
            NodeCallError::Transport(TransportFailure::Exchange(_))
        ),
        "{error:?}"
    );
    assert_eq!(error.submit_answer(), SubmitAnswer::Unconfirmed);

    let error = submission_answered(Some(error_answer(12)))
        .await
        .unwrap_err();
    assert_eq!(error.submit_answer(), SubmitAnswer::Refused);
}

/// The clock is paused and jumps ahead whenever every task waits, so 5 seconds pass at once.
#[tokio::test(start_paused = true)]
async fn a_call_without_an_answer_ends_after_five_seconds() {
    let started = tokio::time::Instant::now();
    let error = submission_answered(None).await.unwrap_err();
    assert_eq!(error, NodeCallError::Timeout);
    assert_eq!(error.submit_answer(), SubmitAnswer::Unconfirmed);
    assert_eq!(started.elapsed(), CALL_TIMEOUT);
}

//! The JSON-RPC API of a node that produces no blocks, as dev-01's API node is: a transfer
//! submitted over HTTP is pooled, reaches the producer, and is included; the account reads
//! follow it; every refusal comes back under its code; a transfer with metadata is included
//! and read back with it; a transfer that waits is queued until its release time; and the port
//! answers the health check, a browser's preflight, and nothing else.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use starknet_pq_api::api_counters::{ApiMethod, SubmitAnswer};
use starknet_pq_api::hex_param::from_hex;
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FUNDED_BALANCE, FundedAccounts, reward_address,
};
use starknet_pq_devnet::devnet_producer::{ApiListen, DevnetConfig, NODE_COMMIT, launch, run};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::domain_tags::{SIGNERS_TAG, TX_LIST_LEAF_TAG};
use starknet_pq_ledger_core::{
    AccountPolicy, BLOCK_GAS_LIMIT, BoundedVec, Delay, Encode, GasPrice, LogicalKey, Metadata,
    RoleLists, SigningKey, TransactionVersion, Triplet, TripletIndex, decode_exact, hash_encoded,
    to_prefixed_hex,
};
use starknet_pq_ledger_core::{LedgerHash, LedgerHasher};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::hash::Address;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::release_outcome::release_commitment;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::{
    Action, Amount, Nonce, SignatureScheme, Transaction, Transfer, Transfers, TxBody,
};
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_p2p::upgrades::{Upgrade, UpgradeId, Upgrades};
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};
use starknet_pq_producer::runner::RunError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WAIT: Duration = Duration::from_secs(120);

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_45"),
    fee_params: DEFAULT_FEE_PARAMS,
    // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
    difficulty: 100_000,
    // One scheme: the assertions below name it.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};
/// The funded account the test pays from, and the price it offers per unit of gas.
const PAYER: usize = 0;
/// A funded account of index 1 modulo 4: its transfers, which its guardian co-signs, wait
/// ten minutes.
const DELAYED_PAYER: usize = 1;
/// The guardian of every funded account of odd index.
const GUARDIAN: usize = 0;
const PRICE: u128 = DEFAULT_FEE_PARAMS.min_price().0;
const AMOUNT: u128 = 1_234;

/// A node of the test network: a producer when `produce_blocks`, else one that relays
/// and keeps a pool. No process is a transaction simulator, so the only transactions are the
/// test's.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: None,
        storage_engine: Default::default(),
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        inbound_tx_wait_secs: 1,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// Polls `check` until it returns `Some`, failing after [`WAIT`].
async fn wait_for<T, F, Fut>(what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let started = Instant::now();
    loop {
        if let Some(found) = check().await {
            return found;
        }
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An HTTP answer: the status, the headers with lowercase names, and the body.
struct HttpAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpAnswer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name == name)
            .map(|(_, value)| value.as_str())
    }
}

/// One HTTP/1.1 exchange on a connection of its own: `method path`, with `body` as JSON when
/// given, and `extra_headers` as whole lines.
async fn http(
    api_addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[&str],
    body: Option<&str>,
) -> HttpAnswer {
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for header in extra_headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    if let Some(body) = body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    request.push_str("\r\n");
    request.push_str(body.unwrap_or(""));
    let stream = TcpStream::connect(api_addr).await.unwrap();
    let (mut from_server, mut to_server) = stream.into_split();
    let mut answer = Vec::new();
    // A server that refuses a long request may answer and close before it has read all of it.
    // The write can then fail, and the read can end in an error with all, part or none of the
    // answer taken. So the answer is read while the request is written, and neither result
    // fails the test by itself: an answer without a whole head fails where it is parsed, with
    // both results in the message.
    let (write_result, read_result) = tokio::join!(
        to_server.write_all(request.as_bytes()),
        from_server.read_to_end(&mut answer),
    );
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or_else(|| {
        panic!("no end of head in {answer:?} (write: {write_result:?}, read: {read_result:?})")
    });
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|status_line| status_line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head:?}"));
    let headers = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
        .collect::<Vec<_>>();
    assert!(
        !headers
            .iter()
            .any(|(name, value)| name == "transfer-encoding" && value.contains("chunked")),
        "the test's HTTP client reads no chunked body: {head}"
    );
    HttpAnswer {
        status,
        headers,
        body: body.to_string(),
    }
}

/// The path that serves `method`: submissions have one of their own.
fn path_of(method: &str) -> &'static str {
    if method == "spq_submitTransaction" {
        "/v0/submit"
    } else {
        "/v0"
    }
}

/// One JSON-RPC call on the path that serves it: the whole response object.
async fn call(api_addr: SocketAddr, method: &str, params: Value) -> Value {
    call_on(api_addr, path_of(method), method, params).await
}

/// One JSON-RPC call on `path`: the whole response object.
async fn call_on(api_addr: SocketAddr, path: &str, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let answer = http(api_addr, "POST", path, &[], Some(&request.to_string())).await;
    assert_eq!(answer.status, 200, "{method}: {}", answer.body);
    serde_json::from_str(&answer.body).unwrap_or_else(|_| panic!("not JSON: {}", answer.body))
}

/// The result of a call that must succeed.
async fn result(api_addr: SocketAddr, method: &str, params: Value) -> Value {
    let response = call(api_addr, method, params).await;
    assert_eq!(response.get("error"), None, "{method} failed: {response}");
    response["result"].clone()
}

/// The error of a call that must fail: its code, its message and its data.
async fn error(api_addr: SocketAddr, method: &str, params: Value) -> (i64, String, Value) {
    let response = call(api_addr, method, params).await;
    let error = response
        .get("error")
        .unwrap_or_else(|| panic!("{method} succeeded: {response}"));
    (
        error["code"].as_i64().unwrap(),
        error["message"].as_str().unwrap().to_string(),
        error.get("data").cloned().unwrap_or(Value::Null),
    )
}

/// The number a result's decimal string `field` stands for: every 64-bit number of the API.
fn number_of(field: &Value) -> u64 {
    field.as_str().unwrap().parse().unwrap()
}

/// The bytes a result's hex string `field` stands for: a raw header or a raw body.
fn bytes_of_hex(field: &Value) -> Vec<u8> {
    from_hex(field.as_str().unwrap(), TxBody::MAX_ENCODED_BYTES).unwrap()
}

fn initial_policy_state() -> Value {
    json!({"in_force": null, "pending_change": null, "history_watchers": []})
}

/// A transfer of `amount` from the payer to `recipient` at `nonce`, signed with the payer's
/// key.
fn transfer(
    devnet_accounts: &FundedAccounts,
    nonce: u64,
    recipient: Address,
    amount: u128,
) -> Transaction {
    signed(
        devnet_accounts,
        transfer_body(devnet_accounts, nonce, recipient, amount),
    )
}

fn transfer_body(
    devnet_accounts: &FundedAccounts,
    nonce: u64,
    recipient: Address,
    amount: u128,
) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: devnet_accounts.address(PAYER),
        nonce: Nonce(nonce),
        price: GasPrice(PRICE),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            transfers: Transfers::new(vec![Transfer {
                recipient,
                amount: Amount(amount),
            }])
            .unwrap(),
        },
        metadata: None,
    }
}

/// `body` signed with the payer's key.
fn signed(devnet_accounts: &FundedAccounts, body: TxBody) -> Transaction {
    signed_by(devnet_accounts, PAYER, body)
}

/// `body` signed with the key of funded account `account` alone.
fn signed_by(devnet_accounts: &FundedAccounts, account: usize, body: TxBody) -> Transaction {
    let owner = devnet_accounts
        .key(account)
        .authorize_tx(&body.tx_hash(PARAMS.chain_id));
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

async fn submit(api_addr: SocketAddr, transaction: &Transaction) -> Value {
    call(
        api_addr,
        "spq_submitTransaction",
        json!({"transaction": to_prefixed_hex(&transaction.encode())}),
    )
    .await
}

/// The error of a submission that must be refused.
async fn refused(api_addr: SocketAddr, transaction: &Transaction) -> (i64, String, Value) {
    let response = submit(api_addr, transaction).await;
    let error = response
        .get("error")
        .unwrap_or_else(|| panic!("the submission was accepted: {response}"));
    (
        error["code"].as_i64().unwrap(),
        error["message"].as_str().unwrap().to_string(),
        error.get("data").cloned().unwrap_or(Value::Null),
    )
}

async fn wait_for_api_ready(api: SocketAddr) {
    wait_for("the API node to finish its relay handshake", || async {
        (http(api, "GET", "/health", &[], None).await.status == 200).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_sent_through_the_api_is_pooled_included_and_refused_by_code() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let api_node = launch(&config(vec![producer_addr], false)).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_server = api_node.serve_api(&PARAMS, listener).unwrap();
    let api = api_server.local_addr();
    wait_for_api_ready(api).await;

    let genesis_hash = to_prefixed_hex(
        PARAMS
            .genesis_header(devnet_accounts.genesis_accounts())
            .hash()
            .as_bytes(),
    );
    let payer = to_prefixed_hex(devnet_accounts.address(PAYER).as_bytes());
    // An address nobody was ever paid at: the transfer creates its record.
    let recipient_address = Address::from([0xab; 32]);
    let recipient = to_prefixed_hex(recipient_address.as_bytes());

    // --- The network, the head and the accounts before anything is sent. No miner runs yet,
    // so the chain stands at genesis and the pool keeps what it is given.
    assert_eq!(
        result(api, "spq_getNetwork", json!({})).await,
        json!({
            "api_version": "0.1.0",
            "chain_id": "DEV_45",
            "genesis_hash": genesis_hash,
            "schemes": ["slh_blake2s_128s"],
            "tx_versions": [1],
            "block_interval_seconds": "10",
            "max_future_timestamp_seconds": "30",
            "funded_accounts": "2",
            "node_commit": NODE_COMMIT.filter(|commit| !commit.is_empty()),
            "fee_params":{"min_price":"100000000000","max_price":"1300000000000000"},
            "delay_params": {
                "block_release_gas_limit": BLOCK_GAS_LIMIT.0.to_string(),
            },
            "unsafe_schemes": [],
        })
    );
    assert_eq!(
        result(api, "spq_getHead", json!({})).await,
        json!({
            "hash": genesis_hash,
            "height": "0",
            "timestamp": PARAMS.genesis_params().timestamp.to_string(),
        })
    );
    let genesis_head = json!({"hash": genesis_hash, "height": "0"});
    assert_eq!(
        result(api, "spq_getForks", json!({})).await,
        json!({"head": genesis_head, "blocks": [], "truncated": false,
            "current":[{"hash":genesis_hash, "height":"0", "parent_hash":format!("0x{:064x}", 0)}],
            "older_height":null, "newer_height":null})
    );
    assert_eq!(
        result(
            api,
            "spq_getForks",
            json!({"from_height":"1","to_height":"256"})
        )
        .await,
        json!({"head": genesis_head, "blocks": [], "current":[], "truncated": false,
            "older_height":null, "newer_height":null})
    );
    let before = result(api, "spq_getAccount", json!({"address": payer})).await;
    assert_eq!(
        before,
        json!({
            "head": genesis_head,
            "address": payer,
            "exists": true,
            "balance": FUNDED_BALANCE.to_string(),
            "nonce": "0",
            "waiting_fees": "0",
            "policy_state": initial_policy_state(),
            "alert": null,
        })
    );
    assert_eq!(
        result(api, "spq_getAccount", json!({"address": recipient})).await,
        json!({
            "head": genesis_head,
            "address": recipient,
            "exists": false,
            "balance": "0",
            "nonce": "0",
            "waiting_fees": "0",
            "policy_state": initial_policy_state(),
            "alert": null,
        })
    );

    // --- Submission reports the pool while the chain still has no inclusion.
    let paid = transfer(&devnet_accounts, 0, recipient_address, AMOUNT);
    let paid_hash = to_prefixed_hex(paid.tx_hash(PARAMS.chain_id).as_bytes());
    let pooled = json!({"hash": paid_hash, "status": "pool"});
    assert_eq!(submit(api, &paid).await["result"], pooled);
    // The same transaction again is found where it is.
    assert_eq!(submit(api, &paid).await["result"], pooled);
    assert_eq!(
        result(api, "spq_getTransactionStatus", json!({"hash": paid_hash})).await,
        json!({"head": genesis_head, "inclusion": null})
    );
    assert_eq!(
        result(
            api,
            "spq_getAccount",
            json!({"address": payer, "include_watcher_delay_level": false})
        )
        .await,
        before
    );
    // A read pinned to the head it is made at succeeds.
    let pinned = result(
        api,
        "spq_getAccount",
        json!({"address": payer, "at": genesis_hash, "include_watcher_delay_level": true}),
    )
    .await;
    assert_eq!(pinned["nonce"], "0");
    assert_eq!(pinned["watcher_delay_level"], 0);
    assert_eq!(pinned["watcher_alert_levels"], json!([]));

    // --- Refusals while it waits in the pool, each under its code.
    // The account's next transaction, before this one is included.
    assert_eq!(
        refused(
            api,
            &transfer(&devnet_accounts, 1, recipient_address, AMOUNT)
        )
        .await,
        (
            11,
            "NONCE_TOO_HIGH".to_string(),
            json!({"expected_nonce": "0"})
        )
    );
    // The price error takes precedence over the stale signature and the competing bid.
    let mut underpriced = paid.clone();
    underpriced.body.price = GasPrice(PRICE - 1);
    assert_eq!(
        refused(api, &underpriced).await,
        (33, "PRICE_BELOW_MINIMUM".to_string(), Value::Null)
    );
    // Another transaction at the same nonce that pays no more.
    assert_eq!(
        refused(
            api,
            &transfer(&devnet_accounts, 0, recipient_address, AMOUNT + 1)
        )
        .await,
        (
            26,
            "REPLACEMENT_UNDERPRICED".to_string(),
            json!({"pool_tx_hash": paid_hash})
        )
    );
    // The bid fits the price field but exceeds the network maximum.
    let expensive = TxBody {
        price: GasPrice(PARAMS.fee_params.max_price().0 + 1),
        ..transfer_body(&devnet_accounts, 0, recipient_address, AMOUNT)
    };
    assert_eq!(
        refused(api, &signed(&devnet_accounts, expensive)).await,
        (13, "PRICE_ABOVE_MAXIMUM".to_string(), Value::Null)
    );
    // A zero amount fails before the pool conflict.
    assert_eq!(
        refused(api, &transfer(&devnet_accounts, 0, recipient_address, 0)).await,
        (16, "ZERO_TRANSFER_AMOUNT".to_string(), Value::Null)
    );
    // An empty list is valid and competes for the same nonce like any other transfer.
    let no_recipient = TxBody {
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            transfers: Transfers::new(Vec::new()).expect("no transfer is in bounds"),
        },
        ..transfer_body(&devnet_accounts, 0, recipient_address, AMOUNT)
    };
    assert_eq!(
        refused(api, &signed(&devnet_accounts, no_recipient)).await,
        (
            26,
            "REPLACEMENT_UNDERPRICED".to_string(),
            json!({"pool_tx_hash": paid_hash})
        )
    );
    // The default policy disables alerts.
    let alert = TxBody {
        action: Action::Alert {
            level: Delay::TwoHours,
        },
        ..transfer_body(&devnet_accounts, 0, recipient_address, AMOUNT)
    };
    assert_eq!(
        refused(api, &signed(&devnet_accounts, alert)).await,
        (8, "ROLE_DISABLED".to_string(), json!({"role":"watcher"}))
    );
    // A valid transaction with one bit of its signature changed: the signature's last byte,
    // which the byte that says there is no custody authorization follows.
    let mut tampered = paid.encode();
    let last_signature_byte = tampered.len() - 2;
    tampered[last_signature_byte] ^= 1;
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&tampered)})
        )
        .await,
        (
            2,
            "INVALID_SIGNATURE".to_string(),
            json!({"role":"owner","signature_index":0})
        )
    );
    // A replacement of the pooled payment whose signature does not verify is answered for its
    // signature: the refusal of a replacement names the sender's pool transaction, which only
    // the sender's keys may learn.
    let mut tampered_replacement =
        transfer(&devnet_accounts, 0, recipient_address, AMOUNT + 1).encode();
    let last_signature_byte = tampered_replacement.len() - 2;
    tampered_replacement[last_signature_byte] ^= 1;
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&tampered_replacement)})
        )
        .await,
        (
            2,
            "INVALID_SIGNATURE".to_string(),
            json!({"role":"owner","signature_index":0})
        )
    );
    // One the state refuses is answered for that before its signature is checked: the next
    // nonce's transfer with the same bit changed is NONCE_TOO_HIGH, not INVALID_SIGNATURE.
    let mut tampered_ahead = transfer(&devnet_accounts, 1, recipient_address, AMOUNT).encode();
    let last_signature_byte = tampered_ahead.len() - 2;
    tampered_ahead[last_signature_byte] ^= 1;
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&tampered_ahead)})
        )
        .await,
        (
            11,
            "NONCE_TOO_HIGH".to_string(),
            json!({"expected_nonce": "0"})
        )
    );
    // A signature in a scheme the network does not accept is named, with its role and index,
    // before any check reads the state.
    let other_scheme = SignatureScheme::SlhDsaSha2_128s;
    let other_key =
        SigningKey::from_seed(other_scheme, &vec![7; other_scheme.seed_bytes()]).unwrap();
    let wrong_scheme_body = transfer_body(&devnet_accounts, 0, recipient_address, AMOUNT);
    let wrong_scheme = Transaction {
        authorization: RoleLists::from_single_signers(
            Some(other_key.authorize_tx(&wrong_scheme_body.tx_hash(PARAMS.chain_id))),
            None,
        ),
        body: wrong_scheme_body,
    };
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&wrong_scheme.encode())})
        )
        .await,
        (
            7,
            "WRONG_SIGNATURE_SCHEME".to_string(),
            json!({"role":"owner","signature_index":0})
        )
    );
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../docs/signed_transaction_vectors.json"
    ))
    .unwrap();
    for (name, code, message, role) in [
        ("guardian_key_twice", 3, "DUPLICATE_SIGNER", "guardian"),
        (
            "sender_keys_out_of_order",
            4,
            "INVALID_SIGNATURE_ORDER",
            "owner",
        ),
    ] {
        let vector = vectors["undecodable"]
            .as_array()
            .unwrap()
            .iter()
            .find(|vector| vector["name"] == name)
            .unwrap();
        assert_eq!(
            error(
                api,
                "spq_submitTransaction",
                json!({"transaction": vector["encoding"]})
            )
            .await,
            (
                code,
                message.to_owned(),
                json!({"role":role,"signature_index":1})
            )
        );
    }
    // Bytes that are not a transaction.
    let (code, message, data) =
        error(api, "spq_submitTransaction", json!({"transaction": "0x00"})).await;
    assert_eq!((code, message.as_str()), (1, "MALFORMED_TRANSACTION"));
    assert_eq!(data, Value::Null);
    // A valid encoding with a byte after it.
    let mut trailing = paid.encode();
    trailing.push(0);
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&trailing)})
        )
        .await
        .0,
        1
    );

    // --- A miner starts: the transfer is included, by the producer the API node relayed it to.
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let included = wait_for("the transfer to be included", || async {
        let status = result(api, "spq_getTransactionStatus", json!({"hash": paid_hash})).await;
        status["inclusion"].is_object().then_some(status)
    })
    .await;
    // The chain stops, so the reads below are all at one head.
    miner.shutdown().await;
    let head = wait_for("the head to settle", || async {
        let before = result(api, "spq_getHead", json!({})).await;
        // A fixed wait, to show that the head did not move within it: a block the miner mined
        // before it stopped would have arrived by then.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = result(api, "spq_getHead", json!({})).await;
        let producer_head = producer.handle().head().await.unwrap();
        (before == after && after["hash"] == json!(to_prefixed_hex(producer_head.hash.as_bytes())))
            .then_some(after)
    })
    .await;
    let head_ref = json!({"hash": head["hash"], "height": head["height"]});
    let status = result(api, "spq_getTransactionStatus", json!({"hash": paid_hash})).await;
    let included_height = number_of(&included["inclusion"]["height"]);
    assert_eq!(
        status,
        json!({
            "head": head_ref,
            "inclusion": {
                "hash": included["inclusion"]["hash"],
                "height": included_height.to_string(),
                "position": 0,
                "depth": (number_of(&head["height"]) - included_height + 1).to_string(),
            },
            // Paid at once: nothing waits.
            "delayed": null,
        })
    );

    // --- The block that includes it, by hash, by height, and with its bodies.
    let block = result(
        api,
        "spq_getBlock",
        json!({"block_id": included["inclusion"]["hash"]}),
    )
    .await;
    assert_eq!(block["hash"], included["inclusion"]["hash"]);
    assert_eq!(block["height"], json!(included_height.to_string()));
    // One entry: a client can reconstruct the header commitment from the compact response.
    let compact = &block["tx_entries"][0];
    let signer_hash = hash_encoded(SIGNERS_TAG, &paid.authorization.signers());
    assert_eq!(
        block["tx_entries"],
        json!([{"tx_hash": paid_hash, "signer_keys_hash": to_prefixed_hex(signer_hash.as_bytes())}])
    );
    let leaf = LedgerHasher::hash(
        TX_LIST_LEAF_TAG,
        &[
            bytes_of_hex(&compact["tx_hash"]),
            bytes_of_hex(&compact["signer_keys_hash"]),
        ]
        .concat(),
    );
    assert_eq!(
        block["tx_list_commitment"],
        to_prefixed_hex(leaf.as_bytes())
    );
    assert!(block["tx_entries"][0].get("body").is_none());
    let with_bodies = result(
        api,
        "spq_getBlock",
        json!({"block_id": included_height.to_string(), "bodies": true}),
    )
    .await;
    assert_eq!(
        with_bodies["tx_entries"][0]["body"],
        json!({
            "version": 1,
            "sender": payer,
            "nonce": "0",
            "price": PRICE.to_string(),
            "triplet_index": 0,
            "action": "transfer", "transfers": [{"recipient": recipient, "amount": AMOUNT.to_string()}],
            // The payer's transfers wait for nothing: the block paid it.
            // It carries no metadata.
            "metadata": null,
        })
    );
    let mut without_bodies = with_bodies.clone();
    let entry = without_bodies["tx_entries"][0].as_object_mut().unwrap();
    entry.remove("body");
    assert_eq!(entry.remove("effect"), Some(json!("paid")));
    let payer_key = devnet_accounts.key(PAYER).public_key();
    assert_eq!(
        without_bodies["tx_entries"],
        json!([{
            "tx_hash": paid_hash, "sender_signers": [{"scheme":"slh_blake2s_128s","public_key":to_prefixed_hex(payer_key.as_bytes())}],
            "guardian_signers": []
        }])
    );

    // --- Its raw form, asked for alone: the canonical bytes of its header and of each body,
    // which a client decodes and hashes itself instead of trusting the fields the node decoded.
    let mut raw = result(
        api,
        "spq_getBlock",
        json!({"block_id": included["inclusion"]["hash"], "raw": true}),
    )
    .await;
    let raw_header: BlockHeader = decode_exact(&bytes_of_hex(&raw["raw_header"])).unwrap();
    assert_eq!(
        json!(to_prefixed_hex(raw_header.hash().as_bytes())),
        block["hash"]
    );
    // What the header alone says, which no decoded field does: the block met this network's
    // difficulty.
    assert_eq!(
        raw_header.difficulty_target,
        PARAMS.genesis_params().difficulty_target
    );
    // The block's proof of work, which a client checks from the bytes alone: it commits to
    // the block hash and meets the target the raw header names.
    let raw_aux_pow: AuxPow = decode_exact(&bytes_of_hex(&raw["raw_aux_pow"])).unwrap();
    assert_eq!(
        raw_aux_pow.check(
            &raw_header.hash(),
            AUX_POW_CHAIN_ID,
            raw_header.difficulty_target
        ),
        Ok(())
    );
    // Genesis has none.
    let raw_genesis = result(api, "spq_getBlock", json!({"block_id": "0", "raw": true})).await;
    assert_eq!(raw_genesis.get("raw_aux_pow"), Some(&json!(null)));
    let raw_bodies: Vec<TxBody> = raw["raw_bodies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|raw_body| decode_exact(&bytes_of_hex(raw_body)).unwrap())
        .collect();
    assert_eq!(raw_bodies, vec![paid.body.clone()]);
    let hashes_of_raw_bodies: Vec<String> = raw_bodies
        .iter()
        .map(|body| to_prefixed_hex(body.tx_hash(PARAMS.chain_id).as_bytes()))
        .collect();
    assert_eq!(json!(hashes_of_raw_bodies), json!([paid_hash]));
    // Raw and decoded requests expose the same signer lists.
    assert_eq!(raw["tx_entries"][0].get("body"), None);
    let raw_fields = raw.as_object_mut().unwrap();
    assert!(raw_fields.remove("raw_header").is_some());
    assert!(raw_fields.remove("raw_bodies").is_some());
    assert!(raw_fields.remove("raw_aux_pow").is_some());
    assert_eq!(raw, without_bodies);
    // With the bodies too, both forms come, each in its field.
    let both_forms = result(
        api,
        "spq_getBlock",
        json!({"block_id": included_height.to_string(), "bodies": true, "raw": true}),
    )
    .await;
    assert_eq!(both_forms["tx_entries"], with_bodies["tx_entries"]);
    assert_eq!(
        both_forms["raw_bodies"],
        json!([to_prefixed_hex(&paid.body.encode())])
    );
    assert_eq!(
        both_forms["raw_header"],
        json!(to_prefixed_hex(&raw_header.encode()))
    );

    let latest = result(api, "spq_getBlock", json!({"block_id": "latest"})).await;
    assert_eq!(latest["hash"], head["hash"]);
    assert_eq!(latest["height"], head["height"]);
    assert_eq!(
        result(
            api,
            "spq_getBlock",
            json!({"block_id": (number_of(&head["height"]) + 1).to_string()})
        )
        .await,
        Value::Null
    );
    assert_eq!(
        result(
            api,
            "spq_getBlock",
            json!({"block_id": to_prefixed_hex(&[0x77; 32])})
        )
        .await,
        Value::Null
    );

    // This is the only transaction in the block.
    let gas = u128::from(number_of(&block["gas_used"]));
    let fee = gas * PRICE;
    assert_eq!(
        result(api, "spq_getAccount", json!({"address": payer})).await,
        json!({
            "head": head_ref,
            "address": payer,
            "exists": true,
            "balance": (*FUNDED_BALANCE - AMOUNT - fee).to_string(),
            "nonce": "1",
            "waiting_fees": "0",
            "policy_state": initial_policy_state(),
            "alert": null,
        })
    );
    assert_eq!(
        result(api, "spq_getAccount", json!({"address": recipient})).await,
        json!({
            "head": head_ref,
            "address": recipient,
            "exists": true,
            "balance": AMOUNT.to_string(),
            "nonce": "0",
            "waiting_fees": "0",
            "policy_state": initial_policy_state(),
            "alert": null,
        })
    );

    // --- After inclusion: the same transaction is reported included, its nonce is spent, and
    // a transfer of more than the balance is not covered.
    assert_eq!(
        submit(api, &paid).await["result"],
        json!({"hash": paid_hash, "status": "included"})
    );
    assert_eq!(
        refused(
            api,
            &transfer(&devnet_accounts, 0, recipient_address, AMOUNT + 7)
        )
        .await,
        (
            10,
            "NONCE_TOO_LOW".to_string(),
            json!({"expected_nonce": "1"})
        )
    );
    assert_eq!(
        refused(
            api,
            &transfer(&devnet_accounts, 1, recipient_address, *FUNDED_BALANCE)
        )
        .await,
        (12, "INSUFFICIENT_FUNDS".to_string(), Value::Null)
    );
    // A transaction the node never saw.
    assert_eq!(
        result(
            api,
            "spq_getTransactionStatus",
            json!({"hash": to_prefixed_hex(&[0x55; 32])})
        )
        .await,
        json!({"head": head_ref, "inclusion": null})
    );

    // --- A read pinned to a block that is no longer the head fails, and names the head.
    assert_eq!(
        error(
            api,
            "spq_getAccount",
            json!({"address": payer, "at": genesis_hash, "include_watcher_delay_level": true})
        )
        .await,
        (28, "HEAD_MOVED".to_string(), json!({"head": head_ref}))
    );
    assert_eq!(
        error(
            api,
            "spq_getTransactionStatus",
            json!({"hash": paid_hash, "at": genesis_hash})
        )
        .await
        .0,
        28
    );

    // --- Calls that are not well formed, under JSON-RPC's own codes.
    for (method, params) in [
        // Hex without its prefix, with an uppercase digit, of the wrong length.
        ("spq_getAccount", json!({"address": payer[2..]})),
        ("spq_getAccount", json!({"address": payer.to_uppercase()})),
        ("spq_getAccount", json!({"address": "0x00"})),
        // A parameter the method does not know, and a missing one.
        (
            "spq_getAccount",
            json!({"address": payer, "block": "latest"}),
        ),
        ("spq_getAccount", json!({})),
        (
            "spq_getAccount",
            json!({"address": payer, "include_watcher_delay_level": "true"}),
        ),
        ("spq_getTransactionStatus", json!({"hash": 7})),
        ("spq_getForks", json!({"from_height":"0"})),
        ("spq_getForks", json!({"to_height":"9"})),
        ("spq_getForks", json!({"from_height":1,"to_height":"2"})),
        ("spq_getForks", json!({"from_height":null,"to_height":null})),
        ("spq_getForks", json!({"height":"3"})),
        ("spq_getBlock", json!({"block_id": "newest"})),
        ("spq_getBlock", json!({"block_id": -1})),
        ("spq_submitTransaction", json!({"transaction": "0xabc"})),
        ("spq_submitTransaction", json!({"transaction": "abcd"})),
    ] {
        let (code, message, data) = error(api, method, params.clone()).await;
        assert_eq!(code, -32602, "{method} {params}");
        if method == "spq_getForks" {
            assert_eq!(
                data,
                json!(
                    "expected no parameters or only from_height and to_height as decimal strings"
                )
            );
        }
        if method == "spq_submitTransaction" {
            assert_eq!(message, "Invalid params");
            assert_eq!(data, Value::Null);
        }
    }
    for (first, last, reason) in [
        ("0", "256", "expected 1 to 256 heights in ascending order"),
        ("2", "1", "expected 1 to 256 heights in ascending order"),
        ("01", "2", "expected a canonical decimal height"),
        (
            "0",
            "18446744073709551616",
            "expected a canonical decimal height",
        ),
    ] {
        let params = json!({"from_height": first, "to_height": last});
        assert_eq!(
            error(api, "spq_getForks", params).await,
            (-32602, "Invalid params".to_string(), json!(reason))
        );
    }
    for method in ["spq_getHead", "spq_getNetwork"] {
        let expected = result(api, method, json!({})).await;
        assert_eq!(result(api, method, json!([])).await, expected);
        for params in [json!({"at": "latest"}), json!([1])] {
            assert_eq!(error(api, method, params).await.0, -32602);
        }
    }
    assert_eq!(error(api, "spq_getBalance", json!({})).await.0, -32601);
    let unparsable = http(api, "POST", "/v0", &[], Some("{not json")).await;
    let unparsable: Value = serde_json::from_str(&unparsable.body).unwrap();
    assert_eq!(unparsable["error"]["code"], json!(-32700));

    // --- Batches: answered call by call, up to the cap.
    let head_call = |id: usize| json!({"jsonrpc": "2.0", "id": id, "method": "spq_getHead"});
    let batch = Value::Array((0..50).map(head_call).collect());
    let num_head_calls = || api_server.counts().call_times[ApiMethod::GetHead as usize].count();
    let num_head_calls_before = num_head_calls();
    let answer = http(api, "POST", "/v0", &[], Some(&batch.to_string())).await;
    let answers: Value = serde_json::from_str(&answer.body).unwrap();
    // The batch is counted call by call.
    assert_eq!(num_head_calls() - num_head_calls_before, 50);
    assert_eq!(answers.as_array().unwrap().len(), 50);
    assert!(
        answers
            .as_array()
            .unwrap()
            .iter()
            .all(|answer| answer["result"] == head),
        "{answers}"
    );
    // --- Paths: a submission only on its own, one call per request; every read only on /v0.
    let paid_hex = to_prefixed_hex(&paid.encode());
    let wrong_path =
        |path: &str| json!({"code": 34, "message": "WRONG_PATH", "data": {"path": path}});
    let submitted_on_reads = call_on(
        api,
        "/v0",
        "spq_submitTransaction",
        json!({"transaction": paid_hex}),
    )
    .await;
    assert_eq!(submitted_on_reads["error"], wrong_path("/v0/submit"));
    let read_on_submit = call_on(api, "/v0/submit", "spq_getHead", json!({})).await;
    assert_eq!(read_on_submit["error"], wrong_path("/v0"));
    let submit_call = json!({
        "jsonrpc": "2.0", "id": 7, "method": "spq_submitTransaction",
        "params": {"transaction": paid_hex},
    });
    // Even a batch of one submission is refused on the submission path.
    let one_in_a_batch = Value::Array(vec![submit_call.clone()]);
    let answer = http(
        api,
        "POST",
        "/v0/submit",
        &[],
        Some(&one_in_a_batch.to_string()),
    )
    .await;
    let answers: Value = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(
        answers,
        json!([{"jsonrpc": "2.0", "id": 7, "error": {"code": 35, "message": "SUBMISSION_BATCH"}}])
    );
    // In a batch of reads, the submission alone is refused.
    let mixed = Value::Array(vec![head_call(6), submit_call]);
    let answer = http(api, "POST", "/v0", &[], Some(&mixed.to_string())).await;
    let answers: Value = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(answers[0]["result"], head, "{answers}");
    assert_eq!(answers[1]["error"], wrong_path("/v0/submit"), "{answers}");
    // A submission sent as a notification, with no id, is never run: not alone on /v0, and not
    // fifty in a batch on /v0/submit. The node checks no signature and holds nothing new.
    let unsent = transfer(&devnet_accounts, 1, recipient_address, AMOUNT);
    let notification = json!({
        "jsonrpc": "2.0", "method": "spq_submitTransaction",
        "params": {"transaction": to_prefixed_hex(&unsent.encode())},
    });
    let before = api_node.handle().metrics().await.unwrap();
    let answer = http(api, "POST", "/v0", &[], Some(&notification.to_string())).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let notifications = Value::Array(vec![notification; 50]);
    let answer = http(
        api,
        "POST",
        "/v0/submit",
        &[],
        Some(&notifications.to_string()),
    )
    .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let after = api_node.handle().metrics().await.unwrap();
    assert_eq!(
        (
            after.signatures_verified,
            after.txs_pooled,
            after.txs_refused
        ),
        (
            before.signatures_verified,
            before.txs_pooled,
            before.txs_refused
        )
    );

    let over_cap = Value::Array((0..51).map(head_call).collect());
    let answer = http(api, "POST", "/v0", &[], Some(&over_cap.to_string())).await;
    let refused_batch: Value = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(
        refused_batch["error"]["code"],
        json!(-32010),
        "{refused_batch}"
    );

    // The transaction byte cap still applies inside the larger HTTP envelope.
    let oversized = format!("0x{}", "00".repeat(Transaction::MAX_ENCODED_BYTES + 1));
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": oversized})
        )
        .await
        .0,
        -32602
    );

    let counts = api_server.counts();
    // The payer alone had a transaction pooled.
    assert_eq!(counts.num_recent_senders, 1);
    let num_calls = |method: ApiMethod| counts.call_times[method as usize].count();
    // Every submission that reached the method is counted once, under its outcome.
    let answers = [
        (SubmitAnswer::Pool, 2),
        (SubmitAnswer::Included, 1),
        (SubmitAnswer::Malformed, 5),
        (SubmitAnswer::Authorization, 6),
        (SubmitAnswer::Nonce, 3),
        (SubmitAnswer::InsufficientFunds, 1),
        (SubmitAnswer::Price, 2),
        (SubmitAnswer::PoolFull, 0),
        (SubmitAnswer::Replacement, 2),
        (SubmitAnswer::RuleNotMet, 1),
        (SubmitAnswer::Internal, 0),
    ];
    for ((answer, count), counted) in answers.into_iter().zip(counts.submissions) {
        assert_eq!(counted, count, "{answer:?}");
    }
    assert_eq!(
        counts.submissions.iter().sum::<u64>(),
        num_calls(ApiMethod::SubmitTransaction)
    );

    api_server.stop().await;
    // A stopped server answers nothing more.
    assert!(TcpStream::connect(api).await.is_err());
    api_node.shutdown().await;
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_with_metadata_is_included_and_read_back_with_it() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let api_node = launch(&config(vec![producer_addr], false)).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_server = api_node.serve_api(&PARAMS, listener).unwrap();
    let api = api_server.local_addr();
    wait_for_api_ready(api).await;

    // A transfer whose sender says 32 bytes to whoever reads it, each byte another.
    let metadata_bytes: [u8; 32] =
        core::array::from_fn(|index| 0x40 + u8::try_from(index).unwrap());
    let recipient_address = Address::from([0xcd; 32]);
    let recipient = to_prefixed_hex(recipient_address.as_bytes());
    let payer = to_prefixed_hex(devnet_accounts.address(PAYER).as_bytes());
    let body = TxBody {
        metadata: Some(Metadata(metadata_bytes)),
        ..transfer_body(&devnet_accounts, 0, recipient_address, AMOUNT)
    };
    let body_length = body.encoded_len();
    assert_eq!(body_length, 141);
    let sent = signed(&devnet_accounts, body);
    let sent_hash = to_prefixed_hex(sent.tx_hash(PARAMS.chain_id).as_bytes());

    // A field whose first byte is neither 0, for none, nor 1, for some, is refused before any
    // rule runs: the field begins 33 bytes before the end of the body, which the transaction
    // starts with.
    let mut unknown_field_byte = sent.encode();
    let metadata_field_at = body_length - 33;
    assert_eq!(unknown_field_byte[metadata_field_at], 1);
    unknown_field_byte[metadata_field_at] = 2;
    assert_eq!(
        error(
            api,
            "spq_submitTransaction",
            json!({"transaction": to_prefixed_hex(&unknown_field_byte)}),
        )
        .await,
        (1, "MALFORMED_TRANSACTION".to_string(), Value::Null)
    );

    // The node pools the transfer as it does any other.
    assert_eq!(
        submit(api, &sent).await["result"],
        json!({"hash": sent_hash, "status": "pool"})
    );

    // A miner starts, and a block includes it.
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let included = wait_for("the transfer to be included", || async {
        let status = result(api, "spq_getTransactionStatus", json!({"hash": sent_hash})).await;
        status["inclusion"].is_object().then_some(status)
    })
    .await;
    miner.shutdown().await;

    // The block's bodies give the metadata back: the 32 bytes, in order.
    let block = result(
        api,
        "spq_getBlock",
        json!({"block_id": included["inclusion"]["hash"], "bodies": true}),
    )
    .await;
    assert_eq!(
        block["tx_entries"][0]["body"],
        json!({
            "version": 1,
            "sender": payer,
            "nonce": "0",
            "price": PRICE.to_string(),
            "triplet_index": 0,
            "action": "transfer", "transfers": [{"recipient": recipient, "amount": AMOUNT.to_string()}],
            "metadata": "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f",
        })
    );
    // The block holds this transaction alone.
    // One BLAKE2s signer, the 141-byte body and both list counts, the sender update
    // and policy read (1,500), the recipient credit (1,000) and one new account.
    assert_eq!(
        block["gas_used"],
        json!((56_240 + 143 * 16 + 1_500 + 1_000 + 1_000_000).to_string())
    );

    api_server.stop().await;
    api_node.shutdown().await;
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alert_from_a_watchtower_is_pooled_and_mined() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let api_node = launch(&config(vec![producer_addr], false)).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_server = api_node.serve_api(&PARAMS, listener).unwrap();
    let api = api_server.local_addr();
    wait_for_api_ready(api).await;

    // Install a watcher policy before sending an alert at the next nonce.
    let watchtower = 0;
    let sender = devnet_accounts.address(watchtower);
    let key = LogicalKey::new(devnet_accounts.key(watchtower).public_key().clone(), None).unwrap();
    let initial = BoundedVec::new(vec![Triplet::INITIAL]).unwrap();
    let policy = AccountPolicy::new(
        BoundedVec::new(vec![key]).unwrap(),
        initial.clone(),
        initial,
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        Some(1),
    )
    .unwrap();
    let make = |nonce, action, price| {
        signed_by(
            &devnet_accounts,
            watchtower,
            TxBody {
                sender,
                action,
                price: GasPrice(price),
                ..transfer_body(&devnet_accounts, nonce, Address::default(), AMOUNT)
            },
        )
    };
    let setup = make(
        0,
        Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).unwrap(),
            proposed_policy: policy,
        },
        PARAMS.fee_params.max_price().0,
    );
    let setup_hash = to_prefixed_hex(setup.tx_hash(PARAMS.chain_id).as_bytes());
    assert_eq!(submit(api, &setup).await["result"]["hash"], setup_hash);
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    wait_for("the watcher opt-in to take effect", || async {
        let account = result(
            api,
            "spq_getAccount",
            json!({"address":to_prefixed_hex(sender.as_bytes())}),
        )
        .await;
        (account["policy_state"]["in_force"]["threshold_as_watcher"] == 1).then_some(())
    })
    .await;
    let raise = Action::Alert {
        level: Delay::TwoHours,
    };
    let overflow = make(1, raise.clone(), u128::MAX);
    assert_eq!(
        refused(api, &overflow).await,
        (14, "ARITHMETIC_OVERFLOW".to_string(), Value::Null)
    );
    let alert = make(1, raise, PARAMS.fee_params.max_price().0 + 1);
    let alert_hash = to_prefixed_hex(alert.tx_hash(PARAMS.chain_id).as_bytes());
    assert_eq!(
        submit(api, &alert).await["result"],
        json!({"hash":alert_hash,"status":"pool"})
    );
    let block_hash = wait_for("the alert to be included", || async {
        let status = result(api, "spq_getTransactionStatus", json!({"hash": alert_hash})).await;
        status["inclusion"]
            .is_object()
            .then(|| status["inclusion"]["hash"].clone())
    })
    .await;
    miner.shutdown().await;

    // The account reports when the level was set. It remains until changed.
    let raised_at =
        result(api, "spq_getBlock", json!({"block_id": block_hash})).await["timestamp"].clone();
    let account = result(
        api,
        "spq_getAccount",
        json!({"address": to_prefixed_hex(sender.as_bytes()), "include_watcher_delay_level": true}),
    )
    .await;
    assert_eq!(account["watcher_delay_level"], 0);
    assert_eq!(
        account["alert"],
        json!({
            "level": 3,
            "level_set_at": raised_at,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_that_waits_is_queued_until_its_release_time() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let api_node = launch(&config(vec![producer_addr], false)).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_server = api_node.serve_api(&PARAMS, listener).unwrap();
    let api = api_server.local_addr();
    wait_for_api_ready(api).await;
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();

    // The owner installs the policy. The guardian can co-sign at nonce zero.
    let policy = devnet_accounts.policy(DELAYED_PAYER);
    let setup = signed_by(
        &devnet_accounts,
        DELAYED_PAYER,
        TxBody {
            sender: devnet_accounts.address(DELAYED_PAYER),
            action: Action::ChangePolicy {
                triplet_index: TripletIndex::new(0).unwrap(),
                proposed_policy: policy.clone(),
            },
            ..transfer_body(&devnet_accounts, 0, Address::default(), AMOUNT)
        },
    );
    let setup_hash = to_prefixed_hex(setup.tx_hash(PARAMS.chain_id).as_bytes());
    // Exercise the default public listener with a signed policy change. Pad the JSON
    // with whitespace to reach the exact transport cap without changing signed bytes.
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "spq_submitTransaction",
        "params": {"transaction": to_prefixed_hex(&setup.encode())},
    });
    let mut body = request.to_string();
    body.push_str(&" ".repeat(1024 * 1024 - body.len()));
    assert_eq!(body.len(), 1024 * 1024);
    let answer = http(api, "POST", "/v0/submit", &[], Some(&body)).await;
    assert_eq!(answer.status, 200);
    let submitted: Value = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(submitted["result"]["hash"], setup_hash, "{submitted}");
    body.push(' ');
    let too_long = http(api, "POST", "/v0/submit", &[], Some(&body)).await;
    assert_eq!(too_long.status, 413);
    wait_for("the policy to take effect", || async {
        let account = result(
            api,
            "spq_getAccount",
            json!({"address": to_prefixed_hex(devnet_accounts.address(DELAYED_PAYER).as_bytes())}),
        )
        .await;
        (account["policy_state"]["in_force"]["guardian"]
            == to_prefixed_hex(devnet_accounts.address(GUARDIAN).as_bytes()))
        .then_some(())
    })
    .await;
    let body = TxBody {
        sender: devnet_accounts.address(DELAYED_PAYER),
        ..transfer_body(&devnet_accounts, 1, Address::from([0xac; 32]), AMOUNT)
    };
    let tx_hash = body.tx_hash(PARAMS.chain_id);
    let sign = |account: usize| devnet_accounts.key(account).authorize_tx(&tx_hash);
    let transfer = Transaction {
        authorization: RoleLists::from_single_signers(
            Some(sign(DELAYED_PAYER)),
            Some(sign(GUARDIAN)),
        ),
        body,
    };
    let transfer_hash = to_prefixed_hex(tx_hash.as_bytes());
    let submitted = submit(api, &transfer).await;
    assert_eq!(submitted["result"]["hash"], transfer_hash, "{submitted}");
    let included = wait_for("the transfer to be included", || async {
        let status = result(
            api,
            "spq_getTransactionStatus",
            json!({"hash": transfer_hash}),
        )
        .await;
        status["inclusion"].is_object().then_some(status)
    })
    .await;

    // The block that requests it releases nothing: no transfer waited before it.
    let requested = result(
        api,
        "spq_getBlock",
        json!({"block_id": included["inclusion"]["hash"], "releases": true}),
    )
    .await;
    let empty_root = to_prefixed_hex(release_commitment(&[]).as_bytes());
    assert_eq!(
        (&requested["release_commitment"], &requested["releases"]),
        (&json!(empty_root), &json!([]))
    );
    let due_time = number_of(&requested["timestamp"]) + Delay::TenMinutes.seconds();
    let with_bodies = result(
        api,
        "spq_getBlock",
        json!({"block_id": included["inclusion"]["hash"], "bodies": true}),
    )
    .await;
    let position = usize::try_from(included["inclusion"]["position"].as_u64().unwrap()).unwrap();
    let queued = &with_bodies["tx_entries"][position];
    assert_eq!(queued["tx_hash"], transfer_hash);
    assert_eq!(queued["effect"], "delayed");
    assert_eq!(queued["body"]["triplet_index"], 0);
    assert!(queued["body"].get("release_at").is_none());
    assert!(queued["body"].get("effect").is_none());

    miner.shutdown().await;

    // Status shows the wait. Other tests cover the release without waiting here.
    // `tx_execution_test.rs` follows a
    // transfer to its release, `release_outcome_test.rs` the commitment of a block's releases, and the API's
    // `method_results_test.rs` how a block lists its releases and a released transfer's status.
    let waiting_status = json!({"outcome": null, "reason": null, "release_at": due_time.to_string(), "release_block": null});
    assert_eq!(included["delayed"], waiting_status, "{included}");
    let status = result(
        api,
        "spq_getTransactionStatus",
        json!({"hash": transfer_hash}),
    )
    .await;
    assert_eq!(status["delayed"], waiting_status, "{status}");
    api_server.stop().await;
    api_node.shutdown().await;
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_port_answers_health_checks_and_preflights_and_nothing_else() {
    let node = launch(&config(vec![], false)).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_server = node.serve_api(&PARAMS, listener).unwrap();
    let api = api_server.local_addr();

    // A standalone node still serves RPC despite being unready for routed traffic.
    let health = http(api, "GET", "/health", &[], None).await;
    assert_eq!(health.status, 503, "{}", health.body);
    assert_eq!(
        serde_json::from_str::<Value>(&health.body).unwrap(),
        json!({"status": "no_pool_peer", "head_height": "0", "peers": 0})
    );
    assert_eq!(health.header("access-control-allow-origin"), Some("*"));

    // What a browser asks before a page of another origin posts JSON, on either JSON-RPC path.
    for path in ["/v0", "/v0/submit"] {
        let preflight = http(
            api,
            "OPTIONS",
            path,
            &[
                "Origin: https://wallet.example",
                "Access-Control-Request-Method: POST",
                "Access-Control-Request-Headers: content-type",
            ],
            None,
        )
        .await;
        assert_eq!(preflight.status, 204, "{path}");
        assert_eq!(preflight.header("access-control-allow-origin"), Some("*"));
        assert_eq!(
            preflight.header("access-control-allow-methods"),
            Some("POST, GET, OPTIONS")
        );
        assert_eq!(
            preflight.header("access-control-allow-headers"),
            Some("content-type")
        );
        assert_eq!(preflight.body, "");
    }

    // The answer to the call itself carries the header the browser checks.
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "spq_getHead"}).to_string();
    let answer = http(
        api,
        "POST",
        "/v0",
        &["Origin: https://wallet.example"],
        Some(&request),
    )
    .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("access-control-allow-origin"), Some("*"));

    // Nothing else is served: other paths, and other methods on the three paths.
    for (method, path, body, status) in [
        ("POST", "/", Some(request.as_str()), 404),
        ("POST", "/v1", Some(request.as_str()), 404),
        ("GET", "/metrics", None, 404),
        ("POST", "/v0/submit/", Some(request.as_str()), 404),
        ("GET", "/v0", None, 405),
        ("GET", "/v0/submit", None, 405),
        ("POST", "/health", Some(request.as_str()), 405),
    ] {
        let answer = http(api, method, path, &[], body).await;
        assert_eq!(answer.status, status, "{method} {path}");
    }

    // The node stops while the API still listens: the health check fails and says why, and a
    // call is answered with an error, not left hanging.
    node.shutdown().await;
    let health = http(api, "GET", "/health", &[], None).await;
    assert_eq!(health.status, 503, "{}", health.body);
    assert_eq!(
        serde_json::from_str::<Value>(&health.body).unwrap(),
        json!({"status": "stopped"})
    );
    assert_eq!(health.header("access-control-allow-origin"), Some("*"));
    assert_eq!(
        error(api, "spq_getHead", json!({})).await,
        (-32603, "Internal error".to_string(), Value::Null)
    );
    api_server.stop().await;
}

/// What the process printed so far, readable while `run` still writes to it.
#[derive(Clone, Default)]
struct Printed(Arc<Mutex<Vec<u8>>>);

impl Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Printed {
    /// The address in the `api on` line, once it is printed.
    fn api_addr(&self) -> Option<SocketAddr> {
        let printed = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        printed
            .lines()
            .find_map(|line| line.strip_prefix("api on ")?.parse().ok())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_serves_the_api_where_its_configuration_says_and_stops_it_with_the_node() {
    let config = DevnetConfig {
        api_listen: Some(ApiListen {
            address: SocketAddr::from(([127, 0, 0, 1], 0)),
            idle_timeout: Duration::from_secs(30),
        }),
        run_for: Some(Duration::from_secs(3)),
        ..config(vec![], false)
    };
    let printed = Printed::default();
    let mut out = printed.clone();
    let process = tokio::spawn(async move { run(&config, &mut out).await.map(|_| ()) });
    let api = wait_for("the `api on` line", || async { printed.api_addr() }).await;
    assert_eq!(
        result(api, "spq_getHead", json!({})).await["height"],
        json!("0")
    );
    // The run ends at its deadline, and the API with it.
    process.await.unwrap().unwrap();
    assert!(TcpStream::connect(api).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_unsafe_schemes_are_those_of_the_next_block() {
    const UPGRADES: Upgrades = Upgrades::new(&[
        Upgrade::LAUNCH,
        Upgrade {
            id: UpgradeId([1; 4]),
            height: Height(1),
            unsafe_schemes: &[SignatureScheme::SlhDsaSha2_128s],
            ..Upgrade::LAUNCH
        },
        Upgrade {
            id: UpgradeId([2; 4]),
            height: Height(2),
            ..Upgrade::LAUNCH
        },
    ]);
    let params = ChainParams {
        upgrades: UPGRADES,
        ..PARAMS
    };
    let producer = launch(&DevnetConfig {
        params,
        ..config(vec![], true)
    })
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = producer.serve_api(&params, listener).unwrap();
    // No miner runs yet, so the head is genesis.
    let network = result(api.local_addr(), "spq_getNetwork", json!({})).await;
    assert_eq!(network["unsafe_schemes"], json!(["slh_dsa_sha2_128s"]));

    // From block 1 on, the next block follows the last upgrade, which lists none.
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    wait_for("the unsafe schemes to follow the head", || async {
        let network = result(api.local_addr(), "spq_getNetwork", json!({})).await;
        (network["unsafe_schemes"] == json!([])).then_some(())
    })
    .await;
    miner.shutdown().await;
}

#[tokio::test]
async fn a_taken_api_address_fails_the_start() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = DevnetConfig {
        api_listen: Some(ApiListen {
            address: taken.local_addr().unwrap(),
            idle_timeout: Duration::from_secs(30),
        }),
        ..config(vec![], false)
    };
    let mut out = Vec::new();
    let error = run(&config, &mut out).await.unwrap_err();
    assert!(
        matches!(&error, RunError::Io(io_error) if io_error.kind() == io::ErrorKind::AddrInUse),
        "{error}"
    );
    // Nothing was started before the failure.
    assert_eq!(out, b"");
}

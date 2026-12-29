//! The faucet beside a devnet's producer and miner: seventeen addresses ask, more than one
//! transaction carries, and each gets one payout; one that asks again gets no second.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_proof_verifier::ProofFormat;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, FundedAccounts, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_devnet_accounts::{funded_account, funded_seed};
use starknet_pq_faucet::{Faucet, FaucetConfig, NodeClient};
use starknet_pq_json_rpc_client::json_rpc_client::exchange;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_key_file::AccountKeyFile;
use starknet_pq_ledger_core::{ChainId, to_prefixed_hex};
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use tokio::net::TcpListener;

/// How long the whole flow may take. It takes a few seconds on a development machine.
const WAIT: Duration = Duration::from_secs(120);
const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_46"),
    // The real prices and gas limits: a payout to sixteen new accounts must fit them.
    fee_params: DEFAULT_FEE_PARAMS,
    // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
    difficulty: 100_000,
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};
/// 10 STRK, in base units.
const PAYOUT: &str = "10000000000000000000";

fn localhost() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn producer_config() -> DevnetConfig {
    DevnetConfig {
        listen: localhost(),
        peers: vec![],
        peer_names: vec![],
        seeds: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: true,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: None,
        metrics_listen: None,
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        finality: FINALITY,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: ProofFormat::Standard,
        replace_proven_signatures: false,
        retention: Retention::full_archive(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// The result of one JSON-RPC call at `server`.
async fn result(server: SocketAddr, method: &str, params: Value) -> Value {
    let endpoint = JsonRpcEndpoint::from_url(&format!("http://{server}/v0")).unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let (_, body) = exchange(&endpoint, None, request.to_string(), 1 << 20)
        .await
        .unwrap();
    let mut answer: Value = serde_json::from_slice(&body.unwrap()).unwrap();
    assert_eq!(answer.get("error"), None, "{method}: {answer}");
    answer["result"].take()
}

/// The balance of `address` at the node's head, and that head's height.
async fn balance(node: SocketAddr, address: &str) -> (String, u64) {
    let account = result(node, "spq_getAccount", json!({"address": address})).await;
    (
        account["balance"].as_str().unwrap().to_owned(),
        account["head"]["height"].as_str().unwrap().parse().unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seventeen_addresses_get_one_payout_each() {
    let started = Instant::now();
    let producer = launch(&producer_config()).await.unwrap();
    let node_listener = TcpListener::bind(localhost()).await.unwrap();
    let node_api = producer.serve_api(&PARAMS, node_listener).unwrap();
    let node = node_api.local_addr();
    let _miner = LocalMiner::launch(&producer, reward_address(0))
        .await
        .unwrap();

    let directory = tempfile::tempdir().unwrap();
    let key_file = directory.path().join("faucet-key");
    let (scheme, scheme_index) = funded_account(0);
    let seed = funded_seed(PARAMS.chain_id, scheme_index, scheme);
    let key = AccountKeyFile::from_seed(scheme, &seed).unwrap();
    std::fs::write(&key_file, key.to_line().as_bytes()).unwrap();
    let faucet = Faucet::start(FaucetConfig {
        key_file,
        node: NodeClient::new(&format!("http://{node}/v0")).unwrap(),
        listen: localhost(),
        is_behind_load_balancer: false,
        wallet_url: None,
    })
    .await
    .unwrap();
    let faucet_api = faucet.local_addr().unwrap();
    let running_faucet = tokio::spawn(faucet.run());

    let info = result(faucet_api, "faucet_getInfo", json!({})).await;
    let faucet_address = FundedAccounts::new(&PARAMS).address(0);
    assert_eq!(
        info["address"],
        to_prefixed_hex(faucet_address.as_bytes()).as_str()
    );
    assert_eq!(info["payout"], PAYOUT);

    let addresses: Vec<String> = (1..=17).map(|byte| to_prefixed_hex(&[byte; 32])).collect();
    for address in &addresses {
        let payout = result(
            faucet_api,
            "faucet_requestPayout",
            json!({"address": address}),
        )
        .await;
        assert_eq!(payout["state"], "queued", "{payout}");
    }
    for address in &addresses {
        loop {
            let (paid, _) = balance(node, address).await;
            let payout = result(faucet_api, "faucet_getPayout", json!({"address": address})).await;
            if paid == PAYOUT && payout["state"] == "included" {
                break;
            }
            assert!(paid == "0" || paid == PAYOUT, "{address} holds {paid}");
            assert!(!running_faucet.is_finished(), "the faucet stopped");
            assert!(
                started.elapsed() < WAIT,
                "{address} holds {paid}, its payout is {payout}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // One asks again and is answered the payout it had. Two blocks later no address holds more.
    let [first, ..] = addresses.as_slice() else {
        unreachable!("seventeen addresses");
    };
    let (_, asked_at_height) = balance(node, first).await;
    let again = result(
        faucet_api,
        "faucet_requestPayout",
        json!({"address": first}),
    )
    .await;
    assert_eq!(again["state"], "included");
    while balance(node, first).await.1 < asked_at_height + 2 {
        assert!(started.elapsed() < WAIT, "no two blocks came");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for address in &addresses {
        assert_eq!(balance(node, address).await.0, PAYOUT);
    }
    running_faucet.abort();
}

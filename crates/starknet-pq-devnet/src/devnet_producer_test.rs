use std::net::{Ipv4Addr, SocketAddr};
use std::time::Instant;

use serde_json::{Value, json};
use starknet_pq_discovery::AddressPolicy;
use starknet_pq_json_rpc_client::json_rpc_client::{LEAST_MAX_RESPONSE_BYTES, exchange};
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_ledger_core::{
    Action, Metadata, Nonce, RoleLists, TokenId, TransactionVersion, Transfer, Transfers,
    TripletIndex, TxBody,
};
use starknet_pq_net::connection_summary::ConnectionKind;
use starknet_pq_net::discovery_stats::DialKind;
use starknet_pq_p2p::node::{Refusal, SubmitOutcome};
use starknet_pq_p2p::storage::WriteOp;
use starknet_pq_p2p::transaction::{Transaction, size_bytes};
use tempfile::TempDir;

use super::*;
use crate::chain_params::{DEVNET_PARAMS, FundedAccounts, reward_address};
use crate::cli::default_config;
use crate::testnet_preset::{TESTNET_GENESIS_ACCOUNTS, TESTNET_GENESIS_HASH};

/// The default config, which joins the testnet, listening where nothing else does.
fn testnet_config() -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        ..default_config()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_testnet_node_starts_from_the_preset_genesis() {
    let producer = launch(&testnet_config()).await.unwrap();
    assert_eq!(producer.status().await.unwrap().head, TESTNET_GENESIS_HASH);
    assert_eq!(*producer.genesis_accounts, TESTNET_GENESIS_ACCOUNTS);
    // A count would have a wallet offer the demo accounts, which this genesis does not fund.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let api_server = producer.serve_api(&TESTNET_PARAMS, listener).unwrap();
    let endpoint =
        JsonRpcEndpoint::from_url(&format!("http://{}/v0", api_server.local_addr())).unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "spq_getNetwork", "params": {}});
    let (_, answer) = exchange(
        &endpoint,
        None,
        request.to_string(),
        LEAST_MAX_RESPONSE_BYTES,
    )
    .await
    .unwrap();
    let answer: Value = serde_json::from_slice(&answer.unwrap()).unwrap();
    assert_eq!(answer["result"]["chain_id"], "SNL1_TESTNET");
    assert_eq!(
        answer["result"].get("funded_accounts"),
        Some(&Value::Null),
        "{answer}"
    );
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_testnet_node_of_another_genesis_is_refused_before_it_opens_storage() {
    let parent = TempDir::new().unwrap();
    let data_dir = parent.path().join("data");
    let mut config = testnet_config();
    // Twice the difficulty: a small change rounds to the same compact target.
    config.params.difficulty *= 2;
    config.data_dir = Some(data_dir.clone());
    let actual = config
        .params
        .genesis_header(TESTNET_GENESIS_ACCOUNTS.to_vec())
        .hash();

    let Err(error) = launch(&config).await else {
        panic!("a node of another genesis was launched");
    };

    assert_eq!(
        error.to_string(),
        format!(
            "this build's testnet settings do not give the genesis it expects: {TESTNET_GENESIS_HASH} \
             expected, {actual} from the settings"
        )
    );
    assert!(!data_dir.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_testnet_node_of_other_parameters_is_refused_before_it_opens_storage() {
    let parent = TempDir::new().unwrap();
    let data_dir = parent.path().join("data");
    // Neither is covered by the genesis hash.
    let changes: [fn(&mut ChainParams); 2] = [
        |params| params.block_interval_secs += 1,
        |params| params.difficulty_half_life_blocks = None,
    ];
    for change in changes {
        let mut config = testnet_config();
        change(&mut config.params);
        config.data_dir = Some(data_dir.clone());

        let Err(RunError::Io(error)) = launch(&config).await else {
            panic!("a testnet node of other parameters was launched");
        };

        assert_eq!(
            error.get_ref().unwrap().downcast_ref::<NotTestnetParams>(),
            Some(&NotTestnetParams)
        );
        assert!(!data_dir.exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_deletes_bodies_beside_a_proof_verifier_is_refused_before_it_opens_storage() {
    let parent = TempDir::new().unwrap();
    let data_dir = parent.path().join("data");
    let mut config = testnet_config();
    assert_eq!(config.retention, Retention::pruned(180));
    config.proof_format = Some(ProofFormat::Standard);
    config.replace_proven_signatures = true;
    config.data_dir = Some(data_dir.clone());

    let Err(RunError::Io(error)) = launch(&config).await else {
        panic!("a node that deletes bodies beside a proof verifier was launched");
    };

    assert_eq!(
        error
            .get_ref()
            .unwrap()
            .downcast_ref::<PrunedBodiesWithProofs>(),
        Some(&PrunedBodiesWithProofs)
    );
    assert!(!data_dir.exists());
    // An archive node keeps every body.
    config.retention = Retention::archive(180);
    assert_eq!(PrunedBodiesWithProofs::check(&config), Ok(()));
    // A node that deletes them has no verifier, and does not replace proven signatures.
    config.retention = Retention::pruned(180);
    config.proof_format = None;
    assert_eq!(
        PrunedBodiesWithProofs::check(&config),
        Err(PrunedBodiesWithProofs)
    );
    config.replace_proven_signatures = false;
    assert_eq!(PrunedBodiesWithProofs::check(&config), Ok(()));
}

/// A node on a new chain of the devnet in `data_dir`, with no miner.
fn on_disk_config(data_dir: &Path) -> DevnetConfig {
    DevnetConfig {
        params: DEVNET_PARAMS,
        network: NetworkChoice::Devnet,
        data_dir: Some(data_dir.to_path_buf()),
        ..testnet_config()
    }
}

/// Stores in the database in `data_dir` that the pruning pass deleted the bodies of the block at
/// height 1.
fn store_pruned_bodies(data_dir: &Path) {
    let path = data_dir.join(DATABASE_NAME);
    let mut storage = DiskStorage::<RocksDatabase>::open(path).unwrap();
    storage.write(vec![WriteOp::SetPruneFloors {
        floors: PruneFloors {
            undo: Height(1),
            bodies: Height(2),
        },
    }]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_bodies_were_deleted_from_is_refused_beside_a_proof_verifier() {
    let data_dir = TempDir::new().unwrap();
    let mut with_verifier = on_disk_config(data_dir.path());
    with_verifier.proof_format = Some(ProofFormat::Standard);
    with_verifier.replace_proven_signatures = true;
    with_verifier.retention = Retention::full_archive();
    launch(&with_verifier).await.unwrap().shutdown().await;
    store_pruned_bodies(data_dir.path());

    let Err(RunError::Io(error)) = launch(&with_verifier).await else {
        panic!("a node with a verifier was launched on pruned bodies");
    };
    assert_eq!(
        error
            .get_ref()
            .unwrap()
            .downcast_ref::<PrunedBodiesWithProofs>(),
        Some(&PrunedBodiesWithProofs)
    );

    // Nor does it open for a node without a verifier that replaces proven signatures.
    let mut without_verifier = DevnetConfig {
        proof_format: None,
        ..with_verifier
    };
    assert!(without_verifier.replace_proven_signatures);
    let Err(RunError::Io(error)) = launch(&without_verifier).await else {
        panic!("a node that replaces signatures was launched on pruned bodies");
    };
    assert_eq!(
        error
            .get_ref()
            .unwrap()
            .downcast_ref::<PrunedBodiesWithProofs>(),
        Some(&PrunedBodiesWithProofs)
    );

    // It opens for a node that does neither.
    without_verifier.replace_proven_signatures = false;
    launch(&without_verifier).await.unwrap().shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_on_disk_stores_its_address_book_when_it_stops() {
    let data_dir = TempDir::new().unwrap();
    launch(&on_disk_config(data_dir.path()))
        .await
        .unwrap()
        .shutdown()
        .await;
    assert!(data_dir.path().join(ADDRESS_BOOK_FILE_NAME).is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_on_disk_reports_the_size_of_its_database() {
    let data_dir = TempDir::new().unwrap();
    let producer = launch(&on_disk_config(data_dir.path())).await.unwrap();
    let path = data_dir.path().join(DATABASE_NAME);
    let bytes_before = storage_bytes(&path).unwrap();
    let snapshot = producer.metrics_snapshot().await.unwrap();
    let reported = snapshot.storage_file_bytes.unwrap();
    // No block is mined, but a thread of RocksDB may add to its `LOG` file meanwhile.
    let bytes_after = storage_bytes(&path).unwrap();
    assert!(
        (bytes_before..=bytes_after).contains(&reported),
        "{reported} is not in {bytes_before}..={bytes_after}"
    );
    producer.shutdown().await;
}

#[test]
fn the_size_of_a_database_is_its_files() {
    let directory = TempDir::new().unwrap();
    std::fs::write(directory.path().join("one"), [0; 7]).unwrap();
    std::fs::write(directory.path().join("other"), [0; 5]).unwrap();
    assert_eq!(storage_bytes(directory.path()).unwrap(), 12);
    let error = storage_bytes(&directory.path().join("missing")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_in_memory_has_no_durations_of_storage_writes() {
    let producer = launch(&testnet_config()).await.unwrap();
    let snapshot = producer.metrics_snapshot().await.unwrap();
    assert_eq!(snapshot.storage_connect_writes, None);
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_on_disk_gives_the_durations_of_its_database_s_connect_writes() {
    let data_dir = TempDir::new().unwrap();
    let producer = launch(&on_disk_config(data_dir.path())).await.unwrap();
    let snapshot = producer.metrics_snapshot().await.unwrap();
    // A start on an empty directory connects genesis: one write that connects a block.
    assert_eq!(snapshot.storage_connect_writes.unwrap().count(), 1);
    producer.shutdown().await;
}

#[test]
fn the_connections_line_lists_each_connection_or_says_there_is_none() {
    assert_eq!(connections_line(&[]), "connections: none");
    let connections = [
        ConnectionSummary {
            addr: SocketAddr::from(([10, 0, 0, 7], 51_000)),
            kind: ConnectionKind::Inbound,
            is_handshaken: true,
        },
        ConnectionSummary {
            addr: SocketAddr::from(([10, 0, 0, 8], 9000)),
            kind: ConnectionKind::Outbound(DialKind::BlocksOnly),
            is_handshaken: false,
        },
    ];
    assert_eq!(
        connections_line(&connections),
        "connections: 10.0.0.7:51000 inbound, 10.0.0.8:9000 outbound blocks_only no-handshake"
    );
}

/// A node that takes private addresses records the one its peer announces, on localhost here,
/// which a node with the default policy refuses. A node announces itself to a peer it dialed
/// as soon as the two exchanged handshakes.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_launched_with_the_private_policy_records_its_peer_s_address() {
    let mut config = testnet_config();
    config.discovery = DiscoveryOverrides {
        address_policy: AddressPolicy::PrivateNetwork,
        ..DiscoveryOverrides::default()
    };
    let listener = launch(&config).await.unwrap();
    config.peers = vec![listener.handle().local_addr().unwrap()];
    let dialer = launch(&config).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    while listener.handle().discovery_counts().num_addresses_added == 0 {
        assert!(
            Instant::now() < deadline,
            "the listener recorded no address in time: {:?}",
            listener.handle().discovery_counts()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    dialer.shutdown().await;
    listener.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pool_keeps_to_the_size_and_the_time_limit_of_the_config() {
    let accounts = FundedAccounts::derive(&DEVNET_PARAMS, 1, None);
    let payment = |metadata| {
        let body = TxBody {
            version: TransactionVersion::V1,
            sender: accounts.address(0),
            nonce: Nonce(0),
            price: DEVNET_PARAMS.fee_params.min_price(),
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                token_id: TokenId::Strk,
                transfers: Transfers::new(vec![Transfer {
                    recipient: reward_address(1),
                    amount: Amount(1),
                }])
                .unwrap(),
            },
            metadata,
        };
        let owner = accounts
            .key(0)
            .authorize_tx(&body.tx_hash(DEVNET_PARAMS.chain_id));
        Transaction {
            body,
            authorization: RoleLists::from_single_signers(Some(owner), None),
        }
    };
    let (smaller, larger) = (payment(None), payment(Some(Metadata([7; 32]))));
    let producer = launch(&DevnetConfig {
        params: DEVNET_PARAMS,
        network: NetworkChoice::Devnet,
        max_pool_bytes: size_bytes(&smaller),
        pool_tx_ttl_secs: 1,
        ..testnet_config()
    })
    .await
    .unwrap();
    let handle = producer.handle();
    assert_eq!(
        handle.submit_transaction(larger).await.unwrap(),
        SubmitOutcome::Refused(Refusal::PoolFull)
    );
    assert_eq!(
        handle.submit_transaction(smaller).await.unwrap(),
        SubmitOutcome::Pool
    );
    // No miner takes it into a block, so only its age empties the pool.
    let submitted = Instant::now();
    while handle.pool_size().await.unwrap() != 0 {
        assert!(
            submitted.elapsed() < Duration::from_secs(30),
            "the payment stayed in the pool"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    producer.shutdown().await;
}

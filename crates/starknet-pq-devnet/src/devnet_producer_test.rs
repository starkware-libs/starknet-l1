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
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::node::{Refusal, SubmitOutcome};
use starknet_pq_p2p::storage::{ChainHead, StoredHeader, WriteOp};
use starknet_pq_p2p::transaction::{Transaction, size_bytes};
use tempfile::TempDir;

use super::*;
use crate::chain_params::{DEVNET_PARAMS, FundedAccounts, reward_address};
use crate::cli::default_config;
use crate::testnet_preset::{TESTNET_GENESIS_ACCOUNTS, TESTNET_GENESIS_HASH, TESTNET_PARAMS};

/// The finality depth of a node of the default block interval.
const FINALITY_DEPTH: u64 = TESTNET_PARAMS.finality_depth();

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
async fn a_testnet_node_refuses_other_parameters_before_deriving_rules_or_opening_storage() {
    let parent = TempDir::new().unwrap();
    let data_dir = parent.path().join("data");
    let changes: [fn(&mut ChainParams); 7] = [
        |params| params.difficulty *= 2,
        |params| params.difficulty += 1, // Rounds to the same compact target.
        |params| params.block_interval_secs += 1,
        |params| params.block_interval_secs = 0,
        |params| params.difficulty_half_life_blocks = None,
        |params| params.difficulty_half_life_blocks = Some(0),
        |params| params.difficulty_half_life_blocks = Some(u64::MAX),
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

/// A node on a new chain of the devnet in `data_dir`, with no miner.
fn on_disk_config(data_dir: &Path) -> DevnetConfig {
    DevnetConfig {
        params: DEVNET_PARAMS,
        network: NetworkChoice::Devnet,
        data_dir: Some(data_dir.to_path_buf()),
        ..testnet_config()
    }
}

/// Puts an empty block on genesis, the head of the database in `data_dir`, and stores that the
/// pruning pass deleted its undo record, or its bodies.
fn store_pruned_block(data_dir: &Path, deleted: DeletedEarlier) {
    let (undo, list) = match deleted {
        DeletedEarlier::Bodies => (false, true),
        DeletedEarlier::UndoRecords => (true, false),
    };
    let floor_after = |is_deleted| if is_deleted { Height(2) } else { Height(1) };
    let path = data_dir.join(DATABASE_NAME);
    let mut storage = DiskStorage::<RocksDatabase>::open(path).unwrap();
    let genesis = storage.header(storage.head().unwrap().hash).unwrap();
    assert_eq!(genesis.height, Height::GENESIS);
    let header = BlockHeader {
        parent_hash: genesis.header.hash(),
        height: Height(1),
        ..genesis.header
    };
    let block_hash = header.hash();
    let total_work = genesis.total_work.plus(header.difficulty_target.work());
    storage.write(vec![
        WriteOp::PutBlock {
            block_hash,
            stored: StoredHeader {
                header,
                height: Height(1),
                total_work,
                ..genesis
            },
            aux_pow: None,
            transactions: vec![],
        },
        WriteOp::ConnectHead {
            head: ChainHead {
                hash: block_hash,
                height: Height(1),
                total_work,
            },
        },
        WriteOp::PruneBlock {
            block_hash,
            undo,
            list,
        },
        WriteOp::SetPruneFloors {
            floors: PruneFloors {
                undo: floor_after(undo),
                bodies: floor_after(list),
                bodies_end: floor_after(list),
            },
        },
    ]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_bodies_were_deleted_from_opens_for_a_pruned_node_alone() {
    let data_dir = TempDir::new().unwrap();
    let mut config = on_disk_config(data_dir.path());
    config.replace_proven_signatures = true;
    config.retention = Retention::pruned(FINALITY_DEPTH);
    launch(&config).await.unwrap().shutdown().await;
    store_pruned_block(data_dir.path(), DeletedEarlier::Bodies);
    launch(&config).await.unwrap().shutdown().await;

    config.retention = Retention::archive(FINALITY_DEPTH, DEVNET_PARAMS.block_interval_secs);
    assert_eq!(refusal_to_launch(&config).await, DeletedEarlier::Bodies);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_undo_records_were_deleted_from_opens_for_all_but_a_full_archive_node() {
    let data_dir = TempDir::new().unwrap();
    let mut config = on_disk_config(data_dir.path());
    config.retention = Retention::archive(FINALITY_DEPTH, DEVNET_PARAMS.block_interval_secs);
    launch(&config).await.unwrap().shutdown().await;
    store_pruned_block(data_dir.path(), DeletedEarlier::UndoRecords);
    launch(&config).await.unwrap().shutdown().await;

    config.retention = Retention::full_archive();
    assert_eq!(
        refusal_to_launch(&config).await,
        DeletedEarlier::UndoRecords
    );
}

/// Why the node of `config` is not launched on what an earlier run left of its database.
async fn refusal_to_launch(config: &DevnetConfig) -> DeletedEarlier {
    let Err(RunError::Io(error)) = launch(config).await else {
        panic!("the node was launched, or refused for another reason");
    };
    *error
        .into_inner()
        .unwrap()
        .downcast::<DeletedEarlier>()
        .unwrap()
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

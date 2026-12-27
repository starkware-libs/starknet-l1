use std::net::{Ipv4Addr, SocketAddr};

use tempfile::TempDir;

use starknet_pq_p2p::storage::WriteOp;

use super::*;
use crate::chain_params::DEVNET_PARAMS;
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
fn on_disk_config(data_dir: &Path, storage_engine: StorageEngine) -> DevnetConfig {
    DevnetConfig {
        params: DEVNET_PARAMS,
        network: NetworkChoice::Devnet,
        data_dir: Some(data_dir.to_path_buf()),
        storage_engine,
        ..testnet_config()
    }
}

/// Stores in the database of `engine` in `data_dir` that the pruning pass deleted the bodies
/// of the block at height 1.
fn store_pruned_bodies(data_dir: &Path, engine: StorageEngine) {
    fn store<D: Database>(data_dir: &Path) {
        let path = data_dir.join(D::ENGINE.database_name());
        let mut storage = DiskStorage::<D>::open(path).unwrap();
        storage.write(vec![WriteOp::SetPruneFloors {
            floors: PruneFloors {
                undo: Height(1),
                bodies: Height(2),
            },
        }]);
    }
    match engine {
        StorageEngine::Redb => store::<RedbDatabase>(data_dir),
        StorageEngine::RocksDb => store::<RocksDatabase>(data_dir),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_bodies_were_deleted_from_is_refused_beside_a_proof_verifier() {
    for engine in StorageEngine::ALL {
        let data_dir = TempDir::new().unwrap();
        let mut with_verifier = on_disk_config(data_dir.path(), engine);
        with_verifier.proof_format = Some(ProofFormat::Standard);
        with_verifier.replace_proven_signatures = true;
        with_verifier.retention = Retention::full_archive();
        launch(&with_verifier).await.unwrap().shutdown().await;
        store_pruned_bodies(data_dir.path(), engine);

        let Err(RunError::Io(error)) = launch(&with_verifier).await else {
            panic!("a {engine} node with a verifier was launched on pruned bodies");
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
            panic!("a {engine} node that replaces signatures was launched on pruned bodies");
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
}

#[tokio::test(flavor = "multi_thread")]
async fn a_data_directory_of_another_engine_is_refused_and_left_as_it_is() {
    for (engine, other_engine) in [
        (StorageEngine::Redb, StorageEngine::RocksDb),
        (StorageEngine::RocksDb, StorageEngine::Redb),
    ] {
        let data_dir = TempDir::new().unwrap();
        launch(&on_disk_config(data_dir.path(), engine))
            .await
            .unwrap()
            .shutdown()
            .await;

        let Err(error) = launch(&on_disk_config(data_dir.path(), other_engine)).await else {
            panic!("a {other_engine} node was launched on a {engine} database");
        };

        let database_path = data_dir.path().join(engine.database_name());
        assert_eq!(
            error.to_string(),
            format!(
                "{}: the data directory holds a chain in a {engine} database: continue it with \
                 `--storage-engine {engine}`, or give the {other_engine} node another directory",
                database_path.display()
            )
        );
        let entries: Vec<_> = std::fs::read_dir(data_dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![database_path]);
        // The engine it was started with still opens it.
        launch(&on_disk_config(data_dir.path(), engine))
            .await
            .unwrap()
            .shutdown()
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_on_either_engine_reports_the_size_of_its_database() {
    for engine in StorageEngine::ALL {
        let data_dir = TempDir::new().unwrap();
        let producer = launch(&on_disk_config(data_dir.path(), engine))
            .await
            .unwrap();
        let path = data_dir.path().join(engine.database_name());
        let bytes_before = storage_bytes(&path).unwrap();
        let snapshot = producer.metrics_snapshot().await.unwrap();
        let reported = snapshot.storage_file_bytes.unwrap();
        // No block is mined, but a thread of RocksDB may add to its `LOG` file meanwhile.
        let bytes_after = storage_bytes(&path).unwrap();
        assert!(
            (bytes_before..=bytes_after).contains(&reported),
            "{engine}: {reported} is not in {bytes_before}..={bytes_after}"
        );
        producer.shutdown().await;
    }
}

#[test]
fn the_size_of_a_database_is_its_files() {
    let directory = TempDir::new().unwrap();
    let file = directory.path().join("one");
    std::fs::write(&file, [0; 7]).unwrap();
    std::fs::write(directory.path().join("other"), [0; 5]).unwrap();
    assert_eq!(storage_bytes(&file).unwrap(), 7);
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
async fn a_node_on_either_engine_gives_the_durations_of_its_database_s_connect_writes() {
    for engine in StorageEngine::ALL {
        let data_dir = TempDir::new().unwrap();
        let producer = launch(&on_disk_config(data_dir.path(), engine))
            .await
            .unwrap();
        let snapshot = producer.metrics_snapshot().await.unwrap();
        // A start on an empty directory connects genesis: one write that connects a block.
        assert_eq!(
            snapshot.storage_connect_writes.unwrap().count(),
            1,
            "{engine}"
        );
        producer.shutdown().await;
    }
}

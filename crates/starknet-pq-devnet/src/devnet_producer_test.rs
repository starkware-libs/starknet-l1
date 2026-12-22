use std::net::{Ipv4Addr, SocketAddr};

use tempfile::TempDir;

use super::*;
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
        |params| params.difficulty_period_blocks = None,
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

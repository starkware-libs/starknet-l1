use std::time::Duration;

use super::*;

use crate::fake_payments::MIN_PAYMENT_INTERVAL;
use crate::simulator::DEFAULT_SEED;
use starknet_pq_devnet::chain_params::{
    DEFAULT_BLOCK_INTERVAL_SECS, DEVNET_PARAMS, DIFFICULTY_PERIOD_BLOCKS,
};
use starknet_pq_devnet::cli::{USAGE, default_config, parse_args};

fn parse(args: &[&str]) -> Result<Command<TxSimulatorConfig>, CliError> {
    parse_tx_simulator_args(args.iter().map(OsString::from))
}

/// The configuration `args` parse to.
fn parsed(args: &[&str]) -> TxSimulatorConfig {
    match parse(args) {
        Ok(Command::Run(config)) => *config,
        other => panic!("{args:?} parsed as {other:?}"),
    }
}

#[test]
fn the_tx_simulator_is_a_node_without_a_pool_that_sends_payments() {
    let config = parsed(&["--peer", "127.0.0.1:9000"]);
    assert!(!config.node.relay_txs);
    assert!(!config.node.produce_blocks);
    assert_eq!(config.node.mining_rpc, None);
    // 5 payments per block of 20 seconds: one every 4 seconds.
    assert_eq!(config.simulator.payment_interval, Duration::from_secs(4));
    assert_eq!(config.simulator.seed, DEFAULT_SEED);
    assert_eq!(
        config.node.peers,
        vec!["127.0.0.1:9000".parse::<std::net::SocketAddr>().unwrap()]
    );

    let config = parsed(&["--txs-per-block", "20", "--seed", "7"]);
    // 20 payments per block of 20 seconds.
    assert_eq!(config.simulator.payment_interval, Duration::from_secs(1));
    assert_eq!(config.simulator.seed, 7);

    // No flags is the default simulator on a node of the default network.
    let config = parsed(&[]);
    assert_eq!(config.node.params, default_config().params);
    assert_eq!(
        config.simulator,
        SimulatorConfig {
            payment_interval: Duration::from_secs(4),
            ..SimulatorConfig::default()
        }
    );
}

#[test]
fn the_tx_simulator_does_not_mine() {
    assert_eq!(
        parse(&["--producer", "1"]),
        Err(CliError::UnknownFlag("--producer".to_string()))
    );
    for flag in [
        "--mining-listen",
        "--mining-user",
        "--mining-password",
        "--mining-auth",
        "--mining-cookie-file",
        "--mining-no-auth",
        "--mining-target-name",
    ] {
        assert_eq!(
            parse(&[flag, "x"]),
            Err(CliError::UnknownFlag(flag.to_string())),
            "{flag}"
        );
    }
    // A password in one argument with its flag is refused without being shown, as by every
    // process.
    assert_eq!(
        parse(&["--mining-password=hunter2"]),
        Err(CliError::MiningPasswordInline)
    );
    // And one after a flag of the simulator's that took `--mining-password` for its value.
    assert_eq!(
        parse(&["--seed", "--mining-password", "hunter2"]),
        Err(CliError::MissingValue {
            flag: "--seed".to_string()
        })
    );
}

#[test]
fn the_tx_simulator_takes_its_flags_with_no_command_before_them() {
    assert_eq!(
        parse(&["run"]),
        Err(CliError::UnknownFlag("run".to_string()))
    );
    for help in ["--help", "-h"] {
        assert_eq!(parse(&[help]), Ok(Command::Help));
        assert_eq!(parse(&["--split-accounts", help]), Ok(Command::Help));
        // Help wins over a flag after it that is out of range, of the simulator or the node's.
        assert_eq!(parse(&[help, "--txs-per-block", "0"]), Ok(Command::Help));
        assert_eq!(parse(&[help, "--seed"]), Ok(Command::Help));
        assert_eq!(parse(&[help, "--listen", "bad"]), Ok(Command::Help));
        // A flag before it is still read, and refused.
        assert_eq!(
            parse(&["--txs-per-block", "0", help]),
            Err(parse(&["--txs-per-block", "0"]).unwrap_err())
        );
    }
}

#[test]
fn only_its_own_flag_splits_its_accounts_over_the_producers() {
    assert!(parsed(&["--split-accounts"]).simulator.split_accounts);
    assert!(!parsed(&[]).simulator.split_accounts);
}

#[test]
fn the_tx_simulator_spreads_its_payments_per_block_over_the_block_interval() {
    // Whichever of the two flags comes first.
    for args in [
        [
            "--devnet",
            "--txs-per-block",
            "141",
            "--block-interval-secs",
            "60",
        ],
        [
            "--block-interval-secs",
            "60",
            "--txs-per-block",
            "141",
            "--devnet",
        ],
    ] {
        let config = parsed(&args);
        // A minute over 141 payments, to the millisecond below.
        assert_eq!(
            config.simulator.payment_interval,
            Duration::from_millis(425)
        );
        assert_eq!(config.node.params.block_interval_secs, 60);
    }
}

#[test]
fn the_simulator_s_numbers_are_checked_for_range() {
    for (flag, value, min, max) in [
        ("--txs-per-block", "0", 1, 1_024),
        ("--txs-per-block", "1025", 1, 1_024),
        ("--simulator-id", "4294967296", 0, u64::from(u32::MAX)),
        ("--tx-simulator-accounts", "1", 2, 8192),
        ("--tx-simulator-accounts", "8193", 2, 8192),
    ] {
        assert_eq!(
            parse(&[flag, value]),
            Err(CliError::OutOfRange {
                flag: flag.into(),
                value: value.into(),
                min,
                max
            })
        );
    }
    assert_eq!(
        parse(&["--seed", "seven"]),
        Err(CliError::NotAWholeNumber {
            flag: "--seed".to_string(),
            value: "seven".to_string(),
        })
    );
    assert_eq!(
        parse(&["--txs-per-block"]),
        Err(CliError::MissingValue {
            flag: "--txs-per-block".to_string(),
        })
    );
    // The largest values within the bounds are taken.
    let config = parsed(&[
        "--txs-per-block",
        "1024",
        "--simulator-id",
        "4294967295",
        "--tx-simulator-accounts",
        "8192",
    ]);
    assert_eq!(config.simulator.id, u32::MAX);
    assert_eq!(config.simulator.num_accounts, 8192);
    // 1024 payments over the default 20 seconds.
    assert_eq!(config.simulator.payment_interval, Duration::from_millis(19));
}

#[test]
fn test_simulator_settings_do_not_change_the_chain() {
    let config = parsed(&[
        "--simulator-id",
        "4294967295",
        "--tx-simulator-accounts",
        "8192",
        "--simulator-settings",
        "load.json",
    ]);
    assert_eq!(config.node.params, default_config().params);
    assert_eq!(
        config.simulator,
        SimulatorConfig {
            id: u32::MAX,
            num_accounts: 8192,
            settings: Some(PathBuf::from("load.json")),
            ..SimulatorConfig::default()
        }
    );
}

#[test]
fn the_source_key_file_is_the_simulator_s_own_flag() {
    let config = parsed(&["--source-key-file", "/keys/source-key"]);
    assert_eq!(
        config.simulator.source_key_file,
        Some(PathBuf::from("/keys/source-key"))
    );
    assert_eq!(parsed(&[]).simulator.source_key_file, None);
    assert_eq!(
        parse(&["--source-key-file"]),
        Err(CliError::MissingValue {
            flag: "--source-key-file".to_string()
        })
    );
    // A node takes no private key.
    assert_eq!(
        parse_args(["run", "--source-key-file", "/keys/source-key"].map(OsString::from)),
        Err(CliError::UnknownFlag("--source-key-file".to_string()))
    );
    assert!(!USAGE.contains("--source-key-file"));
}

#[test]
fn the_node_s_flags_reach_the_simulator_s_node() {
    let config = parsed(&[
        "--devnet",
        "--network",
        "42",
        "--metrics-listen",
        "[::]:9100",
        "--no-proofs",
        "--seed",
        "3",
    ]);
    assert_eq!(config.node.params.network.0, 42);
    assert_eq!(
        config.node.metrics_listen,
        Some("[::]:9100".parse().unwrap())
    );
    assert_eq!(config.node.proof_format, None);
    assert_eq!(config.simulator.seed, 3);
    // An error of the node's flags is the node parser's.
    assert_eq!(
        parse(&["--block-interval-secs", "0"]),
        Err(CliError::OutOfRange {
            flag: "--block-interval-secs".to_string(),
            min: 1,
            max: 86_400,
            value: "0".to_string(),
        })
    );
}

#[test]
fn usage_names_the_simulator_s_defaults_and_bounds() {
    assert!(TX_SIMULATOR_USAGE.contains(&format!("(default {})", DEVNET_PARAMS.difficulty)));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("(default {DEFAULT_BLOCK_INTERVAL_SECS})")));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("Every {DIFFICULTY_PERIOD_BLOCKS} blocks")));
    // The least time between two payments, as a rate.
    let max_txs_per_minute = 60_000 / MIN_PAYMENT_INTERVAL.as_millis();
    assert_eq!(max_txs_per_minute, 6_000);
    assert!(TX_SIMULATOR_USAGE.contains(&format!("at most {max_txs_per_minute} a minute")));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("2 to {MAX_SIMULATOR_ACCOUNTS}")));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("1 to {MAX_TXS_PER_INTERVAL} (default")));
    assert!(TX_SIMULATOR_USAGE.contains(&format!(
        "(default {})",
        SimulatorConfig::default().num_accounts
    )));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("(default {DEFAULT_TXS_PER_BLOCK})")));
    assert!(TX_SIMULATOR_USAGE.contains(&format!("(default {DEFAULT_SEED})")));
    let example = "SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s";
    assert_eq!(
        TX_SIMULATOR_USAGE.matches("[--scheme NAME[,NAME]]").count(),
        1
    );
    assert!(TX_SIMULATOR_USAGE.contains(&format!("--scheme {example}")));
    // Each binary's usage names its own flags and not the other's.
    assert!(
        !TX_SIMULATOR_USAGE.contains("--producer") && !TX_SIMULATOR_USAGE.contains("--mining-")
    );
    assert!(!USAGE.contains("--txs-per-block"));
}

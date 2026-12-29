use super::*;
use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_p2p::pruning::{PRUNE_TXS_PER_BATCH, PruneBatchTxs, min_prune_batch_txs};
use starknet_pq_p2p::retention::{ARCHIVE_UNDO_BLOCKS, Retention};

use crate::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, DEFAULT_GENESIS_TIMESTAMP, DEVNET_PARAMS,
    DIFFICULTY_HALF_LIFE_BLOCKS,
};
use crate::mining_rpc_config::{DEFAULT_MINING_LISTEN, MiningRpcConfig};
use crate::testnet_preset::{NetworkChoice, TESTNET_PARAMS};

/// Parses `args` as a node's command line: `non-producer` stands for a node that produces no
/// blocks, as a process built on the devnet runs one, whose flags follow it, and any other word
/// is `spq-devnet`'s command.
fn parse(args: &[&str]) -> Result<Command, CliError> {
    match args.split_first() {
        Some((&"non-producer", flags)) => parse_non_producer_args(flags.iter().map(OsString::from)),
        _ => parse_args(args.iter().map(OsString::from)),
    }
}

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

#[test]
fn run_without_flags_is_a_node_that_produces_blocks() {
    assert_eq!(
        parse(&["run"]),
        Ok(Command::Run(Box::new(default_config())))
    );
    let config = default_config();
    assert_eq!(config.listen, addr("0.0.0.0:9000"));
    assert!(config.produce_blocks);
    assert_eq!(config.network, NetworkChoice::Testnet);
    assert_eq!(config.params.difficulty, 36_000_000);
    assert_eq!(config.params.fee_params, TESTNET_PARAMS.fee_params);
    assert_eq!(config.params.chain_id, ChainId::TESTNET);
    assert_eq!(
        config.params.genesis_timestamp,
        TESTNET_PARAMS.genesis_timestamp
    );
    assert_eq!(config.params.block_interval_secs, 20);
    // The difficulty is adjusted unless the command line says otherwise.
    assert_eq!(config.params.difficulty_half_life_blocks, Some(60));
    assert_eq!(config.run_for, None);
    assert_eq!(config.metrics_listen, None);
    assert!(!config.verbose);
    // A node is pruned unless told otherwise, and a pruned node has no proof verifier: it
    // holds no proof to drop a signature for.
    assert_eq!(config.retention, Retention::pruned(FINALITY_DEPTH_BLOCKS));
    assert_eq!(config.proof_format, None);
    assert!(!config.replace_proven_signatures);
}

fn config_of(args: &[&str]) -> DevnetConfig {
    match parse(args) {
        Ok(Command::Run(config)) => *config,
        other => panic!("{args:?}: a config, got {other:?}"),
    }
}

#[test]
fn no_flags_join_the_testnet() {
    for process in ["run", "non-producer"] {
        // What a node chooses for itself leaves it on the testnet.
        for flags in [
            &[][..],
            &["--verbose"],
            &["--no-proofs"],
            &["--data-dir", "/var/lib/spq"],
        ] {
            let args = [&[process], flags].concat();
            let config = config_of(&args);
            assert_eq!(config.network, NetworkChoice::Testnet, "{args:?}");
            assert_eq!(config.params, TESTNET_PARAMS, "{args:?}");
        }
    }
}

#[test]
fn devnet_alone_keeps_the_default_values() {
    for process in ["run", "non-producer"] {
        let config = config_of(&[process, "--devnet"]);
        assert_eq!(config.network, NetworkChoice::Devnet);
        assert_eq!(config.params, DEVNET_PARAMS);
    }
}

#[test]
fn devnets_cannot_use_public_chain_ids() {
    for id in [ChainId::MAINNET, ChainId::TESTNET] {
        assert_eq!(
            parse(&["run", "--devnet", "--chain-id", id.as_str()]),
            Err(CliError::ReservedChainId(id))
        );
    }
}

#[test]
fn every_network_rule_needs_devnet() {
    let fee_params = |min_price: u128, max_price: u128| {
        FeeParams::new(GasPrice(min_price), GasPrice(max_price)).unwrap()
    };
    // Each rule, and what a devnet given it alone starts from.
    let rules: [(&[&str], ChainParams); 7] = [
        (
            &["--chain-id", "DEV_7"],
            ChainParams {
                chain_id: ChainId::from_static("DEV_7"),
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--genesis-timestamp", "1800000000"],
            ChainParams {
                genesis_timestamp: 1_800_000_000,
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--difficulty", "9"],
            ChainParams {
                difficulty: 9,
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--fixed-difficulty"],
            ChainParams {
                difficulty_half_life_blocks: None,
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--block-interval-secs", "5"],
            ChainParams {
                block_interval_secs: 5,
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--min-price", "1"],
            ChainParams {
                fee_params: fee_params(1, DEVNET_PARAMS.fee_params.max_price().0),
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--max-price", "300000000000000"],
            ChainParams {
                fee_params: fee_params(DEVNET_PARAMS.fee_params.min_price().0, 300_000_000_000_000),
                ..DEVNET_PARAMS
            },
        ),
    ];
    // A rule that restates its default, and one whose price bounds a devnet would refuse, are
    // refused for the missing flag too.
    let refused_alone = [&["--chain-id", "SNL1_DEVNET"][..], &["--max-price", "1"]];
    for process in ["run", "non-producer"] {
        for rule in rules.iter().map(|(rule, _)| *rule).chain(refused_alone) {
            assert_eq!(
                parse(&[&[process], rule].concat()),
                Err(CliError::NeedsDevnet {
                    flag: rule[0].to_string()
                }),
                "{rule:?}"
            );
        }
        for (rule, expected) in rules {
            for args in [
                [&[process, "--devnet"], rule].concat(),
                [&[process], rule, &["--devnet"]].concat(),
            ] {
                let config = config_of(&args);
                assert_eq!(config.network, NetworkChoice::Devnet, "{args:?}");
                assert_eq!(config.params, expected, "{args:?}");
            }
        }
    }
}

#[test]
fn a_missing_devnet_names_the_first_rule_and_leaves_help() {
    assert_eq!(
        parse(&["run", "--fixed-difficulty", "--chain-id", "DEV_7"]),
        Err(CliError::NeedsDevnet {
            flag: "--fixed-difficulty".to_string()
        })
    );
    assert_eq!(
        CliError::NeedsDevnet {
            flag: "--chain-id".to_string()
        }
        .to_string(),
        "`--chain-id` sets a rule of the network, which only a development network (--devnet) \
         lets you choose"
    );
    assert_eq!(
        parse(&["run", "--chain-id", "DEV_7", "--help"]),
        Ok(Command::Help)
    );
}

#[test]
fn a_node_verifies_the_standard_proof_format_or_none() {
    let proof_format = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.proof_format,
        other => panic!("a config, got {other:?}"),
    };
    for process in ["run", "non-producer"] {
        // A node that keeps every body verifies the standard format unless told otherwise.
        for preset in ["--archive", "--full-archive"] {
            assert_eq!(
                proof_format(&[process, preset]),
                Some(ProofFormat::Standard)
            );
            assert_eq!(proof_format(&[process, "--no-proofs", preset]), None);
        }
        // A pruned node, which a node is by default, has no verifier, and may say so.
        assert_eq!(proof_format(&[process]), None);
        assert_eq!(proof_format(&[process, "--pruned"]), None);
        assert_eq!(proof_format(&[process, "--no-proofs"]), None);
        // The test format is for tests alone: no flag selects it.
        assert_eq!(
            parse(&[process, "--archive", "--insecure-test-proofs"]),
            Err(CliError::UnknownFlag("--insecure-test-proofs".to_string()))
        );
    }
}

#[test]
fn a_node_with_a_verifier_replaces_the_signatures_its_proofs_cover_unless_told_to_keep_them() {
    let replaces = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.replace_proven_signatures,
        other => panic!("a config, got {other:?}"),
    };
    for process in ["run", "non-producer"] {
        assert!(replaces(&[process, "--archive"]));
        assert!(!replaces(&[process, "--archive", "--keep-signatures"]));
        assert!(!replaces(&[process, "--keep-signatures", "--archive"]));
        // A node with no verifier keeps them with no flag, and may say so.
        assert!(!replaces(&[process]));
        assert!(!replaces(&[process, "--keep-signatures"]));
        assert!(!replaces(&[process, "--archive", "--no-proofs"]));
        assert!(!replaces(&[process, "--no-proofs", "--keep-signatures"]));
        // The flag that dropped them is gone: dropping them is the default.
        assert_eq!(
            parse(&[process, "--replace-signatures"]),
            Err(CliError::UnknownFlag("--replace-signatures".to_string()))
        );
    }
}

#[test]
fn every_flag_applies() {
    let parsed = parse(&[
        "run",
        "--devnet",
        "--listen",
        "127.0.0.1:9000",
        "--peer",
        "127.0.0.1:9001",
        "--peer",
        "[::1]:9002",
        "--difficulty",
        "1000",
        "--min-price",
        "7",
        "--max-price",
        "99",
        "--chain-id",
        "DEV_42",
        "--genesis-timestamp",
        "1800000000",
        "--status-secs",
        "2",
        "--run-secs",
        "60",
        "--data-dir",
        "/var/lib/spq/producer-3",
        "--metrics-listen",
        "0.0.0.0:9100",
        "--api-listen",
        "127.0.0.1:9545",
        "--block-interval-secs",
        "60",
        "--fixed-difficulty",
        "--verbose",
        "--archive",
        "--keep-signatures",
        "--max-pool-mib",
        "64",
        "--pool-tx-ttl-secs",
        "600",
        "--inbound-tx-wait-secs",
        "9",
    ]);
    assert_eq!(
        parsed,
        Ok(Command::Run(Box::new(DevnetConfig {
            listen: addr("127.0.0.1:9000"),
            peers: vec![addr("127.0.0.1:9001"), addr("[::1]:9002")],
            peer_names: vec![],
            seeds: vec![],
            params: ChainParams {
                chain_id: ChainId::from_static("DEV_42"),
                genesis_timestamp: 1_800_000_000,
                difficulty: 1000,
                fee_params: FeeParams::new(GasPrice(7), GasPrice(99)).unwrap(),
                block_interval_secs: 60,
                difficulty_half_life_blocks: None,
                ..DEVNET_PARAMS
            },
            network: NetworkChoice::Devnet,
            relay_txs: true,
            produce_blocks: true,
            data_dir: Some("/var/lib/spq/producer-3".into()),
            metrics_listen: Some(addr("0.0.0.0:9100")),
            api_listen: Some(ApiListen {
                address: addr("127.0.0.1:9545"),
                idle_timeout: Duration::from_secs(30)
            }),
            // With a data directory, the mining calls on localhost, behind its cookie file.
            mining_rpc: Some(MiningRpcConfig {
                listen: DEFAULT_MINING_LISTEN,
                auth: true,
                user_password: None,
                salted_hashes: Vec::new(),
                cookie_file: None,
                target_name: TargetName::default(),
            }),
            status_interval: Duration::from_secs(2),
            run_for: Some(Duration::from_secs(60)),
            verbose: true,
            proof_format: Some(ProofFormat::Standard),
            replace_proven_signatures: false,
            max_pool_bytes: 67_108_864,
            pool_tx_ttl_secs: 600,
            inbound_tx_wait_secs: 9,
            discovery: Default::default(),
            log_connections: false,
            retention: Retention::archive(180),
            prune_batch_txs: PruneBatchTxs::DEFAULT,
        })))
    );
}

#[test]
fn help_wins_anywhere() {
    assert_eq!(parse(&["help"]), Ok(Command::Help));
    assert_eq!(parse(&["--help"]), Ok(Command::Help));
    assert_eq!(parse(&["-h"]), Ok(Command::Help));
    assert_eq!(
        parse(&["run", "--listen", "127.0.0.1:9000", "--help"]),
        Ok(Command::Help)
    );
}

#[test]
fn run_secs_zero_means_until_interrupted() {
    let Ok(Command::Run(config)) = parse(&["run", "--run-secs", "0"]) else {
        panic!("not a run");
    };
    assert_eq!(config.run_for, None);
}

#[test]
fn missing_unknown_and_valueless_arguments_are_rejected() {
    assert_eq!(parse(&[]), Err(CliError::MissingCommand));
    assert_eq!(
        parse(&["mine"]),
        Err(CliError::UnknownCommand("mine".to_string()))
    );
    assert_eq!(
        parse(&["run", "--port", "9000"]),
        Err(CliError::UnknownFlag("--port".to_string()))
    );
    assert_eq!(
        parse(&["run", "--peer"]),
        Err(CliError::MissingValue {
            flag: "--peer".to_string()
        })
    );
    assert_eq!(
        parse(&["run", "--listen", "127.0.0.1:9000", "extra"]),
        Err(CliError::UnknownFlag("extra".to_string()))
    );
}

#[test]
fn numbers_are_checked_for_shape_and_range() {
    assert_eq!(
        parse(&["run", "--difficulty", "many"]),
        Err(CliError::NotAWholeNumber {
            flag: "--difficulty".to_string(),
            value: "many".to_string(),
        })
    );
    assert_eq!(
        parse(&["run", "--difficulty", "99999999999999999999999"]),
        Err(CliError::OutOfRange {
            flag: "--difficulty".to_string(),
            min: 2,
            max: u64::MAX,
            value: "99999999999999999999999".to_string(),
        })
    );
    assert_eq!(
        parse(&["run", "--devnet", "--min-price", "0"]),
        Err(CliError::PriceBounds(PriceBoundsError))
    );
    assert_eq!(
        parse(&["run", "--devnet", "--max-price", "6", "--min-price", "7"]),
        Err(CliError::PriceBounds(PriceBoundsError))
    );
    let too_large = format!("{}0", u128::MAX);
    assert_eq!(
        parse(&["run", "--max-price", &too_large]),
        Err(CliError::PriceOverflow {
            flag: "--max-price".to_string()
        })
    );
    let Ok(Command::Run(config)) =
        parse(&["run", "--devnet", "--max-price", "1", "--min-price", "1"])
    else {
        panic!("equal positive bounds are valid");
    };
    assert_eq!(
        config.params.fee_params,
        FeeParams::new(GasPrice(1), GasPrice(1)).unwrap()
    );
    // A difficulty of 2 is the easiest target a header may hold; below it there is none.
    for below in ["0", "1"] {
        assert_eq!(
            parse(&["run", "--difficulty", below]),
            Err(CliError::OutOfRange {
                flag: "--difficulty".to_string(),
                min: 2,
                max: u64::MAX,
                value: below.to_string(),
            })
        );
    }
    for (within, difficulty) in [("2", 2), ("18446744073709551615", u64::MAX)] {
        let Ok(Command::Run(config)) = parse(&["run", "--devnet", "--difficulty", within]) else {
            panic!("a difficulty of {within} is in range");
        };
        assert_eq!(config.params.difficulty, difficulty);
        config.params.target();
    }
    // The last timestamp a block may have is the last a genesis block may have.
    let last_timestamp = MAX_BLOCK_TIMESTAMP.to_string();
    let Ok(Command::Run(config)) =
        parse(&["run", "--devnet", "--genesis-timestamp", &last_timestamp])
    else {
        panic!("a genesis timestamp of {last_timestamp} is in range");
    };
    assert_eq!(config.params.genesis_timestamp, MAX_BLOCK_TIMESTAMP);
    let past_last = (MAX_BLOCK_TIMESTAMP + 1).to_string();
    assert_eq!(
        parse(&["run", "--genesis-timestamp", &past_last]),
        Err(CliError::OutOfRange {
            flag: "--genesis-timestamp".to_string(),
            min: 0,
            max: MAX_BLOCK_TIMESTAMP,
            value: past_last.clone(),
        })
    );
    for out_of_range in ["0", "86401"] {
        assert_eq!(
            parse(&["non-producer", "--block-interval-secs", out_of_range]),
            Err(CliError::OutOfRange {
                flag: "--block-interval-secs".to_string(),
                min: 1,
                max: 86_400,
                value: out_of_range.to_string(),
            })
        );
    }
    assert_eq!(
        parse(&["run", "--status-secs", "0"]),
        Err(CliError::OutOfRange {
            flag: "--status-secs".to_string(),
            min: 1,
            max: MAX_STATUS_SECS,
            value: "0".to_string(),
        })
    );
}

#[test]
fn addresses_need_a_port() {
    assert_eq!(
        parse(&["run", "--listen", "127.0.0.1"]),
        Err(CliError::NotAnAddress {
            flag: "--listen".to_string(),
            value: "127.0.0.1".to_string(),
        })
    );
    for not_a_peer in [
        "localhost",
        "localhost:",
        ":9000",
        "localhost:0",
        "a b:9000",
        "http://a:9000",
    ] {
        assert_eq!(
            parse(&["run", "--peer", not_a_peer]),
            Err(CliError::NotAnAddress {
                flag: "--peer".to_string(),
                value: not_a_peer.to_string(),
            })
        );
    }
}

#[test]
fn a_peer_is_an_address_or_a_name_to_resolve() {
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--peer",
        "10.0.0.1:9000",
        "--peer",
        "producer-0.producers:9000",
        "--peer",
        "localhost:9001",
    ]) else {
        panic!("not a run command");
    };
    assert_eq!(config.peers, vec![addr("10.0.0.1:9000")]);
    assert_eq!(
        config.peer_names,
        vec!["producer-0.producers:9000", "localhost:9001"]
    );
}

#[test]
fn non_unicode_arguments_are_rejected() {
    use std::os::unix::ffi::OsStringExt;

    let bad = OsString::from_vec(vec![b'r', b'u', b'n', 0xff]);
    assert_eq!(
        parse_args([bad]),
        Err(CliError::NotUnicode {
            lossy: "run\u{fffd}".to_string()
        })
    );
}

#[test]
fn errors_display_their_cause() {
    assert_eq!(
        CliError::NotAnAddress {
            flag: "--peer".to_string(),
            value: "x".to_string(),
        }
        .to_string(),
        "`--peer` needs an ip:port or host:port address, got `x`"
    );
    assert_eq!(
        CliError::OutOfRange {
            flag: "--block-interval-secs".to_string(),
            min: 1,
            max: 9,
            value: "0".to_string(),
        }
        .to_string(),
        "`--block-interval-secs` must be between 1 and 9, got 0"
    );
}

#[test]
fn usage_names_the_default_difficulty() {
    assert!(USAGE.contains(&format!("(default {})", DEVNET_PARAMS.difficulty)));
    assert!(USAGE.contains(&format!("(default {DEFAULT_BLOCK_INTERVAL_SECS})")));
    assert!(USAGE.contains(&format!("(default {DEFAULT_GENESIS_TIMESTAMP})")));
    assert!(USAGE.contains(&format!("every {DIFFICULTY_HALF_LIFE_BLOCKS} intervals")));
    // The name the mining port answers the full target under when it is told none.
    assert!(USAGE.contains(&format!(
        "answers the full target under: {}\n                        (default)",
        TargetName::default().field()
    )));
}

#[test]
fn only_a_run_node_with_a_data_directory_serves_the_mining_calls_with_no_flag() {
    let mining_listen = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.mining_rpc.map(|mining_rpc| mining_rpc.listen),
        other => panic!("a config, got {other:?}"),
    };
    assert_eq!(
        mining_listen(&["run", "--data-dir", "/var/lib/spq"]),
        Some(DEFAULT_MINING_LISTEN)
    );
    assert_eq!(mining_listen(&["run"]), None);
    assert_eq!(
        mining_listen(&["non-producer", "--data-dir", "/var/lib/spq"]),
        None
    );
}

/// The transaction simulator is another binary, `spq-tx-simulator`: `spq-devnet` knows neither
/// its command nor its flags.
#[test]
fn the_tx_simulator_is_its_own_binary() {
    for args in [
        &["tx-simulator"][..],
        &["tx-simulator", "--txs-per-block", "20"],
    ] {
        assert_eq!(
            parse(args),
            Err(CliError::UnknownCommand("tx-simulator".to_string())),
            "{args:?}"
        );
    }
    for (flag, value) in [
        ("--txs-per-block", "30"),
        ("--seed", "7"),
        ("--simulator-id", "1"),
        ("--tx-simulator-accounts", "8"),
        ("--simulator-settings", "load.json"),
    ] {
        for command in ["run", "non-producer"] {
            assert_eq!(
                parse(&[command, flag, value]),
                Err(CliError::UnknownFlag(flag.to_string())),
                "{command} {flag}"
            );
        }
    }
    for command in ["run", "non-producer"] {
        assert_eq!(
            parse(&[command, "--split-accounts"]),
            Err(CliError::UnknownFlag("--split-accounts".to_string()))
        );
    }
    assert!(USAGE.contains("spq-tx-simulator --help"));
    assert!(!USAGE.contains("--txs-per-block") && !USAGE.contains("--seed"));
}

/// A node that produces no blocks takes no flag of the mining calls, and no node takes the
/// producer's number it once took: every `run` node produces blocks.
#[test]
fn a_node_that_produces_no_blocks_takes_no_flag_of_a_producer() {
    for command in ["run", "non-producer"] {
        assert_eq!(
            parse(&[command, "--producer", "1"]),
            Err(CliError::UnknownFlag("--producer".to_string()))
        );
    }
    assert!(!USAGE.contains("--producer"));
    assert_eq!(
        parse(&["non-producer", "--mining-listen", "127.0.0.1:9550"]),
        Err(CliError::UnknownFlag("--mining-listen".to_string()))
    );
    let Ok(Command::Run(config)) = parse(&["non-producer", "--peer", "127.0.0.1:9000"]) else {
        panic!("a node's flags parse");
    };
    assert!(!config.produce_blocks);
    assert_eq!(config.mining_rpc, None);
    assert_eq!(config.peers, vec![addr("127.0.0.1:9000")]);
    for help in ["--help", "-h"] {
        assert_eq!(parse(&["non-producer", help]), Ok(Command::Help));
    }
    // It takes no command word either.
    assert_eq!(
        parse(&["non-producer", "run"]),
        Err(CliError::UnknownFlag("run".to_string()))
    );
}

/// The miner is another binary, `spq-miner`: a node's parser does not know a `miner` command.
#[test]
fn the_miner_command_is_not_a_node_s() {
    for args in [
        &["miner"][..],
        &["miner", "--peer", "127.0.0.1:9000"],
        &["miner", "--mining-rpc", "http://127.0.0.1:9332/"],
    ] {
        assert_eq!(
            parse(args),
            Err(CliError::UnknownCommand("miner".to_string())),
            "{args:?}"
        );
    }
    // The flags the miner that was a node took are no command's.
    for command in ["run", "non-producer"] {
        assert_eq!(
            parse(&[command, "--job-refresh-secs", "1"]),
            Err(CliError::UnknownFlag("--job-refresh-secs".to_string())),
            "{command}"
        );
    }
}

#[test]
fn the_metrics_address_is_an_ip_and_a_port_for_a_producer_or_the_tx_simulator() {
    for command in ["run", "non-producer"] {
        let Ok(Command::Run(config)) = parse(&[command, "--metrics-listen", "[::]:9100"]) else {
            panic!("{command} takes --metrics-listen");
        };
        assert_eq!(config.metrics_listen, Some(addr("[::]:9100")));
    }
    // A name is for peers only: the process binds this address itself.
    assert_eq!(
        parse(&["run", "--metrics-listen", "localhost:9100"]),
        Err(CliError::NotAnAddress {
            flag: "--metrics-listen".to_string(),
            value: "localhost:9100".to_string(),
        })
    );
    assert_eq!(
        parse(&["run", "--metrics-listen"]),
        Err(CliError::MissingValue {
            flag: "--metrics-listen".to_string(),
        })
    );
}

#[test]
fn the_difficulty_is_fixed_only_when_asked() {
    for command in ["run", "non-producer"] {
        let Ok(Command::Run(adjusted)) = parse(&[command]) else {
            panic!("{command} parses");
        };
        assert_eq!(
            adjusted.params.difficulty_half_life_blocks,
            Some(DIFFICULTY_HALF_LIFE_BLOCKS)
        );
        let Ok(Command::Run(fixed)) = parse(&[command, "--devnet", "--fixed-difficulty"]) else {
            panic!("{command} --fixed-difficulty parses");
        };
        assert_eq!(fixed.params.difficulty_half_life_blocks, None);
    }
    // It takes no value.
    assert_eq!(
        parse(&["run", "--fixed-difficulty", "yes"]),
        Err(CliError::UnknownFlag("yes".to_string()))
    );
}

#[test]
fn there_is_no_api_unless_an_address_is_given_and_every_process_takes_one() {
    for command in ["run", "non-producer"] {
        let Ok(Command::Run(config)) = parse(&[command]) else {
            panic!("{command} parses");
        };
        assert_eq!(config.api_listen, None);
        let Ok(Command::Run(config)) = parse(&[command, "--api-listen", "127.0.0.1:9545"]) else {
            panic!("{command} takes --api-listen");
        };
        assert_eq!(
            config.api_listen,
            Some(ApiListen {
                address: addr("127.0.0.1:9545"),
                idle_timeout: Duration::from_secs(30)
            })
        );
    }
    // A name is for peers only: the process binds this address itself.
    assert_eq!(
        parse(&["run", "--api-listen", "localhost:9545"]),
        Err(CliError::NotAnAddress {
            flag: "--api-listen".to_string(),
            value: "localhost:9545".to_string(),
        })
    );
    assert_eq!(
        parse(&["run", "--api-listen"]),
        Err(CliError::MissingValue {
            flag: "--api-listen".to_string(),
        })
    );
}

#[test]
fn api_idle_time_has_a_positive_bounded_duration_in_either_flag_order() {
    let flag = "--api-idle-timeout-secs";
    let listen = "--api-listen";
    let address = "127.0.0.1:9545";
    for (args, seconds) in [
        (["run", flag, "1", listen, address], 1),
        (["run", listen, address, flag, "3600"], 3600),
    ] {
        let Ok(Command::Run(config)) = parse(&args) else {
            panic!("{args:?} parses");
        };
        assert_eq!(
            config.api_listen,
            Some(ApiListen {
                address: addr(address),
                idle_timeout: Duration::from_secs(seconds),
            })
        );
    }
    for value in ["0", "3601"] {
        assert_eq!(
            parse(&["run", flag, value]),
            Err(CliError::OutOfRange {
                flag: flag.to_string(),
                value: value.to_string(),
                min: 1,
                max: 3600,
            })
        );
    }
}

#[test]
fn an_api_idle_timeout_without_the_api_is_refused() {
    assert_eq!(
        parse(&["run", "--api-idle-timeout-secs", "620"]),
        Err(CliError::ApiIdleTimeoutWithoutApi)
    );
    assert_eq!(
        CliError::ApiIdleTimeoutWithoutApi.to_string(),
        "`--api-idle-timeout-secs` needs the API, which `--api-listen` turns on"
    );
}

#[test]
fn run_takes_the_flags_of_the_mining_port() {
    let salted = "pool:9c8e1a2b3c4d5e6f708192a3b4c5d6e7$\
                  484b71c564e202b3cd6f382cb98c289b9163499a47c5d198a00ec34f5cfa4487";
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--mining-listen",
        "127.0.0.1:9332",
        "--mining-user",
        "operator",
        "--mining-password",
        "hunter2",
        "--mining-auth",
        salted,
        "--mining-auth",
        salted,
        "--mining-cookie-file",
        "/run/spq/cookie",
        "--mining-target-name",
        "_target",
    ]) else {
        panic!("run takes the mining flags");
    };
    assert_eq!(
        config.mining_rpc,
        Some(MiningRpcConfig {
            listen: addr("127.0.0.1:9332"),
            auth: true,
            user_password: Some(("operator".to_string(), MiningPassword::new("hunter2"))),
            salted_hashes: vec![salted.to_string(), salted.to_string()],
            cookie_file: Some(PathBuf::from("/run/spq/cookie")),
            target_name: TargetName::UnderscoreTarget,
        })
    );

    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--mining-listen",
        "127.0.0.1:9332",
        "--mining-no-auth",
    ]) else {
        panic!("run takes --mining-no-auth");
    };
    assert!(!config.mining_rpc.unwrap().auth);

    // The data directory may follow the port on the command line.
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--mining-listen",
        "127.0.0.1:9332",
        "--data-dir",
        "/var/lib/spq",
    ]) else {
        panic!("a data directory is a place for the cookie");
    };
    assert_eq!(config.mining_rpc.unwrap().cookie_file, None);
}

#[test]
fn mining_flags_that_make_no_port_are_refused() {
    assert_eq!(
        parse(&["run", "--mining-listen", "127.0.0.1:9332"]),
        Err(CliError::Mining(MiningFlagsError::NoCredential))
    );
    // A credential with no address is the default port's.
    let Ok(Command::Run(config)) =
        parse(&["run", "--mining-user", "operator", "--mining-password", "x"])
    else {
        panic!("a credential applies to the default port");
    };
    assert_eq!(config.mining_rpc.unwrap().listen, DEFAULT_MINING_LISTEN);
    assert_eq!(
        parse(&["run", "--mining-listen", "localhost:9332"]),
        Err(CliError::NotAnAddress {
            flag: "--mining-listen".to_string(),
            value: "localhost:9332".to_string(),
        })
    );
    assert_eq!(
        CliError::Mining(MiningFlagsError::UserWithoutPassword).to_string(),
        "`--mining-user` needs `--mining-password`"
    );
    // A node that produces no blocks, such as the transaction simulator's, does not serve the
    // mining calls.
    for command in ["non-producer"] {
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
                parse(&[command, flag, "x"]),
                Err(CliError::UnknownFlag(flag.to_string())),
                "{command} {flag}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_mining_password_that_is_not_utf8_is_refused_without_showing_it() {
    use std::os::unix::ffi::OsStringExt;

    let not_utf8 = OsString::from_vec(b"s3cr\xffet".to_vec());
    let args = |flag: &str| {
        vec![
            OsString::from("run"),
            OsString::from(flag),
            not_utf8.clone(),
        ]
    };
    let error = parse_args(args("--mining-password")).unwrap_err();
    assert_eq!(error, CliError::MiningPasswordNotUnicode);
    assert_eq!(
        error.to_string(),
        "the value of `--mining-password` is not UTF-8"
    );
    // The value of another flag is shown, as before.
    assert_eq!(
        parse_args(args("--mining-user")),
        Err(CliError::NotUnicode {
            lossy: "s3cr\u{fffd}et".to_string()
        })
    );
}

#[test]
fn a_mining_password_misplaced_on_the_command_line_is_never_shown() {
    let inline = "`--mining-password` takes its value as the next argument, not after `=`";
    // In one argument with its flag: as a flag of any command, as the value of a flag that
    // would show a bad value, and as the command.
    for args in [
        &["run", "--mining-password=hunter2"][..],
        &["non-producer", "--mining-password=hunter2"],
        &["miner", "--mining-password=hunter2"],
        &["run", "--mining-listen", "--mining-password=hunter2"],
        &["run", "--difficulty", "--mining-password=hunter2"],
        &["run", "--data-dir", "--mining-password=hunter2"],
        &["--mining-password=hunter2", "run"],
    ] {
        let error = parse(args).unwrap_err();
        assert_eq!(error, CliError::MiningPasswordInline, "{args:?}");
        assert_eq!(error.to_string(), inline);
    }
    // After a flag that took `--mining-password` for its own value.
    assert_eq!(
        parse(&["run", "--mining-user", "--mining-password", "hunter2"]),
        Err(CliError::MissingValue {
            flag: "--mining-user".to_string()
        })
    );
    // With the flags the wrong way round, where the password would be read as a flag.
    assert_eq!(
        parse(&["run", "--mining-password", "--mining-user", "hunter2"]),
        Err(CliError::MissingValue {
            flag: "--mining-password".to_string()
        })
    );
    // A password that does not start with `--` is taken, a single dash included.
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--mining-listen",
        "127.0.0.1:9332",
        "--mining-user",
        "pool",
        "--mining-password",
        "-hunter2",
    ]) else {
        panic!("a password may start with one dash");
    };
    assert_eq!(
        config.mining_rpc.unwrap().user_password,
        Some(("pool".to_string(), MiningPassword::new("-hunter2")))
    );
}

#[cfg(unix)]
#[test]
fn an_inline_mining_password_that_is_not_utf8_is_not_shown() {
    use std::os::unix::ffi::OsStringExt;

    let inline = OsString::from_vec(b"--mining-password=s3cr\xffet".to_vec());
    assert_eq!(
        parse_args([OsString::from("run"), inline]),
        Err(CliError::MiningPasswordNotUnicode)
    );
}

#[test]
fn only_a_run_node_listens_on_the_network_s_port_by_default() {
    let listen = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.listen,
        other => panic!("a config, got {other:?}"),
    };
    assert_eq!(listen(&["run"]), DEFAULT_LISTEN);
    assert_eq!(listen(&["non-producer"]), NON_PRODUCER_LISTEN);
    // A given address wins for both.
    assert_eq!(
        listen(&["run", "--listen", "127.0.0.1:9100"]),
        addr("127.0.0.1:9100")
    );
    assert_eq!(
        listen(&["non-producer", "--listen", "127.0.0.1:9101"]),
        addr("127.0.0.1:9101")
    );
}

#[test]
fn the_pool_s_size_and_time_limit_are_settable() {
    let limits_of = |args: &[&str]| {
        let config = config_of(args);
        (config.max_pool_bytes, config.pool_tx_ttl_secs)
    };
    assert_eq!(limits_of(&["run"]), (256 << 20, 3_600));
    assert!(USAGE.contains("(default 256)") && USAGE.contains("(default 3600)"));
    assert_eq!(
        limits_of(&["run", "--max-pool-mib", "1", "--pool-tx-ttl-secs", "1"]),
        (1 << 20, 1)
    );
    let most_mib = usize::MAX >> 20;
    assert_eq!(
        limits_of(&["run", "--max-pool-mib", &most_mib.to_string()]),
        (most_mib << 20, 3_600)
    );
    let past_most_mib = (most_mib + 1).to_string();
    let most_mib = u64::try_from(most_mib).unwrap();
    for (flag, value, max) in [
        ("--max-pool-mib", "0", most_mib),
        ("--max-pool-mib", &past_most_mib, most_mib),
        ("--pool-tx-ttl-secs", "0", u64::MAX),
    ] {
        assert_eq!(
            parse(&["run", flag, value]),
            Err(CliError::OutOfRange {
                flag: flag.to_string(),
                min: 1,
                max,
                value: value.to_string(),
            })
        );
    }
}

#[test]
fn the_wait_of_a_new_inbound_peer_is_settable() {
    let wait_of = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.inbound_tx_wait_secs,
        other => panic!("expected a run command, got {other:?}"),
    };
    assert_eq!(wait_of(&["run"]), INBOUND_TX_WAIT_SECS);
    assert_eq!(wait_of(&["run", "--inbound-tx-wait-secs", "0"]), 0);
    assert_eq!(wait_of(&["run", "--inbound-tx-wait-secs", "3600"]), 3_600);
    assert_eq!(
        parse(&["run", "--inbound-tx-wait-secs", "3601"]),
        Err(CliError::OutOfRange {
            flag: "--inbound-tx-wait-secs".to_string(),
            min: 0,
            max: 3_600,
            value: "3601".to_string(),
        })
    );
}

#[test]
fn a_node_of_either_network_logs_its_connections_when_asked() {
    assert!(!config_of(&["run"]).log_connections);
    assert!(config_of(&["run", "--log-connections"]).log_connections);
    assert!(config_of(&["non-producer", "--devnet", "--log-connections"]).log_connections);
}

#[test]
fn a_devnet_node_takes_an_address_policy_and_the_intervals_of_discovery() {
    assert_eq!(config_of(&["run"]).discovery, DiscoveryOverrides::default());
    assert_eq!(
        config_of(&["run", "--devnet"]).discovery,
        DiscoveryOverrides::default()
    );
    assert_eq!(
        config_of(&["run", "--devnet", "--address-policy", "internet"]).discovery,
        DiscoveryOverrides::default()
    );
    // `--devnet` may follow the flags it allows.
    let given = config_of(&[
        "run",
        "--address-policy",
        "private",
        "--address-forward-secs",
        "1",
        "--self-announcement-secs",
        "86400",
        "--feeler-secs",
        "5",
        "--devnet",
    ]);
    assert_eq!(
        given.discovery,
        DiscoveryOverrides {
            address_policy: AddressPolicy::PrivateNetwork,
            address_forward_interval: Some(Duration::from_secs(1)),
            self_announcement_interval: Some(Duration::from_secs(86_400)),
            feeler_interval: Some(Duration::from_secs(5)),
        }
    );
}

#[test]
fn a_flag_of_discovery_is_refused_without_devnet_and_out_of_range() {
    let flags = [
        &["--address-policy", "private"][..],
        &["--address-policy", "internet"],
        &["--address-forward-secs", "30"],
        &["--self-announcement-secs", "30"],
        &["--feeler-secs", "30"],
    ];
    for process in ["run", "non-producer"] {
        for flag in flags {
            assert_eq!(
                parse(&[&[process], flag].concat()),
                Err(CliError::DiscoveryFlagNeedsDevnet {
                    flag: flag[0].to_string()
                }),
                "{flag:?}"
            );
        }
    }
    assert_eq!(
        CliError::DiscoveryFlagNeedsDevnet {
            flag: "--feeler-secs".to_string()
        }
        .to_string(),
        "`--feeler-secs` changes the node's peer discovery, which only a development network \
         (--devnet) lets you do"
    );

    let unknown = CliError::UnknownAddressPolicy("lan".to_string());
    assert_eq!(
        parse(&["run", "--devnet", "--address-policy", "lan"]),
        Err(unknown.clone())
    );
    assert_eq!(
        unknown.to_string(),
        "unknown address policy `lan`; the policies: internet private"
    );
    for flag in [
        "--address-forward-secs",
        "--self-announcement-secs",
        "--feeler-secs",
    ] {
        for value in ["0", "86401"] {
            assert_eq!(
                parse(&["run", "--devnet", flag, value]),
                Err(CliError::OutOfRange {
                    flag: flag.to_string(),
                    min: 1,
                    max: 86_400,
                    value: value.to_string(),
                }),
                "{flag} {value}"
            );
        }
    }
}

fn retention_of(args: &[&str]) -> Retention {
    config_of(args).retention
}

fn kept(num_blocks: u64) -> BlocksKept {
    BlocksKept::Newest(num_blocks)
}

#[test]
fn without_a_retention_flag_a_node_is_pruned() {
    for process in ["run", "non-producer"] {
        assert_eq!(retention_of(&[process]), Retention::pruned(180));
        assert_eq!(
            retention_of(&[process]),
            retention_of(&[process, "--pruned"])
        );
        // The depth is the one given, as with the flag.
        assert_eq!(
            retention_of(&[process, "--finality-depth", "5"]),
            Retention::pruned(5)
        );
    }
    // The presets a process that must keep more looks for are these three.
    assert_eq!(
        RETENTION_PRESET_FLAGS,
        ["--pruned", "--archive", "--full-archive"]
    );
}

#[test]
fn a_preset_is_its_retention_at_the_finality_depth() {
    for process in ["run", "non-producer"] {
        assert_eq!(
            retention_of(&[process, "--no-proofs", "--pruned"]),
            Retention::pruned(180)
        );
        assert_eq!(
            retention_of(&[process, "--archive"]),
            Retention::archive(180)
        );
        assert_eq!(
            retention_of(&[process, "--full-archive"]),
            Retention::full_archive()
        );
        // The depth may come before the preset or after it.
        for args in [
            [process, "--no-proofs", "--finality-depth", "5", "--pruned"],
            [process, "--pruned", "--finality-depth", "5", "--no-proofs"],
        ] {
            assert_eq!(retention_of(&args), Retention::pruned(5));
        }
        assert_eq!(
            retention_of(&[process, "--archive", "--finality-depth", "1"]),
            Retention::archive(1)
        );
        // The same preset twice is that preset.
        assert_eq!(
            retention_of(&[process, "--archive", "--archive"]),
            Retention::archive(180)
        );
    }
    assert_eq!(FINALITY_DEPTH_BLOCKS, 180);
    assert!(USAGE.contains(&format!("(default {FINALITY_DEPTH_BLOCKS})")));
    assert_eq!(ARCHIVE_UNDO_BLOCKS, 129_600);
    assert!(USAGE.contains(&format!("the newest {ARCHIVE_UNDO_BLOCKS}\n")));
    assert_eq!(PRUNE_TXS_PER_BATCH, 384);
    assert!(USAGE.contains(&format!("(default {PRUNE_TXS_PER_BATCH},")));
}

#[test]
fn two_presets_are_refused() {
    for (first, second) in [
        ("--pruned", "--archive"),
        ("--archive", "--full-archive"),
        ("--full-archive", "--pruned"),
    ] {
        for process in ["run", "non-producer"] {
            assert_eq!(
                parse(&[process, "--no-proofs", first, second]),
                Err(CliError::TwoRetentionPresets { first, second })
            );
        }
    }
    assert_eq!(
        CliError::TwoRetentionPresets {
            first: "--pruned",
            second: "--archive",
        }
        .to_string(),
        "`--pruned` and `--archive` are two presets of what the node keeps: give one"
    );
}

#[test]
fn a_number_replaces_the_preset_s_wherever_it_stands() {
    let longer_undo = Retention::new(kept(180), true, kept(300), BlocksKept::All, 180).unwrap();
    for args in [
        ["run", "--archive", "--keep-undo-blocks", "300"],
        ["run", "--keep-undo-blocks", "300", "--archive"],
    ] {
        assert_eq!(retention_of(&args), longer_undo);
    }
    assert_eq!(
        retention_of(&[
            "run",
            "--keep-signature-blocks",
            "200",
            "--keep-body-blocks",
            "200",
            "--keep-undo-blocks",
            "190",
            "--pruned",
            "--no-proofs",
        ]),
        Retention::new(kept(200), false, kept(190), kept(200), 180).unwrap()
    );
    // `all` is a number too: an archive that keeps every undo record and every signature.
    assert_eq!(
        retention_of(&[
            "non-producer",
            "--archive",
            "--keep-undo-blocks",
            "all",
            "--keep-signature-blocks",
            "all",
        ]),
        Retention::full_archive()
    );
    // Without a preset the numbers replace those of a pruned node.
    assert_eq!(
        retention_of(&[
            "run",
            "--keep-body-blocks",
            "300",
            "--keep-signature-blocks",
            "300"
        ]),
        Retention::new(kept(300), false, kept(180), kept(300), 180).unwrap()
    );
    // A pruned node told to keep everything deletes nothing by depth.
    assert_eq!(
        retention_of(&[
            "run",
            "--keep-signature-blocks",
            "all",
            "--keep-undo-blocks",
            "all",
            "--keep-body-blocks",
            "all",
        ]),
        Retention::unpruned()
    );
    assert_eq!(
        retention_of(&["run", "--full-archive", "--keep-signature-blocks", "180"]),
        Retention::new(kept(180), true, BlocksKept::All, BlocksKept::All, 180).unwrap()
    );
}

#[test]
fn numbers_that_break_a_rule_of_the_retention_are_refused_with_the_rule() {
    let refused = |args: &[&str]| match parse(args) {
        Err(CliError::Retention(rule)) => rule,
        other => panic!("{args:?}: a broken rule, got {other:?}"),
    };
    // The finality depth itself is kept, and one block fewer is not.
    assert_eq!(
        retention_of(&["run", "--archive", "--keep-undo-blocks", "180"]),
        Retention::new(kept(180), true, kept(180), BlocksKept::All, 180).unwrap()
    );
    assert_eq!(
        refused(&["run", "--archive", "--keep-undo-blocks", "179"]),
        RetentionError::UndoBelowFinality
    );
    assert_eq!(
        retention_of(&[
            "run",
            "--finality-depth",
            "5",
            "--archive",
            "--keep-undo-blocks",
            "5"
        ]),
        Retention::new(kept(5), true, kept(5), BlocksKept::All, 5).unwrap()
    );
    assert_eq!(
        refused(&[
            "run",
            "--archive",
            "--keep-undo-blocks",
            "4",
            "--finality-depth",
            "5"
        ]),
        RetentionError::UndoBelowFinality
    );
    assert_eq!(
        refused(&["run", "--archive", "--keep-signature-blocks", "179"]),
        RetentionError::SignaturesBelowFinality
    );
    assert_eq!(
        refused(&[
            "run",
            "--no-proofs",
            "--pruned",
            "--keep-undo-blocks",
            "181"
        ]),
        RetentionError::BodiesBelowUndo
    );
    assert_eq!(
        refused(&[
            "run",
            "--no-proofs",
            "--pruned",
            "--keep-signature-blocks",
            "181"
        ]),
        RetentionError::SignaturesAboveBodies
    );
    assert_eq!(
        refused(&["run", "--no-proofs", "--pruned", "--wait-for-proof"]),
        RetentionError::WaitForProofWithoutAllBodies
    );
    assert_eq!(
        refused(&[
            "run",
            "--keep-body-blocks",
            "all",
            "--keep-signature-blocks",
            "200"
        ]),
        RetentionError::UnprovenBodyAlone
    );
    assert_eq!(
        CliError::Retention(RetentionError::UndoBelowFinality).to_string(),
        "the node cannot keep what the retention flags ask for: undo records must be kept for \
         at least the finality depth"
    );
}

#[test]
fn a_number_of_blocks_kept_is_a_whole_number_from_one_or_all() {
    for flag in [
        "--keep-signature-blocks",
        "--keep-undo-blocks",
        "--keep-body-blocks",
        "--finality-depth",
    ] {
        assert_eq!(
            parse(&["run", flag, "0"]),
            Err(CliError::OutOfRange {
                flag: flag.to_string(),
                min: 1,
                max: u64::MAX,
                value: "0".to_string(),
            })
        );
        assert_eq!(
            parse(&["run", flag, "many"]),
            Err(CliError::NotAWholeNumber {
                flag: flag.to_string(),
                value: "many".to_string(),
            })
        );
        assert_eq!(
            parse(&["run", flag]),
            Err(CliError::MissingValue {
                flag: flag.to_string(),
            })
        );
    }
    // The depth is a number of blocks only.
    assert_eq!(
        parse(&["run", "--finality-depth", "all"]),
        Err(CliError::NotAWholeNumber {
            flag: "--finality-depth".to_string(),
            value: "all".to_string(),
        })
    );
    // The largest number is taken.
    let most_blocks = u64::MAX.to_string();
    assert_eq!(
        retention_of(&["run", "--archive", "--keep-undo-blocks", &most_blocks]),
        Retention::new(kept(180), true, kept(u64::MAX), BlocksKept::All, 180).unwrap()
    );
}

/// The transactions the devnet's full blocks add each second at its default block interval,
/// rounded up: the fewest a pruning batch may take there.
fn min_batch_txs() -> usize {
    min_prune_batch_txs(
        DEVNET_PARAMS.max_txs_per_block,
        DEVNET_PARAMS.block_interval_secs,
    )
}

#[test]
fn a_node_given_no_pruning_batch_takes_the_default_or_what_its_full_blocks_add_if_more() {
    for process in ["run", "non-producer"] {
        for args in [
            vec![process],
            vec![process, "--devnet"],
            vec![process, "--pruned", "--no-proofs"],
        ] {
            assert_eq!(
                config_of(&args).prune_batch_txs,
                PruneBatchTxs::DEFAULT,
                "{args:?}"
            );
        }
        // Blocks a second apart add all their transactions each second, more than the default.
        let config = config_of(&[process, "--devnet", "--block-interval-secs", "1"]);
        assert_eq!(
            config.prune_batch_txs.get(),
            DEVNET_PARAMS.max_txs_per_block
        );
    }
}

#[test]
fn a_pruning_batch_is_at_least_what_the_network_s_full_blocks_add_a_second() {
    let batch_of = |args: &[&str]| {
        parse(args).map(|command| match command {
            Command::Run(config) => config.prune_batch_txs.get(),
            other => panic!("{args:?}: a config, got {other:?}"),
        })
    };
    let min = min_batch_txs();
    let (at_min, below_min) = (min.to_string(), (min - 1).to_string());
    for process in ["run", "non-producer"] {
        // With or without a retention that prunes, which alone reads it.
        for retention in [&[][..], &["--pruned", "--no-proofs"]] {
            let with = |num_txs: &str| {
                let mut args = vec![process, "--prune-batch-txs", num_txs];
                args.extend(retention);
                batch_of(&args)
            };
            assert_eq!(with(&at_min), Ok(min));
            assert_eq!(
                with(&below_min),
                Err(CliError::PruneBatch(PruneBatchError {
                    num_txs: min - 1,
                    min
                }))
            );
            assert_eq!(
                with("0"),
                Err(CliError::PruneBatch(PruneBatchError { num_txs: 0, min }))
            );
            assert_eq!(with("100000"), Ok(100_000));
        }
        // The least follows the block interval, wherever its flag comes.
        for args in [
            [
                process,
                "--devnet",
                "--block-interval-secs",
                "1",
                "--prune-batch-txs",
                &at_min,
            ],
            [
                process,
                "--prune-batch-txs",
                &at_min,
                "--block-interval-secs",
                "1",
                "--devnet",
            ],
        ] {
            assert_eq!(
                batch_of(&args),
                Err(CliError::PruneBatch(PruneBatchError {
                    num_txs: min,
                    min: DEVNET_PARAMS.max_txs_per_block
                })),
                "{args:?}"
            );
        }
        assert_eq!(
            batch_of(&[process, "--prune-batch-txs", "many"]),
            Err(CliError::NotAWholeNumber {
                flag: "--prune-batch-txs".to_string(),
                value: "many".to_string(),
            })
        );
        assert_eq!(
            batch_of(&[process, "--prune-batch-txs"]),
            Err(CliError::MissingValue {
                flag: "--prune-batch-txs".to_string(),
            })
        );
        // A number too large for a count is out of range.
        assert_eq!(
            batch_of(&[process, "--prune-batch-txs", "99999999999999999999"]),
            Err(CliError::OutOfRange {
                flag: "--prune-batch-txs".to_string(),
                min: 0,
                max: u64::try_from(usize::MAX).unwrap(),
                value: "99999999999999999999".to_string(),
            })
        );
    }
    assert_eq!(
        CliError::PruneBatch(PruneBatchError {
            num_txs: 3,
            min: 205
        })
        .to_string(),
        "`--prune-batch-txs`: a pruning batch of 3 transactions is below the 205 that this \
         chain's full blocks add each second, and a node that prunes by depth deletes one batch a second"
    );
}

#[test]
fn a_node_that_deletes_bodies_has_no_proof_verifier() {
    for process in ["run", "non-producer"] {
        for args in [
            vec![process, "--pruned"],
            vec![process, "--pruned", "--no-proofs"],
            vec![process, "--no-proofs", "--pruned"],
        ] {
            let config = config_of(&args);
            assert_eq!(config.retention, Retention::pruned(180));
            assert_eq!(config.proof_format, None);
        }
        // Numbers that delete bodies are as good as the preset.
        let config = config_of(&[
            process,
            "--keep-body-blocks",
            "500",
            "--keep-signature-blocks",
            "500",
            "--keep-undo-blocks",
            "200",
        ]);
        assert_eq!(config.retention.bodies(), BlocksKept::Newest(500));
        assert_eq!(config.proof_format, None);
        // A node that keeps every body has its verifier.
        for preset in ["--archive", "--full-archive"] {
            assert_eq!(
                config_of(&[process, preset]).proof_format,
                Some(ProofFormat::Standard)
            );
        }
    }
    assert_eq!(
        CliError::PrunedBodiesWithProofs.to_string(),
        "a node that deletes bodies, as a pruned node does, takes no proof verifier: with one \
         it reads the transaction lists of old blocks for its proven chain"
    );
}

#[test]
fn usage_names_every_retention_flag() {
    for flag in [
        "--pruned | --archive | --full-archive",
        "--keep-signature-blocks N|all",
        "--keep-undo-blocks N|all",
        "--keep-body-blocks N|all",
        "--wait-for-proof",
        "--finality-depth N",
        "--prune-batch-txs N",
    ] {
        // Once in the synopsis and once in the list of flags.
        assert_eq!(USAGE.matches(flag).count(), 2, "{flag}");
    }
}

#[test]
fn a_seed_is_a_name_or_an_address_kept_as_written() {
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--dns-seed",
        "seed.example:9000",
        "--dns-seed",
        "10.0.0.1:9000",
    ]) else {
        panic!("not a run command");
    };
    assert_eq!(config.seeds, vec!["seed.example:9000", "10.0.0.1:9000"]);
    // A seed is no peer: the node does not dial it for being named.
    assert_eq!(config.peers, vec![]);
    assert_eq!(config.peer_names, Vec::<String>::new());
}

#[test]
fn a_seed_that_is_neither_a_name_nor_an_address_with_a_port_is_refused() {
    for not_a_seed in ["seed.example", "seed.example:0", "a b:9000", ":9000"] {
        assert_eq!(
            parse(&["run", "--dns-seed", not_a_seed]),
            Err(CliError::NotAnAddress {
                flag: "--dns-seed".to_string(),
                value: not_a_seed.to_string(),
            }),
            "{not_a_seed}"
        );
    }
    assert_eq!(
        CliError::NotAnAddress {
            flag: "--dns-seed".to_string(),
            value: "x".to_string(),
        }
        .to_string(),
        "`--dns-seed` needs an ip:port or host:port address, got `x`"
    );
    assert_eq!(
        parse(&["run", "--dns-seed"]),
        Err(CliError::MissingValue {
            flag: "--dns-seed".to_string()
        })
    );
}

use super::*;
use starknet_pq_api::aux_calls::TargetName;

use crate::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, DEVNET_PARAMS, DIFFICULTY_PERIOD_BLOCKS,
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
    assert_eq!(config.params.network, NetworkId(1));
    assert_eq!(config.params.schemes, SchemeSet::all());
    assert_eq!(config.params.block_interval_secs, 20);
    // The difficulty is adjusted unless the command line says otherwise.
    assert_eq!(config.params.difficulty_period_blocks, Some(60));
    assert_eq!(config.run_for, None);
    assert_eq!(config.metrics_listen, None);
    assert!(!config.verbose);
    // A node verifies proofs of the standard format unless told otherwise, drops the
    // signatures they cover and keeps its last five checkpoints.
    assert_eq!(config.proof_format, Some(ProofFormat::Standard));
    assert!(config.replace_proven_signatures);
    assert_eq!(config.checkpoint_cap.map(CheckpointCap::get), Some(5));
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
fn every_network_rule_needs_devnet() {
    let fee_params = |min_price: u128, max_price: u128| {
        FeeParams::new(GasPrice(min_price), GasPrice(max_price)).unwrap()
    };
    // Each rule, and what a devnet given it alone starts from.
    let rules: [(&[&str], ChainParams); 7] = [
        (
            &["--network", "7"],
            ChainParams {
                network: NetworkId(7),
                ..DEVNET_PARAMS
            },
        ),
        (
            &["--scheme", "SLH-DSA-SHA2-128s"],
            ChainParams {
                schemes: SchemeSet::single(SignatureScheme::SlhDsaSha2_128s),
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
                difficulty_period_blocks: None,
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
    let refused_alone = [&["--network", "1"][..], &["--max-price", "1"]];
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
        parse(&["run", "--fixed-difficulty", "--network", "7"]),
        Err(CliError::NeedsDevnet {
            flag: "--fixed-difficulty".to_string()
        })
    );
    assert_eq!(
        CliError::NeedsDevnet {
            flag: "--network".to_string()
        }
        .to_string(),
        "`--network` sets a rule of the network, which only a development network (--devnet) \
         lets you choose"
    );
    assert_eq!(
        parse(&["run", "--network", "7", "--help"]),
        Ok(Command::Help)
    );
}

#[test]
fn a_node_takes_another_proof_format_or_none() {
    let proof_format = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.proof_format,
        other => panic!("a config, got {other:?}"),
    };
    for process in ["run", "non-producer"] {
        assert_eq!(proof_format(&[process]), Some(ProofFormat::Standard));
        assert_eq!(
            proof_format(&[process, "--insecure-test-proofs"]),
            Some(ProofFormat::InsecureTest)
        );
        assert_eq!(proof_format(&[process, "--no-proofs"]), None);
    }
}

#[test]
fn a_node_with_a_verifier_replaces_the_signatures_its_proofs_cover_unless_told_to_keep_them() {
    let replaces = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.replace_proven_signatures,
        other => panic!("a config, got {other:?}"),
    };
    for process in ["run", "non-producer"] {
        assert!(replaces(&[process]));
        assert!(!replaces(&[process, "--keep-signatures"]));
        // A node with no verifier keeps them with no flag, and may say so.
        assert!(!replaces(&[process, "--no-proofs"]));
        assert!(!replaces(&[process, "--no-proofs", "--keep-signatures"]));
        assert!(replaces(&[process, "--insecure-test-proofs"]));
        // The flag that dropped them is gone: dropping them is the default.
        assert_eq!(
            parse(&[process, "--replace-signatures"]),
            Err(CliError::UnknownFlag("--replace-signatures".to_string()))
        );
    }
}

#[test]
fn a_node_with_a_verifier_keeps_its_last_five_checkpoints_or_as_many_as_it_is_told() {
    let cap = |args: &[&str]| match parse(args) {
        Ok(Command::Run(config)) => config.checkpoint_cap.map(CheckpointCap::get),
        other => panic!("a config, got {other:?}"),
    };
    for process in ["run", "non-producer"] {
        assert_eq!(cap(&[process]), Some(5));
        assert_eq!(cap(&[process, "--keep-checkpoints", "7"]), Some(7));
        assert_eq!(cap(&[process, "--keep-checkpoints", "all"]), None);
        // The smallest and the largest cap are taken, and the first number past each is not.
        assert_eq!(cap(&[process, "--keep-checkpoints", "2"]), Some(2));
        assert_eq!(
            cap(&[process, "--keep-checkpoints", "1000000"]),
            Some(1_000_000)
        );
        for outside in ["1", "1000001"] {
            assert_eq!(
                parse(&[process, "--keep-checkpoints", outside]),
                Err(CliError::OutOfRange {
                    flag: "--keep-checkpoints".to_string(),
                    min: 2,
                    max: 1_000_000,
                    value: outside.to_string(),
                })
            );
        }
        assert_eq!(
            parse(&[process, "--keep-checkpoints"]),
            Err(CliError::MissingValue {
                flag: "--keep-checkpoints".to_string(),
            })
        );
        // With no verifier the node makes no checkpoint to keep or drop: it has no cap, and
        // is told of none, in either order.
        assert_eq!(cap(&[process, "--no-proofs"]), None);
        for args in [
            [process, "--keep-checkpoints", "7", "--no-proofs"],
            [process, "--no-proofs", "--keep-checkpoints", "7"],
            [process, "--no-proofs", "--keep-checkpoints", "all"],
        ] {
            assert_eq!(parse(&args), Err(CliError::KeepCheckpointsWithoutProofs));
        }
    }
    assert_eq!(
        CliError::KeepCheckpointsWithoutProofs.to_string(),
        "`--keep-checkpoints` needs a proof verifier, and `--no-proofs` gives none"
    );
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
        "--scheme",
        "slh-dsa-sha2-128s",
        "--network",
        "42",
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
        "--insecure-test-proofs",
        "--keep-signatures",
        "--keep-checkpoints",
        "7",
    ]);
    assert_eq!(
        parsed,
        Ok(Command::Run(Box::new(DevnetConfig {
            listen: addr("127.0.0.1:9000"),
            peers: vec![addr("127.0.0.1:9001"), addr("[::1]:9002")],
            peer_names: vec![],
            params: ChainParams {
                network: NetworkId(42),
                difficulty: 1000,
                fee_params: FeeParams::new(GasPrice(7), GasPrice(99)).unwrap(),
                schemes: SchemeSet::single(SignatureScheme::SlhDsaSha2_128s),
                block_interval_secs: 60,
                difficulty_period_blocks: None,
                ..DEVNET_PARAMS
            },
            network: NetworkChoice::Devnet,
            relay_txs: true,
            produce_blocks: true,
            data_dir: Some("/var/lib/spq/producer-3".into()),
            metrics_listen: Some(addr("0.0.0.0:9100")),
            api_listen: Some(addr("127.0.0.1:9545")),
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
            proof_format: Some(ProofFormat::InsecureTest),
            replace_proven_signatures: false,
            checkpoint_cap: Some(CheckpointCap::new(7).unwrap()),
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
    assert!(USAGE.contains(&format!("Every {DIFFICULTY_PERIOD_BLOCKS} blocks")));
    // The name the mining port answers the full target under when it is told none.
    assert!(USAGE.contains(&format!(
        "answers the full target under: {}\n                        (default)",
        TargetName::default().field()
    )));
}

#[test]
fn the_scheme_is_named_as_the_ledger_names_it() {
    for scheme in SignatureScheme::ALL {
        let Ok(Command::Run(config)) = parse(&["run", "--devnet", "--scheme", scheme.name()])
        else {
            panic!("{scheme} is a scheme");
        };
        assert_eq!(config.params.schemes, SchemeSet::single(scheme));
        assert!(USAGE.contains(scheme.name()));
    }
    let error = parse(&["run", "--scheme", "rsa"]).unwrap_err();
    assert_eq!(error, CliError::UnknownScheme("rsa".to_string()));
    assert_eq!(
        error.to_string(),
        "unknown signature scheme `rsa`; the schemes: SLH-DSA-SHA2-128s SLH-BLAKE2s-128s \
         SLH-BLAKE2s-128f SLH-DSA-SHA2-128f"
    );
}

#[test]
fn the_scheme_flag_takes_several_schemes_separated_by_commas() {
    let Ok(Command::Run(config)) = parse(&[
        "run",
        "--devnet",
        "--scheme",
        "SLH-BLAKE2s-128s,slh-dsa-sha2-128s",
    ]) else {
        panic!("two schemes parse");
    };
    assert_eq!(
        config.params.schemes,
        SchemeSet::new(&[
            SignatureScheme::SlhBlake2s128s,
            SignatureScheme::SlhDsaSha2_128s
        ])
        .unwrap()
    );

    for (value, error) in [
        (
            "SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s,SLH-DSA-SHA2-128s",
            CliError::RepeatedScheme(SignatureScheme::SlhDsaSha2_128s),
        ),
        (
            "SLH-DSA-SHA2-128s,,SLH-BLAKE2s-128s",
            CliError::UnknownScheme(String::new()),
        ),
        ("", CliError::UnknownScheme(String::new())),
        (
            "SLH-DSA-SHA2-128s, SLH-BLAKE2s-128s",
            CliError::UnknownScheme(" SLH-BLAKE2s-128s".to_string()),
        ),
    ] {
        assert_eq!(parse(&["run", "--scheme", value]), Err(error), "{value:?}");
    }

    // The usage names the flag's list form, and its example parses.
    let example = "SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s";
    assert_eq!(USAGE.matches("[--scheme NAME[,NAME]]").count(), 1);
    assert!(USAGE.contains(&format!("--scheme {example}")));
    let Ok(Command::Run(config)) = parse(&["run", "--devnet", "--scheme", example]) else {
        panic!("the usage's example parses");
    };
    assert_eq!(
        config.params.schemes,
        SchemeSet::new(&[
            SignatureScheme::SlhDsaSha2_128s,
            SignatureScheme::SlhBlake2s128s
        ])
        .unwrap()
    );
    assert_eq!(
        CliError::RepeatedScheme(SignatureScheme::SlhDsaSha2_128s).to_string(),
        "`--scheme` names SLH-DSA-SHA2-128s more than once"
    );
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
            adjusted.params.difficulty_period_blocks,
            Some(DIFFICULTY_PERIOD_BLOCKS)
        );
        let Ok(Command::Run(fixed)) = parse(&[command, "--devnet", "--fixed-difficulty"]) else {
            panic!("{command} --fixed-difficulty parses");
        };
        assert_eq!(fixed.params.difficulty_period_blocks, None);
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
        assert_eq!(config.api_listen, Some(addr("127.0.0.1:9545")));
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
        &["run", "--scheme", "--mining-password=hunter2"],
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

use std::ffi::OsString;

use starknet_pq_devnet::chain_params::{ChainParams, DEVNET_PARAMS};
use starknet_pq_devnet::cli::{CliError, default_config};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_p2p::checkpoint_cap::CheckpointCap;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::NetworkId;
use starknet_pq_proof_verifier::ProofFormat;

use crate::chain_prover::{DEFAULT_RANGES_IN_FLIGHT, DEFAULT_REORG_DEPTH};
use crate::cli::{ProverCliError, ProverCommand, parse_args};
use crate::prover_process::ProveConfig;
use crate::range_policy::RangePolicy;
use crate::worker_process::{DEFAULT_REDIAL_INTERVAL, WorkerConfig};

fn parse(args: &[&str]) -> Result<ProverCommand, ProverCliError> {
    parse_args(args.iter().map(OsString::from))
}

#[test]
fn test_commands_and_help() {
    assert_eq!(parse(&[]), Err(ProverCliError::MissingCommand));
    // A node that is not a prover is `spq-devnet`'s to run.
    for command in ["run", "sync"] {
        assert_eq!(
            parse(&[command]),
            Err(ProverCliError::UnknownCommand(command.to_string()))
        );
    }
    for args in [&["help"][..], &["--help"], &["-h"], &["work", "--help"]] {
        assert_eq!(parse(args), Ok(ProverCommand::Help), "{args:?}");
    }
}

#[test]
fn test_a_worker_takes_its_prover_and_the_proof_format_and_nothing_else() {
    assert_eq!(
        parse(&["work", "--prover", "prover-0.provers:9100"]),
        Ok(ProverCommand::Work(WorkerConfig {
            prover: "prover-0.provers:9100".to_string(),
            format: ProofFormat::Standard,
            redial_interval: DEFAULT_REDIAL_INTERVAL,
        }))
    );
    assert_eq!(
        parse(&[
            "work",
            "--insecure-test-proofs",
            "--prover",
            "127.0.0.1:9100"
        ]),
        Ok(ProverCommand::Work(WorkerConfig {
            prover: "127.0.0.1:9100".to_string(),
            format: ProofFormat::InsecureTest,
            redial_interval: DEFAULT_REDIAL_INTERVAL,
        }))
    );
    assert_eq!(parse(&["work"]), Err(ProverCliError::MissingProver));
    assert_eq!(
        parse(&["work", "--prover"]),
        Err(ProverCliError::Flag(CliError::MissingValue {
            flag: "--prover".to_string()
        }))
    );
    // A worker is not a node: it takes none of a node's flags.
    assert_eq!(
        parse(&[
            "work",
            "--prover",
            "127.0.0.1:9100",
            "--listen",
            "0.0.0.0:9000"
        ]),
        Err(ProverCliError::NotForWork("--listen".to_string()))
    );
}

#[cfg(unix)]
#[test]
fn test_a_prover_address_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStringExt;

    let args = [
        OsString::from("work"),
        OsString::from("--prover"),
        OsString::from_vec(vec![0x66, 0xff]),
    ];
    assert_eq!(
        parse_args(args),
        Err(ProverCliError::Flag(CliError::NotUnicode {
            lossy: "f\u{fffd}".to_string()
        }))
    );
}

/// The config `prove` gives with `--workers-listen 127.0.0.1:9100` and nothing else.
fn default_prove_config() -> ProveConfig {
    let mut devnet = default_config();
    // A prover keeps no pool, produces no blocks, and accepts peers on a port the OS picks on
    // localhost.
    devnet.relay_txs = false;
    devnet.produce_blocks = false;
    devnet.listen = "127.0.0.1:0".parse().unwrap();
    // Nor drops a signature: it proves from them.
    devnet.replace_proven_signatures = false;
    assert_eq!(devnet.proof_format, Some(ProofFormat::Standard));
    ProveConfig {
        format: ProofFormat::Standard,
        policy: RangePolicy::DEFAULT,
        workers_listen: "127.0.0.1:9100".parse().unwrap(),
        max_ranges_in_flight: DEFAULT_RANGES_IN_FLIGHT,
        reorg_depth: DEFAULT_REORG_DEPTH,
        devnet,
    }
}

#[test]
fn test_a_prover_takes_its_own_flags_and_gives_the_rest_to_its_node() {
    assert_eq!(
        parse(&["prove", "--workers-listen", "127.0.0.1:9100"]),
        Ok(ProverCommand::Prove(Box::new(default_prove_config())))
    );
    let mut expected = default_prove_config();
    expected.format = ProofFormat::InsecureTest;
    expected.devnet.proof_format = Some(ProofFormat::InsecureTest);
    expected.policy = RangePolicy {
        max_signatures: 16_384,
        max_blocks: 1_024,
        depth: 0,
    };
    expected.max_ranges_in_flight = 1;
    expected.reorg_depth = 10_000;
    expected.devnet.params = ChainParams {
        network: NetworkId(7),
        ..DEVNET_PARAMS
    };
    expected.devnet.network = NetworkChoice::Devnet;
    expected.devnet.peers = vec!["127.0.0.1:9000".parse().unwrap()];
    assert_eq!(
        parse(&[
            "prove",
            "--devnet",
            "--range-blocks",
            "1024",
            "--network",
            "7",
            "--range-signatures",
            "16384",
            "--insecure-test-proofs",
            "--peer",
            "127.0.0.1:9000",
            "--range-depth",
            "0",
            "--ranges-in-flight",
            "1",
            "--reorg-depth",
            "10000",
            "--workers-listen",
            "127.0.0.1:9100",
        ]),
        Ok(ProverCommand::Prove(Box::new(expected)))
    );
    assert_eq!(parse(&["prove", "--help"]), Ok(ProverCommand::Help));
}

#[test]
fn test_a_prover_s_flags_are_held_to_their_ranges() {
    let listen = ["--workers-listen", "127.0.0.1:9100"];
    let out_of_range = |flag: &str, value: &str, min: u64, max: u64| {
        let args = [&["prove"][..], &listen, &[flag, value]].concat();
        assert_eq!(
            parse(&args),
            Err(ProverCliError::Flag(CliError::OutOfRange {
                flag: flag.to_string(),
                value: value.to_string(),
                min,
                max,
            })),
            "{flag} {value}"
        );
    };
    out_of_range("--range-signatures", "0", 1, 16_384);
    out_of_range("--range-signatures", "16385", 1, 16_384);
    out_of_range("--range-blocks", "0", 1, 1_024);
    out_of_range("--range-blocks", "1025", 1, 1_024);
    out_of_range("--range-depth", "10001", 0, 10_000);
    out_of_range("--reorg-depth", "10001", 0, 10_000);
    out_of_range("--ranges-in-flight", "0", 1, 1_024);
    out_of_range("--ranges-in-flight", "1025", 1, 1_024);

    assert_eq!(
        parse(&["prove", "--workers-listen"]),
        Err(ProverCliError::Flag(CliError::MissingValue {
            flag: "--workers-listen".to_string()
        }))
    );
    assert_eq!(
        parse(&["prove", "--workers-listen", "nowhere"]),
        Err(ProverCliError::Flag(CliError::NotAnAddress {
            flag: "--workers-listen".to_string(),
            value: "nowhere".to_string()
        }))
    );
    assert_eq!(parse(&["prove"]), Err(ProverCliError::MissingWorkersListen));
}

#[test]
fn test_a_prover_does_not_mine_and_needs_the_scheme_the_proofs_cover() {
    let listen = ["--workers-listen", "127.0.0.1:9100"];
    assert_eq!(
        parse(&[&["prove"][..], &listen, &["--producer", "1"]].concat()),
        Err(ProverCliError::Flag(CliError::UnknownFlag(
            "--producer".to_string()
        )))
    );
    // A network that does not accept the scheme the proofs cover: nothing would be proven.
    for schemes in [
        "slh-dsa-sha2-128s",
        "SLH-BLAKE2s-128f",
        "SLH-DSA-SHA2-128s,SLH-BLAKE2s-128f,SLH-DSA-SHA2-128f",
    ] {
        assert_eq!(
            parse(&[&["prove"][..], &listen, &["--devnet", "--scheme", schemes]].concat()),
            Err(ProverCliError::ProvenSchemeNotAccepted),
            "{schemes}"
        );
    }
    // A network that accepts it and another: the transactions signed only under it are
    // proven, and the others are not covered.
    let mut expected = default_prove_config();
    expected.devnet.params = ChainParams {
        schemes: SchemeSet::new(&[
            SignatureScheme::SlhDsaSha2_128s,
            SignatureScheme::SlhBlake2s128s,
        ])
        .unwrap(),
        ..DEVNET_PARAMS
    };
    expected.devnet.network = NetworkChoice::Devnet;
    assert_eq!(
        parse(
            &[
                &["prove"][..],
                &listen,
                &["--devnet", "--scheme", "SLH-BLAKE2s-128s,SLH-DSA-SHA2-128s"]
            ]
            .concat()
        ),
        Ok(ProverCommand::Prove(Box::new(expected)))
    );
    // The node's flag for no verifier is not a prover's: its node verifies its listings.
    assert_eq!(
        parse(&[&["prove"][..], &listen, &["--no-proofs"]].concat()),
        Err(ProverCliError::NotForProve("--no-proofs".to_string()))
    );
    // The one that drops old checkpoints is: a prover resumes from its node's last
    // checkpoint, which a cap never takes.
    match parse(&[&["prove"][..], &listen, &["--keep-checkpoints", "7"]].concat()) {
        Ok(ProverCommand::Prove(config)) => {
            assert_eq!(
                config.devnet.checkpoint_cap.map(CheckpointCap::get),
                Some(7)
            );
        }
        other => panic!("a prover's config, got {other:?}"),
    }
    // A flag the node does not know is the node's parser's to refuse.
    assert!(matches!(
        parse(&[&["prove"][..], &listen, &["--no-such-flag"]].concat()),
        Err(ProverCliError::Flag(_))
    ));
}

#[test]
fn a_mining_password_misplaced_on_the_command_line_is_never_shown() {
    // As the command, and as the value of a flag of the prover's own.
    for args in [
        &["--mining-password=hunter2", "prove"][..],
        &["prove", "--workers-listen", "--mining-password=hunter2"],
        &["work", "--prover", "--mining-password=hunter2"],
    ] {
        assert_eq!(
            parse_args(args.iter().map(OsString::from)).err(),
            Some(ProverCliError::Flag(CliError::MiningPasswordInline)),
            "{args:?}"
        );
    }
    // After a flag of the prover's own that takes a value, the flag is no value: the
    // password after it is not read as an argument, which an error would show.
    for (args, flag) in [
        (
            &["work", "--prover", "--mining-password", "hunter2"][..],
            "--prover",
        ),
        (
            &["prove", "--workers-listen", "--mining-password", "hunter2"],
            "--workers-listen",
        ),
        (
            &["prove", "--range-blocks", "--mining-password", "hunter2"],
            "--range-blocks",
        ),
    ] {
        let error = parse_args(args.iter().map(OsString::from)).unwrap_err();
        assert_eq!(
            error,
            ProverCliError::Flag(CliError::MissingValue {
                flag: flag.to_string()
            }),
            "{args:?}"
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
    // `work` takes no mining flag: it is refused by name before its value is read.
    let error =
        parse_args(["work", "--mining-password", "hunter2"].map(OsString::from)).unwrap_err();
    assert_eq!(
        error,
        ProverCliError::NotForWork("--mining-password".to_string())
    );
}

#[test]
fn test_a_prover_s_node_takes_no_node_s_port_unless_told_to() {
    let listen = |args: &[&str]| match parse(args) {
        Ok(ProverCommand::Prove(config)) => config.devnet.listen,
        other => panic!("a prover's config, got {other:?}"),
    };
    let prove = ["prove", "--workers-listen", "127.0.0.1:9700"];
    assert_eq!(listen(&prove), "127.0.0.1:0".parse().unwrap());
    assert_eq!(
        listen(&[&prove[..], &["--listen", "0.0.0.0:9000"]].concat()),
        "0.0.0.0:9000".parse().unwrap()
    );
}

#[test]
fn test_a_prover_s_node_serves_the_mining_calls_only_when_told_to() {
    // The port, and whether the node produces blocks for the calls it serves there.
    let mining_listen = |args: &[&str]| match parse(args) {
        Ok(ProverCommand::Prove(config)) => {
            assert!(
                !config.devnet.produce_blocks,
                "a prover's node produced blocks"
            );
            config.devnet.mining_rpc.map(|mining| mining.listen)
        }
        other => panic!("a prover's config, got {other:?}"),
    };
    let prove = ["prove", "--workers-listen", "127.0.0.1:9700"];
    // A data directory alone opens no port, where a `spq-devnet run` node would open
    // 127.0.0.1:9550 and take it from another node on the machine.
    assert_eq!(
        mining_listen(&[&prove[..], &["--data-dir", "/var/lib/spq"]].concat()),
        None
    );
    assert_eq!(mining_listen(&prove), None);
    // A mining flag is passed on to the node, which serves the port where it is told, and
    // still hands out no candidate.
    assert_eq!(
        mining_listen(
            &[
                &prove[..],
                &[
                    "--data-dir",
                    "/var/lib/spq",
                    "--mining-listen",
                    "127.0.0.1:9332"
                ]
            ]
            .concat()
        ),
        Some("127.0.0.1:9332".parse().unwrap())
    );
}

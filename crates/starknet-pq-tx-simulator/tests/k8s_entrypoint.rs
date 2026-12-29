//! The pod entrypoint (`deploy/k8s/entrypoint.sh`) builds command lines the binary accepts:
//! producer <i> is number i + 1, serves the API and dials the producers before it by name,
//! and the transaction simulator, a syncing node and the prover dial all of them. A proving
//! worker dials the prover alone. A producer serves the mining calls on localhost alone, and the
//! miner beside it in its pod is no node: it mines there with the producer's cookie and pays the
//! producer. Over several clusters (deploy/helm/starknet-l1) a producer and its miner are given
//! the producer's number and every node its peers. A pod joins the testnet unless its
//! environment says it is a development network's (`DEVNET=true`), whose settings it takes from
//! the node's defaults unless the environment names others. The node image alone
//! runs the node with the flags after its name, so every pod of that image starts the
//! entrypoint.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command as Process;
use std::time::Duration;

use starknet_pq_devnet::chain_params::{DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address};
use starknet_pq_devnet::cli::{CliError, Command, parse_args};
use starknet_pq_devnet::devnet_producer::{ApiListen, DevnetConfig};
use starknet_pq_devnet::mining_rpc_config::DEFAULT_MINING_LISTEN;
use starknet_pq_devnet::rpc_miner_config::{
    DEFAULT_MINING_RPC, RpcMinerCommand, RpcMinerConfig, RpcMinerCredential, parse_rpc_miner_args,
};
use starknet_pq_devnet::testnet_preset::{NetworkChoice, TESTNET_PARAMS};
use starknet_pq_discovery::AddressPolicy;
use starknet_pq_p2p::pruning::{PruneBatchError, PruneBatchTxs, min_prune_batch_txs};
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_producer::runner::DiscoveryOverrides;
use starknet_pq_proof_verifier::ProofFormat;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::TxSimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator_cli::parse_tx_simulator_args;

/// Runs the entrypoint with `env` on top of a network of three producers, with the network's
/// other settings the node's defaults, asking it to print
/// its command line: the words after the program name, or the error it printed. The program
/// must be `spq-devnet`.
fn entrypoint(env: &[(&str, &str)]) -> Result<Vec<String>, String> {
    let mut words = command_line(env)?.into_iter();
    assert_eq!(words.next().as_deref(), Some("spq-devnet"));
    Ok(words.collect())
}

/// The whole command line the entrypoint prints for `env`, the program included, or the error
/// it printed.
fn command_line(env: &[(&str, &str)]) -> Result<Vec<String>, String> {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/k8s/entrypoint.sh");
    let output = Process::new("bash")
        .arg(script)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs([("PRODUCERS", "3"), ("SPQ_PRINT_COMMAND", "1")])
        .envs(env.iter().copied())
        .output()
        .unwrap();
    if !output.status.success() {
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let line = String::from_utf8(output.stdout).unwrap();
    Ok(line.split_whitespace().map(str::to_string).collect())
}

/// The text of `name` under the repository's root.
fn repository_file(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// The text of `name` under `deploy/k8s`.
fn manifest(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/k8s")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// What the entrypoint starts for `env`, read by its program's own parser: a node of
/// `spq-devnet`, or the transaction simulator of `spq-tx-simulator`, which takes its flags
/// alone.
enum Started {
    Node(DevnetConfig),
    TxSimulator(TxSimulatorConfig),
}

fn started(env: &[(&str, &str)]) -> Started {
    let words = command_line(env).unwrap();
    let (program, args) = words.split_first().unwrap();
    let args = args.iter().map(Into::into);
    match program.as_str() {
        "spq-devnet" => match parse_args(args) {
            Ok(Command::Run(config)) => Started::Node(*config),
            other => panic!("{words:?} parsed as {other:?}"),
        },
        "spq-tx-simulator" => match parse_tx_simulator_args(args) {
            Ok(Command::Run(config)) => Started::TxSimulator(*config),
            other => panic!("{words:?} parsed as {other:?}"),
        },
        other => panic!("{other} is no node's program"),
    }
}

/// The configuration of the node the entrypoint starts for `env`: `spq-devnet`'s, or the
/// transaction simulator's own node.
fn parsed(env: &[(&str, &str)]) -> DevnetConfig {
    match started(env) {
        Started::Node(config) => config,
        Started::TxSimulator(config) => config.node,
    }
}

/// The simulator's own settings the entrypoint starts the transaction simulator with for `env`.
fn parsed_simulator(env: &[(&str, &str)]) -> SimulatorConfig {
    match started(env) {
        Started::TxSimulator(config) => config.simulator,
        Started::Node(_) => panic!("{env:?} starts no transaction simulator"),
    }
}

#[test]
fn a_producer_pod_mines_and_dials_the_producers_before_it() {
    let first = parsed(&[("ROLE", "producer"), ("POD_NAME", "producer-0")]);
    assert!(first.produce_blocks);
    assert!(first.peer_names.is_empty() && first.peers.is_empty());
    assert_eq!(first.listen, "0.0.0.0:9000".parse().unwrap());
    assert_eq!(first.data_dir, Some("/data".into()));
    // The testnet's.
    assert_eq!(first.params, TESTNET_PARAMS);
    assert_eq!(first.params.chain_id, ChainId::TESTNET);
    assert_eq!(first.params.difficulty, 36_000_000);
    assert!(first.relay_txs);
    assert_eq!(first.metrics_listen, Some("0.0.0.0:9464".parse().unwrap()));
    assert_eq!(
        first.api_listen,
        Some(ApiListen {
            address: "0.0.0.0:9545".parse().unwrap(),
            idle_timeout: Duration::from_secs(620)
        })
    );

    // None of the network's settings is on its command line.
    assert_eq!(
        entrypoint(&[("ROLE", "producer"), ("POD_NAME", "producer-1")]).unwrap(),
        [
            "run",
            "--data-dir",
            "/data",
            "--status-secs",
            "30",
            "--listen",
            "0.0.0.0:9000",
            "--metrics-listen",
            "0.0.0.0:9464",
            "--api-listen",
            "0.0.0.0:9545",
            "--api-idle-timeout-secs",
            "620",
            "--peer",
            "producer-0.producers:9000",
        ]
    );

    let third = parsed(&[("ROLE", "producer"), ("POD_NAME", "producer-2")]);
    assert_eq!(
        third.peer_names,
        vec!["producer-0.producers:9000", "producer-1.producers:9000"]
    );
    assert_eq!(third.params, first.params);
}

#[test]
fn the_tx_simulator_pod_dials_every_producer_and_splits_its_accounts() {
    // Its own binary, which takes the node's flags with no command word before them.
    let words = command_line(&[("ROLE", "tx-simulator")]).unwrap();
    assert_eq!(words[0], "spq-tx-simulator");
    assert!(words[1].starts_with("--"), "{words:?}");
    let env = [("ROLE", "tx-simulator"), ("TXS_PER_BLOCK", "2")];
    let (tx_simulator, simulator) = (parsed(&env), parsed_simulator(&env));
    assert!(!tx_simulator.produce_blocks);
    assert!(!tx_simulator.relay_txs && simulator.split_accounts);
    // Its pod is dialed and probed on the port of a node.
    assert_eq!(tx_simulator.listen, "0.0.0.0:9000".parse().unwrap());
    // Two payments per block of the default 20 seconds.
    assert_eq!(simulator.payment_interval, Duration::from_secs(10));
    assert_eq!(
        tx_simulator.peer_names,
        vec![
            "producer-0.producers:9000",
            "producer-1.producers:9000",
            "producer-2.producers:9000"
        ]
    );
    // The names follow the StatefulSet, the Service and the port.
    let renamed_env = [
        ("ROLE", "tx-simulator"),
        ("SPLIT_ACCOUNTS", "false"),
        ("PRODUCER_PREFIX", "bp"),
        ("PEER_DOMAIN", "bps.spq.svc.cluster.local"),
        ("PORT", "9100"),
    ];
    let renamed = parsed(&renamed_env);
    assert!(!parsed_simulator(&renamed_env).split_accounts);
    assert_eq!(renamed.peer_names[2], "bp-2.bps.spq.svc.cluster.local:9100");
    assert_eq!(renamed.listen, "0.0.0.0:9100".parse().unwrap());
}

#[test]
fn test_simulator_pods_isolate_their_keys_and_mount_live_settings() {
    let simulator = parsed_simulator(&[
        ("ROLE", "tx-simulator"),
        ("PRODUCER_NUMBER", "3"),
        ("POD_NAME", "simulator-2"),
        ("SIMULATOR_SETTINGS", "/load/settings.json"),
        ("TXS_PER_BLOCK", "ignored"),
    ]);
    assert_eq!(simulator.id, (3 << 16) | 2);
    assert_eq!(
        simulator.settings,
        Some(PathBuf::from("/load/settings.json"))
    );
    for (key, value) in [
        ("PRODUCER_NUMBER", "65536"),
        ("POD_NAME", "simulator-65536"),
        ("POD_NAME", "simulator-bad"),
    ] {
        let result = entrypoint(&[
            ("ROLE", "tx-simulator"),
            ("PRODUCERS", "65536"),
            ("PEERS", ""),
            (key, value),
        ]);
        assert_eq!(
            result.unwrap_err(),
            "invalid simulator cluster or pod ordinal\n"
        );
    }
}

#[test]
fn only_the_simulator_s_pod_is_given_the_source_key_file() {
    let source_key = ("SOURCE_KEY_FILE", "/keys/source-key");
    let simulator = parsed_simulator(&[("ROLE", "tx-simulator"), source_key]);
    assert_eq!(
        simulator.source_key_file,
        Some(PathBuf::from("/keys/source-key"))
    );
    // Unset and empty alike, the simulator keeps to the keys anyone can derive.
    for env in [
        &[("ROLE", "tx-simulator")][..],
        &[("ROLE", "tx-simulator"), ("SOURCE_KEY_FILE", "")],
    ] {
        assert_eq!(parsed_simulator(env).source_key_file, None);
    }
    for role in ["producer", "miner", "sync", "prover", "prover-worker"] {
        // A format for the prover and its worker, which need one, and so a producer that
        // keeps every body.
        let env = [
            ("ROLE", role),
            ("POD_NAME", "producer-0"),
            ("PROOFS", "standard"),
            ("RETENTION", "archive"),
        ];
        assert_eq!(
            command_line(&[&env[..], &[source_key]].concat()),
            command_line(&env),
            "{role}"
        );
        assert!(command_line(&env).is_ok(), "{role}");
    }
}

/// A producer serves the API, where API_PORT says; no other pod does, and there is no pod of its
/// own for it.
#[test]
fn a_producer_pod_serves_the_api_and_no_other_pod_does() {
    let moved = parsed(&[
        ("ROLE", "producer"),
        ("POD_NAME", "producer-2"),
        ("API_PORT", "8080"),
    ]);
    assert_eq!(
        moved.api_listen,
        Some(ApiListen {
            address: "0.0.0.0:8080".parse().unwrap(),
            idle_timeout: Duration::from_secs(620)
        })
    );
    // It relays the transactions it is sent, as every producer.
    assert!(moved.relay_txs);
    for role in [&[("ROLE", "tx-simulator")][..], &[("ROLE", "sync")]] {
        let mut env = role.to_vec();
        env.push(("API_PORT", "9545"));
        assert_eq!(parsed(&env).api_listen, None);
    }
    for role in [
        &[("ROLE", "prover"), ("PROOFS", "standard")][..],
        &[("ROLE", "prover-worker"), ("PROOFS", "standard")],
        &[("ROLE", "miner"), ("POD_NAME", "producer-0")],
    ] {
        let mut env = role.to_vec();
        env.push(("API_PORT", "9545"));
        let words = command_line(&env).unwrap();
        assert!(
            !words.iter().any(|word| word == "--api-listen"),
            "{words:?}"
        );
    }
    let api = entrypoint(&[("ROLE", "api")]);
    assert!(api.unwrap_err().contains("ROLE must be"));
}

#[test]
fn every_node_s_pod_serves_metrics_unless_the_port_is_zero() {
    let tx_simulator = parsed(&[("ROLE", "tx-simulator")]);
    assert_eq!(
        tx_simulator.metrics_listen,
        Some("0.0.0.0:9464".parse().unwrap())
    );
    let moved = parsed(&[("ROLE", "tx-simulator"), ("METRICS_PORT", "9500")]);
    assert_eq!(moved.metrics_listen, Some("0.0.0.0:9500".parse().unwrap()));
    for role in [
        &[("ROLE", "tx-simulator")][..],
        &[("ROLE", "producer"), ("POD_NAME", "producer-1")],
        &[("ROLE", "sync")],
    ] {
        let mut env = role.to_vec();
        env.push(("METRICS_PORT", "0"));
        assert_eq!(parsed(&env).metrics_listen, None);
    }
}

/// The manifests name the metrics port in four places that must agree with the entrypoint's
/// default: the shared configuration, and each pod's container port and scrape annotation. The
/// miner in a producer's pod answers on a port of its own, which the pod monitoring scrapes too.
#[test]
fn the_manifests_agree_on_the_metrics_port() {
    assert!(manifest("config.yaml").contains("\n  METRICS_PORT: \"9464\"\n"));
    for pods in [
        "producers.yaml",
        "tx-simulator.yaml",
        "prover/prover.yaml",
        "prover/syncer.yaml",
    ] {
        let pods = manifest(pods);
        assert!(pods.contains("            - name: metrics\n              containerPort: 9464\n"));
        assert!(pods.contains("        prometheus.io/port: \"9464\"\n"));
    }
    let producers = manifest("producers.yaml");
    assert!(
        producers.contains("            - name: METRICS_PORT\n              value: \"9465\"\n")
    );
    assert!(
        producers
            .contains("            - name: miner-metrics\n              containerPort: 9465\n")
    );
    let pod_monitoring = manifest("pod-monitoring.yaml");
    assert!(pod_monitoring.contains("    - port: metrics\n"));
    assert!(pod_monitoring.contains("    - port: miner-metrics\n"));
}

/// Each pod with a node (producers, transaction simulator, prover) keeps its chain on a
/// persistent volume and reads it back before it opens its port, so each has the same startup
/// probe: 15 minutes before the kubelet restarts it. A liveness probe alone would restart a pod
/// that is still reading a long chain. The syncer starts from an empty chain, with the same
/// probe.
#[test]
fn every_pod_has_fifteen_minutes_to_open_its_port() {
    let startup_probe = "          startupProbe:\n            tcpSocket:\n              port: p2p\n            periodSeconds: 10\n            failureThreshold: 90\n";
    for pods in [
        "producers.yaml",
        "tx-simulator.yaml",
        "prover/prover.yaml",
        "prover/syncer.yaml",
    ] {
        let text = manifest(pods);
        assert!(
            text.contains(startup_probe),
            "{pods} lacks the 15-minute startup probe on the p2p port, exactly as the others have it"
        );
        assert!(
            !text.contains("initialDelaySeconds"),
            "{pods} delays a probe where the startup probe should wait"
        );
    }
}

/// Once a pod is up, the kubelet probes its metrics port and not its P2P port: a node whose
/// inbound slots are full closes a peer's connection for each new one before it reads a byte
/// (design §1.4), and a probe's connection is one. The startup probe, which ends when the
/// port opens, is the only one on the P2P port, in the manifests and in the Helm chart.
#[test]
fn no_pod_is_probed_on_its_p2p_port_once_it_is_up() {
    let liveness_probe = "          livenessProbe:\n            tcpSocket:\n              port: metrics\n            periodSeconds: 30\n";
    for pods in [
        "producers.yaml",
        "tx-simulator.yaml",
        "prover/prover.yaml",
        "prover/syncer.yaml",
    ] {
        let text = manifest(pods);
        assert!(
            text.contains(liveness_probe),
            "{pods} lacks the liveness probe on the metrics port, exactly as the others have it"
        );
        assert_eq!(
            text.matches("tcpSocket:\n              port: p2p\n")
                .count(),
            1,
            "{pods}: probes on the p2p port"
        );
    }
    let chart_helpers = repository_file("deploy/helm/starknet-l1/templates/_helpers.tpl");
    assert!(
        chart_helpers
            .contains("livenessProbe:\n  tcpSocket:\n    port: metrics\n  periodSeconds: 30\n")
    );
    assert_eq!(
        chart_helpers.matches("tcpSocket:\n    port: p2p\n").count(),
        1
    );
}

/// The API port is named in the shared configuration, which the entrypoint reads, and in the
/// manifests, which do not read it: the producers' container port, and the load balancer's
/// health check. Each Service sends to the container port by its name, on the producers.
#[test]
fn the_manifests_agree_on_the_api_port() {
    assert!(manifest("config.yaml").contains("\n  API_PORT: \"9545\"\n"));
    let producers = manifest("producers.yaml");
    assert!(producers.contains("            - name: api\n              containerPort: 9545\n"));
    assert!(producers.contains("      port: 9545\n      targetPort: api\n"));
    assert!(producers.contains("              path: /health\n              port: api\n"));
    let ingress = manifest("api-ingress.yaml");
    assert!(ingress.contains("    requestPath: /health\n    port: 9545\n"));
    assert!(ingress.contains("      port: 9545\n      targetPort: api\n"));
    // The Ingress redirects HTTP to HTTPS through the FrontendConfig the same file defines.
    assert!(ingress.contains(
        "kind: FrontendConfig\nmetadata:\n  name: api\nspec:\n  redirectToHttps:\n    enabled: true\n"
    ));
    assert!(ingress.contains("    networking.gke.io/v1beta1.FrontendConfig: api\n"));
    // Every Service selects the producers: in producers.yaml the headless one and the `api` one,
    // and the Ingress's.
    assert_eq!(
        producers
            .matches("  selector:\n    app: spq-producer\n")
            .count(),
        2
    );
    assert!(ingress.contains("  selector:\n    app: spq-producer\n"));
}

/// A manifest that is not in the kustomization is not deployed, and a pod whose label is not
/// in the pod monitoring is not scraped.
#[test]
fn every_kind_of_pod_is_deployed_and_scraped() {
    let kustomization = manifest("kustomization.yaml");
    for (pods, roles, app) in [
        ("producers.yaml", &["producer", "miner"][..], "spq-producer"),
        ("tx-simulator.yaml", &["tx-simulator"], "spq-tx-simulator"),
    ] {
        assert!(kustomization.contains(&format!("\n  - {pods}\n")), "{pods}");
        let pods = manifest(pods);
        for role in roles {
            assert!(pods.contains(&format!(
                "            - name: ROLE\n              value: {role}\n"
            )));
        }
        assert!(pods.contains(&format!("        app: {app}\n")));
    }
    // The prover's, applied on their own.
    let prover_kustomization = manifest("prover/kustomization.yaml");
    for (pods, role, app) in [
        ("prover/prover.yaml", "prover", "spq-prover"),
        ("prover/prover.yaml", "prover-worker", "spq-prover-worker"),
        ("prover/syncer.yaml", "sync", "spq-syncer"),
    ] {
        let file = pods.trim_start_matches("prover/");
        assert!(
            prover_kustomization.contains(&format!("\n  - {file}\n")),
            "{pods}"
        );
        let pods = manifest(pods);
        assert!(pods.contains(&format!(
            "            - name: ROLE\n              value: {role}\n"
        )));
        assert!(pods.contains(&format!("        app: {app}\n")));
    }
    // Every pod with a node is scraped, the producers' with their miners; a proving worker
    // serves no metrics.
    assert!(
        manifest("pod-monitoring.yaml")
            .contains("        values: [spq-producer, spq-tx-simulator, spq-prover, spq-syncer]\n")
    );
}

#[test]
fn a_pod_without_devnet_joins_the_testnet() {
    for devnet in [&[][..], &[("DEVNET", "false")], &[("DEVNET", "")]] {
        for role in ["producer", "sync", "tx-simulator"] {
            let env = [&[("ROLE", role), ("POD_NAME", "producer-0")], devnet].concat();
            let node = parsed(&env);
            assert_eq!(node.network, NetworkChoice::Testnet, "{env:?}");
            assert_eq!(node.params, TESTNET_PARAMS, "{env:?}");
        }
    }
    let node = parsed(&[("ROLE", "sync"), ("DEVNET", "true")]);
    assert_eq!(node.network, NetworkChoice::Devnet);
    assert_eq!(node.params, DEVNET_PARAMS);
}

#[test]
fn a_chain_id_without_devnet_does_not_start() {
    let words = entrypoint(&[("ROLE", "sync"), ("CHAIN_ID", "DEV_7")]).unwrap();
    assert_eq!(
        parse_args(words.into_iter().map(Into::into)),
        Err(CliError::NeedsDevnet {
            flag: "--chain-id".to_string()
        })
    );
}

#[test]
fn a_devnet_value_other_than_true_or_false_is_refused() {
    let refused = entrypoint(&[("ROLE", "sync"), ("DEVNET", "1")]);
    assert_eq!(
        refused.unwrap_err(),
        "DEVNET must be true or false, got 1\n"
    );
}

#[test]
fn a_log_connections_value_other_than_true_or_false_is_refused() {
    let refused = entrypoint(&[("ROLE", "sync"), ("LOG_CONNECTIONS", "1")]);
    assert_eq!(
        refused.unwrap_err(),
        "LOG_CONNECTIONS must be true or false, got 1\n"
    );
}

#[test]
fn test_the_settings_of_discovery_reach_a_devnet_s_pods_and_are_the_node_s_own_when_unset() {
    let unset = parsed(&[
        ("ROLE", "producer"),
        ("POD_NAME", "producer-1"),
        ("DEVNET", "true"),
    ]);
    assert_eq!(unset.discovery, DiscoveryOverrides::default());
    assert!(!unset.log_connections);
    // A node of the testnet logs its connections too, when asked.
    let logging = parsed(&[
        ("ROLE", "producer"),
        ("POD_NAME", "producer-1"),
        ("LOG_CONNECTIONS", "true"),
    ]);
    assert!(logging.log_connections);
    assert_eq!(logging.network, NetworkChoice::Testnet);

    let settings = [
        ("DEVNET", "true"),
        ("ADDRESS_POLICY", "private"),
        ("ADDRESS_FORWARD_SECS", "2"),
        ("SELF_ANNOUNCEMENT_SECS", "60"),
        ("FEELER_SECS", "5"),
    ];
    let mut producer_env = vec![("ROLE", "producer"), ("POD_NAME", "producer-1")];
    producer_env.extend(settings);
    let mut tx_simulator_env = vec![("ROLE", "tx-simulator")];
    tx_simulator_env.extend(settings);
    for discovery in [
        parsed(&producer_env).discovery,
        parsed(&tx_simulator_env).discovery,
    ] {
        assert_eq!(discovery.address_policy, AddressPolicy::PrivateNetwork);
        assert_eq!(
            discovery.address_forward_interval,
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            discovery.self_announcement_interval,
            Some(Duration::from_secs(60))
        );
        assert_eq!(discovery.feeler_interval, Some(Duration::from_secs(5)));
    }
}

#[test]
fn test_the_network_s_block_interval_and_start_difficulty_reach_every_pod() {
    let settings = [
        ("DEVNET", "true"),
        ("CHAIN_ID", "DEV_7"),
        ("GENESIS_TIMESTAMP", "1800000000"),
        ("BLOCK_INTERVAL_SECS", "60"),
        ("DIFFICULTY", "5000"),
        ("MIN_PRICE", "7"),
        ("MAX_PRICE", "99"),
        ("PORT", "9100"),
        ("TXS_PER_BLOCK", "141"),
    ];
    let mut producer_env = vec![("ROLE", "producer"), ("POD_NAME", "producer-1")];
    producer_env.extend(settings);
    let mut tx_simulator_env = vec![("ROLE", "tx-simulator")];
    tx_simulator_env.extend(settings);
    let (producer, tx_simulator) = (parsed(&producer_env), parsed(&tx_simulator_env));
    // All are of the same network.
    assert_eq!(producer.params, tx_simulator.params);
    assert_eq!(producer.params.chain_id, ChainId::from_static("DEV_7"));
    assert_eq!(producer.params.genesis_timestamp, 1_800_000_000);
    assert_eq!(producer.params.block_interval_secs, 60);
    assert_eq!(producer.params.fee_params.min_price().0, 7);
    assert_eq!(producer.params.fee_params.max_price().0, 99);
    assert_eq!(producer.params.difficulty, 5000);
    assert_eq!(producer.listen, "0.0.0.0:9100".parse().unwrap());
    // A pod's difficulty is adjusted: the entrypoint has no way to fix it.
    assert_eq!(producer.params.difficulty_half_life_blocks, Some(60));
    // 141 payments per block of a minute.
    assert_eq!(
        parsed_simulator(&tx_simulator_env).payment_interval,
        Duration::from_millis(425)
    );

    // What is not set is the binary's default.
    let default_env = [("ROLE", "tx-simulator"), ("DIFFICULTY", "")];
    let default = parsed(&default_env);
    assert_eq!(default.params.block_interval_secs, 20);
    assert_eq!(default.params.difficulty, 36_000_000);
    assert_eq!(default.params.fee_params, TESTNET_PARAMS.fee_params);
    assert_eq!(
        parsed_simulator(&default_env).payment_interval,
        Duration::from_secs(4)
    );
}

/// `config.yaml` is the environment of every pod: with it the entrypoint starts the network
/// its comments describe.
#[test]
fn test_the_network_configuration_sets_twenty_seconds_per_block_without_the_simulator_load() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/k8s/config.yaml");
    let config = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    // The entries of `data`: two spaces, a name in capitals, a value.
    let entries: Vec<(&str, &str)> = config
        .lines()
        .filter_map(|line| line.strip_prefix("  ")?.split_once(": "))
        .filter(|(name, _)| {
            name.chars()
                .all(|character| character.is_ascii_uppercase() || character == '_')
        })
        .map(|(name, value)| (name, value.trim_matches('"')))
        .collect();
    let names: Vec<&str> = entries.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "DEVNET",
            "PRODUCERS",
            "STATUS_SECS",
            "METRICS_PORT",
            "API_PORT",
            "PROOFS",
            "RETENTION",
            "PROVER_WORKERS_PORT",
        ]
    );
    let mut tx_simulator_env = vec![("ROLE", "tx-simulator")];
    tx_simulator_env.extend(entries.iter().copied());
    let tx_simulator = parsed(&tx_simulator_env);
    assert_eq!(tx_simulator.network, NetworkChoice::Devnet);
    assert_eq!(tx_simulator.params.chain_id, ChainId::DEVNET);
    assert_eq!(tx_simulator.params.block_interval_secs, 20);
    assert_eq!(tx_simulator.params.difficulty_half_life_blocks, Some(60));
    assert_eq!(tx_simulator.params.difficulty, 36_000_000);
    assert_eq!(tx_simulator.params.fee_params, DEFAULT_FEE_PARAMS);
    assert_eq!(tx_simulator.api_listen, None);
    assert_eq!(tx_simulator.peer_names.len(), 3);
    assert_eq!(
        tx_simulator.metrics_listen,
        Some("0.0.0.0:9464".parse().unwrap())
    );
    // A miner takes the same file: of its entries it reads the number of producers and the
    // status interval.
    let mut miner_env = vec![("ROLE", "miner"), ("POD_NAME", "producer-2")];
    miner_env.extend(entries.iter().copied());
    let miner = parsed_miner(&miner_env);
    assert_eq!(miner.reward_address, reward_address(3));
    assert_eq!(miner.status_interval, Duration::from_secs(30));
    // So does a producer, which serves the API where the file says.
    let mut producer_env = vec![("ROLE", "producer"), ("POD_NAME", "producer-1")];
    producer_env.extend(entries.iter().copied());
    let producer = parsed(&producer_env);
    assert_eq!(producer.params, tx_simulator.params);
    assert_eq!(
        producer.api_listen,
        Some(ApiListen {
            address: "0.0.0.0:9545".parse().unwrap(),
            idle_timeout: Duration::from_secs(620)
        })
    );
    // Every node verifies proofs of the standard format, and drops the signatures they cover,
    // producer 0 too.
    let mut producer_0_env = vec![("ROLE", "producer"), ("POD_NAME", "producer-0")];
    producer_0_env.extend(entries.iter().copied());
    for node in [&tx_simulator, &producer, &parsed(&producer_0_env)] {
        assert_eq!(node.proof_format, Some(ProofFormat::Standard));
        assert!(node.replace_proven_signatures);
    }
    // The prover listens for its workers where the workers dial it.
    let mut prover_env = vec![("ROLE", "prover"), ("PROOFS", "standard")];
    prover_env.extend(entries.iter().copied());
    let prover = command_line(&prover_env).unwrap().join(" ");
    assert!(prover.contains("--workers-listen 0.0.0.0:9100"), "{prover}");
    let mut worker_env = vec![("ROLE", "prover-worker"), ("PROOFS", "standard")];
    worker_env.extend(entries.iter().copied());
    assert_eq!(
        command_line(&worker_env).unwrap(),
        ["spq-prover", "work", "--prover", "prover-0.provers:9100"]
    );
    assert!(manifest("prover/prover.yaml").contains("    - name: workers\n      port: 9100\n"));
    assert!(
        manifest("prover/prover.yaml")
            .contains("            - name: workers\n              containerPort: 9100\n")
    );
}

#[test]
fn a_pod_outside_the_network_is_refused() {
    let beyond = entrypoint(&[("ROLE", "producer"), ("POD_NAME", "producer-3")]);
    assert!(beyond.unwrap_err().contains("not one of the 3 producers"));
    let unnamed = entrypoint(&[("ROLE", "producer")]);
    assert!(unnamed.unwrap_err().contains("POD_NAME"));
    let other_role = entrypoint(&[("ROLE", "observer")]);
    assert!(other_role.unwrap_err().contains("ROLE must be"));
}

#[test]
fn a_sync_pod_follows_every_producer_and_serves_nothing() {
    let sync = parsed(&[("ROLE", "sync")]);
    assert_eq!(sync.api_listen, None);
    assert_eq!(
        sync.peer_names,
        vec![
            "producer-0.producers:9000",
            "producer-1.producers:9000",
            "producer-2.producers:9000"
        ]
    );
    assert_eq!(sync.data_dir, Some("/data".into()));
    assert_eq!(sync.metrics_listen, Some("0.0.0.0:9464".parse().unwrap()));
    // It produces for the miners that call it, as every node; no miner calls it.
    assert!(sync.produce_blocks);
    let producer = parsed(&[("ROLE", "producer"), ("POD_NAME", "producer-0")]);
    assert_eq!(sync.params, producer.params);
}

/// `PROOFS` is the format every node verifies, the same for all of them; a miner is no node
/// and takes none. A node with a verifier keeps every body: the producer by its `RETENTION`,
/// the others as archive nodes. With no `PROOFS` a node is pruned, and has no verifier.
#[test]
fn every_node_takes_the_network_s_proof_format() {
    let nodes = [
        &[
            ("ROLE", "producer"),
            ("POD_NAME", "producer-1"),
            ("RETENTION", "archive"),
        ][..],
        &[("ROLE", "tx-simulator")],
        &[("ROLE", "sync")],
    ];
    for (proofs, format) in [
        (Some("standard"), Some(ProofFormat::Standard)),
        (Some("none"), None),
        (None, None),
    ] {
        for node in nodes {
            let mut env = node.to_vec();
            if let Some(proofs) = proofs {
                env.push(("PROOFS", proofs));
            } else {
                env.retain(|(name, _)| *name != "RETENTION");
            }
            let config = parsed(&env);
            assert_eq!(config.proof_format, format, "{env:?}");
            let retention = match proofs {
                Some("standard") => Retention::archive(180),
                Some(_) if env.contains(&("RETENTION", "archive")) => Retention::archive(180),
                _ => Retention::pruned(180),
            };
            assert_eq!(config.retention, retention, "{env:?}");
        }
        // The miner's command line takes no proof flag, whatever the setting.
        let mut miner = vec![("ROLE", "miner"), ("POD_NAME", "producer-0")];
        if let Some(proofs) = proofs {
            miner.push(("PROOFS", proofs));
        }
        let words = miner_entrypoint(&miner);
        assert!(!words.iter().any(|word| word == "--no-proofs"), "{words:?}");
    }
    // A producer that keeps every body verifies the standard format with no `PROOFS`.
    let archive = parsed(&[
        ("ROLE", "producer"),
        ("POD_NAME", "producer-1"),
        ("RETENTION", "archive"),
    ]);
    assert_eq!(archive.proof_format, Some(ProofFormat::Standard));
    // A pruned producer has no verifier: beside a format the pod does not start.
    for retention in [None, Some("pruned")] {
        let mut env = vec![
            ("ROLE", "producer"),
            ("POD_NAME", "producer-1"),
            ("PROOFS", "standard"),
        ];
        env.extend(retention.map(|retention| ("RETENTION", retention)));
        assert!(
            entrypoint(&env)
                .unwrap_err()
                .contains("PROOFS=standard: a pruned producer has no proof verifier"),
            "{env:?}"
        );
    }
    // The test format is for tests alone: no pod takes it.
    for other in ["fast", "insecure-test"] {
        let refused = entrypoint(&[("ROLE", "sync"), ("PROOFS", other)]);
        assert_eq!(
            refused.unwrap_err().trim_end(),
            format!("PROOFS must be standard or none, got {other}")
        );
    }
}

/// Every node with a verifier drops the signatures the proven chain covers unless
/// `REPLACE_SIGNATURES` is false. The miner and the prover take no such flag.
#[test]
fn every_node_drops_signatures_unless_told_to_keep_them() {
    for (setting, replaces) in [(None, true), (Some("false"), false), (Some("true"), true)] {
        let with = |env: &[(&'static str, &'static str)]| {
            let mut env = env.to_vec();
            env.extend([("PROOFS", "standard"), ("RETENTION", "archive")]);
            env.extend(setting.map(|setting| ("REPLACE_SIGNATURES", setting)));
            env
        };
        for node in [
            &[("ROLE", "producer"), ("POD_NAME", "producer-0")][..],
            &[("ROLE", "producer"), ("POD_NAME", "producer-1")],
            &[("ROLE", "producer"), ("POD_NAME", "producer-2")],
            &[("ROLE", "tx-simulator")],
            &[("ROLE", "sync")],
        ] {
            assert_eq!(
                parsed(&with(node)).replace_proven_signatures,
                replaces,
                "{node:?}"
            );
        }
        for no_such_flag in [
            &[("ROLE", "prover"), ("PROOFS", "standard")][..],
            &[("ROLE", "miner"), ("POD_NAME", "producer-0")],
        ] {
            let words = command_line(&with(no_such_flag)).unwrap();
            assert!(
                !words.iter().any(|word| word == "--keep-signatures"),
                "{words:?}"
            );
        }
    }
    // With no proofs there is nothing to replace: the setting is left out, and the node
    // starts.
    for node in [
        &[("ROLE", "producer"), ("POD_NAME", "producer-1")][..],
        &[("ROLE", "tx-simulator")],
        &[("ROLE", "sync")],
    ] {
        let mut env = node.to_vec();
        env.extend([("PROOFS", "none"), ("REPLACE_SIGNATURES", "true")]);
        let config = parsed(&env);
        assert_eq!(config.proof_format, None, "{env:?}");
        assert!(!config.replace_proven_signatures, "{env:?}");
    }
    let other = entrypoint(&[("ROLE", "sync"), ("REPLACE_SIGNATURES", "yes")]);
    assert!(
        other
            .unwrap_err()
            .contains("REPLACE_SIGNATURES must be true or false, got yes")
    );
}

/// `RETENTION`, `FINALITY_DEPTH` and `PRUNE_BATCH_TXS` are the producer's node's `--pruned`,
/// `--archive` or `--full-archive`, `--finality-depth` and `--prune-batch-txs`. Unset or empty
/// they give no flag.
#[test]
fn a_producer_pod_keeps_and_prunes_what_its_environment_says() {
    let producer = |env: &[(&'static str, &'static str)]| {
        let mut with_role = vec![("ROLE", "producer"), ("POD_NAME", "producer-1")];
        with_role.extend_from_slice(env);
        with_role
    };
    let retention_words = |env: &[(&'static str, &'static str)]| -> Vec<String> {
        entrypoint(&producer(env))
            .unwrap()
            .into_iter()
            .filter(|word| {
                [
                    "--pruned",
                    "--archive",
                    "--full-archive",
                    "--finality-depth",
                    "--prune-batch-txs",
                ]
                .contains(&word.as_str())
            })
            .collect()
    };
    for unset in [
        &[][..],
        &[
            ("RETENTION", ""),
            ("FINALITY_DEPTH", ""),
            ("PRUNE_BATCH_TXS", ""),
        ],
    ] {
        assert_eq!(retention_words(unset), Vec::<String>::new());
        let config = parsed(&producer(unset));
        // A node is pruned by default.
        assert_eq!(config.retention, Retention::pruned(180));
        assert_eq!(config.prune_batch_txs, PruneBatchTxs::DEFAULT);
    }

    // A node that deletes bodies has no verifier, with the network's proofs off or unset.
    for proofs in [&[][..], &[("PROOFS", "none")]] {
        let mut env = vec![("RETENTION", "pruned")];
        env.extend(proofs);
        let pruned = parsed(&producer(&env));
        assert_eq!(pruned.retention, Retention::pruned(180));
        assert_eq!(pruned.proof_format, None);
    }
    let archive = parsed(&producer(&[
        ("RETENTION", "archive"),
        ("FINALITY_DEPTH", "12"),
    ]));
    assert_eq!(archive.retention, Retention::archive(12));
    let full_archive = parsed(&producer(&[("RETENTION", "full-archive")]));
    assert_eq!(full_archive.retention, Retention::full_archive());

    let pruned_sooner = parsed(&producer(&[
        ("RETENTION", "pruned"),
        ("PROOFS", "none"),
        ("FINALITY_DEPTH", "3"),
    ]));
    assert_eq!(pruned_sooner.retention, Retention::pruned(3));
    assert_eq!(pruned_sooner.prune_batch_txs, PruneBatchTxs::DEFAULT);

    let larger_batches = parsed(&producer(&[
        ("RETENTION", "pruned"),
        ("PROOFS", "none"),
        ("PRUNE_BATCH_TXS", "1000"),
    ]));
    assert_eq!(larger_batches.retention, Retention::pruned(180));
    assert_eq!(larger_batches.prune_batch_txs.get(), 1_000);

    // The node itself refuses a batch of fewer transactions than the testnet's full blocks add each second.
    let words = entrypoint(&producer(&[("PRUNE_BATCH_TXS", "1")])).unwrap();
    assert_eq!(
        parse_args(words.iter().map(Into::into)),
        Err(CliError::PruneBatch(PruneBatchError {
            num_txs: 1,
            min: min_prune_batch_txs(
                TESTNET_PARAMS.max_txs_per_block,
                TESTNET_PARAMS.block_interval_secs
            ),
        }))
    );
}

#[test]
fn a_retention_setting_the_node_would_not_take_stops_the_producer_pod() {
    for (variable, value, message) in [
        (
            "RETENTION",
            "light",
            "RETENTION must be pruned, archive or full-archive, got light",
        ),
        (
            "RETENTION",
            "--pruned",
            "RETENTION must be pruned, archive or full-archive, got --pruned",
        ),
        (
            "FINALITY_DEPTH",
            "0",
            "FINALITY_DEPTH must be a number of blocks, 1 or more, got 0",
        ),
        (
            "FINALITY_DEPTH",
            "ten",
            "FINALITY_DEPTH must be a number of blocks, 1 or more, got ten",
        ),
        (
            "PRUNE_BATCH_TXS",
            "0",
            "PRUNE_BATCH_TXS must be a number of transactions, 1 or more, got 0",
        ),
        (
            "PRUNE_BATCH_TXS",
            "all",
            "PRUNE_BATCH_TXS must be a number of transactions, 1 or more, got all",
        ),
    ] {
        let refused = entrypoint(&[
            ("ROLE", "producer"),
            ("POD_NAME", "producer-0"),
            (variable, value),
        ]);
        assert_eq!(refused.unwrap_err().trim_end(), message);
    }
}

/// The settings are the producer's alone: the other roles, which may read them from the
/// shared configuration, start as without them.
#[test]
fn no_pod_but_a_producer_s_reads_the_retention_settings() {
    let settings = [
        ("RETENTION", "light"),
        ("PRUNE_BATCH_TXS", "0"),
        ("FINALITY_DEPTH", "0"),
    ];
    for role in [
        &[("ROLE", "tx-simulator")][..],
        &[("ROLE", "sync")],
        &[("ROLE", "prover"), ("PROOFS", "standard")],
        &[("ROLE", "prover-worker"), ("PROOFS", "standard")],
        &[("ROLE", "miner"), ("POD_NAME", "producer-0")],
    ] {
        let mut with_settings = role.to_vec();
        with_settings.extend_from_slice(&settings);
        assert_eq!(
            command_line(&with_settings).unwrap(),
            command_line(role).unwrap(),
            "{role:?}"
        );
    }
}

/// The prover runs `spq-prover prove`: its own flags, then those of the devnet node it is,
/// which `spq-devnet run` takes.
#[test]
fn the_prover_pod_proves_with_workers_and_dials_every_producer() {
    let words = command_line(&[("ROLE", "prover"), ("PROOFS", "standard")]).unwrap();
    assert_eq!(&words[..2], ["spq-prover", "prove"]);
    let at = words
        .iter()
        .position(|word| word == "--workers-listen")
        .unwrap();
    assert_eq!(words[at + 1], "0.0.0.0:9100");
    // Without its own flags, the rest is a devnet node that follows the chain.
    let mut node_words = vec!["run".to_string()];
    node_words.extend(words[2..at].iter().chain(&words[at + 2..]).cloned());
    let node = match parse_args(node_words.iter().map(Into::into)) {
        Ok(Command::Run(config)) => *config,
        other => panic!("{node_words:?} parsed as {other:?}"),
    };
    assert_eq!(
        node.peer_names,
        vec![
            "producer-0.producers:9000",
            "producer-1.producers:9000",
            "producer-2.producers:9000"
        ]
    );
    assert_eq!(node.data_dir, Some("/data".into()));
    // Its pod is dialed and probed on the port of a node.
    assert_eq!(node.listen, "0.0.0.0:9000".parse().unwrap());
    let producer = parsed(&[("ROLE", "producer"), ("POD_NAME", "producer-0")]);
    assert_eq!(node.params, producer.params);

    // The range flags come from the environment, only when set.
    let set = command_line(&[
        ("ROLE", "prover"),
        ("PROOFS", "standard"),
        ("PROVER_WORKERS_PORT", "9200"),
        ("RANGE_SIGNATURES", "48"),
        ("RANGE_BLOCKS", "60"),
        ("RANGE_DEPTH", "3"),
        ("RANGES_IN_FLIGHT", "8"),
        ("REORG_DEPTH", "50"),
    ])
    .unwrap()
    .join(" ");
    for flags in [
        "--workers-listen 0.0.0.0:9200",
        "--range-signatures 48",
        "--range-blocks 60",
        "--range-depth 3",
        "--ranges-in-flight 8",
        "--reorg-depth 50",
    ] {
        assert!(set.contains(flags), "{flags} in {set}");
    }
    assert!(
        !words
            .iter()
            .any(|word| word.starts_with("--range") || word == "--reorg-depth")
    );
    // With no format, or none named, the nodes verify no proof: the prover does not start.
    for no_format in [&[][..], &[("PROOFS", "")], &[("PROOFS", "none")]] {
        let refused = command_line(&[&[("ROLE", "prover")][..], no_format].concat());
        assert!(
            refused.unwrap_err().contains("a prover makes proofs"),
            "{no_format:?}"
        );
    }
}

#[test]
fn a_proving_worker_pod_dials_the_prover_alone() {
    assert_eq!(
        // The network's settings, which every pod reads, are not the worker's.
        command_line(&[
            ("ROLE", "prover-worker"),
            ("PROOFS", "standard"),
            ("DEVNET", "true")
        ])
        .unwrap(),
        ["spq-prover", "work", "--prover", "prover-0.provers:9100"]
    );
    assert_eq!(
        command_line(&[
            ("ROLE", "prover-worker"),
            ("PROOFS", "standard"),
            ("PROVER_WORKERS_PORT", "9200"),
        ])
        .unwrap(),
        ["spq-prover", "work", "--prover", "prover-0.provers:9200"]
    );
    for no_format in [&[][..], &[("PROOFS", "")], &[("PROOFS", "none")]] {
        let refused = command_line(&[&[("ROLE", "prover-worker")][..], no_format].concat());
        assert!(
            refused
                .unwrap_err()
                .contains("a prover-worker makes proofs"),
            "{no_format:?}"
        );
    }
}

/// An address a miner is told to pay in place of its producer's: 1000, in 64 hex digits.
const OTHER_REWARD_ADDRESS: &str =
    "00000000000000000000000000000000000000000000000000000000000003e8";

/// The words after the program name of the entrypoint's command line for `env`, whose program
/// must be `spq-miner`.
fn miner_entrypoint(env: &[(&str, &str)]) -> Vec<String> {
    let mut words = command_line(env).unwrap().into_iter();
    assert_eq!(words.next().as_deref(), Some("spq-miner"));
    words.collect()
}

/// The miner that the entrypoint's command line for `env` runs.
fn parsed_miner(env: &[(&str, &str)]) -> RpcMinerConfig {
    let words = miner_entrypoint(env);
    let args: Vec<_> = words.iter().map(Into::into).collect();
    match parse_rpc_miner_args(&args) {
        Ok(RpcMinerCommand::Run(config)) => *config,
        Ok(RpcMinerCommand::Help) => panic!("{words:?} asks for the usage"),
        Err(error) => panic!("{words:?} is refused: {error}"),
    }
}

/// Every producer serves the mining calls on localhost alone, behind the cookie it writes to its
/// data directory, for the miner in its pod; what the environment says of a port or of who may
/// call opens nothing to the cluster. A syncing node, which has a data directory too, serves them
/// the same way.
#[test]
fn a_producer_pod_serves_the_mining_calls_on_localhost_alone() {
    for env in [
        &[("ROLE", "producer"), ("POD_NAME", "producer-1")][..],
        &[
            ("ROLE", "producer"),
            ("POD_NAME", "producer-1"),
            ("MINING_PORT", "9550"),
            ("MINING_AUTH", "miner:0f1e2d3c$00112233"),
        ],
        &[("ROLE", "sync")],
    ] {
        let node = parsed(env);
        let mining_rpc = node.mining_rpc.unwrap();
        assert_eq!(mining_rpc.listen, DEFAULT_MINING_LISTEN, "{env:?}");
        assert!(mining_rpc.auth, "{env:?}");
        assert!(mining_rpc.salted_hashes.is_empty(), "{env:?}");
        assert!(mining_rpc.user_password.is_none(), "{env:?}");
        // The cookie goes to the data directory, where the miner reads it.
        assert_eq!(mining_rpc.cookie_file, None, "{env:?}");
        assert_eq!(node.data_dir, Some("/data".into()), "{env:?}");
    }
    // The transaction simulator serves none.
    assert!(parsed(&[("ROLE", "tx-simulator")]).mining_rpc.is_none());
}

#[test]
fn a_miner_container_mines_on_the_producer_of_its_pod_for_that_producer() {
    let env = [
        ("ROLE", "miner"),
        ("POD_NAME", "producer-0"),
        ("DEVNET", "true"),
    ];
    // `spq-miner` takes its flags alone, with no command word before them.
    let words = miner_entrypoint(&env);
    assert!(words[0].starts_with("--"), "{words:?}");
    // None of these flags of a node: the miner's parser takes none of them and would refuse
    // the line. It takes `--metrics-listen`, checked below. Nor the mining calls' URL: the
    // producer serves them where the miner looks by default.
    for flag in [
        "--listen",
        "--devnet",
        "--chain-id",
        "--data-dir",
        "--peer",
        "--mining-rpc",
    ] {
        assert!(!words.contains(&flag.to_string()), "{words:?}");
    }
    let first = parsed_miner(&env);
    assert_eq!(
        format!(
            "http://{}{}",
            first.endpoint.host_and_port(),
            first.endpoint.path()
        ),
        DEFAULT_MINING_RPC
    );
    // The cookie the producer writes to the data directory the two share.
    assert!(
        matches!(&first.credential, RpcMinerCredential::CookieFile(path)
            if path == &PathBuf::from("/data/.cookie")),
        "{:?}",
        first.credential
    );
    // The first producer's reward address: its blocks are that producer's own.
    assert_eq!(first.reward_address, reward_address(1));
    assert_eq!(first.num_threads.map(u16::from), Some(1));
    assert_eq!(first.status_interval, Duration::from_secs(30));
    assert_eq!(first.run_for, None);
    // Its metrics on METRICS_PORT, which its pod sets apart from the producer's, or none with
    // that port at 0.
    assert_eq!(first.metrics_listen, Some("0.0.0.0:9464".parse().unwrap()));
    let moved = parsed_miner(&[
        ("ROLE", "miner"),
        ("POD_NAME", "producer-0"),
        ("METRICS_PORT", "9465"),
    ]);
    assert_eq!(moved.metrics_listen, Some("0.0.0.0:9465".parse().unwrap()));
    let without = parsed_miner(&[
        ("ROLE", "miner"),
        ("POD_NAME", "producer-0"),
        ("METRICS_PORT", "0"),
    ]);
    assert_eq!(without.metrics_listen, None);

    // Each pays the producer of its pod.
    for (pod, producer_id) in [("producer-1", 2), ("producer-2", 3)] {
        let miner = parsed_miner(&[("ROLE", "miner"), ("POD_NAME", pod)]);
        assert_eq!(miner.reward_address, reward_address(producer_id), "{pod}");
    }

    let tuned = parsed_miner(&[
        ("ROLE", "miner"),
        ("POD_NAME", "producer-1"),
        ("REWARD_ADDRESS", OTHER_REWARD_ADDRESS),
        ("DATA_DIR", "/var/lib/spq"),
        ("MINER_THREADS", "4"),
        ("STATUS_SECS", "5"),
    ]);
    assert_eq!(tuned.reward_address, reward_address(1000));
    assert!(
        matches!(&tuned.credential, RpcMinerCredential::CookieFile(path)
            if path == &PathBuf::from("/var/lib/spq/.cookie")),
        "{:?}",
        tuned.credential
    );
    assert_eq!(tuned.num_threads.map(u16::from), Some(4));
    assert_eq!(tuned.status_interval, Duration::from_secs(5));
    let cookie_given = parsed_miner(&[
        ("ROLE", "miner"),
        ("POD_NAME", "producer-1"),
        ("MINING_COOKIE_FILE", "/run/spq/cookie"),
    ]);
    assert!(
        matches!(&cookie_given.credential, RpcMinerCredential::CookieFile(path)
            if path == &PathBuf::from("/run/spq/cookie")),
        "{:?}",
        cookie_given.credential
    );

    // Without a pod of a producer it does not start, as a producer would not.
    let unnamed = entrypoint(&[("ROLE", "miner")]);
    assert!(unnamed.unwrap_err().contains("POD_NAME"));
    let beyond = entrypoint(&[("ROLE", "miner"), ("POD_NAME", "producer-3")]);
    assert!(beyond.unwrap_err().contains("not one of the 3 producers"));
}

/// The miner is a container of the producers' pod, which mounts the producer's volume
/// read-only for the cookie, as the same user; nothing opens the mining calls to the cluster,
/// and no Secret holds a credential for them.
#[test]
fn the_miner_runs_beside_each_producer_on_its_cookie() {
    let producers = manifest("producers.yaml");
    assert!(producers.contains(
        "        - name: miner\n          image: spq-devnet-tools\n          env:\n            \
         - name: ROLE\n              value: miner\n"
    ));
    assert!(producers.contains(
        "            - name: data\n              mountPath: /data\n              readOnly: true\n"
    ));
    // The cookie is readable by its owner alone: both containers run as the pod's user.
    assert_eq!(producers.matches("runAsUser").count(), 1);
    assert!(producers.contains("        runAsUser: 10001\n"));
    // Each miner pays its producer.
    assert!(!producers.contains("\n            - name: REWARD_ADDRESS\n"));
    for name in [
        "producers.yaml",
        "config.yaml",
        "README.md",
        "devnet-steps.sh",
    ] {
        let text = manifest(name);
        assert!(!text.contains("name: mining\n"), "{name}");
        assert!(!text.contains("MINING_PORT"), "{name}");
        assert!(!text.contains("MINING_AUTH"), "{name}");
    }
}

/// A network over several clusters (deploy/helm/starknet-l1): each producer's number is
/// given, not taken from its pod's ordinal, and its pod's name is not needed.
#[test]
fn a_producer_pod_given_its_number_takes_its_place_whatever_its_pod() {
    // Without PEERS it dials the producers before its number by name, as one of the
    // StatefulSet.
    for (number, num_before) in [("1", 0), ("2", 1), ("3", 2)] {
        let before: Vec<String> = (0..num_before)
            .map(|ordinal| format!("producer-{ordinal}.producers:9000"))
            .collect();
        let producer = parsed(&[
            ("ROLE", "producer"),
            ("POD_NAME", "producer-0"),
            ("PRODUCER_NUMBER", number),
        ]);
        assert_eq!(producer.peer_names, before, "{number}");
        let unnamed = parsed(&[("ROLE", "producer"), ("PRODUCER_NUMBER", number)]);
        assert_eq!(unnamed.peer_names, before, "{number}");
    }
    // Every producer with a verifier drops its signatures, whatever its number.
    for number in ["1", "2", "3"] {
        let producer = parsed(&[
            ("ROLE", "producer"),
            ("POD_NAME", "producer-0"),
            ("PRODUCER_NUMBER", number),
            ("PROOFS", "standard"),
            ("RETENTION", "archive"),
        ]);
        assert!(producer.replace_proven_signatures, "{number}");
    }
}

#[test]
fn a_producer_number_outside_the_network_is_refused() {
    for number in [
        "0",
        "4",
        "-1",
        "abc",
        "1.5",
        "01",
        " 2",
        "99999999999999999999",
    ] {
        let refused = entrypoint(&[("ROLE", "producer"), ("PRODUCER_NUMBER", number)]);
        assert_eq!(
            refused.unwrap_err(),
            format!("PRODUCER_NUMBER must be one of the 3 producers, 1 to 3, got {number}\n"),
            "{number:?}"
        );
    }
    // Its miner is refused the same, rather than mining on a producer that does not exist.
    let miner = entrypoint(&[("ROLE", "miner"), ("PRODUCER_NUMBER", "4")]);
    assert_eq!(
        miner.unwrap_err(),
        "PRODUCER_NUMBER must be one of the 3 producers, 1 to 3, got 4\n"
    );
}

/// PEERS names every node's peers, addresses or names, in place of the producers' names.
#[test]
fn every_node_dials_exactly_the_peers_given() {
    let peers = "203.0.113.11:9000 203.0.113.12:9000 producer-0.local-producers:9000";
    let addresses: Vec<SocketAddr> = vec![
        "203.0.113.11:9000".parse().unwrap(),
        "203.0.113.12:9000".parse().unwrap(),
    ];
    for node in [
        &[("ROLE", "producer"), ("PRODUCER_NUMBER", "2")][..],
        &[("ROLE", "producer"), ("POD_NAME", "producer-2")],
        &[("ROLE", "tx-simulator")],
        &[("ROLE", "sync")],
    ] {
        let mut env = node.to_vec();
        env.push(("PEERS", peers));
        let config = parsed(&env);
        assert_eq!(config.peers, addresses, "{node:?}");
        assert_eq!(
            config.peer_names,
            vec!["producer-0.local-producers:9000"],
            "{node:?}"
        );
    }
    // The prover is a node too; its line is `spq-prover prove`'s.
    let words =
        command_line(&[("ROLE", "prover"), ("PROOFS", "standard"), ("PEERS", peers)]).unwrap();
    let dialed: Vec<&str> = words
        .windows(2)
        .filter(|pair| pair[0] == "--peer")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(
        dialed,
        vec![
            "203.0.113.11:9000",
            "203.0.113.12:9000",
            "producer-0.local-producers:9000"
        ]
    );
    // A proving worker and a miner are no nodes: they dial no peer.
    for not_a_node in [
        &[("ROLE", "prover-worker"), ("PROOFS", "standard")][..],
        &[("ROLE", "miner"), ("POD_NAME", "producer-0")],
    ] {
        let mut env = not_a_node.to_vec();
        env.push(("PEERS", peers));
        let words = command_line(&env).unwrap();
        assert!(!words.iter().any(|word| word == "--peer"), "{words:?}");
    }
    // Set to nothing, none: a producer alone in its network dials no name of a StatefulSet
    // it is not part of.
    for node in [
        &[("ROLE", "producer"), ("PRODUCER_NUMBER", "3")][..],
        &[("ROLE", "sync")],
    ] {
        for nothing in ["", " "] {
            let mut env = node.to_vec();
            env.push(("PEERS", nothing));
            let alone = parsed(&env);
            assert!(
                alone.peers.is_empty() && alone.peer_names.is_empty(),
                "{env:?}"
            );
        }
    }
}

#[test]
fn a_peer_that_is_not_host_and_port_is_refused() {
    for peer in ["203.0.113.11", "host:", ":9000", "host:port", "a:1:2"] {
        let refused = entrypoint(&[("ROLE", "sync"), ("PEERS", peer)]);
        assert_eq!(
            refused.unwrap_err(),
            format!("PEERS must be host:port or IPv4:port separated by spaces, got {peer}\n"),
            "{peer:?}"
        );
    }
    // A peer on a later line is dialed, and a bad one there is refused too.
    let config = parsed(&[
        ("ROLE", "sync"),
        ("PEERS", "203.0.113.11:9000\n203.0.113.12:9000"),
    ]);
    assert_eq!(
        config.peers,
        vec![
            "203.0.113.11:9000".parse::<SocketAddr>().unwrap(),
            "203.0.113.12:9000".parse().unwrap(),
        ]
    );
    let refused = entrypoint(&[("ROLE", "sync"), ("PEERS", "203.0.113.11:9000\nhost:")]);
    assert_eq!(
        refused.unwrap_err(),
        "PEERS must be host:port or IPv4:port separated by spaces, got host:\n"
    );
}

/// A miner given its producer's number pays that producer, whatever its pod is called.
#[test]
fn a_miner_given_its_producer_s_number_pays_that_producer() {
    let miner = parsed_miner(&[
        ("ROLE", "miner"),
        ("POD_NAME", "spq-producer-0"),
        ("PRODUCER_NUMBER", "2"),
    ]);
    assert_eq!(miner.reward_address, reward_address(2));
    let unnamed = parsed_miner(&[("ROLE", "miner"), ("PRODUCER_NUMBER", "3")]);
    assert_eq!(unnamed.reward_address, reward_address(3));
    // A given reward address wins.
    let paid = parsed_miner(&[
        ("ROLE", "miner"),
        ("PRODUCER_NUMBER", "3"),
        ("REWARD_ADDRESS", OTHER_REWARD_ADDRESS),
    ]);
    assert_eq!(paid.reward_address, reward_address(1000));
}

/// The node image's command line: the root Dockerfile's last `ENTRYPOINT`, that of the
/// `node` stage, which a build that names no target makes.
fn node_image_entrypoint() -> Vec<String> {
    let dockerfile = repository_file("Dockerfile");
    let (_, node_stage) = dockerfile.rsplit_once("\nFROM ").unwrap();
    assert!(node_stage.starts_with("runtime AS node\n"), "{node_stage}");
    let line = node_stage
        .lines()
        .find_map(|line| line.strip_prefix("ENTRYPOINT "))
        .unwrap();
    serde_json::from_str(line).unwrap()
}

/// `docker run <image> --peer <host>:9000` runs the node on the image's volume with the
/// flags after the image's name added, and a later `--data-dir` moves the chain.
#[test]
fn the_node_image_runs_the_node_with_the_flags_after_its_name() {
    let entrypoint = node_image_entrypoint();
    let (program, defaults) = entrypoint.split_first().unwrap();
    assert_eq!(program, "/usr/local/bin/spq-devnet");
    let run = |extra: &[&str]| {
        let args = defaults
            .iter()
            .map(String::as_str)
            .chain(extra.iter().copied());
        match parse_args(args.map(Into::into)) {
            Ok(Command::Run(config)) => *config,
            other => panic!("{entrypoint:?} {extra:?} parsed as {other:?}"),
        }
    };
    let bare = run(&[]);
    assert_eq!(bare.data_dir, Some(PathBuf::from("/data")));
    assert_eq!(bare.peer_names, Vec::<String>::new());
    let peered = run(&["--peer", "node.example:9000"]);
    assert_eq!(peered.data_dir, Some(PathBuf::from("/data")));
    assert_eq!(peered.peer_names, ["node.example:9000"]);
    let moved = run(&["--data-dir", "/elsewhere"]);
    assert_eq!(moved.data_dir, Some(PathBuf::from("/elsewhere")));
}

/// Every container of the node image, in `deploy/k8s` and in the Helm chart, starts the
/// entrypoint, which reads the pod's environment: the image alone would start a bare node
/// with no peers. The containers of the devnet tools' and the prover's images, the miner
/// beside a producer among them, keep the entrypoint their image has.
#[test]
fn every_pod_of_the_node_image_starts_the_entrypoint() {
    let command = "command: [\"/usr/local/bin/spq-entrypoint\"]";
    let chart = "deploy/helm/starknet-l1/templates/";
    let node_images = [
        ("deploy/k8s/producers.yaml", "image: spq-devnet\n"),
        ("deploy/k8s/prover/syncer.yaml", "image: spq-devnet\n"),
        (&format!("{chart}producer.yaml"), ".Values.images.producer "),
        (&format!("{chart}prover.yaml"), ".Values.images.producer "),
    ];
    for (file, image) in node_images {
        let text = repository_file(file);
        let containers: Vec<&str> = text.split("\n        - name: ").skip(1).collect();
        let (of_the_image, of_other_images): (Vec<&str>, Vec<&str>) = containers
            .iter()
            .partition(|container| container.contains(image));
        assert_eq!(of_the_image.len(), 1, "{file}: containers of {image:?}");
        for container in of_the_image {
            assert!(container.contains(command), "{file}: {container}");
        }
        for container in of_other_images {
            assert!(!container.contains("command:"), "{file}: {container}");
        }
    }
    for file in [
        "deploy/k8s/tx-simulator.yaml",
        "deploy/k8s/prover/prover.yaml",
        "deploy/helm/starknet-l1/templates/simulator.yaml",
    ] {
        assert!(!repository_file(file).contains("command:"), "{file}");
    }
}

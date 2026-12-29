use std::ffi::OsString;

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_pow::work::Work;

use super::{SeederCliError, SeederCommand, parse_seeder_args};
use crate::seeder::SeederConfig;

fn parse(line: &str) -> Result<SeederCommand, SeederCliError> {
    parse_seeder_args(line.split_whitespace().map(OsString::from))
}

fn config(line: &str) -> SeederConfig {
    match parse(line).unwrap() {
        SeederCommand::Run(config) => *config,
        SeederCommand::Help => panic!("{line} asks for help"),
    }
}

#[test]
fn a_seed_alone_crawls_the_testnet() {
    let config = config("--seed node.example.com:9000");
    assert_eq!(config.seeds, ["node.example.com:9000"]);
    assert_eq!(config.policy, AddressPolicy::Internet);
    assert_eq!(config.crawler.chain_id, ChainId::TESTNET);
    assert_eq!(config.crawler.serving_rules.port, 9000);
    assert_eq!(config.crawler.max_per_group.get(), 1);
    assert_eq!(config.crawler.state_path, None);
    assert_eq!(config.dns, None);
}

#[test]
fn a_seed_is_any_host_name_or_ip_address_with_a_port() {
    for seed in [
        "localhost:1",
        "producer-0.producer:9000",
        "spq_node_1:9000",
        "node.example.com.:9000",
        "3.example:9000",
        "192.0.2.1:65535",
        "[2001:db8::1]:9000",
    ] {
        assert_eq!(config(&format!("--seed {seed}")).seeds, [seed]);
    }
}

#[test]
fn every_flag_is_read() {
    let config = config(
        "--seed 192.0.2.1:9001 --seed [2001:db8::1]:9001 --chain-id SNL1_DEVNET --node-port 9001 \
         --min-work 5000 --max-per-group 4 --private-network --state-file nodes.json --dns-listen 192.0.2.9:53 \
         --seed-name seed.example.com --server-name ns.example.com \
         --contact hostmaster.example.com",
    );
    assert_eq!(config.seeds, ["192.0.2.1:9001", "[2001:db8::1]:9001"]);
    assert_eq!(config.policy, AddressPolicy::PrivateNetwork);
    assert_eq!(config.crawler.chain_id, ChainId::DEVNET);
    assert_eq!(config.crawler.serving_rules.port, 9001);
    assert_eq!(config.crawler.serving_rules.min_work, Work::from(5000));
    assert_eq!(config.crawler.max_per_group.get(), 4);
    assert_eq!(config.crawler.state_path, Some("nodes.json".into()));
    let dns = config.dns.unwrap();
    assert_eq!(dns.listen, "192.0.2.9:53".parse().unwrap());
    assert_eq!(dns.zone.seed_name.to_string(), "seed.example.com");
    assert_eq!(dns.zone.server_name.to_string(), "ns.example.com");
    assert_eq!(dns.zone.contact.to_string(), "hostmaster.example.com");
}

#[test]
fn a_bad_command_line_is_refused_with_the_flag() {
    let refusal = |line: &str| parse(line).unwrap_err();
    let missing_flag = |flag| SeederCliError::MissingFlag { flag };
    let invalid = |flag| SeederCliError::InvalidValue { flag };
    assert_eq!(refusal(""), missing_flag("--seed"));
    assert_eq!(
        refusal("--seed"),
        SeederCliError::MissingValue { flag: "--seed" }
    );
    for seed in [
        "node.example.com",
        "node..example.com:9000",
        "node/example.com:9000",
        "-node.example.com:9000",
        "node-.example.com:9000",
        "node.example-:9000",
        "999.1.1.1:9000",
        "192.0.2:9000",
        ".:9000",
        ":9000",
        "node.example.com:65536",
        "node.example.com:0",
        "192.0.2.1:0",
        "[2001:db8::1]:0",
        "2001:db8::1",
        "[2001:db8::1]",
        "[node.example.com]:9000",
    ] {
        assert_eq!(refusal(&format!("--seed {seed}")), invalid("--seed"));
    }
    // An argument with a space, which `parse` would split.
    let spaced = ["--seed", "node example.com:9000"].map(OsString::from);
    assert_eq!(parse_seeder_args(spaced).unwrap_err(), invalid("--seed"));
    assert_eq!(refusal("--chain-id testnet"), invalid("--chain-id"));
    assert_eq!(refusal("--node-port 0"), invalid("--node-port"));
    assert_eq!(refusal("--min-work -1"), invalid("--min-work"));
    assert_eq!(refusal("--max-per-group 0"), invalid("--max-per-group"));
    assert_eq!(
        refusal("--seed a:1 --seed-name seed.example.com"),
        missing_flag("--dns-listen")
    );
    assert_eq!(
        refusal(
            "--seed a:1 --dns-listen 127.0.0.1:53 --seed-name a.example --server-name b.example"
        ),
        missing_flag("--contact")
    );
    for server_name in ["seed.example.com", "ns.seed.example.com"] {
        let line = format!(
            "--seed a:1 --dns-listen 127.0.0.1:53 --seed-name seed.example.com \
             --server-name {server_name} --contact hostmaster.example.com"
        );
        assert_eq!(refusal(&line), invalid("--server-name"));
    }
    assert_eq!(
        refusal("--verbose"),
        SeederCliError::UnknownArgument {
            argument: "--verbose".to_owned()
        }
    );
}

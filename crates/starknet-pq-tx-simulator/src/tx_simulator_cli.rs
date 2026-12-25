//! Command-line parsing of `spq-tx-simulator`: the simulator's own flags, with the rest handed
//! to the parser of a node that produces no blocks, since the simulator runs one.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::simulator::{
    DEFAULT_TXS_PER_BLOCK, MAX_SIMULATOR_ACCOUNTS, SimulatorConfig, payment_interval,
};
use crate::tx_simulator::TxSimulatorConfig;
use starknet_pq_devnet::cli::{
    CliError, Command, check_mining_password_placement, parse_in_range, parse_non_producer_args,
    parse_usize_in_range,
};

/// The most payments `--txs-per-block` asks for per block interval.
const MAX_TXS_PER_INTERVAL: u64 = 1024;

/// The simulator's own flags that take a value.
const SIMULATOR_FLAGS_WITH_VALUES: &[&str] = &[
    "--txs-per-block",
    "--tx-simulator-accounts",
    "--simulator-id",
    "--simulator-settings",
    "--seed",
    "--source-key-file",
];

/// The usage text of `spq-tx-simulator`.
pub const TX_SIMULATOR_USAGE: &str = concat!(
    "\
usage: spq-tx-simulator [--listen ADDR] [--peer ADDR]... [--txs-per-block N]
                        [--seed N] [--split-accounts] [--simulator-id N]
                        [--simulator-settings FILE] [--tx-simulator-accounts N]
                        [--source-key-file FILE]
                        [--data-dir DIR] [--storage-engine redb|rocksdb]
                        [--devnet] [--block-interval-secs N] [--difficulty N]
                        [--fixed-difficulty] [--min-price N] [--max-price N] [--scheme NAME[,NAME]]
                        [--chain-id ID] [--genesis-timestamp N] [--metrics-listen ADDR]
                        [--api-listen ADDR] [--api-idle-timeout-secs N]
                        [--status-secs N] [--run-secs N] [--verbose]
                        [--insecure-test-proofs | --no-proofs] [--keep-signatures]
                        [--keep-checkpoints N|all]

`spq-tx-simulator` runs the transaction simulator of a Starknet L1 development network: a node
that follows the chain, keeps no pool of other people's transactions, and sends fabricated
payments. It funds its own workers from a shared genesis source. Anyone can derive all of its
keys, unless it is given the source's key with --source-key-file; for now anyone can derive that
one too. Give each instance a stable, unique --simulator-id on the network.

",
    starknet_pq_devnet::network_rule!(),
    "\n",
    starknet_pq_devnet::listen_and_peer_flags!(),
    "  --txs-per-block N     payments to send per block interval, 1 to 1024 (default 5), spread
                        evenly over it and at most 6000 a minute. Each worker can send one
                        transaction per block
  --split-accounts      announce each account's payments to one producer only, the accounts
                        dealt out over the connected producers; the other producers learn
                        them from that one. Without it, to all connected producers
  --simulator-id N      unique stable instance number, 0 to 4294967295 (default 0)
  --tx-simulator-accounts N
                        active workers, 2 to 8192 (default 256)
  --simulator-settings FILE
                        JSON file. Reload active_accounts, target_tps, signing_workers
                        and simulator_count (1 to 60, default 1). Instances share target_tps.
                        At startup, single_key (default false) selects owner-only payments.
                        Optional scheme_probabilities assigns schemes per worker using integer
                        percentages totaling 100, e.g. {\"SLH-BLAKE2s-128f\":100}. Only schemes
                        enabled by --scheme may have positive weight. Defaults to round robin.
                        Changing either setting requires a restart and can change addresses.
                        Overrides --tx-simulator-accounts and --txs-per-block. Zero pauses load
  --seed N              seed of the fabricated payments (default 2026)
  --source-key-file FILE
                        the private key of the genesis account that funds the simulator, as
                        spq-keygen writes it. The simulator derives all its other keys from it,
                        so its accounts are others than without the flag. Read once, at startup.
                        A key of another account is refused
",
    starknet_pq_devnet::node_flags!(),
    starknet_pq_devnet::run_and_proof_flags!(),
);

/// Parses the arguments of `spq-tx-simulator` after the program name, as the operating system
/// passed them: its flags, with no command before them.
///
/// # Errors
///
/// As [`starknet_pq_devnet::cli::parse_args`], for a flag: the simulator's own, or one its node refuses,
/// among them the flags of the mining calls.
pub fn parse_tx_simulator_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Command<TxSimulatorConfig>, CliError> {
    let args: Vec<OsString> = args.into_iter().collect();
    // Before any other error, which may show an argument: the node's parser refuses the mining
    // flags, and a password after one must not be read as a flag of the simulator.
    check_mining_password_placement(&args)?;
    let mut simulator = SimulatorConfig::default();
    let mut txs_per_block = DEFAULT_TXS_PER_BLOCK;
    let mut node_args = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str() else {
            node_args.push(arg);
            continue;
        };
        // Help wins over whatever follows it, as in the node's parser, which answers it.
        if flag == "--help" || flag == "-h" {
            node_args.push(arg);
            node_args.extend(args);
            break;
        }
        if flag == "--split-accounts" {
            simulator.split_accounts = true;
            continue;
        }
        if !SIMULATOR_FLAGS_WITH_VALUES.contains(&flag) {
            node_args.push(arg);
            continue;
        }
        let flag = flag.to_string();
        // `--mining-password` in the place of a value would leave the password after it to be
        // read, and shown, as an argument: the value is missing.
        let value = args
            .next()
            .filter(|value| value != "--mining-password")
            .ok_or_else(|| CliError::MissingValue { flag: flag.clone() })?;
        let value = value.to_str().ok_or_else(|| CliError::NotUnicode {
            lossy: value.to_string_lossy().into_owned(),
        })?;
        match flag.as_str() {
            "--txs-per-block" => {
                txs_per_block = parse_in_range(&flag, value, 1, MAX_TXS_PER_INTERVAL)?;
            }
            "--tx-simulator-accounts" => {
                let max = usize::try_from(MAX_SIMULATOR_ACCOUNTS)
                    .expect("the simulator account limit fits a usize");
                simulator.num_accounts = parse_usize_in_range(&flag, value, 2, max)?;
            }
            "--simulator-id" => {
                simulator.id = u32::try_from(parse_in_range(&flag, value, 0, u64::from(u32::MAX))?)
                    .expect("checked against the simulator id limit");
            }
            "--simulator-settings" => simulator.settings = Some(PathBuf::from(value)),
            "--source-key-file" => simulator.source_key_file = Some(PathBuf::from(value)),
            _ => simulator.seed = parse_in_range(&flag, value, 0, u64::MAX)?,
        }
    }
    let mut node = match parse_non_producer_args(node_args)? {
        Command::Help => return Ok(Command::Help),
        Command::Run(node) => *node,
    };
    // The transaction simulator's node keeps no pool of other people's transactions.
    node.relay_txs = false;
    // After every flag: the block interval may follow the payments on the command line.
    simulator.payment_interval = payment_interval(txs_per_block, node.params.block_interval_secs);
    Ok(Command::Run(Box::new(TxSimulatorConfig {
        node,
        simulator,
    })))
}

#[cfg(test)]
#[path = "tx_simulator_cli_test.rs"]
mod tx_simulator_cli_test;

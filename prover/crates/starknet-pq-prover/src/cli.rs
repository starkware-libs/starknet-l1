//! Command-line parsing of `spq-prover`: a prover's own flags, with the rest handed to
//! `spq-devnet run`'s parser, since a prover is a devnet node; and a proving worker's.

use core::fmt;
use std::ffi::OsString;

use starknet_pq_devnet::cli::{
    CliError, Command, NON_PRODUCER_LISTEN, RETENTION_PRESET_FLAGS,
    check_mining_password_placement, parse_args as parse_devnet_args, parse_in_range,
};
use starknet_pq_devnet::devnet_producer::PrunedBodiesWithProofs;
use starknet_pq_proof_verifier::ProofFormat;

use crate::chain_prover::{
    DEFAULT_RANGES_IN_FLIGHT, DEFAULT_REORG_DEPTH_PAST_RANGE_DEPTH, MAX_RANGES_IN_FLIGHT,
};
use crate::prover_process::ProveConfig;
use crate::range_policy::{MAX_RANGE_BLOCKS, MAX_RANGE_SIGNATURES, RangePolicy};
use crate::worker_process::{DEFAULT_REDIAL_INTERVAL, WorkerConfig};

/// The deepest a prover can be told to wait before it takes a block into a range, and the
/// most blocks back it can be told to keep chain proofs for.
const MAX_RANGE_DEPTH: u64 = 10_000;

/// The usage text.
pub const USAGE: &str = "\
usage: spq-prover prove --workers-listen ADDR [--range-signatures N] [--range-blocks K]
                        [--range-depth D] [--ranges-in-flight M] [--reorg-depth R]
                        [--insecure-test-proofs]
                        [spq-devnet run flags, without --no-proofs]
       spq-prover work --prover HOST:PORT [--insecure-test-proofs]

`prove` runs a prover of a Starknet L1 development network (design section 8.9): a node that
does not mine. It follows the chain, has its proving workers prove ranges of it, folds each
range's proof onto one chain proof, and serves the result to the nodes that ask. The proofs
cover signatures of SLH-DSA-SHA2-128s and SLH-BLAKE2s-128s; a transaction with a signature of
another scheme is not proven, and nodes fetch it whole. The prover's own process proves
nothing: without a worker, nothing is proven.
A node is pruned by default; a prover's keeps everything (--full-archive) unless given another
preset, and deletes no body: it proves from the signatures and verifies its own proofs.

`work` runs a proving worker: a process without a node that connects to a prover, proves the
ranges it is given and sends the proofs back. It takes every core. Under the standard format,
with the glibc settings of its image (`GLIBC_TUNABLES`), it peaked at 105.4 GiB of memory on two
leaves of each scheme; under glibc's defaults, four SLH-DSA-SHA2-128s leaves took 116.8 GiB.
The connection is not authenticated or encrypted; the prover's node verifies every proof.

  --workers-listen ADDR  (prove) the address its proving workers connect to
  --range-signatures N   (prove) close a range at the first block that brings it to N
                         signatures, 1 to 16384 (default 480)
  --range-blocks K       (prove) close a range that holds a signature at its Kth block, 1 to
                         1024 (default 360); a range with no signature stays open
  --range-depth D        (prove) take a block into a range once D blocks are above it, 0 to
                         10000 (default 360, two hours of 20-second blocks, past
                         the depth at which blocks are to be final)
  --ranges-in-flight M   (prove) closed ranges that wait for their proofs at once, 1 to 1024
                         (default 16): at least the number of workers
  --reorg-depth R        (prove) keep in memory the chain proof at every range end of the
                         last R blocks, and at the last one at or before them, to resume
                         from after a reorg, 0 to 10000 (default 100 more than
                         --range-depth): only a value above --range-depth keeps more
                         than the last one. Without the proof to
                         resume from, the prover goes back to the end of its node's chain
                         proof, or to genesis after a reorg below that end
  --prover HOST:PORT     (work) the --workers-listen address of the prover to work for; the
                         name is resolved at every dial
  --insecure-test-proofs make and check proofs of the insecure test format: one signature per
                         leaf, a small trace and 4 queries, so no security at all, in a few
                         GB. For tests and local runs only. A prover and its workers must
                         agree

The other flags of `prove` are those of `spq-devnet run`, but `--no-proofs`, since a prover's
node verifies what its prover gives it. Its node keeps every signature its prover proves
from, where another node drops those a proof covers. See `spq-devnet --help`. A prover's
node serves the mining calls only when a mining flag is given, not by default with a data
directory.";

/// A parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProverCommand {
    /// Run a prover.
    Prove(Box<ProveConfig>),
    /// Run a proving worker.
    Work(WorkerConfig),
    /// Print the usage text.
    Help,
}

/// Why a command line was not understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProverCliError {
    MissingCommand,
    /// The command is neither `prove` nor `work`.
    UnknownCommand(String),
    /// `prove` without `--workers-listen`.
    MissingWorkersListen,
    /// A flag of `prove`, of `work` or of the devnet node has no value, or a wrong one.
    Flag(CliError),
    /// A flag `work` does not take, given to it.
    NotForWork(String),
    /// A flag of the devnet node that `prove` does not take, given to it.
    NotForProve(String),
    /// `work` without `--prover`.
    MissingProver,
}

impl fmt::Display for ProverCliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => write!(formatter, "missing command"),
            Self::UnknownCommand(command) => write!(formatter, "unknown command `{command}`"),
            Self::MissingWorkersListen => {
                write!(formatter, "`prove` needs `--workers-listen ADDR`")
            }
            Self::Flag(error) => write!(formatter, "{error}"),
            Self::NotForWork(flag) => write!(formatter, "`work` does not take `{flag}`"),
            Self::NotForProve(flag) => write!(formatter, "`prove` does not take `{flag}`"),
            Self::MissingProver => write!(formatter, "`work` needs `--prover HOST:PORT`"),
        }
    }
}

impl std::error::Error for ProverCliError {}

impl From<CliError> for ProverCliError {
    fn from(error: CliError) -> Self {
        Self::Flag(error)
    }
}

/// Parses the arguments after the program name, as the operating system passed them.
///
/// # Errors
///
/// The command is missing or unknown; for `work`, the first argument that is not UTF-8, is
/// not one of its flags or lacks its value, or `--prover` is not given; for `prove`, a flag
/// without its value or with one out of range, a flag the devnet node refuses, the devnet
/// node's `--no-proofs`, which a prover's node does not take, or `--workers-listen` not given.
pub fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<ProverCommand, ProverCliError> {
    let args: Vec<OsString> = args.into_iter().collect();
    // Before any other error, which may show an argument: `prove` passes the mining flags on.
    check_mining_password_placement(&args).map_err(ProverCliError::Flag)?;
    let mut args = args.into_iter();
    let Some(command) = args.next() else {
        return Err(ProverCliError::MissingCommand);
    };
    match command.to_str() {
        Some("prove") => parse_prove_args(args),
        Some("work") => parse_work_args(args),
        Some("help" | "--help" | "-h") => Ok(ProverCommand::Help),
        _ => Err(ProverCliError::UnknownCommand(
            command.to_string_lossy().into_owned(),
        )),
    }
}

/// Parses the arguments after `prove`: the prover's own flags, and the devnet node's.
fn parse_prove_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<ProverCommand, ProverCliError> {
    let mut format = ProofFormat::Standard;
    let mut policy = RangePolicy::DEFAULT;
    let mut workers_listen = None;
    let mut max_ranges_in_flight = DEFAULT_RANGES_IN_FLIGHT;
    let mut reorg_depth = None;
    let mut devnet_args = vec![OsString::from("run")];
    let mut any_mining_flag = false;
    let mut is_listen_given = false;
    let mut is_retention_given = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().unwrap_or_default().to_string();
        match flag.as_str() {
            "--insecure-test-proofs" => format = ProofFormat::InsecureTest,
            // A prover's node verifies what its prover gives it.
            "--no-proofs" => {
                return Err(ProverCliError::NotForProve(flag));
            }
            "--workers-listen" | "--range-signatures" | "--range-blocks" | "--range-depth"
            | "--reorg-depth" | "--ranges-in-flight" => {
                // `--mining-password` in the place of a value would leave the password
                // after it to be read, and shown, as an argument: the value is missing.
                let value = args
                    .next()
                    .filter(|value| value != "--mining-password")
                    .ok_or_else(|| CliError::MissingValue { flag: flag.clone() })?;
                let value = value.to_str().ok_or_else(|| CliError::NotUnicode {
                    lossy: value.to_string_lossy().into_owned(),
                })?;
                match flag.as_str() {
                    "--workers-listen" => {
                        workers_listen =
                            Some(value.parse().map_err(|_| CliError::NotAnAddress {
                                flag: flag.clone(),
                                value: value.to_string(),
                            })?);
                    }
                    "--range-signatures" => {
                        policy.max_signatures = parse_count(&flag, value, MAX_RANGE_SIGNATURES)?;
                    }
                    "--range-blocks" => {
                        policy.max_blocks = parse_count(&flag, value, MAX_RANGE_BLOCKS)?;
                    }
                    "--range-depth" => {
                        policy.depth = parse_in_range(&flag, value, 0, MAX_RANGE_DEPTH)?;
                    }
                    "--reorg-depth" => {
                        reorg_depth = Some(parse_in_range(&flag, value, 0, MAX_RANGE_DEPTH)?);
                    }
                    _ => max_ranges_in_flight = parse_count(&flag, value, MAX_RANGES_IN_FLIGHT)?,
                }
            }
            _ => {
                any_mining_flag |= flag.starts_with("--mining-");
                is_listen_given |= flag == "--listen";
                is_retention_given |= RETENTION_PRESET_FLAGS.contains(&flag.as_str());
                devnet_args.push(arg);
            }
        }
    }
    // A node is pruned by default, and a pruned node deletes the signatures a prover proves
    // from: a prover's node deletes nothing unless told what to keep.
    if !is_retention_given {
        devnet_args.push(OsString::from("--full-archive"));
    }
    let mut devnet = match parse_devnet_args(devnet_args)? {
        Command::Help => return Ok(ProverCommand::Help),
        Command::Run(devnet) => *devnet,
    };
    // A prover's node produces no blocks: it hands no candidate to a mining call.
    devnet.produce_blocks = false;
    // It serves the mining calls only when told to: the localhost port a node with a data
    // directory opens by default would only take the port from another node on the machine.
    if !any_mining_flag {
        devnet.mining_rpc = None;
    }
    // Nor does it take the port a `spq-devnet run` node listens on by default.
    if !is_listen_given {
        devnet.listen = NON_PRODUCER_LISTEN;
    }
    // A prover keeps no pool: it proves blocks, not the transactions waiting for one.
    devnet.relay_txs = false;
    // Nor does it drop a signature, which a node does by default: after a reorg its prover
    // proves the reverted ranges again, from their signatures. With no finality, any
    // block may be reorged out; once blocks become final, those below it could go.
    devnet.replace_proven_signatures = false;
    // Its node verifies what it proves, in its format.
    devnet.proof_format = Some(format);
    // Which reads the transaction lists of old blocks, so it must delete no body.
    PrunedBodiesWithProofs::check(&devnet)
        .map_err(|PrunedBodiesWithProofs| CliError::PrunedBodiesWithProofs)?;
    Ok(ProverCommand::Prove(Box::new(ProveConfig {
        format,
        policy,
        workers_listen: workers_listen.ok_or(ProverCliError::MissingWorkersListen)?,
        max_ranges_in_flight,
        reorg_depth: reorg_depth.unwrap_or_else(|| {
            policy
                .depth
                .checked_add(DEFAULT_REORG_DEPTH_PAST_RANGE_DEPTH)
                .expect("a range depth is at most MAX_RANGE_DEPTH")
        }),
        devnet,
    })))
}

/// `value` as a count from 1 to `max`, for `flag`.
fn parse_count(flag: &str, value: &str, max: usize) -> Result<usize, CliError> {
    let max = u64::try_from(max).expect("a cap on a count fits a u64");
    let count = parse_in_range(flag, value, 1, max)?;
    Ok(usize::try_from(count).expect("at most `max`, which is a usize"))
}

/// Parses the arguments after `work`.
fn parse_work_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<ProverCommand, ProverCliError> {
    let mut format = ProofFormat::Standard;
    let mut prover = None;
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy().into_owned();
        match flag.as_str() {
            "--insecure-test-proofs" => format = ProofFormat::InsecureTest,
            "--prover" => {
                // `--mining-password` in the place of a value would leave the password
                // after it to be read, and shown, as an argument: the value is missing.
                let value = args
                    .next()
                    .filter(|value| value != "--mining-password")
                    .ok_or_else(|| CliError::MissingValue { flag: flag.clone() })?;
                let value = value.to_str().ok_or_else(|| CliError::NotUnicode {
                    lossy: value.to_string_lossy().into_owned(),
                })?;
                prover = Some(value.to_string());
            }
            "help" | "--help" | "-h" => return Ok(ProverCommand::Help),
            _ => return Err(ProverCliError::NotForWork(flag)),
        }
    }
    Ok(ProverCommand::Work(WorkerConfig {
        prover: prover.ok_or(ProverCliError::MissingProver)?,
        format,
        redial_interval: DEFAULT_REDIAL_INTERVAL,
    }))
}

#[cfg(test)]
#[path = "cli_test.rs"]
mod cli_test;

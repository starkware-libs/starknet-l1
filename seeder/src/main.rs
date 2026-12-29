//! `spq-seeder`: a DNS seeder of a Starknet L1 network. See `spq-seeder --help`.

use std::io;
use std::process::ExitCode;

use starknet_pq_seeder::seeder::{RunningSeeder, SeederConfig};
use starknet_pq_seeder::seeder_cli::{SEEDER_USAGE, SeederCommand, parse_seeder_args};
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn main() -> ExitCode {
    let config = match parse_seeder_args(std::env::args_os().skip(1)) {
        Ok(SeederCommand::Help) => {
            println!("{SEEDER_USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(SeederCommand::Run(config)) => config,
        Err(error) => {
            eprintln!("{error}\n\n{SEEDER_USAGE}");
            return ExitCode::from(2);
        }
    };
    let log_filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned());
    let log_filter: Targets = match log_filter.parse() {
        Ok(log_filter) => log_filter,
        Err(error) => {
            eprintln!("RUST_LOG is not a list of LEVEL or TARGET=LEVEL: {error}");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(io::stderr))
        .with(log_filter)
        .init();
    match Runtime::new()
        .map_err(Into::into)
        .and_then(|runtime| runtime.block_on(run_until_stopped(*config)))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spq-seeder stopped: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs a seeder until the process is told to stop, by Ctrl-C or SIGTERM.
async fn run_until_stopped(config: SeederConfig) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut seeder = RunningSeeder::start(config).await?;
    tokio::select! {
        interrupted = tokio::signal::ctrl_c() => interrupted?,
        _ = terminate.recv() => {}
        () = seeder.failed() => return Err("the crawler or the DNS server panicked".into()),
    }
    seeder.stop().await;
    Ok(())
}

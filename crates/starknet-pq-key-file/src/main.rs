//! `spq-keygen`: makes an account's private key to pipe into a secret store.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, IsTerminal};
use std::os::fd::AsFd;
use std::process::ExitCode;

use starknet_pq_key_file::{KeygenError, USAGE, run_keygen};

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Not `io::stdin` and `io::stdout` themselves, whose buffers would keep a copy of the key that
    // nothing wipes.
    let (mut stdin, mut stdout) = match (unbuffered(io::stdin()), unbuffered(io::stdout())) {
        (Ok(stdin), Ok(stdout)) => (stdin, stdout),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("cannot open stdin and stdout: {error}");
            return ExitCode::FAILURE;
        }
    };
    let stdout_is_terminal = stdout.is_terminal();
    match run_keygen(
        &args,
        &mut stdin,
        &mut stdout,
        &mut io::stderr(),
        stdout_is_terminal,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error @ KeygenError::Usage) => {
            eprintln!("{error}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn unbuffered(stream: impl AsFd) -> io::Result<File> {
    stream.as_fd().try_clone_to_owned().map(File::from)
}

//! The command line of `spq-keygen`.

use core::fmt;
use std::ffi::OsString;
use std::io::{self, Read, Write};

use starknet_pq_devnet_accounts::funded_seed;
use starknet_pq_ledger_core::SignatureScheme;
use zeroize::Zeroizing;

use crate::account_key_file::{AccountKeyFile, KeyFileError};

pub const USAGE: &str = "Usage:
  spq-keygen [--scheme NAME]
      Make a new key: the key line goes to stdout, its address to stderr
  spq-keygen address
      Print the address of the key line on stdin
  spq-keygen devnet --network N --scheme-index I [--scheme NAME]
      Write the key line of account I, among those of its scheme, of devnet N, whether or
      not that devnet funds it. Anyone can derive it: for tests only

NAME is SLH-BLAKE2s-128s (the default), SLH-BLAKE2s-128f, SLH-DSA-SHA2-128s or SLH-DSA-SHA2-128f.";

/// The scheme of a key unless `--scheme` says otherwise: the one the authorization proofs cover.
const DEFAULT_SCHEME: SignatureScheme = SignatureScheme::SlhBlake2s128s;

enum Command {
    NewKey {
        scheme: SignatureScheme,
    },
    DevnetKey {
        scheme: SignatureScheme,
        network: u64,
        scheme_index: u64,
    },
    Address,
}

/// Runs `spq-keygen` with `args`, the program's name left out. A key is secret, so `stdout` and
/// `stdin` must keep no copy of what passes through them, and `stdout_is_terminal` says whether a
/// key written to `stdout` would be shown on a screen, which is refused.
pub fn run_keygen(
    args: &[OsString],
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    stdout_is_terminal: bool,
) -> Result<(), KeygenError> {
    match parse_command(args).ok_or(KeygenError::Usage)? {
        Command::Address => {
            let key_file = AccountKeyFile::read_from(stdin).map_err(KeygenError::KeyFile)?;
            write_address(stdout, &key_file)
        }
        Command::NewKey { scheme } => {
            let key_file = AccountKeyFile::random(scheme).map_err(KeygenError::Random)?;
            write_key(stdout, stdout_is_terminal, &key_file)?;
            // Shown only once the write succeeded, which does not show that the key was stored:
            // the stored key must still be checked.
            write_address(stderr, &key_file)
        }
        Command::DevnetKey {
            scheme,
            network,
            scheme_index,
        } => {
            let seed = Zeroizing::new(funded_seed(network, scheme_index, scheme));
            let key_file =
                AccountKeyFile::from_seed(scheme, &seed).map_err(KeygenError::KeyFile)?;
            write_key(stdout, stdout_is_terminal, &key_file)
        }
    }
}

/// Why `spq-keygen` did not do what it was asked. No message of it shows an argument or any of
/// the input, either of which may be a key.
#[derive(Debug)]
pub enum KeygenError {
    /// The arguments are not of [`USAGE`].
    Usage,
    /// A command that writes a key was run with a terminal as its stdout.
    TerminalStdout,
    /// The key line could not be read.
    KeyFile(KeyFileError),
    /// The operating system gave no random bytes.
    Random(getrandom::Error),
    /// The output could not be written.
    Output(io::Error),
}

impl fmt::Display for KeygenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => formatter.write_str("unrecognized arguments"),
            Self::TerminalStdout => {
                formatter.write_str("the key goes to stdout: pipe it into the secret store")
            }
            Self::KeyFile(error) => error.fmt(formatter),
            Self::Random(error) => write!(formatter, "no random bytes: {error}"),
            Self::Output(error) => write!(formatter, "cannot write the output: {error}"),
        }
    }
}

impl std::error::Error for KeygenError {}

fn write_key(
    stdout: &mut impl Write,
    stdout_is_terminal: bool,
    key_file: &AccountKeyFile,
) -> Result<(), KeygenError> {
    if stdout_is_terminal {
        return Err(KeygenError::TerminalStdout);
    }
    stdout
        .write_all(key_file.to_line().as_bytes())
        .map_err(KeygenError::Output)
}

fn write_address(out: &mut impl Write, key_file: &AccountKeyFile) -> Result<(), KeygenError> {
    writeln!(out, "address 0x{}", key_file.signing_key().address()).map_err(KeygenError::Output)
}

/// The command `args` name; `None` if they are not of [`USAGE`].
fn parse_command(args: &[OsString]) -> Option<Command> {
    let args: Vec<&str> = args.iter().map(|arg| arg.to_str()).collect::<Option<_>>()?;
    let (is_devnet, mut flags) = match args.as_slice() {
        ["address"] => return Some(Command::Address),
        ["devnet", flags @ ..] => (true, flags),
        flags => (false, flags),
    };
    let (mut scheme, mut network, mut scheme_index) = (None, None, None);
    while let [flag, value, rest @ ..] = flags {
        let is_repeated = match *flag {
            "--scheme" => scheme
                .replace(SignatureScheme::from_name_ignoring_case(value)?)
                .is_some(),
            "--network" if is_devnet => network.replace(value.parse().ok()?).is_some(),
            "--scheme-index" if is_devnet => scheme_index.replace(value.parse().ok()?).is_some(),
            _ => return None,
        };
        if is_repeated {
            return None;
        }
        flags = rest;
    }
    if !flags.is_empty() {
        return None;
    }
    let scheme = scheme.unwrap_or(DEFAULT_SCHEME);
    Some(if is_devnet {
        Command::DevnetKey {
            scheme,
            network: network?,
            scheme_index: scheme_index?,
        }
    } else {
        Command::NewKey { scheme }
    })
}

#[cfg(test)]
#[path = "keygen_cli_test.rs"]
mod keygen_cli_test;

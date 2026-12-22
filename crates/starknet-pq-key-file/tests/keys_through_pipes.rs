//! The `spq-keygen` binary on the pipes it is run with.

use std::process::{Command, Output, Stdio};
use std::{env, io};

/// The `spq-keygen` binary. Cargo sets its path at compile time; nextest also sets it at run time
/// to where it unpacked an archive of the tests, which may be another machine than the build.
fn keygen(args: &[&str]) -> Command {
    let binary = env::var_os("CARGO_BIN_EXE_spq-keygen")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_spq-keygen").into());
    let mut command = Command::new(binary);
    command.args(args).stdin(Stdio::null());
    command
}

/// One test, so that no other child is spawned while a pipe is being closed: a child that
/// inherited the reading end would keep it open.
#[test]
fn keys_and_addresses_pass_through_pipes() {
    a_key_that_cannot_be_written_has_no_address_shown();
    bad_arguments_exit_with_the_usage_status();
    a_devnet_key_piped_to_address_gives_the_funded_address();
}

fn a_key_that_cannot_be_written_has_no_address_shown() {
    let (reader, writer) = io::pipe().expect("a pipe can be made");
    drop(reader);
    // The messages of a failed assertion show nothing the process wrote.
    let Output { status, stderr, .. } = keygen(&[])
        .stdout(writer)
        .output()
        .expect("the binary runs");
    assert_eq!(status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(stderr.starts_with("cannot write the output: "));
    assert!(!stderr.contains("0x"), "an address was shown");
}

fn bad_arguments_exit_with_the_usage_status() {
    let Output { status, stdout, .. } = keygen(&["--unknown"]).output().expect("the binary runs");
    assert_eq!(status.code(), Some(2));
    assert!(stdout.is_empty(), "something was written to stdout");
}

fn a_devnet_key_piped_to_address_gives_the_funded_address() {
    let mut writer = keygen(&["devnet", "--network", "1", "--scheme-index", "0"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    let key_line = writer.stdout.take().expect("stdout is piped");
    let address = keygen(&["address"])
        .stdin(key_line)
        .output()
        .expect("the binary runs");
    assert_eq!(writer.wait().expect("the binary ends").code(), Some(0));
    assert_eq!(address.status.code(), Some(0));
    // The pin of `funded_keys_have_the_pinned_addresses` in starknet-pq-devnet: network 1,
    // SLH-BLAKE2s-128s account 0.
    assert_eq!(
        String::from_utf8_lossy(&address.stdout),
        "address 0x117616b21a68d949f5813f8b7589c46a010a69fcf8786ae3b0fc184ad4563aef\n"
    );
}

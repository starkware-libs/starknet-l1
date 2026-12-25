//! The `spq-devnet` and `spq-miner` binaries as real processes on disk: two producers and a miner on
//! the mining calls of each, one producer on each storage engine. Each producer in turn is killed with SIGKILL while the rest keep
//! running and is started again on its data directory: it comes back at the height it had stored,
//! the other producer reaches it again on the address it had, its miner on the mining port it had,
//! and both converge on one head, which keeps growing from the miners' blocks.
//!
//! The processes are observed through what they print: the `listening on` and `mining calls
//! on` lines and the status lines on stdout, and the `block producer started` log line on
//! stderr.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_storage::storage_engine::StorageEngine;
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(180);
/// Expected hashes per block: about a block a second for the one unoptimized miner, slow
/// enough for processes that print their status once a second to be seen on the same head.
const DIFFICULTY: &str = "500000";

/// What a process printed last.
#[derive(Clone, Debug, Default)]
struct Printed {
    listen: Option<SocketAddr>,
    /// Where a producer serves the mining calls.
    mining: Option<SocketAddr>,
    /// Height and short head of the last status line.
    status: Option<(u64, String)>,
}

/// One `spq-devnet` or `spq-miner` process. Killed when dropped, so a failed assertion leaves none behind.
struct Process {
    child: Child,
    printed: Arc<Mutex<Printed>>,
    stderr_path: PathBuf,
}

impl Process {
    /// Starts a node, `program` with the network's flags, `--data-dir <data_dir>` and `flags`;
    /// its stderr goes to `<data_dir>.<run>.log`. `program` is the binary and the words before
    /// the flags: `spq-devnet run`.
    fn start(program: (PathBuf, &[&str]), data_dir: &Path, run: u32, flags: &[String]) -> Self {
        let (binary, command) = program;
        let mut args: Vec<String> = command.iter().map(|word| word.to_string()).collect();
        args.extend(
            [
                // Fast blocks at a low difficulty: the adjustment would slow them to seconds.
                "--devnet",
                "--chain-id",
                "DEV_46",
                "--difficulty",
                DIFFICULTY,
                "--fixed-difficulty",
                "--status-secs",
                "1",
                "--data-dir",
            ]
            .map(String::from),
        );
        args.push(data_dir.to_str().expect("a UTF-8 path").to_string());
        args.extend_from_slice(flags);
        Self::spawn(binary, &args, data_dir.with_extension(format!("{run}.log")))
    }

    /// Starts `binary` with `args`; its stderr goes to `stderr_path`.
    fn spawn(binary: PathBuf, args: &[String], stderr_path: PathBuf) -> Self {
        let mut child = Command::new(binary)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap();
        let printed = Arc::new(Mutex::new(Printed::default()));
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let seen = Arc::clone(&printed);
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                read_stdout_line(&line, &mut seen.lock().unwrap());
            }
        });
        Self {
            child,
            printed,
            stderr_path,
        }
    }

    fn printed(&self) -> Printed {
        self.printed.lock().unwrap().clone()
    }

    fn height(&self) -> u64 {
        self.printed().status.map_or(0, |(height, _)| height)
    }

    /// The address the process listens on, once it printed it.
    fn listen(&self) -> SocketAddr {
        wait_for("a process to listen", || self.printed().listen)
    }

    /// Where the producer serves the mining calls, once it printed it.
    fn mining(&self) -> SocketAddr {
        wait_for("a producer to serve the mining calls", || {
            self.printed().mining
        })
    }

    /// The height the process logged it started at: what its storage held, before it heard
    /// from any peer.
    fn started_at_height(&self) -> u64 {
        wait_for("a process to log its start", || {
            let log = std::fs::read_to_string(&self.stderr_path).ok()?;
            let line = log
                .lines()
                .find(|line| line.contains("block producer started"))?;
            field(line, "height")?.parse().ok()
        })
    }

    /// SIGTERM, as Kubernetes stops a pod; returns whether the process exited with success and
    /// everything it logged.
    fn terminate(mut self) -> (bool, String) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let exited = self.child.wait().unwrap();
        let log = std::fs::read_to_string(&self.stderr_path).unwrap();
        (exited.success(), log)
    }

    /// SIGKILL: the process gets no chance to close its database.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The `spq-devnet` binary. cargo sets its path at compile time; nextest also sets it at run time
/// to where it unpacked an archive of the tests, which may be another machine than the build.
fn spq_devnet_binary() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_spq-devnet").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_spq-devnet")),
        PathBuf::from,
    )
}

/// The `spq-miner` binary, found as `spq-devnet` is.
fn spq_miner_binary() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_spq-miner").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_spq-miner")),
        PathBuf::from,
    )
}

/// The value of `name=value` among the line's words.
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
}

fn read_stdout_line(line: &str, printed: &mut Printed) {
    if let Some(addr) = line.strip_prefix("listening on ") {
        printed.listen = addr.parse().ok();
    } else if let Some(addr) = line.strip_prefix("mining calls on ") {
        printed.mining = addr.parse().ok();
    } else if let (Some(height), Some(head)) = (field(line, "h"), field(line, "head")) {
        printed.status = height.parse().ok().map(|height| (height, head.to_string()));
    }
}

/// Polls `check` until it returns a value, failing after [`WAIT`].
fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until every process printed the same height and head, at `min_height` or above.
fn wait_for_one_head(what: &str, processes: &[&Process], min_height: u64) -> u64 {
    wait_for(what, || {
        let first = processes[0].printed().status?;
        let same = processes
            .iter()
            .all(|process| process.printed().status.as_ref() == Some(&first));
        (same && first.0 >= min_height).then_some(first.0)
    })
}

/// A producer, which serves the mining calls on `mining` to every caller: the port is on the
/// loopback interface, for this test's miner. Its database in `data_dir` is of `engine`.
fn producer(
    (data_dir, engine): (&Path, StorageEngine),
    run: u32,
    (listen, mining): (SocketAddr, SocketAddr),
    peers: &[SocketAddr],
) -> Process {
    let mut flags = vec![
        "--listen".to_string(),
        listen.to_string(),
        "--mining-listen".to_string(),
        mining.to_string(),
        "--mining-no-auth".to_string(),
        "--storage-engine".to_string(),
        engine.to_string(),
    ];
    for peer in peers {
        flags.extend(["--peer".to_string(), peer.to_string()]);
    }
    Process::start((spq_devnet_binary(), &["run"]), data_dir, run, &flags)
}

/// A miner on the mining calls at `mining`, whose blocks pay the reward address numbered
/// `id`: `id` in 64 hex digits. It is no node and keeps nothing; its stderr goes to `log`.
fn miner(log: PathBuf, id: u32, mining: SocketAddr) -> Process {
    let args = [
        "--mining-rpc".to_string(),
        format!("http://{mining}/"),
        "--reward-address".to_string(),
        format!("{id:064x}"),
        "--threads".to_string(),
        "1".to_string(),
    ];
    Process::spawn(spq_miner_binary(), &args, log)
}

#[test]
fn killed_producers_come_back_from_disk_and_the_network_converges() {
    let directory = TempDir::new().unwrap();
    let dir = |name: &str| directory.path().join(name);
    let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();

    let (first_dir, second_dir) = (dir("first"), dir("second"));
    let first_storage = (first_dir.as_path(), StorageEngine::Redb);
    let second_storage = (second_dir.as_path(), StorageEngine::RocksDb);
    let first = producer(first_storage, 0, (any_port, any_port), &[]);
    let (first_addr, first_mining) = (first.listen(), first.mining());
    let second = producer(second_storage, 0, (any_port, any_port), &[first_addr]);
    let (second_addr, second_mining) = (second.listen(), second.mining());
    // A miner on each producer's mining calls. Neither is ever killed: its calls fail while
    // its producer is down, and are answered again once the producer is back on its port.
    let _first_miner = miner(dir("first-miner.log"), 1, first_mining);
    let _second_miner = miner(dir("second-miner.log"), 2, second_mining);
    assert_eq!(first.started_at_height(), 0);
    wait_for_one_head("the first blocks", &[&first, &second], 3);

    // The second producer is killed, and the first continues.
    let killed_at = second.height();
    second.kill();
    wait_for("the first producer continuing alone", || {
        (first.height() >= killed_at + 3).then_some(())
    });
    // It comes back on its address with what it had stored, which is at least the last height
    // it printed, and catches up.
    let second = producer(
        second_storage,
        1,
        (second_addr, second_mining),
        &[first_addr],
    );
    let started_at = second.started_at_height();
    assert!(
        started_at >= killed_at && started_at > 0,
        "started at {started_at}, was killed at {killed_at}"
    );
    let height = wait_for_one_head(
        "the restarted second producer catching up",
        &[&first, &second],
        first.height() + 2,
    );

    // The first producer, which knows no peer, is killed, and the second continues.
    let killed_at = first.height();
    first.kill();
    wait_for("the second producer continuing alone", || {
        (second.height() >= height.max(killed_at) + 3).then_some(())
    });
    // The second producer dials it again: it is the one that reconnects them.
    let first = producer(first_storage, 1, (first_addr, first_mining), &[]);
    let started_at = first.started_at_height();
    assert!(
        started_at >= killed_at,
        "started at {started_at}, was killed at {killed_at}"
    );
    wait_for_one_head(
        "the restarted first producer catching up",
        &[&first, &second],
        second.height() + 2,
    );
}

/// SIGTERM stops a process cleanly: it exits with success after closing its storage, and the
/// next run continues from what it stored.
#[test]
fn a_terminated_producer_stops_cleanly_and_continues_on_the_next_run() {
    let directory = TempDir::new().unwrap();
    let data_dir = directory.path().join("producer");
    let storage = (data_dir.as_path(), StorageEngine::default());
    let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();

    let first_run = producer(storage, 0, (any_port, any_port), &[]);
    let _miner = miner(directory.path().join("miner.log"), 1, first_run.mining());
    wait_for("the first blocks", || {
        (first_run.height() >= 3).then_some(())
    });
    let height = first_run.height();
    let (success, log) = first_run.terminate();
    assert!(success, "{log}");
    assert!(log.contains("stopped"), "{log}");

    let second_run = producer(storage, 1, (any_port, any_port), &[]);
    assert!(second_run.started_at_height() >= height);
}

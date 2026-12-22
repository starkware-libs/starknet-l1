//! Replacing a Kubernetes devnet by a new one in another namespace
//! (`deploy/k8s/move-devnet-to-namespace.sh`), run here against stand-ins for `kubectl` and
//! `docker` that record how they were called: the old namespace is not touched until the new
//! network is up and the operator confirms, the address moves on one confirmation and the old
//! namespace is deleted on another, the two networks never share a number, and a certificate's
//! key is on no command line. No cluster is involved.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

/// Stands in for `kubectl` on a cluster whose namespace `old` holds a devnet of network 7 with
/// an Ingress, its issuer and its certificate. It appends its arguments to `$STUB_DIR/calls`
/// and answers the reads from `STUB_*` variables.
const KUBECTL_STUB: &str = r##"#!/usr/bin/env bash
set -euo pipefail
echo "kubectl $*" >>"$STUB_DIR/calls"
if [ "$1" = kustomize ]; then
    awk '/newName:/ { gsub(/"/, "", $2); name = $2 }
         /newTag:/ { gsub(/"/, "", $2); print "        image: " name ":" $2 }' \
        "$2/kustomization.yaml"
    exit 0
fi
if [ "$1 $2" = "config get-contexts" ]; then
    exit 0
fi
[ "$1" = --context ] || { echo "the context is not named: $*" >&2; exit 1; }
case "$3 $4" in
    "create namespace" | "delete namespace") exit 0 ;;
esac
[ "$3" = --namespace ] || { echo "the namespace is not named: $*" >&2; exit 1; }
namespace=$4
shift 4
jsonpath=
for word in "$@"; do
    case "$word" in jsonpath=*) jsonpath=$word ;; esac
done
case "$1 $2" in
    "get namespace")
        if [ "$namespace" = old ] || [ -n "${STUB_NEW_NAMESPACE_EXISTS:-}" ]; then
            echo "namespace/$3"
        fi
        ;;
    "get statefulset")
        if [ "$namespace" = old ]; then printf 'registry.test/spq-devnet:v0'; else printf '%s' "${STUB_NEW_IMAGE:-}"; fi
        ;;
    "get configmap")
        if [ "$namespace" = old ] && [ -n "${STUB_OLD_NO_CONFIGMAP:-}" ]; then
            echo 'Error from server (NotFound): configmaps "spq-network" not found' >&2
            exit 1
        fi
        case "$namespace $jsonpath" in
            old\ *METRICS_PORT*) printf '%s' "${STUB_OLD_METRICS_PORT-9464}"; exit 0 ;;
            *METRICS_PORT*) printf '%s' "${STUB_NEW_METRICS_PORT-9464}"; exit 0 ;;
        esac
        if [ "$namespace" = old ]; then printf '%s' "${STUB_OLD_NETWORK-7}"; else printf '%s' "${STUB_NEW_NETWORK-8}"; fi
        ;;
    "get secret")
        if [ "$namespace" = new ]; then
            [ -z "${STUB_COPIED_BEFORE:-}" ] || echo "secret/$3"
        elif [ "$3" = spq-api-tls ] && [ -n "$jsonpath" ]; then
            printf '{"kind":"Secret","data":{"tls.key":"a2V5a2V5"}}'
        elif [ "$3" = spq-api-tls ]; then
            echo "secret/spq-api-tls"
        fi
        ;;
    "get issuers.cert-manager.io")
        if [ "$namespace" = new ]; then
            [ -z "${STUB_COPIED_BEFORE:-}" ] || echo "issuer.cert-manager.io/$3"
            exit 0
        fi
        if [ -n "${STUB_NO_ISSUER:-}" ]; then
            echo 'Error from server (NotFound): issuers.cert-manager.io "letsencrypt" not found' >&2
            exit 1
        fi
        if [ -n "$jsonpath" ]; then printf '{"kind":"Issuer","spec":{}}'; else echo "issuer.cert-manager.io/$3"; fi
        ;;
    "get -f") echo "ingress.networking.k8s.io/api" ;;
    "get statefulset,deployment,persistentvolumeclaim,ingress")
        printf 'statefulset.apps/producer\npersistentvolumeclaim/data-producer-0\n'
        ;;
    "get pods") echo "producer-0   0/1   CrashLoopBackOff" ;;
    "get --request-timeout="*)
        reads=$(cat "$STUB_DIR/reads-$namespace" 2>/dev/null || echo 0)
        echo $((reads + 1)) >"$STUB_DIR/reads-$namespace"
        if [ "$namespace" = old ]; then height=500; else height=$reads; fi
        echo "spq_chain_height $height"
        ;;
    "apply -k")
        # Whether the applied manifests carry a development network, and its number.
        grep -E '^  (DEVNET|NETWORK):' "$3/config.yaml" >>"$STUB_DIR/applied-networks" || true
        ;;
    "apply -f")
        case "$3" in
            */private/*)
                cp "$3" "$STUB_DIR/copied-$(basename "$3")"
                ls -l "$3" | cut -c1-10 >>"$STUB_DIR/copied-modes"
                ;;
        esac
        ;;
    "rollout status")
        if [ "$3" = "statefulset/${STUB_NOT_READY:-}" ]; then
            echo "error: timed out waiting for the condition" >&2
            exit 1
        fi
        ;;
    "wait --for=condition=Ready")
        if [ -n "${STUB_ISSUER_NOT_READY:-}" ]; then
            echo "error: timed out waiting for the condition on issuers/letsencrypt" >&2
            exit 1
        fi
        ;;
    "delete ingress.networking.k8s.io/api") ;;
    "delete -f")
        if [ -n "${STUB_DELETION_FAILS:-}" ]; then
            echo "error: timed out waiting for the condition on services/api-ingress" >&2
            exit 1
        fi
        ;;
    *) echo "the stand-in for kubectl has no answer to: $*" >&2; exit 1 ;;
esac
"##;

/// Stands in for `docker`: it records its arguments.
const DOCKER_STUB: &str = "#!/usr/bin/env bash\necho \"docker $*\" >>\"$STUB_DIR/calls\"\n";

/// Stands in for `git`: the commit is `COMMIT`, on a tree without changes.
const GIT_STUB: &str = r#"#!/usr/bin/env bash
case "$*" in
    *"rev-parse --short HEAD") echo abc1234 ;;
    *"status --porcelain") ;;
    *) echo "the stand-in for git has no answer to: $*" >&2; exit 1 ;;
esac
"#;
const COMMIT: &str = "abc1234";

/// Stands in for `sleep`, so a test does not wait between two reads of the height.
const SLEEP_STUB: &str = "#!/usr/bin/env bash\n";

const REGISTRY: &str = "registry.test:5000/team";
const IMAGE: &str = "registry.test:5000/team/spq-devnet:v1";
/// The devnet tools image the run builds beside the node's, for the miner and the simulator.
const TOOLS_IMAGE: &str = "registry.test:5000/team/spq-devnet-tools:v1";
/// What a call on a namespace starts with.
const OLD: &str = "kubectl --context test-context --namespace old";
const NEW: &str = "kubectl --context test-context --namespace new";
const COPY: &str = "<copy of deploy/k8s>";
const INGRESS: &str = "<ingress file>";

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// One run of the script.
struct Run {
    exit_code: i32,
    stdout: String,
    stderr: String,
    /// The calls of `kubectl` and `docker`, in order, each as its command line, with what
    /// differs from run to run named: `<copy of deploy/k8s>`, `<private directory>`,
    /// `<ingress file>` and `--timeout=<left>`.
    calls: Vec<String>,
    stub_dir: tempfile::TempDir,
}

impl Run {
    /// The calls that change something: every one but a read.
    fn changes(&self) -> Vec<&str> {
        self.calls
            .iter()
            .map(String::as_str)
            .filter(|call| {
                let words: Vec<&str> = call.split_whitespace().collect();
                let words = match words.as_slice() {
                    ["kubectl", "--context", _, "--namespace", _, rest @ ..] => rest,
                    ["kubectl", "--context", _, rest @ ..] => rest,
                    other => other,
                };
                !matches!(
                    words,
                    ["get", ..]
                        | ["wait", ..]
                        | ["rollout", "status", ..]
                        | ["kubectl", "config", "get-contexts", ..]
                        | ["kubectl", "kustomize", ..]
                )
            })
            .collect()
    }

    /// The lines of standard output that say what `--dry-run` would do.
    fn would(&self) -> Vec<String> {
        let ingress = self.ingress_file();
        self.stdout
            .lines()
            .filter(|line| line.starts_with("would "))
            .map(|line| line.replace(ingress.to_str().unwrap(), INGRESS))
            .collect()
    }

    fn kept(&self, name: &str) -> String {
        fs::read_to_string(self.stub_dir.path().join(name)).unwrap_or_default()
    }

    fn ingress_file(&self) -> PathBuf {
        self.stub_dir.path().join("api-ingress.yaml")
    }
}

/// What the Ingress file of a run is.
#[derive(Clone, Copy, PartialEq)]
enum Ingress {
    /// No `--ingress-file`.
    None,
    /// The repository's `api-ingress.yaml`, which names no reserved address.
    Shipped,
    /// The same with a reserved address named.
    ReservedAddress,
    /// The same with a namespace in its metadata.
    NamesANamespace,
    /// The same with the certificate's Secret named on a line the script does not read.
    SecretNameNotRead,
    /// The same with a second certificate's Secret named after the first.
    TwoSecretNames,
}

/// Runs the script on the namespaces `old` and `new` with `args`, `typed` on its standard
/// input, and `env` for the stand-ins.
fn move_devnet(args: &[&str], ingress: Ingress, typed: &str, env: &[(&str, &str)]) -> Run {
    let mut all = vec![
        "--context",
        "test-context",
        "--old-namespace",
        "old",
        "--new-namespace",
        "new",
    ];
    all.extend_from_slice(args);
    run_script(&all, ingress, typed, env)
}

fn run_script(args: &[&str], ingress: Ingress, typed: &str, env: &[(&str, &str)]) -> Run {
    let stub_dir = tempfile::tempdir().unwrap();
    let bin_dir = stub_dir.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    for (name, text) in [
        ("kubectl", KUBECTL_STUB),
        ("docker", DOCKER_STUB),
        ("git", GIT_STUB),
        ("sleep", SLEEP_STUB),
    ] {
        let path = bin_dir.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let tmp_dir = stub_dir.path().join("tmp");
    fs::create_dir(&tmp_dir).unwrap();
    let mut path = bin_dir.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let ingress_file = stub_dir.path().join("api-ingress.yaml");
    let shipped =
        fs::read_to_string(repository_root().join("deploy/k8s/api-ingress.yaml")).unwrap();
    let class = "    kubernetes.io/ingress.class: gce\n";
    assert!(shipped.contains(class));
    let text = match ingress {
        Ingress::None | Ingress::Shipped => shipped,
        Ingress::ReservedAddress => shipped.replace(
            class,
            &format!("{class}    kubernetes.io/ingress.global-static-ip-name: spq-api-address\n"),
        ),
        Ingress::SecretNameNotRead => shipped.replace(
            "      secretName: spq-api-tls\n",
            "      secretName: !!str spq-api-tls\n",
        ),
        Ingress::TwoSecretNames => format!("{shipped}    - secretName: another-tls\n"),
        Ingress::NamesANamespace => shipped.replacen(
            "  name: api-ingress\n",
            "  name: api-ingress\n  namespace: old\n",
            1,
        ),
    };
    fs::write(&ingress_file, text).unwrap();
    let mut args: Vec<&str> = args.to_vec();
    if ingress != Ingress::None {
        args.extend(["--ingress-file", ingress_file.to_str().unwrap()]);
    }

    let mut child = Process::new("bash")
        // By a relative path, as an operator at the repository root runs it.
        .arg("deploy/k8s/move-devnet-to-namespace.sh")
        .current_dir(repository_root())
        .args(&args)
        .env_clear()
        .env("PATH", path)
        .env("STUB_DIR", stub_dir.path())
        // Where the script makes its temporary directory, so its paths are told from others.
        .env("TMPDIR", &tmp_dir)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(typed.as_bytes())
        // A run that is refused exits without reading, and may have closed the pipe by now.
        .unwrap_or_default();
    let output = child.wait_with_output().unwrap();

    // Whatever the outcome, nothing of the run is left: no copy, no Secret's file.
    let left: Vec<_> = fs::read_dir(&tmp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(left, Vec::<PathBuf>::new());

    let calls = fs::read_to_string(stub_dir.path().join("calls")).unwrap_or_default();
    Run {
        exit_code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        calls: calls
            .lines()
            .map(|call| {
                call.split(' ')
                    .map(|word| named_word(word, &tmp_dir, &ingress_file))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect(),
        stub_dir,
    }
}

/// `word` of a recorded call with what differs from run to run named.
fn named_word(word: &str, tmp_dir: &Path, ingress_file: &Path) -> String {
    for timeout in ["--timeout=", "--request-timeout="] {
        if word.starts_with(timeout) {
            return format!("{timeout}<left>");
        }
    }
    if Path::new(word) == ingress_file {
        return INGRESS.to_string();
    }
    // The script's directory is one random name under `tmp_dir`.
    let Some(in_work_dir) = word
        .strip_prefix(tmp_dir.to_str().unwrap())
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split_once('/'))
        .map(|(_, in_work_dir)| in_work_dir)
    else {
        return word.to_string();
    };
    if let Some(file) = in_work_dir.strip_prefix("private/") {
        format!("<private directory>/{file}")
    } else if let Some(rest) = in_work_dir.strip_prefix("k8s") {
        format!("{COPY}{rest}")
    } else {
        word.to_string()
    }
}

const BUILD_ARGS: [&str; 4] = ["--registry", REGISTRY, "--tag", "v1"];

fn with_build_args(extra: &[&'static str]) -> Vec<&'static str> {
    let mut args = BUILD_ARGS.to_vec();
    args.extend_from_slice(extra);
    args
}

/// The changes that start the new network, in order.
fn changes_that_start_the_new_network() -> Vec<String> {
    let root = repository_root();
    let root = root.display();
    vec![
        format!(
            "docker build --build-arg SPQ_NODE_COMMIT={COMMIT} --target node -t {IMAGE} {root}"
        ),
        format!("docker push {IMAGE}"),
        format!(
            "docker build --build-arg SPQ_NODE_COMMIT={COMMIT} --target devnet-tools -t {TOOLS_IMAGE} {root}"
        ),
        format!("docker push {TOOLS_IMAGE}"),
        "kubectl --context test-context create namespace new".to_string(),
        format!("{NEW} apply -k {COPY}"),
    ]
}

/// The changes that move the address, in order.
fn changes_that_move_the_address() -> Vec<String> {
    vec![
        format!("{NEW} apply -f <private directory>/letsencrypt.json"),
        format!("{NEW} apply -f <private directory>/spq-api-tls.json"),
        format!("{OLD} delete ingress.networking.k8s.io/api --ignore-not-found --timeout=<left>"),
        format!("{OLD} delete -f {INGRESS} --ignore-not-found --timeout=<left>"),
        format!("{NEW} apply -f {INGRESS}"),
    ]
}

const DELETION_OF_THE_OLD_NAMESPACE: &str =
    "kubectl --context test-context delete namespace old --timeout=<left>";

/// The calls of `run` that change something in the old namespace or delete it.
fn changes_to_the_old_namespace(run: &Run) -> Vec<&str> {
    run.changes()
        .into_iter()
        .filter(|call| call.contains("--namespace old") || call.contains("namespace old "))
        .collect()
}

#[test]
fn a_dry_run_prints_every_change_and_makes_none() {
    let run = move_devnet(
        &with_build_args(&["--dry-run"]),
        Ingress::ReservedAddress,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    // A dry run moves nothing and does not say it did.
    assert!(!run.stdout.contains("now belongs to"), "{}", run.stdout);
    assert!(
        !run.stdout.contains("The Ingress of new gets"),
        "{}",
        run.stdout
    );

    let root = repository_root();
    let root = root.display();
    let mut expected = vec![
        format!(
            "would run: docker build --build-arg SPQ_NODE_COMMIT={COMMIT} --target node -t {IMAGE} {root}"
        ),
        format!("would run: docker push {IMAGE}"),
        format!(
            "would run: docker build --build-arg SPQ_NODE_COMMIT={COMMIT} --target devnet-tools -t {TOOLS_IMAGE} {root}"
        ),
        format!("would run: docker push {TOOLS_IMAGE}"),
        "would run: kubectl --context test-context create namespace new".to_string(),
        format!("would run: {NEW} apply -k {COPY}"),
    ];
    for workload in ["producer", "tx-simulator"] {
        expected.push(format!(
            "would run: {NEW} rollout status statefulset/{workload} --timeout=1200s"
        ));
    }
    expected.extend([
        format!(
            "would read: {NEW} get --raw /api/v1/namespaces/new/pods/producer-0:9464/proxy/metrics, every 5 seconds, until spq_chain_height has grown by 3"
        ),
        "would copy: the issuer letsencrypt from old to new, through a file only its owner reads"
            .to_string(),
        "would copy: the certificate's Secret spq-api-tls from old to new, through a file only its owner reads"
            .to_string(),
        format!(
            "would run: {OLD} delete ingress.networking.k8s.io/api --ignore-not-found --timeout=1200s"
        ),
        format!("would run: {OLD} delete -f {INGRESS} --ignore-not-found --timeout=1200s"),
        format!("would run: {NEW} apply -f {INGRESS}"),
        "would run: kubectl --context test-context delete namespace old --timeout=1200s".to_string(),
    ]);
    assert_eq!(run.would(), expected);

    for line in [
        "context:        test-context",
        "old namespace:  old, network 7, registry.test/spq-devnet:v0",
        "new namespace:  new, which will be made",
        "new network:    8, registry.test:5000/team/spq-devnet:v1 and registry.test:5000/team/spq-devnet-tools:v1 (commit abc1234)",
        "address:        the reserved address 'spq-api-address' moves with the Ingress",
        "    ingress.networking.k8s.io/api",
        "--dry-run: nothing was changed.",
    ] {
        assert!(
            run.stdout.lines().any(|shown| shown == line),
            "no line '{line}' in:\n{}",
            run.stdout
        );
    }
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn a_namespace_that_is_not_named_or_an_option_out_of_range_is_refused_before_anything_runs() {
    let context = ["--context", "test-context"];
    let refusals: Vec<(Vec<&str>, Ingress, &str)> = vec![
        (
            [
                &["--old-namespace", "old", "--new-namespace", "new"][..],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "--context is required",
        ),
        (
            [&context[..], &["--new-namespace", "new"], &BUILD_ARGS].concat(),
            Ingress::None,
            "--old-namespace is required",
        ),
        (
            [&context[..], &["--old-namespace", "old"], &BUILD_ARGS].concat(),
            Ingress::None,
            "--new-namespace is required",
        ),
        (
            [
                &context[..],
                &["--old-namespace", "old", "--new-namespace", "old"],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "are both 'old'",
        ),
        (
            [
                &context[..],
                &["--old-namespace", "old", "--new-namespace", "New"],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "'New' is not a namespace name",
        ),
        (
            [
                &context[..],
                &["--old-namespace", "old", "--new-namespace", "new"],
            ]
            .concat(),
            Ingress::None,
            "--registry is required",
        ),
        (
            [
                &context[..],
                &[
                    "--old-namespace",
                    "old",
                    "--new-namespace",
                    "new",
                    "--network",
                    "08",
                ],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "--network takes a whole number",
        ),
        (
            [
                &context[..],
                &[
                    "--old-namespace",
                    "old",
                    "--new-namespace",
                    "new",
                    "--network",
                    "1234567890123456789",
                ],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "--network takes a whole number",
        ),
        (
            [
                &context[..],
                &[
                    "--old-namespace",
                    "old",
                    "--new-namespace",
                    "new",
                    "--ingress-file",
                    "/no/such/file",
                ],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "is not a file",
        ),
        (
            [
                &context[..],
                &["--old-namespace", "old", "--new-namespace", "new"],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::NamesANamespace,
            "names a namespace",
        ),
        (
            [
                &context[..],
                &["--old-namespace", "old", "--new-namespace", "new", "--yes"],
                &BUILD_ARGS,
            ]
            .concat(),
            Ingress::None,
            "unknown argument '--yes'",
        ),
        (
            [
                &context[..],
                &[
                    "--old-namespace",
                    "old",
                    "--new-namespace",
                    "new",
                    "--resume",
                    "--network",
                    "9",
                ],
            ]
            .concat(),
            Ingress::None,
            "--network does not go with --resume",
        ),
    ];
    for (args, ingress, reason) in refusals {
        let run = run_script(&args, ingress, "new\nold\n", &[]);
        assert_eq!(run.exit_code, 2, "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.starts_with("refused: "),
            "{args:?}: {}",
            run.stderr
        );
        assert!(run.stderr.contains(reason), "{args:?}: {}", run.stderr);
        assert_eq!(run.calls, Vec::<String>::new(), "{args:?}");
    }
}

#[test]
fn both_confirmations_start_the_new_network_move_the_address_and_delete_the_old_namespace() {
    let run = move_devnet(&BUILD_ARGS, Ingress::ReservedAddress, "new\nold\n", &[]);
    assert_eq!(run.exit_code, 0, "{}", run.stderr);

    let mut expected = changes_that_start_the_new_network();
    expected.extend(changes_that_move_the_address());
    expected.push(DELETION_OF_THE_OLD_NAMESPACE.to_string());
    assert_eq!(run.changes(), expected);

    // The new network has a number of its own, the old one's plus one.
    assert_eq!(
        run.kept("applied-networks"),
        "  DEVNET: \"true\"\n  NETWORK: \"8\"\n"
    );
    // Both networks were shown side by side before the first question.
    let table: Vec<&str> = run
        .stdout
        .lines()
        .skip_while(|line| *line != "==> compare the two networks")
        .skip(1)
        .take(5)
        .collect();
    let row = |name: &str, old: &str, new: &str| format!("{name:<11} {old:<40} {new}");
    assert_eq!(
        table,
        [
            row("", "old", "new"),
            row("namespace", "old", "new"),
            row("image", "registry.test/spq-devnet:v0", IMAGE),
            row("network", "7", "8"),
            row("height", "500", "3"),
        ]
    );
    assert!(
        run.stdout
            .contains("The reserved address 'spq-api-address' now belongs to the Ingress of new"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.ends_with(&format!(
            "done: new runs {IMAGE} and {TOOLS_IMAGE} as network 8, and old is gone.\n"
        )),
        "{}",
        run.stdout
    );
}

#[test]
fn the_certificate_is_copied_through_a_private_file_and_its_key_is_on_no_command_line() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);

    // What was applied to the new namespace is what the old one's objects gave.
    assert_eq!(
        run.kept("copied-spq-api-tls.json"),
        r#"{"kind":"Secret","data":{"tls.key":"a2V5a2V5"}}"#
    );
    assert_eq!(
        run.kept("copied-letsencrypt.json"),
        r#"{"kind":"Issuer","spec":{}}"#
    );
    // The stand-in answers any template, so the two the script asks with are pinned here:
    // the object's kind, its name, and of the old object only `spec`, or `type` and `data`.
    let calls = run.calls.join("\n");
    for template in [
        r#"get issuers.cert-manager.io letsencrypt -o jsonpath={"{"}"apiVersion":"cert-manager.io/v1","kind":"Issuer","metadata":{"{"}"name":"letsencrypt"{"}"},"spec":{.spec}{"}"}"#,
        r#"get secret spq-api-tls -o jsonpath={"{"}"apiVersion":"v1","kind":"Secret","metadata":{"{"}"name":"spq-api-tls"{"}"},"type":"{.type}","data":{.data}{"}"}"#,
    ] {
        assert!(calls.contains(template), "{template} is not in:\n{calls}");
    }
    // Only their owner reads the two files.
    assert_eq!(run.kept("copied-modes"), "-rw-------\n-rw-------\n");
    for shown in [&run.stdout, &run.stderr, &run.calls.join("\n")] {
        assert!(!shown.contains("a2V5a2V5"), "the key was shown");
    }
    // Without a reserved address the operator is told to point the DNS record.
    assert!(
        run.stdout
            .contains("The Ingress of new gets a new address: point the host's DNS record at it"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_new_network_that_does_not_come_up_leaves_the_old_one_untouched() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_NOT_READY", "producer")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert_eq!(run.changes(), changes_that_start_the_new_network());
    assert_eq!(changes_to_the_old_namespace(&run), Vec::<&str>::new());
    assert!(
        run.stderr.ends_with(
            "old was not touched. To look again later: the same command with --resume. To \
             remove the new network: kubectl --context test-context delete namespace new\n\
             FAIL  wait until the pods of producer are ready\n"
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn the_address_is_not_moved_unless_the_new_namespace_is_typed() {
    for typed in ["", "\n", "old\n", "yes\n"] {
        let run = move_devnet(&BUILD_ARGS, Ingress::Shipped, typed, &[]);
        assert_eq!(run.exit_code, 1, "typed {typed:?}: {}", run.stderr);
        assert!(
            run.stderr
                .contains("the address was not moved and both networks run"),
            "typed {typed:?}: {}",
            run.stderr
        );
        assert_eq!(
            run.changes(),
            changes_that_start_the_new_network(),
            "typed {typed:?}"
        );
    }
}

#[test]
fn the_old_namespace_is_not_deleted_unless_its_name_is_typed_at_the_second_question() {
    // The new namespace's name, which answered the first question, does not answer the second.
    for typed in ["new\n", "new\nnew\n", "new\nyes\n"] {
        let run = move_devnet(&BUILD_ARGS, Ingress::Shipped, typed, &[]);
        assert_eq!(run.exit_code, 1, "typed {typed:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("old was not deleted and still runs"),
            "typed {typed:?}: {}",
            run.stderr
        );
        let mut expected = changes_that_start_the_new_network();
        expected.extend(changes_that_move_the_address());
        assert_eq!(run.changes(), expected, "typed {typed:?}");
    }
}

#[test]
fn a_resumed_run_builds_and_applies_nothing_and_goes_on_from_the_wait() {
    let run = move_devnet(
        &["--resume"],
        Ingress::Shipped,
        "new\nold\n",
        &[
            ("STUB_NEW_NAMESPACE_EXISTS", "1"),
            ("STUB_NEW_IMAGE", IMAGE),
        ],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    let mut expected = changes_that_move_the_address();
    expected.push(DELETION_OF_THE_OLD_NAMESPACE.to_string());
    assert_eq!(run.changes(), expected);
    // The new network's pods and chain are looked at again before the questions.
    assert!(
        run.calls.contains(&format!(
            "{NEW} rollout status statefulset/tx-simulator --timeout=<left>"
        )),
        "{:?}",
        run.calls
    );
    assert!(
        run.stdout.contains("the chain is at height 3, from 0\n"),
        "{}",
        run.stdout
    );

    // Without a network in the new namespace there is nothing to resume.
    let run = move_devnet(&["--resume"], Ingress::Shipped, "new\nold\n", &[]);
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("holds no devnet to go on with"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn a_new_namespace_that_exists_is_refused_so_the_run_removes_only_what_it_made() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_NEW_NAMESPACE_EXISTS", "1")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("the namespace new exists: name one that does not"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn a_new_namespace_that_holds_a_devnet_is_not_built_over() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[
            ("STUB_NEW_NAMESPACE_EXISTS", "1"),
            ("STUB_NEW_IMAGE", IMAGE),
        ],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("already holds a devnet"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn the_new_network_never_takes_the_old_networks_number() {
    let run = move_devnet(
        &with_build_args(&["--network", "7", "--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("the new network would have the old one's NETWORK, 7"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());

    // A number of the operator's is the one applied.
    let run = move_devnet(
        &with_build_args(&[
            "--network",
            "42",
            "--yes-move-address",
            "--yes-delete-old",
            "--blocks",
            "0",
        ]),
        Ingress::None,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert_eq!(
        run.kept("applied-networks"),
        "  DEVNET: \"true\"\n  NETWORK: \"42\"\n"
    );

    // An old network whose ConfigMap names no NETWORK is of the node's default, 1.
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old", "--blocks", "0"]),
        Ingress::None,
        "",
        &[("STUB_OLD_NETWORK", "")],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert_eq!(
        run.kept("applied-networks"),
        "  DEVNET: \"true\"\n  NETWORK: \"2\"\n"
    );

    // One that names something else, or has no ConfigMap, stops the run.
    for (env, reason) in [
        (
            ("STUB_OLD_NETWORK", "seven"),
            "has no devnet whose NETWORK this script reads",
        ),
        (
            ("STUB_OLD_NO_CONFIGMAP", "1"),
            "not found\nFAIL  read the cluster\n",
        ),
    ] {
        let run = move_devnet(
            &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
            Ingress::None,
            "",
            &[env],
        );
        assert_eq!(run.exit_code, 1, "{env:?}: {}", run.stderr);
        assert!(run.stderr.contains(reason), "{env:?}: {}", run.stderr);
        assert_eq!(run.changes(), Vec::<&str>::new(), "{env:?}");
    }
}

#[test]
fn an_issuer_the_old_namespace_lacks_stops_the_run_before_anything_changes() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_NO_ISSUER", "1")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr.ends_with("not found\nFAIL  read the cluster\n"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn without_an_ingress_file_the_address_is_left_and_the_old_namespace_still_needs_its_name() {
    let run = move_devnet(&BUILD_ARGS, Ingress::None, "old\n", &[]);
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    let mut expected = changes_that_start_the_new_network();
    expected.push(DELETION_OF_THE_OLD_NAMESPACE.to_string());
    assert_eq!(run.changes(), expected);
    assert!(
        run.stdout
            .contains("The address is not moved: no --ingress-file was given.\n"),
        "{}",
        run.stdout
    );
    // What goes with the namespace was listed before the question.
    assert!(
        run.stdout
            .contains("    persistentvolumeclaim/data-producer-0\n"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_resumed_run_stops_on_a_new_network_without_a_number_of_its_own() {
    // A ConfigMap that names no NETWORK is of the node's default, 1.
    for (old_network, new_network, reason) in [
        ("7", "seven", "has no NETWORK this script reads"),
        ("7", "7", "has the old one's NETWORK, 7"),
        ("1", "", "has the old one's NETWORK, 1"),
    ] {
        let run = move_devnet(
            &["--resume", "--yes-move-address", "--yes-delete-old"],
            Ingress::Shipped,
            "",
            &[
                ("STUB_NEW_NAMESPACE_EXISTS", "1"),
                ("STUB_NEW_IMAGE", IMAGE),
                ("STUB_OLD_NETWORK", old_network),
                ("STUB_NEW_NETWORK", new_network),
            ],
        );
        assert_eq!(run.exit_code, 1, "{new_network:?}: {}", run.stderr);
        assert!(
            run.stderr.contains(reason),
            "{new_network:?}: {}",
            run.stderr
        );
        assert_eq!(run.changes(), Vec::<&str>::new(), "{new_network:?}");
    }
}

#[test]
fn a_resumed_run_does_not_copy_over_what_an_earlier_run_copied() {
    let run = move_devnet(
        &["--resume", "--yes-move-address", "--yes-delete-old"],
        Ingress::Shipped,
        "",
        &[
            ("STUB_NEW_NAMESPACE_EXISTS", "1"),
            ("STUB_NEW_IMAGE", IMAGE),
            ("STUB_COPIED_BEFORE", "1"),
        ],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    let mut expected = changes_that_move_the_address()[2..].to_vec();
    expected.push(DELETION_OF_THE_OLD_NAMESPACE.to_string());
    assert_eq!(run.changes(), expected);
}

#[test]
fn a_secret_name_the_script_does_not_read_stops_the_run_before_anything_changes() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::SecretNameNotRead,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("names 'secretName' on a line this script does not read"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn an_issuer_that_is_not_ready_in_the_new_namespace_stops_the_move_before_the_old_ingress_goes() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_ISSUER_NOT_READY", "1")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("the issuer letsencrypt is not ready in new"),
        "{}",
        run.stderr
    );
    // The new network came up: the advice is to go on, not to remove it.
    assert!(
        run.stderr.ends_with(
            "To go on once the cause is fixed: the same command with --resume\n\
             FAIL  copy the issuer and the certificate to new\n"
        ),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("delete namespace"), "{}", run.stderr);
    assert_eq!(changes_to_the_old_namespace(&run), Vec::<&str>::new());
}

#[test]
fn a_deletion_of_the_old_ingress_that_fails_says_how_to_finish_and_keeps_the_old_namespace() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_DELETION_FAILS", "1")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    let ingress = run.ingress_file();
    assert!(
        run.stderr.ends_with(&format!(
            "To finish by hand: kubectl --context test-context --namespace new apply -f {}\n\
             FAIL  delete the Ingress in old\n",
            ingress.display()
        )),
        "{}",
        run.stderr
    );
    assert!(
        !run.changes().contains(&DELETION_OF_THE_OLD_NAMESPACE),
        "{:?}",
        run.calls
    );
    assert!(
        !run.changes()
            .contains(&format!("{NEW} apply -f {INGRESS}").as_str()),
        "{:?}",
        run.calls
    );
}

#[test]
fn a_resumed_run_waits_for_the_issuer_an_earlier_run_copied() {
    let run = move_devnet(
        &["--resume", "--yes-move-address", "--yes-delete-old"],
        Ingress::Shipped,
        "",
        &[
            ("STUB_NEW_NAMESPACE_EXISTS", "1"),
            ("STUB_NEW_IMAGE", IMAGE),
            ("STUB_COPIED_BEFORE", "1"),
            ("STUB_ISSUER_NOT_READY", "1"),
        ],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("the issuer letsencrypt is not ready in new"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

#[test]
fn a_resumed_run_reads_the_chain_on_the_port_the_new_network_serves() {
    let resumed = [
        ("STUB_NEW_NAMESPACE_EXISTS", "1"),
        ("STUB_NEW_IMAGE", IMAGE),
    ];
    let run = move_devnet(
        &["--resume", "--dry-run"],
        Ingress::Shipped,
        "",
        &[resumed[0], resumed[1], ("STUB_NEW_METRICS_PORT", "9999")],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(
        run.stdout.contains("pods/producer-0:9999/proxy/metrics"),
        "{}",
        run.stdout
    );

    let run = move_devnet(
        &["--resume", "--dry-run"],
        Ingress::Shipped,
        "",
        &[resumed[0], resumed[1], ("STUB_NEW_METRICS_PORT", "")],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("gives the METRICS_PORT ''"),
        "{}",
        run.stderr
    );
}

#[test]
fn each_network_s_height_is_read_on_its_own_port() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::Shipped,
        "",
        &[("STUB_OLD_METRICS_PORT", "9001")],
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    let calls = run.calls.join("\n");
    assert!(
        calls.contains("/api/v1/namespaces/old/pods/producer-0:9001/proxy/metrics"),
        "{calls}"
    );
    assert!(
        calls.contains("/api/v1/namespaces/new/pods/producer-0:9464/proxy/metrics"),
        "{calls}"
    );
    assert!(
        !calls.contains("namespaces/new/pods/producer-0:9001"),
        "{calls}"
    );
}

#[test]
fn a_second_secret_name_stops_the_run_before_anything_changes() {
    let run = move_devnet(
        &with_build_args(&["--yes-move-address", "--yes-delete-old"]),
        Ingress::TwoSecretNames,
        "",
        &[],
    );
    assert_eq!(run.exit_code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("names 'secretName' on 2 lines"),
        "{}",
        run.stderr
    );
    assert_eq!(run.changes(), Vec::<&str>::new());
}

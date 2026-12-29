# Running a devnet on Kubernetes

A network of block producers that also serve the API, each in its own pod with its own volume and a
miner beside it, one transaction simulator, and optionally a prover with its proving workers (see
"The prover").

| File | What |
|---|---|
| `../../Dockerfile` | The two images: the node's (`spq-devnet`), which alone runs the node (`docs/DEVNET.md`, "A node in Docker") and which the producers and the syncer run with `entrypoint.sh` as their `command`, and the devnet tools' (`spq-miner`, `spq-tx-simulator`, `spq-faucet`, target `devnet-tools`), whose entrypoint is `entrypoint.sh`, which the miners and the simulator run. |
| `entrypoint.sh` | Turns a pod's environment into its command line. |
| `config.yaml` | The network's parameters, shared by every pod. |
| `producers.yaml` | The producers: a StatefulSet (`producer-0`, `producer-1`, …) whose pods each hold a node and its miner ("The miner"), its headless Service, and the Service `api` over the producers that are ready ("The API"). |
| `tx-simulator.yaml` | The transaction simulator: one pod. |
| `api-ingress.yaml` | An HTTPS address for the API outside the cluster, on GKE. Applied on its own. |
| `kustomization.yaml` | Ties them together and names the image. |
| `start-devnet-over.sh` | Builds and pushes the image of the current commit and starts the devnet over on it: "Deploy" and "Start over" in one run. |
| `move-devnet-to-namespace.sh` | Starts the new network in another namespace beside the old one, and moves the address and deletes the old namespace only once the new one works. See "Replace a devnet beside it". |
| `devnet-steps.sh` | The steps the scripts share (build and push, apply, the waits). Sourced by them, not run. |
| `pod-monitoring.yaml` | Has Google Managed Prometheus scrape the pods' metrics. Applied on its own. |
| `dashboard.json` | A Google Cloud Monitoring dashboard over those metrics. Created with `gcloud`. |
| `prover/` | The prover, its proving workers and a node that syncs from genesis, the first two from their own image. Applied on their own; see "The prover". |

A rolling update to a new image restarts every pod on its volume, and all of them come back on
the same chain and carry on. On GKE a miner does about 564,000 hashes a second on one core,
which the node's default starting difficulty, the testnet's, is set for.

**An image that changes the chain or the storage format cannot be rolled out over a running
devnet**: deploy it with "Start over" under Operate, which says why and what a pod logs. The one
exception is an image that changes the rules from a height on: roll it out over every pod before the
chain reaches the height. See "Upgrading a network" in [`docs/DEVNET.md`](../../docs/DEVNET.md).

## How the pods find each other

Producer `i` is always `producer-<i>.producers:9000`, whatever IP its pod has. Producer `i` dials
the producers before it by that name, and the transaction simulator dials all of them. The miner is
no node: it calls the mining calls of the producer in its own pod, on `127.0.0.1:9550`, which no
other pod reaches. A name is resolved again every 5 seconds
and a peer that is down is dialed again every 5 seconds, so pods can start, stop and restart in any
order.

The transaction simulator deals its accounts out over the producers it is connected to and announces
each account's payments to one producer only; the others learn them by relay. When a producer goes
away its accounts move to the remaining ones. Set `SPLIT_ACCOUNTS: "false"` to announce every
payment to all producers.

## The API

Every producer serves the [wallet and explorer RPC](../../docs/API.md#wallet-and-explorer-rpc)
on port 9545 and relays submitted transactions to the other producers. Inside the cluster it is
`http://api:9545/v0`, a Service that sends each request to a producer that is ready. The
producers are each at their own head, a block apart at times, so two reads in a row may differ
by the newest block. From a laptop:

```
kubectl port-forward -n <namespace> svc/api 9545
curl -s -H 'Content-Type: application/json' http://127.0.0.1:9545/v0 \
    -d '{"jsonrpc":"2.0","id":1,"method":"spq_getHead","params":{}}'
```

A producer is ready when `GET /health` answers 200: it is synced at its best stored head and has
a connected peer that accepts transaction announcements. A producer that is not ready is still
dialed by its peers.
`kubectl port-forward` to the Service picks a pod without asking whether it is ready.

**Demo accounts.** Genesis funds the demo faucet at index 0 and the simulator source
at 1. The demo wallet can mint from the faucet to shared accounts 500 to 511 or
to your own address. The simulator derives a separate set of workers per instance.

**An address outside the cluster.** `api-ingress.yaml` is a GKE Ingress with a certificate, a
Service for it, a BackendConfig whose health check is `GET /health`, and a FrontendConfig that
redirects HTTP to HTTPS. Set its host name and the name of a cert-manager issuer, then
`kubectl apply -n <namespace> -f api-ingress.yaml`; the file's comments say what else it needs.
The load balancer keeps port 80 open and answers it with a redirect, so an issuer that
validates over HTTP (ACME HTTP-01) can fill the certificate, now and at each renewal, and the
API itself is served on HTTPS only. Whoever reaches the address can call the API (see
"Limits"); to limit who does, or how often, attach a Cloud Armor policy in the BackendConfig.
Submissions come on a path of their own, `POST /v0/submit`, one per request, so a rule on
`request.path == '/v0/submit'` can limit them per client more tightly than the reads on `/v0`.

With a Let's Encrypt issuer over HTTP-01, expect the load balancer's address and the
certificate within about ten minutes of the apply, and the load balancer to serve the
certificate a few minutes after that; until then it serves a temporary self-signed one. Once
it does, from outside, `GET /health` answers 200, a call to `/v0` returns the head, plain HTTP
answers 308, and a browser's preflight 204.

## Deploy

CI builds both images and pushes them to the Artifact Registry repository that the repository
variable `IMAGE_REPOSITORY` names (`.github/workflows/publish-images.yml`): on a version tag
such as `v0.1.0`, as `<image>:v0.1.0` and `<image>:<short commit>`, and on a run by hand from
the Actions tab, as `<image>:<short commit>` alone. To build one yourself:

`start-devnet-over.sh` does all of this section and "Start over" in one run, on a namespace
that has a devnet and on one that has none:

```bash
deploy/k8s/start-devnet-over.sh --context <context> --namespace <namespace> --registry <registry>
```

It builds the two images from the working tree and pushes them as `<registry>/spq-devnet:<commit>`
and `<registry>/spq-devnet-tools:<commit>`, deletes the devnet's workloads, what an older devnet
has that these manifests dropped ("A devnet deployed before the miners ran beside the
producers"), and the volumes of the producers and the transaction simulator, applies the
manifests with the new image, and waits until every pod is ready and the chain has grown by 3 blocks. A step that fails is
named, with what the failing command printed.

- It acts on the context and the namespace named on its command line, never on what `kubectl`
  points at, and both are required.
- Before it changes anything it prints the context, the namespace, the image that runs now and
  every object it will delete, and goes on only when the namespace's name is typed (`--yes`
  skips the question). Nothing is deleted before the image is pushed, and the volumes deleted
  are the ones that were shown: if the set changed meanwhile, the run stops.
- `--dry-run` reads the cluster, prints the same and every command that would change
  something, and changes nothing.
- The image is named in a temporary copy of this directory: `kustomization.yaml` in the
  checkout is not edited.
- `--with-prover` starts the prover over as well ("Operate the prover"), on
  `<registry>/spq-prover:<commit>`, which it builds and pushes. Without it the prover is left
  as it is, on a chain that is gone.
- The image's tag is the commit, so the working tree must have no uncommitted change, or
  `--tag` names the image. A node that has pulled a tag does not pull it again: to push
  another image of the same commit (after a build for the wrong platform, say), give a new
  `--tag`.
- `--platform linux/amd64` builds for a cluster of x86-64 machines from an Apple silicon
  laptop. `--tag`, `--blocks` and `--timeout-secs` are described at the top of the script.

Of `config.yaml` (below) it sets `GENESIS_TIMESTAMP` alone. It does not apply
`pod-monitoring.yaml` or `api-ingress.yaml`, and of the miner of "A devnet deployed before the
miner was on the mining calls" it deletes the StatefulSet alone, not its Service or volume. By hand, the steps are:

```
# From the repository root. The build argument is the commit the API's spq_getNetwork reports.
docker build --build-arg SPQ_NODE_COMMIT=$(git rev-parse --short HEAD) \
    -t <registry>/spq-devnet:<tag> .
docker build --build-arg SPQ_NODE_COMMIT=$(git rev-parse --short HEAD) \
    --target devnet-tools -t <registry>/spq-devnet-tools:<tag> .
docker push <registry>/spq-devnet:<tag>
docker push <registry>/spq-devnet-tools:<tag>

cd deploy/k8s
kustomize edit set image spq-devnet=<registry>/spq-devnet:<tag> \
    spq-devnet-tools=<registry>/spq-devnet-tools:<tag>
kubectl apply -n <namespace> -k .
```

Before the first deployment, check `config.yaml`. A devnet that already runs
the miners that were peers is moved first: "A devnet deployed before the miner was on the
mining calls".

`config.yaml` sets `DEVNET: "true"`: the network is a development network, of the node's
default values. With `DEVNET: "false"`, or without it, the
nodes join the testnet and do not start if one of the settings below is set. The simulator then
does not start without its source account's key, which `tx-simulator.yaml` does not mount: mount
it and set `SOURCE_KEY_FILE` to its path, or take `tx-simulator.yaml` out of
`kustomization.yaml`. The Helm chart (`deploy/helm/starknet-l1`) mounts it from a secret store. For a devnet of
other values, add any of these to `config.yaml`; each must be the same on every node, and
changing one starts a different chain:

- `CHAIN_ID` defaults to `SNL1_DEVNET`. Set a distinct ID for independent devnets, using 1–32
  uppercase ASCII letters, digits or underscores. `SNL1_MAINNET` and `SNL1_TESTNET` are reserved.
- `GENESIS_TIMESTAMP`: the genesis block's timestamp, in seconds since the Unix epoch: when the
  network starts. `start-devnet-over.sh` and `move-devnet-to-namespace.sh` set a development
  network's to the time they apply, in their copy of `config.yaml`, and print it. Add the line
  they print to your `config.yaml` before any later `kubectl apply -k`: without it the pods
  restart on another genesis block, which their volumes refuse. A first deployment by hand
  sets it to `date +%s`. Default 1762000000, which is long past: a network that starts on it
  makes a block a second at almost no difficulty for weeks, until it has made up the blocks due
  since then. The testnet's timestamp and genesis hash are compiled into the node. Keep both
  values when resuming that chain.

  For a fresh testnet, set `TESTNET_PARAMS.genesis_timestamp` to the planned start time in
  [testnet_preset.rs](../../crates/starknet-pq-devnet/src/testnet_preset.rs). From the repository
  root, run `cargo test --locked -p starknet-pq-devnet --lib the_preset_has_the_pinned_genesis_hash`.
  With the old pin, the assertion fails. Its `left` value is the computed hash and `right` is the
  old pin. Copy the 32 bytes from `left` into `TESTNET_GENESIS_HASH` in the same file, in order,
  one pair of hex digits per byte. Rerun the test and check it passes before building the nodes.
- `BLOCK_INTERVAL_SECS`: see "Tune" below. Default 20.
- `MIN_PRICE` and `MAX_PRICE` bound bids in base units per gas. Defaults are
  `100000000000` and `1300000000000000`. The maximum excludes alerts.
- `DIFFICULTY`: where the difficulty starts, in expected hashes per block (default
  36,000,000, for three miners of one GKE core). The adjustment
  corrects it, so any value from 2 up works; one near `miners × hash rate of one miner ×
  BLOCK_INTERVAL_SECS` starts at the right pace. For every factor of 2 it is too low or too
  high, the chain settles 60 blocks ahead of its schedule or behind it, at the right pace.

Always set `PRODUCERS`, together with `replicas` in `producers.yaml`: the two must be equal.
The nodes listen on port 9000, which the Services and container ports name: `PORT` moves it
only together with them.

The cluster must provide: a storage class (the manifests use the default one, 20 GiB per
pod), a node pool where a producer's pod gets two cores, one for its node and one for its
miner's hashing, and is not preempted, and pod-to-pod TCP on port 9000 inside the namespace.

If something in the cluster rewrites resource requests when a pod is created, as a rightsizing tool
does, exclude the namespace from it. Hashing (the miner) and signing (the transaction simulator)
each keep a core busy, so a pod given less runs at that speed only while its node has the CPU to
spare. To see what a pod got:
`kubectl get pod -n <namespace> tx-simulator-0 -o jsonpath='{.spec.containers[0].resources}'`.

On GKE the default storage class (`standard-rwo`) makes Persistent Disks, which N4 machines
cannot attach, so the pods with a volume keep off the `n4` machine family (`affinity` in
`producers.yaml` and `tx-simulator.yaml`). Drop that if the volumes are Hyperdisks.

### A devnet deployed before the transaction simulator was renamed

Its transaction simulator is the StatefulSet `wallet`, which these manifests no longer hold:
`kubectl apply` alone leaves it running beside `tx-simulator`, both signing for the same
accounts. `start-devnet-over.sh` deletes it and its volume; by hand:

```bash
kubectl delete -n <namespace> statefulset wallet
kubectl delete -n <namespace> service wallet
kubectl delete -n <namespace> pvc -l app=spq-wallet
```

Its pod label and metric names changed too (`spq-tx-simulator`, `spq_tx_simulator_*`): apply
`pod-monitoring.yaml` again and update the dashboard from `dashboard.json` ("The dashboard").

### A devnet deployed before the miners ran beside the producers

Its API node (the StatefulSet `api`, with a volume, and the Service `api-nodes`), its miners
(the StatefulSet `miner`) and their Secret `spq-mining` are no longer in these manifests:
`kubectl apply` alone leaves them running, the miners on a mining port that is gone.
`start-devnet-over.sh` deletes them and the API node's volume; by hand:

```bash
kubectl delete -n <namespace> statefulset api miner
kubectl delete -n <namespace> service api-nodes
kubectl delete -n <namespace> secret spq-mining
kubectl delete -n <namespace> pvc -l app=spq-api
```

Then apply `api-ingress.yaml` again, whose Service now sends the API's requests to the
producers, and `pod-monitoring.yaml`, which scrapes the miners in the producers' pods, and
update the dashboard from `dashboard.json`.

## Replace a devnet beside it

`start-devnet-over.sh` deletes the network and then starts the new one, so the devnet is down
in between, and stays down if the new image does not come up. `move-devnet-to-namespace.sh`
starts the new network first, in a namespace of its own, and takes the old one away last:

```bash
deploy/k8s/move-devnet-to-namespace.sh --context <context> --old-namespace <old> \
    --new-namespace <new> --registry <registry> --ingress-file <api-ingress.yaml with its host and issuer>
```

Both namespaces must be devnets (`DEVNET: "true"`). A devnet with no `CHAIN_ID` uses
`SNL1_DEVNET`. Use this script only with deployments that support named chain IDs.

1. It builds and pushes the image, makes the new namespace (which must not exist yet) and
   applies the manifests there as a devnet (`DEVNET: "true"`), with a fresh chain ID.
   The default is `SNL1_DEV_` followed by the uppercase namespace with hyphens replaced by
   underscores. Use `--chain-id` for a name longer than 32 characters or a reused namespace.
   The script refuses the old chain ID.
2. It waits until the new network's pods are ready and its chain has grown by 3 blocks. If
   that never happens the run fails, the old namespace has not been touched, and the last
   lines say how to remove the new one.
3. It prints the two networks side by side: namespace, image, chain ID and height.
4. When the new namespace's name is typed, it moves the public address: it copies the issuer
   and the certificate's Secret to the new namespace and waits until the issuer is ready
   there, deletes the Ingress and then the other objects of the file in the old namespace,
   and applies the file in the new one.
5. When the old namespace's name is typed, a second and separate question, it deletes the old
   namespace, after listing what goes with it.

A run stopped at a question leaves both networks running. To continue from step 2, add
`--resume` and omit `--chain-id`. The script reads the ID from the new devnet, builds nothing,
applies none of its manifests and copies only what an earlier run did not. `--dry-run` reads the cluster,
prints every command that would change something and changes nothing. Both namespaces and
the context are required and named on every `kubectl` call.

**The address.** `--ingress-file` is this checkout's `api-ingress.yaml` with the host and
issuer applied to the old namespace: its objects are deleted there by name, and applied to the
new namespace as the file has them. An Ingress of the `gce` class gets a new address in
every namespace, so:

- with a reserved global address named in the file
  (`kubernetes.io/ingress.global-static-ip-name`, commented out as shipped) the address
  itself moves: the host's DNS record stays as it is, and the API is unreachable from the
  deletion of the old Ingress until the new load balancer serves. Expect several minutes, a
  quarter of an hour at the outside: a load balancer is taken down and another made;
- without one the new Ingress gets a new address, the script says so before and after, and
  the host's DNS record must be pointed at it by hand. To adopt a reserved address, reserve
  one, point the DNS record at it and name it in the file before the move.

The certificate's Secret is copied so that the new Ingress serves it at once; cert-manager
in the new namespace may still issue a fresh one in its own time. The issuer is copied when
the file names one of the namespace (`cert-manager.io/issuer`), by its `spec` alone: an ACME
issuer registers a new account there. An issuer whose `spec` names other Secrets of the old
namespace needs them copied by hand, before the old namespace is deleted at step 5: the run
waits for the copied issuer to be ready and stops, before the old Ingress is touched, on one
that is not (a CA issuer without its key), but an issuer can be ready without a Secret it
reads only when it issues (an ACME DNS-01 token), and then the certificate is not renewed.
A cluster-wide issuer needs no copy. The script reads the Secret's and the issuer's names
from plain `key: value` lines of the file, and stops on one it cannot read or on a file
that names two.

None of this has been run on a cluster. Try the move on a test cluster first, and there
check what cert-manager does with the copied Secret (it carries the certificate and its key,
not cert-manager's annotations). Without `--ingress-file` nothing is moved, and an Ingress
of the old namespace goes with it at step 5.

**What it costs and what does not carry over.**

- While both run, everything is there twice: the pods (each producer's miner and the transaction
  simulator keep a core busy), the volumes (20 GiB per pod with one), and with `--with-prover` the prover and its
  workers, which are the largest machines of a devnet.
- The new chain starts at genesis. No block, balance or proof of the old network carries
  over, and the wallets of people must be pointed at the new chain ID.
- The metrics carry the `namespace` label, and `dashboard.json` and the event annotations
  filter by it ("The dashboard"): a dashboard of the old namespace shows nothing of the new
  one until its filters name it.
- `pod-monitoring.yaml` is applied per namespace, by hand, as before.

## Tune

The block interval is a network setting, the node's default of 20 seconds unless
`config.yaml` sets `BLOCK_INTERVAL_SECS`. Simulator load is local.

Edit `load.json` in the `spq-simulator-load` ConfigMap in `tx-simulator.yaml`.
The default is `{"active_accounts":500,"target_tps":2}`. Apply the updated
manifest. Once Kubernetes projects the file, the simulator picks it up on its
next settings check without restarting. Set either value to zero to pause.
Add `"scheme_probabilities":{"SLH-BLAKE2s-128s":80,"SLH-BLAKE2s-128f":20}` to choose the
percentage of accounts per signature scheme, then restart the simulator. Without it the
accounts take the four schemes in turn.
See [simulator settings](../../docs/DEVNET.md#configure-a-simulator) for bounds
and restart behavior. The simulator uses the cluster number and pod ordinal for
its stable ID. Keep each pair unique on the network.

- **`BLOCK_INTERVAL_SECS`**, the block interval. The network holds it: one block per interval is
  due since `GENESIS_TIMESTAMP`, and every block's difficulty is the starting one, halved for each
  60 intervals the chain is behind and doubled for each 60 it is ahead (ASERT). So the
  interval does not depend on the machines' hash rate, and a miner that joins or leaves is absorbed
  within an hour or two. The node's and the transaction simulator's timeouts are multiples of it: a
  pending block is forgotten after 6 intervals, the simulator announces a payment again after 6.
  Changing it makes another chain ("Start over").

What to expect:

- The interval is held on average, counted from the genesis block. Block times are spread out,
  as proof of work's are: with 20 seconds a block, half the blocks come within 14 seconds of
  the one before and one in twenty takes more than a minute.
- The difficulty moves with every block, and wanders by about 8% at a constant hash rate.
  When half the hash rate leaves, blocks take 40 seconds at first, 30 after 20 minutes and 22.5
  after an hour, and the chain stays 60 blocks behind its schedule. When the hash rate doubles,
  they take 10, 15 and 18.8 seconds, and it stays 60 blocks ahead.
- Time the network is down counts as time behind schedule: each 20 minutes halves the
  difficulty. After hours of downtime blocks come as fast as timestamps allow, about one a
  second, until the chain is back on schedule.
- A sender has one pending nonce at a time. Allow enough active accounts for
  several intervals of traffic so a slow block leaves room for new submissions.
- The pool keeps a transaction for an hour, the block-interval histogram's buckets end at 10
  minutes and the dashboard turns "Last block age" red at 5: these suit intervals of 20 seconds
  to two minutes, not of an hour.
- Set `signing_workers` in `load.json` to sign orders for different senders
  concurrently. The default is one. Allow roughly one CPU per busy signer in
  the pod's resource request. Changing that request can restart the pod.
- The adjustment reads header timestamps. A timestamp must be later than its parent's and not
  far ahead of a node's clock (`docs/agents/WORKING_DESIGN.md`, 6.3); within that a producer sets
  it, so this is a rule for a network whose producers are all yours.

At the shipped rate of 2 payments per second, a 20-second interval gives
a target of 40 submissions per simulator. Funding transfers use block space too.

## Watch

```
kubectl logs -n <namespace> -f producer-0 -c producer
kubectl logs -n <namespace> -f producer-0 -c miner
kubectl logs -n <namespace> -f tx-simulator-0
```

Each pod prints a status line every 30 seconds and logs the events listed in
[`docs/DEVNET.md`](../../docs/DEVNET.md#reading-the-logs). The network is healthy when every node shows the same `h=` and `head=`
within a block or two, the miner's `proofs accepted` grows with the height ("The miner"), and
the transaction simulator's `confirmed` follows `sent`.

## Metrics

Every node, the prover's and the syncer's included, answers `GET /metrics` on port 9464
(`METRICS_PORT` in `config.yaml`; `0` turns it off, and the liveness probe, which connects to
that port, then has the pod restarted), and every miner on 9465 in its producer's
pod, with its figures in the Prometheus text format: the status line's and a few more, listed
in [`docs/DEVNET.md`](../../docs/DEVNET.md#metrics). Counters count since the pod started, so they start over at a
restart, which `rate()` and `increase()` allow for.

- **Google Managed Prometheus** (GKE's managed collection):
  `kubectl apply -n <namespace> -f pod-monitoring.yaml`. The samples carry `namespace`, `pod`
  and `container`, and reach Cloud Monitoring within about two minutes. Managed Prometheus
  keeps its own count of a counter, from the first value it scrapes, so a counter read on its
  own there is not the pod's figure (it reads lower); use `rate()` or `increase()`.
- **A Prometheus of your own** that finds targets by annotation: the pods carry
  `prometheus.io/scrape`, `prometheus.io/port` and `prometheus.io/path`, which name one port, so
  such a Prometheus does not scrape the miners.
- **By hand:** `kubectl port-forward -n <namespace> producer-0 9464` and
  `curl localhost:9464/metrics`.

### The dashboard

`dashboard.json` is a Cloud Monitoring dashboard, "Starknet L1 devnet". Its first screen is an
overview:

- twelve numbers: the chain height, the time since the last block, whether the nodes agree on
  the head, the processes reporting, the transaction simulator's backlog of payments, the faults
  and the container restarts of the last hour, the transactions per second the chain includes,
  the fullest mempool in transactions and in bytes, the gas per block, and an estimate of what
  the network costs per day without its traffic;
- four charts: the block interval against its target, the transactions per second the chain
  includes from every sender, the transaction simulators' target and sent rates, and the head's
  height;
- a table with one row per scraped pod: height, peers, pool, CPU, memory, database size,
  time up and, for a producer, its miner's hashes per second.

Under it is an open group, an estimate of what the network costs, and eleven groups of panels that
start collapsed: chain and mining, transactions, the mempool against its limit, the API's calls
and senders, block gas and fees, the chain by signature type, what the signature scheme costs,
peer-to-peer traffic, peer discovery, the miners and the producers' mining port, and the pods'
resources. A panel
that draws one line per process where the lines should overlap, or a line that should stay at
zero, belongs in the overview as a number or a table column, not in a group as a chart.

It reads the metrics Managed Prometheus collects, so `pod-monitoring.yaml` must be applied
first. A dashboard widget has a title and no description, so what each panel shows is written
in "How to read this dashboard", a twelfth collapsed group at the end; keep it in step with
the panels.

The Helm chart's dashboard, `deploy/helm/starknet-l1/dashboard.json`, is this file for a devnet
over several clusters, keyed by `location` and `pod` where this one is by `pod`. After a
change here, run `python3 .github/scripts/helm_dashboard.py` to write it again; CI fails until
it is ("The dashboard" in the chart's README).

```
gcloud monitoring dashboards create --project <project> --config-from-file dashboard.json
```

To change it, edit the file and update the dashboard in place. The API wants the `etag` of the
current version, which the file leaves out:

```
etag=$(gcloud monitoring dashboards describe <dashboard id> --project <project> --format='value(etag)')
jq --arg etag "$etag" '. + {etag: $etag}' dashboard.json > /tmp/dashboard.json
gcloud monitoring dashboards update <dashboard id> --project <project> --config-from-file /tmp/dashboard.json
```

`gcloud monitoring dashboards create --validate-only` checks a file without saving it. It
prints "Created" and an id all the same, and no dashboard has that id.

The file is about one devnet: the resource charts, the cost panels, the table, the restarts and
the guide name the namespace `starknet-pq`, and the event annotations' filters name the cluster
`dev-01` and the namespace. Change all of them for another devnet. The file is in the form the
API returns it (`gcloud monitoring dashboards describe`, without `name` and `etag`): the API
drops a zero `xPos` or `yPos` and adds an empty `style` to text tiles.

The default limit of the pools and the limit of block gas are written in the dashboard as
numbers, so that they show as lines and gauges; a test of `starknet-pq-devnet` holds them to the
code's.

Two of the numbers change colour at values that suit the shipped `config.yaml`, so change
them with it:

- "Last block age" turns red at 5 minutes, fifteen intervals of 20 seconds.
- "Simulator backlog" turns yellow at 120, three 20-second intervals at the default target. One slow block alone leaves more than a block's worth waiting.

A threshold on a whole number sits half a step before it (`1.5` for red at 2 heads, `6.5` for red
below 7 processes: three producers, the transaction simulator and three miners, `119.5` for
yellow at 120 payments). The API reference disagrees on whether the value must exceed the
threshold or can equal it.

The numbers set `outputFullDuration`, without which the console shows a value minutes old
over a 15-minute range.

"Distinct heads" is the lowest count of the last two minutes
(`min_over_time(count(...)[2m:15s])`). The pods are scraped a few seconds apart, so the count
itself is 2 for a moment around every block.

Each of the table's eight queries keeps the one label `pod`, and the table puts the values of
one pod on one row: a producer's node and its miner share one. The two `kubernetes_io:` queries rename `pod_name` to `pod` with
`label_replace` and keep the scraped pods alone (`and on (pod) spq_info`): a pod of the
namespace that exposes no metrics would add a row of two values and nothing else. The value
columns have the ids `value`, `value-1`, `value-2` and so on, in the order of the queries, and
`columnSettings` names them; without it the console calls them "Latest Value (A)", "(B)" and
so on. A title of a number is cut at about 19 characters in a tile 6 columns wide.

The two resource charts of the "Resources" group take the scraped pods alone, as the table
does, so the proving workers are in none of them, and the prover and the syncer are in all
of them, and a producer's pod counts its miner. On the shipped devnet with the prover deployed
and `syncer` scaled to 0, expect `count(spq_info)` to be 8: the four nodes, the three miners
and `prover-0`.

To check a change to the file, ask Managed Prometheus each of its queries directly (each should return data, except the
traffic panels' where the project has no load balancer or gateway, and the processes table's
should return `pod` as their only label), update the dashboard, and see that `describe`
returns the file as it is.

The cost panels count the clusters that run the network, not others of the project. They multiply
the vCPUs of those clusters' machines by one list price written in their queries, that of an
on-demand E2 machine in a US region, and add each cluster's management fee and the disks: the
pods' data volumes, and a boot disk of 100 GB for each machine. The parts, which add up to the
total, are the CPU the pods ask for and the rest of the machines. They do not follow the region,
the machine family, spot prices or a change of Google's prices.

The traffic panels are of the producers alone. They multiply the bytes that Google measures at the
project's passthrough load balancers and NAT gateways by list prices written in their queries: data
sent out at the internet rate, which is what clusters in separate VPC networks pay to reach each
other, and data processed by the gateways and the load balancers. A load balancer's bytes are all
its cluster's producer's. A gateway also carries the transaction simulator's, so the producer is
charged what the gateway carries beyond the bytes of the simulator's pod: a little less than its
own, since some of the simulator's stay in the cluster, and with what the system pods use. Several
producers of one cluster share its traffic evenly. A cluster is matched to its load balancer and
gateway by location, so it must be a regional one. The panels show zero or nothing where the
project has neither. They leave out hourly fees, traffic between zones and the API's responses.

Google limits how many time series a project's dashboards may query per minute, and an open group
is loaded with the page. So a query reads each metric once where it can: it labels the parts of a
sum and joins them with `or`, which also keeps the others when one has no data.

The two panels on what a received transaction costs (time to verify it, bytes received) read the
producers only and divide by `spq_signatures_verified_total`. The transaction simulator's node also
verifies the payments it submits itself, which no message carried, so it would skew them. On a
producer the figure is still an approximation: any transaction that is dropped before its signature
is looked at adds its bytes and a little handling time, and no verification. Among them: a reply
that arrives after the request went to another peer, a transaction the node already holds, one that
can never be included, one the state refuses, and one whose signature is already known to be
invalid.

The markers on the charts are event annotations: changes to the devnet's StatefulSets, and pods
that crash, cannot be scheduled or fail to create a container, on `dev-01` in `starknet-pq`
only. Without `annotations` in the file the console shows its default events for the whole
project. A `kubectl diff` leaves the same audit entry as an apply, so it shows as a change too.

Rates over a window need the window full of samples: after the pods restart or collection
starts, a panel that divides one rate by another can be off by a factor of a few until its
window (the range in brackets in its query, from 1 minute to an hour) has passed.
The miners' panels read what each miner counts, under the name of its producer's pod.

The metric names in the file are checked by tests of `starknet-pq-devnet` and, for the
transaction simulator's, of `starknet-pq-tx-simulator`, since a panel on a name no process exposes stays empty without anyone noticing.

Queries a dashboard starts from, with `pod` as the label that tells the processes apart:

| Question | Query |
|---|---|
| Do the pods agree on the head? (1 = yes) | `count(count_values("head", spq_chain_head_hash_prefix))` |
| How far apart are they? | `max(spq_chain_height) - min(spq_chain_height)` |
| Seconds since the last block | `time() - max(spq_chain_head_timestamp_seconds)` |
| Blocks per minute | `max(delta(spq_chain_height[5m])) / 5` |
| Gas per block, mean | `delta(spq_chain_gas[10m]) / (delta(spq_chain_height[10m]) > 0)` |
| Fees per block, mean, in STRK | `sum by (pod) (increase(spq_chain_signature_type_fees_total[10m])) / (sum by (pod) (increase(spq_chain_blocks_connected_total[10m])) > 0) / 1e18` |
| How full are the pools? | `max(spq_pool_bytes / spq_pool_limit_bytes and on (pod) spq_info{role="node"})` |
| Transactions per block, mean | `(increase(spq_chain_txs_connected_total[10m]) - increase(spq_chain_txs_disconnected_total[10m])) / ((increase(spq_chain_blocks_connected_total[10m]) - increase(spq_chain_blocks_disconnected_total[10m])) > 0)` |
| Payments per block the transaction simulator asks for | `max(spq_block_interval_target_seconds) / max(spq_tx_simulator_payment_interval_seconds)` |
| Gas per block the transaction simulator asks for | `max(spq_block_interval_target_seconds) / max(spq_tx_simulator_payment_interval_seconds) * max(spq_tx_simulator_payment_gas)` |
| Payments waiting for a block | `spq_tx_simulator_txs_pending` |
| Transactions per second on the chain | `max(rate(spq_chain_txs_connected_total[1m]) - rate(spq_chain_txs_disconnected_total[1m]))` |
| Block interval, median and 95th percentile | `histogram_quantile(0.5, sum by (le) (rate(spq_block_interval_seconds_bucket[30m])))`, and `0.95` |
| Time to inclusion, 95th percentile | `histogram_quantile(0.95, sum by (le) (rate(spq_tx_simulator_inclusion_seconds_bucket[15m])))` |
| Time to sign a payment, mean | `sum(rate(spq_tx_simulator_signing_seconds_sum[15m])) / sum(rate(spq_tx_simulator_signing_seconds_count[15m]))` |
| Time to handle a received transaction on a node, mean (mostly its signature verification) | `(rate(spq_message_handling_seconds_total{message="Txs"}[5m]) / ignoring (message) rate(spq_signatures_verified_total[5m])) and on (pod) spq_info{role="node"}` |
| Bytes sent by kind of message, before encryption | `sum by (message) (rate(spq_message_bytes_total{direction="sent"}[5m]))` |
| Connections of a node by kind, and the size of its address book | `sum by (pod, kind) (spq_connections)`, `sum by (pod, table) (spq_address_book_addresses)` |
| Dials per minute by what they are for and how they ended | `sum by (kind, result) (rate(spq_dials_ended_total[5m])) * 60` |
| Addresses heard from peers per minute, against those taken | `sum(rate(spq_addresses_received_total[5m])) * 60`, against `sum(rate(spq_addresses_taken_total[5m])) * 60` |
| Database growth | `deriv(spq_storage_file_bytes[30m])` |

## The prover

The prover (design section 8.9) is a node that does not mine. It follows the chain, gives
ranges of it to its proving workers, folds each range's proof onto one chain proof and gives
its node the result, which the node verifies, keeps and serves. Every other node
verifies proofs of the network's format: it asks its peers for proven ranges every 10 seconds
and extends its proven chain over the blocks it holds, and a node that is behind syncs from
proofs, without the signatures they cover. Nothing depends on the prover: without it the
nodes verify every signature, as they do past the chain proof's end. Its files are in `prover/`,
applied on their own:

| File | What |
|---|---|
| `../../prover/Dockerfile` | The prover image: the `spq-prover` binary, built on the prover workspace's nightly toolchain for x86-64 machines with AVX2 (not GCE's oldest N1 machines), and `entrypoint.sh`. |
| `prover/prover.yaml` | The prover: a StatefulSet (`prover-0`) with its volume, behind the headless Service `provers`; and `prover-worker`, a Deployment of proving workers. |
| `prover/syncer.yaml` | `syncer`, a node that syncs from genesis, at 0 replicas. It runs the devnet image. |
| `prover/kustomization.yaml` | Ties them together and names the two images. |

### Deploy the prover

After the devnet, in the same namespace, whose `spq-network` ConfigMap it reads:

```
docker build -f prover/Dockerfile -t <registry>/spq-prover:<tag> .   # from the repository root
docker push <registry>/spq-prover:<tag>

cd deploy/k8s/prover
kustomize edit set image spq-prover=<registry>/spq-prover:<tag>
kustomize edit set image spq-devnet=<registry>/spq-devnet:<tag>     # the devnet's image
kubectl apply -n <namespace> -k .
kubectl apply -n <namespace> -f ../pod-monitoring.yaml   # scrapes the prover and the syncer too
```

At the defaults a block is proven once the blocks of twice the time finality takes are above it,
so on a devnet younger than that `proven=` in the status lines and `spq_proven_height` stay 0. To try the prover on a
fresh devnet, set `RANGE_DEPTH` to a few blocks in `config.yaml`.

The syncer runs the devnet's image, which must have this entrypoint: an image built before
it refuses `ROLE=sync`, and the syncer restarts in a loop. The prover dials every producer,
like the transaction simulator, and its workers dial the prover. Both of their pods keep off N1
machines, some of which lack AVX2. The proofs cover signatures of every scheme.
Every node verifies the format the prover makes, `standard`. The producers are archive nodes,
which a node is by default and `RETENTION` in `config.yaml` names, and so are the prover and the
syncer. The transaction simulator is a pruned node: once a block is final it deletes its undo
record, and once a proof covers the block too, its signatures and bodies. Without a prover, it
keeps those. An archive node does not start on a volume a pruned node deleted bodies from:
change `RETENTION` from `pruned` with "Start over". The prover keeps its chain proof on its
volume and stops on a volume whose chain proof is of another format than the image makes. A
chain proof of the same format made under other circuit keys, by an image whose format changed
its circuits under the same tag, passes that check but nothing extends it: the prover retries
the fold onto it without end, and a node with the new keys refuses it. Deploy an image that
changes the format or its circuits with "Start over" too.

**Replacing signatures.** Unless `REPLACE_SIGNATURES` is `"false"` in `config.yaml`, the
producers and the syncer drop the signature of each transaction their proven chain covers, and
keep its body (`docs/DEVNET.md`). A pruned node, as the transaction simulator is, deletes both
together whatever the setting, and a producer with `RETENTION` `full-archive` keeps every
signature. The prover's node keeps them to prove
from, and serves them: a node that syncs proven blocks by signatures needs the prover, or a node
with `REPLACE_SIGNATURES` `"false"`, among its `PEERS`, beside the producers, which serve the
blocks no proof covers yet. A change needs a restart of those pods (`--keep-signatures` when
false), not "Start over": a node goes through the blocks proven before as well, about 8,000
transactions a second.

**Workers.** The prover proves nothing itself. Each worker asks for 28 cores and 120 GiB, with a
limit of 132 GiB, a machine of 32 vCPUs and 256 GB to itself, and can be on a spot machine:
a worker that goes away costs the range it was proving, which the prover gives to another. Add the node selector and toleration
of the cluster's spot pool to the `prover-worker` Deployment. A worker serves no metrics and
is not scraped; the dashboard's resource charts show the scraped pods alone. The workers' port is not
authenticated or encrypted, so keep it inside the cluster; the prover's node verifies every
proof a worker sends.

**Settings.** `spq-prover prove`'s range flags are read from `RANGE_SIGNATURES`,
`RANGE_BLOCKS`, `RANGE_DEPTH`, `RANGES_IN_FLIGHT` and `REORG_DEPTH`, which `config.yaml` leaves
unset. By default a range closes at the first block that brings it to 480 signatures, or at its
360th block if it holds a signature by then (one with none stays open); a block is taken once
the 20-second blocks of twice the time finality takes are above it (a network of another block
interval sets its own `RANGE_DEPTH`, and `REORG_DEPTH` follows it unless set); and 16 ranges wait
for their proofs at once (`spq-prover --help`). Under the shipped load a block of one interval holds up
to 40 payments, and usually somewhat fewer ("Tune"), about 60 signatures since an odd-indexed
account's payment has two signatures, so a range is about eight blocks. A block that takes
several intervals holds those intervals' payments, so a range of such blocks is fewer. A change
needs only a restart of the prover pod.

**What to expect** under the standard format. A worker's process peaks near 127 GiB whatever
the schemes of its ranges (126.4 GiB proving two `SLH-BLAKE2s-128s` leaves and 119.1 GiB two
`SLH-DSA-SHA2-128s` ones, with the four leaves committed, on a 32-vCPU AMD machine, with the
image's `GLIBC_TUNABLES`; the cgroup, page cache included, reached 126.7 GiB; with the
two 128s leaves alone it was 105.4 GiB proving two leaves of each scheme and 98.8 GiB proving
four `SLH-DSA-SHA2-128s` leaves), so each worker needs a machine of 32 vCPUs and 256 GB to
itself (an n2-highmem-32 or an n2d-highmem-32; not one of 128 GB, 116.5 GiB allocatable, where a
worker was killed for its memory). The image's huge pages need the
machine's transparent huge page mode (`/sys/kernel/mm/transparent_hugepage/enabled`) to be
`madvise` or `always`; under `never` a proof takes about half as long again. The cluster figure
below, how many workers the transaction simulator kept busy, was measured over an hour
with 5 workers on n2-standard-32 spot machines (Intel at 2.8 GHz) at 22 signatures a leaf, before
the leaf grew to 99: measure it again. The workers the shipped load needs are computed from the
times of `authorization_proof_cost`.

- **Proving.** A range's proof is a tree of leaves of 99 `SLH-BLAKE2s-128s`, 65
  `SLH-DSA-SHA2-128s`, 33 `SLH-BLAKE2s-128f` or 21 `SLH-DSA-SHA2-128f` signatures, their leaf
  folds and folds; the figures are for `SLH-BLAKE2s-128s`.
  On an e2-standard-32 (Intel at 2.2 GHz), `authorization_proof_cost prove 99` (the example of
  `starknet-pq-circuit-proofs`) takes about 106 seconds and `prove 198` about 165, after a setup of
  about 33: a leaf takes about 59 seconds whatever it holds, and a tree of full leaves costs a
  worker about 0.84 seconds per signature, against 1.65 at 22 a leaf on the same machine. Folding a range's
  proof onto the chain proof is one fold, about 24 seconds there. At 22 a leaf on the n2 workers,
  a worker spent 0.94 seconds per signature over 5,135 signatures in 30 ranges, and a fold onto
  the chain proof took 10.8 to 12.8 seconds.
- **How far the proofs trail the head.** A block is taken once `RANGE_DEPTH` are above it, by
  default the blocks of twice the time finality takes, and a range is whole blocks proven by one
  worker. So the proven chain trails the head by those blocks and the time to fill, prove and fold a
  range, and a devnet younger than that has no proof yet.
- **How many workers.** The seconds of a worker that the ranges of a minute take / 60, and one
  more to catch up after a slow stretch. At 120 payments a minute, a typical eight-block range
  has about 480 signatures. Its 5 leaves and 5 folds, plus one fold onto the chain proof,
  take about 440 seconds of a worker every 160 seconds (59 seconds per leaf and 24 per fold).
  That keeps about 2.7 workers busy. The manifest has 4. At 22 a leaf, on the n2
  workers, the transaction simulator's 85 signatures a minute kept 1.3 of the 5 busy on
  average.
- **Size.** A proof is 1,185,676 bytes whatever it covers: 151 signatures' worth. A node takes a
  range's end and the chain proof in one reply, and the bodies of its transactions
  (about 128 bytes each) in place of the signed transactions (about 8,000 bytes each).
- **Verifying.** A node verifies a chain proof in about half a second on an n2-standard-32,
  whatever it covers; the devnet's nodes, on shared e2 cores, took 1.2 to 1.9 seconds. The prover's node verifies
  each proof a worker sends, and every other node each listing it takes.

### Try a sync from proofs

`syncer` keeps its chain in an `emptyDir`, so every new pod syncs the whole chain from genesis:

```
kubectl scale -n <namespace> deployment syncer --replicas=1
kubectl logs -n <namespace> -f deployment/syncer
kubectl scale -n <namespace> deployment syncer --replicas=0
```

A node at genesis asks a peer for its proven ranges, fetches the blocks they cover with the
bodies of their transactions in place of the signatures, executes them in memory, verifies the
one proof and only then writes them, in one write: the log shows a `new head` line whose
`added=` is the number of blocks. The rest of the chain, past the end of the peers' chain
proof, it syncs by signatures, by default the blocks of twice the time finality takes. On a devnet
with no proof yet the peers list nothing, and the syncer syncs the whole chain by signatures. Applying `prover/`
again scales `syncer` back to 0.

What to expect, as measured when the proofs trailed the head by 6 blocks and a range: a syncer
next to a copy of it that verified every signature, both on
e2-standard-4 machines, two runs each, after 22 to 25 seconds of key derivation before the node
listens:

| Chain | | From proofs | By signatures |
|---|---|---|---|
| Height 72 to 76, about 6,000 transactions | Time to the head | 2.6 to 3.0 s, of which 1.5 to 1.7 s for blocks 1 to 61 from one proof | 6.5 to 6.7 s |
| | Signatures verified | 824 to 924 | 6,027 to 6,067 |
| | Bytes received | 8.8 to 9.6 MB | 49.2 to 49.4 MB |
| | Peak memory | 514 MB | 143 to 153 MB |

The 5,100 transactions of blocks 1 to 61 come as 0.66 MB of bodies and a 1.2 MB reply of proven
ranges, in place of about 41 MB of signed transactions; verifying its proof took 1.3 to 1.5
seconds, and is what raises the node's peak memory. The rest of the bytes are the blocks past
the proof and the payments the producers relay to any node. A reply holds at most 262,144
entries (`MAX_INTERVAL_ENTRIES`), about 2,600 blocks under the shipped load. A node at genesis
takes a shorter proven chain in one interval, and a longer one a reply at a time, under the
proof, which it verifies first (design section 8.5, "A proof ahead").

### Operate the prover

- **Restart:** `kubectl delete pod -n <namespace> prover-0`. It comes back on its volume and
  goes on from the end of its node's proven chain; the ranges its workers were proving are
  proven again. A worker dials the prover again within 10 seconds of losing it.
- **More or fewer workers:** `kubectl scale -n <namespace> deployment prover-worker
  --replicas=N`.
- **Start the prover over** (after the devnet started over): with the devnet,
  `start-devnet-over.sh --with-prover` ("Deploy"); alone, from the repository root:
  ```
  kubectl delete -n <namespace> -k deploy/k8s/prover
  kubectl delete -n <namespace> pvc -l app=spq-prover
  kubectl apply -n <namespace> -k deploy/k8s/prover
  ```
- **Check a configuration without a cluster**, from the repository root: `ROLE=prover
  PRODUCERS=3 SPQ_PRINT_COMMAND=1 deploy/k8s/entrypoint.sh`,
  and `ROLE=prover-worker` or `ROLE=sync` for the others.

## The miner

Each producer serves the [mining RPC](../../docs/API.md#mining-rpc) on `127.0.0.1:9550`.
The pod's `miner` container requests work with `createauxblock` and submits proofs
with `submitauxblock`.

The calls are behind the cookie the producer writes to its data directory at every start,
`/data/.cookie`. The miner mounts the producer's volume read-only and reads the cookie before
every call, so it may start before the producer has written one, and takes up the new one
after the producer restarts. The two containers run as the pod's one user, the only one that
reads the file. Nothing of the credential is in a Secret or in this directory.

### Reading a miner's log

```bash
kubectl logs -n <namespace> producer-0 -c miner --tail 3
```

A miner prints `miner: hashes … | proofs accepted … refused … failed … | polls failed …` every
`STATUS_SECS`:

- `proofs accepted` is the blocks it made, and `refused` the proofs the producer answered no to.
- `failed` counts the proofs whose call failed or timed out, and those for a block that is no
  longer among the producer's last answers. With more than one miner some of the latter are
  expected: another block came first.
- `polls failed` counts the calls for work that gave none: the call failed, timed out or
  answered something else. When it rises and nothing is accepted, the producer has no work
  to give yet, or has not written its cookie yet. A producer has none while it reads its
  chain back and catches up after a restart, which passes. The miner's log names the error
  of each failed call.

To change what runs:

- Every producer has one miner. For more hash rate, raise `MINER_THREADS` in `producers.yaml`
  and its CPU request with it, a core per thread.
- Set `REWARD_ADDRESS` in `producers.yaml` to change which address a miner pays. Each node
  counts main-chain blocks above genesis stored from proofs submitted to it, regardless of the address.
  The dashboard divides the hourly change in that count by the same node's net height gain.
  It leaves a gap when height stays flat or falls, or the count resets on restart. A reorg
  can push a share below 0% or above 100%. Replacing another node's block with two of
  this node's blocks gives a net gain of one and a share of 200%.

### A devnet deployed before the miner was on the mining calls

Its `miner` was a node with a volume and a Service. A StatefulSet cannot be changed into this
one, and these manifests no longer hold that miner, so remove the old one before applying:

```bash
kubectl delete -n <namespace> statefulset miner
kubectl delete -n <namespace> service miner
kubectl delete -n <namespace> pvc -l app=spq-miner
kubectl delete -n <namespace> statefulset rpc-miner --ignore-not-found
```

## Operate

- **Restart a pod:** `kubectl delete pod producer-1`. It stops on SIGTERM, comes back on its
  volume at the height it stored, and catches up.
- **Add a producer:** raise `PRODUCERS` and `replicas` by one and apply. The new pod syncs from
  the others, with a miner of its own; restart the transaction simulator (`kubectl delete pod
  tx-simulator-0`) so it dials the new one. Blocks come faster until the difficulty has taken
  the new miner in, within an hour or two.
- **Start over** with fresh volumes when changing `GENESIS_TIMESTAMP`, `BLOCK_INTERVAL_SECS`,
  `DIFFICULTY`, `MIN_PRICE`, `MAX_PRICE`, `CHAIN_ID`, genesis accounts, delay parameters, block limits,
  launch issuance schedule, difficulty adjustment or storage format. Also start over if a build
  changes circuit keys under the same proof format tag. No pod detects that change (see
  "Deploy the prover"). The storage marker's version
  does not change before release, so it does not tell an older layout either: start over for a
  build that keeps one chain proof from one that kept checkpoints and authorization records,
  whose rows it cannot read.
  An incompatible volume puts a pod in a restart loop. A different genesis hash, including
  a change to either price bound or the launch difficulty rule, gives "holds the chain of another network".
  An invalid or missing storage marker gives "the storage has an incompatible format
  marker ..., this build reads version ...". The same goes for a `DATA_DIR` of `scripts/devnet.sh`
  written with other parameters: the processes exit at once, with the error in
  `devnet-logs/`. To start over, run `start-devnet-over.sh` ("Deploy"), which also
  builds and pushes the image of the current commit, or delete the volumes by hand:
  ```
  kubectl delete -n <namespace> -k .
  kubectl delete -n <namespace> pvc -l app=spq-producer
  kubectl delete -n <namespace> pvc -l app=spq-tx-simulator
  # Set GENESIS_TIMESTAMP in config.yaml to the output of `date +%s`, then:
  kubectl apply -n <namespace> -k .
  ```
  On a devnet deployed before the transaction simulator was renamed, or before the miners ran
  beside the producers, delete what it left too ("Deploy").
  With the prover, start it over too ("Operate the prover"; the script's `--with-prover`).
- **Check a configuration without a cluster:**
  `ROLE=producer POD_NAME=producer-2 PRODUCERS=3 SPQ_PRINT_COMMAND=1 ./entrypoint.sh` prints
  the command line; add the network's settings `config.yaml` sets, if any.

## Limits

- Peer connections are encrypted and not authenticated: anything that can reach port 9000 can
  connect as a peer. Keep the Service inside the cluster.
- One cluster only. Producers in other clusters would need addresses reachable from outside.
- Peers are the fixed names above; discovery is not wired in.
- The funded accounts' keys are derived from the chain ID: anyone who knows it can sign for
  them.
- Give each concurrent simulator a distinct, stable ID. Reusing an ID makes two
  simulators sign competing orders for the same workers and nonces.
- The API is not authenticated and not rate-limited per client: it limits the size of a request
  and of a batch, the time a request's body takes to arrive, and the requests in progress of all
  clients together. It allows calls from any web page: whoever reaches it can read every account and
  send transactions. Keep its Service inside the cluster, or put a load balancer that limits
  clients in front of it (a Cloud Armor policy with `api-ingress.yaml`, "The API").
- The miner works on a simulated Bitcoin mining job inside the binary. No Bitcoin node or
  pool is involved.
- Processes with the same chain ID but different issuance schedules or difficulty rules can
  still connect. Their genesis hashes differ, so header sync finds no common block and the
  connection closes. Use the same build and ConfigMap for every pod.
- The miner has no probe: its log and its metrics are the only view of it.
- The liveness probe only checks that the metrics port accepts connections, so a pod whose
  `METRICS_PORT` is `0` is restarted for it. It is not on the P2P port: a node whose inbound
  slots are full closes a peer's connection for each new one, the kubelet's included.
- A node reads the headers of its chain back from its volume before it opens its port, which
  takes longer as the chain grows. The startup probe allows 15 minutes.
- The metrics endpoint is not authenticated or encrypted either, and there is no Service for
  it: it is reached at a pod's address, inside the cluster.

# A Helm chart for one cluster of a devnet

A devnet spread over several Kubernetes clusters, one producer per cluster, is this chart
installed once in each, with a values file per cluster. In one cluster it deploys:

| What | How |
|---|---|
| The block producer `producer.number` | A StatefulSet of one pod with its volume. Its P2P port is exposed to the other clusters by a Service of type LoadBalancer on `producer.p2pIP`, a reserved regional address. It serves the mining calls on `127.0.0.1` alone, to its pod. |
| A miner on that producer (`miner.enabled`) | A second container in the producer's pod (`spq-miner`, no node), calling the producer's mining calls on `127.0.0.1` with the cookie the producer writes to its volume. Its blocks pay the producer's reward address unless `miner.rewardAddress` is set. |
| The API | Served by the producer, behind a GKE Ingress (`api.ingress.enabled`) on the reserved global address `api.globalStaticIPName`, over plain HTTP unless `api.tls` is on. Its BackendConfig checks `GET /health` and attaches the Cloud Armor policy `api.cloudArmorPolicy` when set. |
| The transaction simulator (`simulator.enabled`) | A StatefulSet that funds and signs payments between its own workers. |
| The prover, its workers and a syncer (`prover.enabled`, off by default) | As `deploy/k8s/prover`; `prover.workers.spot` puts the workers on spot machines. |
| A PodMonitoring (`metrics.podMonitoring`) | Google Managed Prometheus scrapes every pod that serves metrics. |
| The network's ConfigMap | From `network` and `ports`. |

The pods start from the same entrypoint as `deploy/k8s` (`deploy/k8s/entrypoint.sh`). The chart
gives the producer its number in `PRODUCER_NUMBER` and its peers in `PEERS`: the producers of
the other clusters, `peers`. The other nodes get this cluster's producer and those same
`peers`. The miner mines on the producer of its pod, at the default address of the mining calls.

## Values

Required, with no default. The render fails without them:

- `images.<role>.repository` and `images.<role>.tag` for `producer`, and for `miner`,
  `simulator` and `prover` when each is enabled. The syncer runs the `producer` image.
- `producer.number`: 1 to `network.producers`, a different one in every cluster.
- `producer.p2pIP`: the reserved regional address of this cluster's producer.
- `api.globalStaticIPName`, while `api.ingress.enabled` is on, and `api.tls.secretName` with
  `api.tls.enabled`. With `api.tls.clusterIssuer`, a cert-manager ClusterIssuer fills that Secret
  for `api.tls.hosts`, which it then requires.
- `externalSecrets.store`, with `simulator.sourceKeySecret`.

Usually set: `peers`, the `IPv4:port` P2P addresses of the other clusters' producers.

The images must have this chart's entrypoint, which reads `PRODUCER_NUMBER` and `PEERS`: an
image built before it dials names this chart does not make.

**`network` and `ports` must be identical in the values of every cluster.** The nodes join
the testnet unless `network.devnet` is `true`, and only then may `network` set `id`, `scheme`,
`blockIntervalSecs`, `difficulty`, `minPrice` or `maxPrice` (`values.yaml` lists them): the
render fails on one of them without `devnet`. A node with a different network ID, scheme,
block interval, difficulty, price bounds or genesis allocation starts another chain and needs
fresh volumes. Keep the proof format consistent. The P2P port is 9000.

**Simulators.** Give every cluster a distinct, stable `producer.number`. The
simulator combines it with its StatefulSet ordinal to derive its own accounts.
Genesis funds only the shared simulator source and the demo faucet. Start with
fresh data when switching to this genesis.

Change `simulator.accounts`, `simulator.targetTps` or `simulator.signingWorkers`
to adjust a running simulator. The default is 2 TPS across the whole network.
Set the same `simulator.targetTps` in every cluster. The rate is now shared, so a
previous setting of 2 in three clusters drops from 6 TPS to 2 TPS in total.
By default there is one simulator per producer. Set `simulator.count` (1 to 60) in
every cluster if a different number is running. Use a whole rate from 0 to 100.
Budget one CPU per busy signer in
`simulator.resources.requests.cpu` when sizing the pod.
These values update a dedicated ConfigMap. Once Kubernetes projects the file,
the simulator picks up the settings without a restart. Set accounts or targetTps to zero
to pause. `simulator.schemeProbabilities` sets the percentage of accounts that sign with
each scheme and restarts the simulator when it changes. Left empty, the accounts take the
network's schemes in turn. See [simulator settings](../../../docs/DEVNET.md#configure-a-simulator).

**The simulator's keys.** Anyone can derive them, unless `simulator.sourceKeySecret` names a
secret that holds the private key of the genesis account that funds the simulator
([making one](../../../docs/DEVNET.md#making-an-account-key)). The chart then makes an
`ExternalSecret`, for which the cluster must run the External Secrets Operator with a
`ClusterSecretStore` named `externalSecrets.store`, and mounts the key in the simulator's pod
alone, at `/keys`. The simulator derives all its other keys from it, so its accounts are others
than without it, and does not start with the key of another account. It reads the key only when it
starts: naming another secret restarts it, a new version of the same secret does not. For now anyone can derive that account's own key too, on a devnet and on the testnet, so
the simulator's accounts are no safer with it
([more](../../../docs/DEVNET.md#configure-a-simulator)).

Leave `prover.enabled: false` in all clusters but one so only one prover handles
each range.

The values files, with their addresses and names of cloud resources, belong in a private
repository, not this one. `values.example.yaml` shows one with placeholders.

## Install

A version tag of this repository on a commit that has the chart's publishing job, such as a
future `v0.1.0-rc.3`, publishes the chart as version `0.1.0-rc.3` to the OCI repository the
repository variable `HELM_REPOSITORY` names (`.github/workflows/publish-images.yml`), beside the
images of the same tag. The tag must be `v<major>.<minor>.<patch>[-<pre-release>]` and make a
valid `helm.sh/chart` label (at most 63 characters, ending alphanumeric); for a tag the images'
check accepts but this one does not, the images are published and the chart job fails. A tag
on an older commit, as `v0.1.0-rc.1` and `v0.1.0-rc.2` are, has no chart. Install a published
chart (`oci://<HELM_REPOSITORY>/starknet-l1 --version <version>`) or, as below, this directory.

Once per cluster, with that cluster's values file:

```
kubectl create namespace <namespace>
helm install <release> deploy/helm/starknet-l1 -n <namespace> -f <cluster values file>
```

`helm upgrade` with the same arguments applies a change, but not one to a `storage` value:
Kubernetes does not change a StatefulSet's volume claims, so that takes a new release, or the
StatefulSet deleted with `--cascade=orphan` and the claims resized by hand. A change to the network ConfigMap
restarts every pod. The resources are named after the release, so install one release per
namespace.

A release installed before the miner ran in the producer's pod keeps its API node's volume
claim and the mining Secret it was given: delete them by hand after the upgrade. Its
`api.enabled` is gone: the producer always serves the API, and `api.ingress.enabled: false` is
what keeps it from an address outside the cluster.

`ports.p2p` is gone too: the P2P port is 9000, and a values file that still sets it changes
nothing. A release that sets a network rule (`id`, `scheme` and the like) needs
`network.devnet: true` beside it: the values still apply, and keep it on its chain.

## The dashboard

`dashboard.json` is a Cloud Monitoring dashboard of every cluster of the devnet together, for
a project that holds their metrics. It is `deploy/k8s/dashboard.json` made for this chart by
`.github/scripts/helm_dashboard.py`: the rows and lines are told apart by `location` and `pod`,
since every cluster has a pod of each name, and the processes table names the region first. The
namespace is `starknet-l1`, the event annotations name no cluster, and for three clusters
"Processes reporting" turns red below 9 and "Payments waiting" yellow from 120 at the shared default of 2 TPS.
Its last group, "How to read this dashboard", explains the panels, and "The dashboard" in
`deploy/k8s/README.md` their queries.

Do not edit the file: change `deploy/k8s/dashboard.json` and run

```
python3 .github/scripts/helm_dashboard.py
```

CI fails when the file is not what the script writes. For another namespace or number of
clusters, change `NAMESPACE` or `CLUSTERS` and `CLUSTERS_IN_WORDS` in the script.

It reads the metrics the PodMonitoring has Managed Prometheus collect. Create it once:

```
gcloud monitoring dashboards create --project <project> --config-from-file deploy/helm/starknet-l1/dashboard.json
```

and update it in place after a change, with the `etag` of the version it replaces:

```
etag=$(gcloud monitoring dashboards describe <dashboard id> --project <project> --format='value(etag)')
jq --arg etag "$etag" '. + {etag: $etag}' deploy/helm/starknet-l1/dashboard.json > /tmp/dashboard.json
gcloud monitoring dashboards update <dashboard id> --project <project> --config-from-file /tmp/dashboard.json
```

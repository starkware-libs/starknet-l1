# A Helm chart for one cluster of a devnet

A devnet spread over several Kubernetes clusters, one producer per cluster, is this chart
installed once in each, with a values file per cluster. In one cluster it deploys:

| What | How |
|---|---|
| The block producer `producer.number` | A StatefulSet of one pod with its volume. Its P2P port is exposed to the other clusters by a Service of type LoadBalancer on `producer.p2pIP`, a reserved regional address. It serves the mining calls on `127.0.0.1` alone, to its pod. |
| A miner on that producer (`miner.enabled`) | A second container in the producer's pod (`spq-miner`, no node), calling the producer's mining calls on `127.0.0.1` with the cookie the producer writes to its volume. Its blocks pay the producer's reward address unless `miner.rewardAddress` is set. |
| The API | Served by the producer, behind a GKE Ingress (`api.ingress.enabled`) on the reserved global address `api.globalStaticIPName`, over plain HTTP unless `api.tls` is on. Its BackendConfig checks `GET /health` and attaches the Cloud Armor policy `api.cloudArmorPolicy`. See "The API's firewall". |
| The transaction simulator (`simulator.enabled`) | A StatefulSet that funds and signs payments between its own workers. |
| The prover, its workers and a syncer (`prover.enabled`, off by default) | As `deploy/k8s/prover`; `prover.workers.spot` puts the workers on spot machines. |
| A faucet (`faucet.enabled`, off by default) | A Deployment of one pod, in a namespace of its own, that pays test STRK through this cluster's API, behind a GKE Ingress of its own over HTTPS only and a Cloud Armor policy. See "The faucet". |
| A DNS seeder (`seeder.enabled`, off by default) | A Deployment of one pod with a volume, in a namespace of its own, that crawls the network and answers DNS queries on `seeder.dnsIP`, a reserved regional address. See "The DNS seeder". |
| A PodMonitoring (`metrics.podMonitoring`) | Google Managed Prometheus scrapes every pod that serves metrics. |
| The network's ConfigMap | From `network` and `ports`. |

The pods, but for the faucet's and the seeder's, start from the same entrypoint as `deploy/k8s`
(`deploy/k8s/entrypoint.sh`). The chart gives the producer its number in `PRODUCER_NUMBER` and
its peers in `PEERS`: the producers of the other clusters, `peers`. The other nodes get this
cluster's producer and those same `peers`. The miner mines on the producer of its pod, at the
default address of the mining calls.

## Values

Required, with no default. The render fails without them:

- `images.<role>.repository` and `images.<role>.tag` for `producer`, and for `miner`,
  `simulator`, `prover`, `faucet` and `seeder` when each is enabled. The syncer runs the
  `producer` image.
- `producer.number`: 1 to `network.producers`, a different one in every cluster.
- `producer.p2pIP`: the reserved regional address of this cluster's producer.
- `api.globalStaticIPName` and `api.cloudArmorPolicy`, while `api.ingress.enabled` is on, and
  `api.tls.secretName` with `api.tls.enabled`. With `api.tls.clusterIssuer`, a cert-manager
  ClusterIssuer fills that Secret for `api.tls.hosts`, which it then requires.
- `externalSecrets.store`, with `simulator.sourceKeySecret` or `faucet.enabled`.
- `faucet.namespace` and `faucet.keySecret`, with `faucet.enabled`; and, under `faucet.ingress`,
  `globalStaticIPName`, `cloudArmorPolicy`, `host` and `tlsSecretName`, unless
  `faucet.loadBalancer.enabled` is `true`.
- `seeder.namespace`, `seeder.dnsIP`, `seeder.seedName`, `seeder.serverName` and `seeder.contact`,
  with `seeder.enabled`.

Usually set: `peers`, the `IPv4:port` P2P addresses of the other clusters' producers.

The images must have this chart's entrypoint, which reads `PRODUCER_NUMBER` and `PEERS`: an
image built before it dials names this chart does not make.

**`network` and `ports` must be identical in the values of every cluster.** The nodes join
the testnet unless `network.devnet` is `true`, and only then may `network` set `chainId`,
`genesisTimestamp`, `blockIntervalSecs`, `difficulty`, `minPrice` or `maxPrice`
(`values.yaml` lists them): the render fails on one of them without `devnet`. Another
chain ID, genesis timestamp, block interval, difficulty, price bounds or genesis
allocation is another chain: a node refuses to start on the volumes of the old one and needs
fresh ones. Keep the proof format consistent. The P2P port is 9000.

**Simulators.** Give every cluster a distinct, stable `producer.number`. The
simulator combines it with its StatefulSet ordinal to derive its own accounts.
A devnet's genesis funds only the shared simulator source and the demo faucet, the testnet's the
bridge's treasury too. Start with fresh data when switching to this genesis.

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
four schemes in turn. See [simulator settings](../../../docs/DEVNET.md#configure-a-simulator).

**The simulator's keys.** `simulator.sourceKeySecret` names a secret that holds the private key of
the genesis account that funds the simulator. The testnet's simulator does not start without it.
On a devnet (`network.devnet: true`) it may be left empty, or hold the key that
[`spq-keygen devnet`](../../../docs/DEVNET.md#genesis-account-keys) derives: anyone can derive the
simulator's keys either way. The chart makes an
`ExternalSecret`, for which the cluster must run the External Secrets Operator with a
`ClusterSecretStore` named `externalSecrets.store`, and mounts the key in the simulator's pod
alone, at `/keys`. The simulator derives all its other keys from it, so its accounts are others
than without it, and does not start with the key of another account. It reads the key only when it
starts: naming another secret restarts it, a new version of the same secret does not
([more](../../../docs/DEVNET.md#configure-a-simulator)).

Leave `prover.enabled: false` in all clusters but one so only one prover handles
each range, and `faucet.enabled: false` in all but one: two faucets on one key take each other's
nonces.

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
StatefulSet deleted with `--cascade=orphan` and the claims resized by hand. A change to the
network ConfigMap restarts every pod but the faucet's and the seeder's, which do not read it. The
resources are named after the release, so install one release per namespace.

A release installed before the miner ran in the producer's pod keeps its API node's volume
claim and the mining Secret it was given: delete them by hand after the upgrade. Its
`api.enabled` is gone: the producer always serves the API, and `api.ingress.enabled: false` is
what keeps it from an address outside the cluster.

`ports.p2p` is gone too: the P2P port is 9000, and a values file that still sets it changes
nothing. Set `network.devnet: true` to choose devnet rules such as `chainId` and `minPrice`.
The chart ignores the retired `network.id` and `network.scheme`. Set `network.chainId` explicitly
for a custom devnet and start with fresh volumes when switching from numeric IDs.

Use [`spq-keygen devnet`](../../../docs/DEVNET.md#genesis-account-keys) with the new chain ID to
derive the simulator source and genesis faucet keys. Update their secrets
(`simulator.sourceKeySecret` and `faucet.keySecret`) where configured. If the faucet uses an
independent key instead, fund its address on the new chain. Restart affected pods once the
secrets have synced.

A producer is an archive node by default: it keeps every body, verifies proofs and deletes a
signature once its block is past the finality depth and a proof covers it (`docs/DEVNET.md`, "Pruning by
depth"), so without a prover every signature stays. The simulator is always a pruned node:
it deletes undo records once their block is final, and signatures and bodies once it is final and
proven. `network.retention: pruned` has the producers do the same. An archive node does not start
on a volume a pruned one deleted bodies from: give the producers fresh volumes when you change
`network.retention` from `pruned`.

## The API's firewall

The chart gives the API a public address only behind a Cloud Armor policy, `api.cloudArmorPolicy`,
which must exist first. Its rule throttles each client IP and answers 429 above the rate. An office
can share one IP and a wallet polls, so leave room, such as 300 requests a minute. A rule on
`request.path == '/v0/submit'` can limit submissions more tightly.

The chart checks that a policy is named, not what its rules are. After the install, check that it
is attached, as for the faucet's below, with the Ingress `<release>-api`. A cluster without a
public API sets `api.ingress.enabled: false` and needs no policy.

## The faucet

`faucet.enabled` deploys [`spq-faucet`](../../../docs/DEVNET.md#a-faucet), which pays 10 STRK to
each address that asks, once a day, and serves a page to ask on at `https://<host>/`. Anyone its
firewall lets in can ask. With `faucet.walletUrl` the page links to a wallet. Have these first:

- The namespace `faucet.namespace`. One of its own keeps the Secret with the key apart from the
  network's pods; the release's works too.
- A reserved global IPv4 address, `faucet.ingress.globalStaticIPName`, another than the API's, and
  a DNS record that points `faucet.ingress.host` at it. Over IPv6 one person can have thousands of
  the /64 networks that the faucet counts as clients.
- The certificate, in the Secret `faucet.ingress.tlsSecretName` of that namespace. With
  `faucet.ingress.clusterIssuer`, a cert-manager ClusterIssuer makes it instead.
- A Cloud Armor policy, `faucet.ingress.cloudArmorPolicy`, with two rules. The first throttles
  each client IP and answers 429 above the rate; it matches the countries or addresses you choose,
  or every address once the faucet is for everyone. An office can share one IP and an open page
  polls, so leave room, such as 600 requests a minute. The second, the default rule, denies
  everyone else with 403.
- The key of an account that pays, and is used for nothing else, in the secret store under the name
  `faucet.keySecret`. Use the [genesis faucet key](../../../docs/DEVNET.md#genesis-account-keys)
  or [make an independent key](../../../docs/DEVNET.md#making-an-account-key).
  The cluster must run the External Secrets Operator, and the ClusterSecretStore
  `externalSecrets.store` must admit the faucet's namespace.
- Funds on that account. The faucet logs a warning when it holds less than 10,000 STRK.

With `faucet.loadBalancer.enabled: true` the reserved address, the DNS record, the certificate and
the policy are not needed. The faucet then has a load balancer of its own and answers plain HTTP at
`http://<address>:9600/`, at the address this prints, which changes when the Service is made again:

```
kubectl get service <release>-faucet -n <faucet namespace> \
  -o jsonpath='{.status.loadBalancer.ingress[0].ip}'
```

Anyone who finds that address can ask, unless `faucet.loadBalancer.sourceRanges` lists who may. The
faucet's own limits still hold, a payout a day per address and 50 per client, so use it only where
the funds are worth nothing.

Then set `images.faucet`, a devnet tools image that has `spq-faucet`, and the `faucet` values, as
`values.example.yaml` shows, and upgrade the release. The log line `faucet started` must show the
account's address.

A policy that is attached to nothing protects nothing. With the Ingress, once it has its address,
read which backend service it made, and check that the policy is that backend's:

```
kubectl get ingress <release>-faucet -n <faucet namespace> \
  -o jsonpath='{.metadata.annotations.ingress\.kubernetes\.io/backends}'
gcloud compute backend-services describe <backend service> --global --project <project> \
  --format='value(securityPolicy)'
```

Then ask from an address the policy does not let in: `https://<host>/health` must answer 403.

**Restart the faucet whenever the chain starts over**, with `kubectl rollout restart
deployment/<release>-faucet -n <faucet namespace>`. A chain started over with the same parameters
has the same genesis block, so the faucet does not notice and still counts the payouts of the old
chain. Every restart forgets the queue and the daily limits: an address can ask again within the
day, and must if its payout was still queued. One already sent is usually still paid, unless the
chain itself started over, so an address that asks again can get two payouts. If it does not arrive,
ask again. The faucet reads its key only when it starts: naming another secret restarts it, a new
version of the same secret does not.

To move the faucet to another `faucet.namespace` or another cluster, set `faucet.enabled: false`
and upgrade the release, wait until its pod is gone, and only then enable it at the new place.
Otherwise two faucets run on one key for a while.

Behind the Ingress the faucet takes a client's address from the load balancer's `X-Forwarded-For`,
which another client could forge, so a NetworkPolicy lets only Google's load balancer and health
checks reach its pod. It holds only in a cluster that enforces network policies (GKE Dataplane V2 or Calico): in
another, any pod can pass the firewall and the limit per client.

## The DNS seeder

`seeder.enabled` deploys [`spq-seeder`](../../../seeder/README.md), which a new node asks for its
first peers (`--dns-seed <seedName>:9000`). Enable it in one cluster. Have these first:

- The namespace `seeder.namespace`.
- A reserved regional IPv4 address, `seeder.dnsIP`, in the cluster's region.
- Two DNS records: `NS`, from `seeder.seedName` to `seeder.serverName`, in the zone above
  `seeder.seedName`; and `A`, from `seeder.serverName` to `seeder.dnsIP`, in the zone that holds
  `seeder.serverName`, which may be another one.

Then set `images.seeder` and the `seeder` values, as `values.example.yaml` shows, and upgrade the
release. `producer.p2pSourceRanges` of every cluster must admit the address the seeder dials from:
the egress address of its cluster, and for the producer beside it perhaps its pod's own address.
They must admit the new nodes too: the seeder lists every node it reaches itself, and behind such a
rule others may not reach it.

The settings are in the ConfigMap `<release>-seeder`. Change them in the values file: the upgrade
restarts the seeder, which answers no query meanwhile and keeps the nodes it found. A seeder that
does not start on its settings answers none until the next upgrade, since the old pod is stopped
first. The render refuses such a `seeder.maxPerGroup`, `seeder.minWork` or `seeder.serverName`, and
does not check the three names otherwise.

The volume holds the nodes of one network, and the seeder does not start on those of another. When
the chain ID changes (`network.chainId`, or `network.devnet`), upgrade once with `seeder.enabled:
false`, which deletes the volume's claim, and enable it again in the next upgrade.

The log line `chose the addresses to serve` counts the good nodes. To check the answers:

```
dig @<seeder.dnsIP> <seeder.seedName> A
dig @<seeder.dnsIP> <seeder.seedName> A +tcp
dig <seeder.seedName> A
```

The third goes through the DNS records. The seeder serves no metrics yet.

## The dashboard

`dashboard.json` is a Cloud Monitoring dashboard of every cluster of the devnet together, for
a project that holds their metrics. It is `deploy/k8s/dashboard.json` made for this chart by
`.github/scripts/helm_dashboard.py`: the rows and lines are told apart by `location` and `pod`,
since every cluster has a pod of each name, and the processes table names the region first. The
namespace is `starknet-l1`, the event annotations name no cluster, and for three clusters
"Processes reporting" turns red below 9 and "Simulator backlog" yellow from 120 at the shared default of 2 TPS.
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

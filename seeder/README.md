# spq-seeder

A DNS seeder for Starknet L1: it crawls a network and answers DNS queries for one name with the
addresses of nodes that are up. The design and the plan are in
[`docs/agents/DNS_SEEDER_DESIGN.md`](../docs/agents/DNS_SEEDER_DESIGN.md).

It is a Cargo workspace of its own. Run every command from this directory:

```bash
cargo test --locked
cargo run --release --locked -- --help
```

## Try it

Crawl from one node and answer on a local port:

```bash
cargo run --release --locked -- --seed node.example.com:9000 --state-file nodes.json \
  --dns-listen 127.0.0.1:5353 --seed-name seed.example.com --server-name ns.example.com \
  --contact hostmaster.example.com
```

Ask it:

```bash
dig @127.0.0.1 -p 5353 seed.example.com A
```

For nodes on one machine or in one cluster add `--private-network`.

## Point a node at it

A node asks the seed name when it knows few or no peers:

```bash
spq-devnet run --dns-seed seed.example.com:9000
```

The port is the one the node dials every answered address at, so it must be the seeder's
`--node-port`.

## Serve a real name

In the zone above the seed name, delegate the name to the host the seeder runs on:

```
seed.example.com.  NS  ns.example.com.
ns.example.com.    A   192.0.2.1
```

`ns.example.com` must not be below `seed.example.com`: the seeder answers only for the seed name.

DNS is served on port 53, UDP and TCP. Do not run the seeder as root for it: forward the port, or
grant the one capability (`AmbientCapabilities=CAP_NET_BIND_SERVICE` in a systemd unit). Listen on
the host's own address, not on `0.0.0.0`, where another resolver may hold the port.

## Run it in a container

From the repository's root:

```bash
docker build -f seeder/Dockerfile -t spq-seeder .
```

The arguments after the image's name are the seeder's flags. It runs as user 10001, so listen on a
high port and publish port 53 to it, and keep `--state-file` on a volume at `/data`. Here the
address to listen on is `0.0.0.0` (`--dns-listen 0.0.0.0:5353`): a published port leads to the
container's own address, not to its `127.0.0.1`, and no other resolver is in the container. The
Helm chart runs it this way (`deploy/helm/starknet-l1/README.md`, "The DNS seeder").

## Nothing here is secret

The seeder takes no key and no credential. Keep it so, since this repository is published: no real
host names, addresses, zone files, DNSSEC keys or state files in a commit. `.gitignore` covers the
usual ones in this directory.

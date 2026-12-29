# DNS seeder: design and plan

A node that starts for the first time knows no peer. A DNS seeder crawls the network, keeps the
nodes that are up, and answers DNS queries for one name with some of their addresses. The new node
looks the name up, dials what it gets, and learns the rest from its peers' gossip.

Status: phase 1 (section 8) is built, in `seeder/`, and nodes ask the seeds they are given with
`--dns-seed` (`WORKING_DESIGN.md`, 1.1). No node has a seed built in. Nothing here changes the peer
protocol.

## 1. What other proof-of-work chains do

| Chain | Seeder | What a node ships with | What we take |
|---|---|---|---|
| Bitcoin | [`sipa/bitcoin-seeder`](https://github.com/sipa/bitcoin-seeder), C++: crawler, scores and DNS server in one process. Newer: [`achow101/dnsseedrs`](https://github.com/achow101/dnsseedrs), the same in Rust, with DNSSEC and one address per network group | Several seed names, each of another operator, and a list of fixed addresses if none answers | The whole shape: windows and thresholds, revisits, answers, and the [policy for operators](https://github.com/bitcoin/bitcoin/blob/master/doc/dnsseed-policy.md) |
| Litecoin, Dogecoin | Bitcoin's | Litecoin 5 DNS seeds, Dogecoin 2, both with fixed addresses beside them | A small chain gets by with a few seeds |
| Zcash | A fork of Bitcoin's, then [`ZcashFoundation/dnsseeder`](https://github.com/ZcashFoundation/dnsseeder) in Go, which is a plugin of the CoreDNS server; since 2026 a Rust one on the libraries of the Zebra node | DNS seeds | Build the crawler on the node's own network crates; a limit of 10 queries a second per client |
| Kaspa | [`kaspanet/dnsseeder`](https://github.com/kaspanet/dnsseeder) in Go, on the node's own packages: starts from one node it is given, keeps peers in a JSON file | DNS seeds | One given node is enough to start; a plain JSON file is enough state |
| Decred | [`decred/dcrseeder`](https://github.com/decred/dcrseeder): the same crawler, but answers over an HTTP API behind TLS | HTTPS seeders | Not taken now. See section 9 |
| Monero | Not studied | Fixed `IP:port` seed nodes in the source | Fixed addresses as the fallback |

What they agree on: the crawler speaks the real protocol, a node is judged by how often it was up
and not by one visit, the answer is a small random sample, and seeds are only the way in, after which
gossip takes over. Bitcoin also spreads its seeds over independent operators; Dogecoin's two are
under one domain.

The Zcash Foundation's Rust seeder was read about and not read; its row rests on public summaries.

## 2. What is reused

From this repository, by path and unchanged: the transport with its encryption, and the framing
(`starknet-pq-net`), the messages (`starknet-pq-p2p`), and the address type, the rule for which
addresses the internet routes, and the network groups (`starknet-pq-discovery`). A change to the
wire protocol therefore breaks the seeder's build and not a running seeder. The flow test uses the
net crate's own test helpers to run real nodes.

From others:

- `dnsseedrs` is under the MIT license. The windows, thresholds and average, and the way an answer
  is built with the `domain` crate, are adapted from it. `seeder/THIRD_PARTY_NOTICES.md` holds its
  notice.
- `bitcoin-seeder` states no license for its own files, so none of its code is copied. Only its
  ideas are used.

Differences from `dnsseedrs`, each deliberate:

| Here | Why |
|---|---|
| Fixed-point scores | Production code of this repository uses no floating point |
| A score is the plain mean of the visits until they fill its window | There the first visit alone sets every score, so a node that answered once and is down four visits in five would stay good for weeks. In `bitcoin-seeder` scores start at 0, so a new node that is up is not good between its fourth visit and about four hours, too harsh for a young network |
| A JSON file, no SQLite | At most 100,000 small records, read once and written every 5 minutes |
| No DNSSEC in the process | Section 6 |
| No names per service flag (`x9.`) | Nodes announce no services |
| Caps per network group on what is told and what is tracked | One party cannot fill the table |

## 3. How it works

```
seeds ──> node table ──due──> visits (64 at once) ──> node table ──good──> choice ──> DNS server
              ^                    │ addresses told                         every 30 s   UDP + TCP
              └────────────────────┘
```

1. **Visit.** Dial, exchange keys, read the node's `Handshake`, check the chain ID, answer with the
   address the node was reached at, send `GetAddr`, take one `Addr`, leave. The seeder claims
   no work and names the node's own head, so no node syncs from it. A node whose handshake is read
   is up, whether or not it tells addresses.
2. **Schedule.** A node that is up is visited every 10 minutes; each failure in a row doubles the
   wait, up to about 11 hours. An address that never answered is dropped after 3 visits, and a node
   that did after 30 days without an answer. The operator's seeds are not dropped while
   their names have them; an address that has left its name is a node like any other if it ever
   answered, and is dropped if not. Nodes that answered before and new addresses take turns, so a
   flood of made-up addresses does not starve the visits that keep the answers right.
3. **Good.** The last visit found the node up; it listens on the network's default port (a DNS
   answer has no port); its address is one the internet routes; it claims at least `--min-work`;
   and up to 3 visits at least half succeeded, or after that one of these holds:

   | Window | Score above | Visits above |
   |---|---|---|
   | 2 hours | 85% | 2 |
   | 8 hours | 70% | 4 |
   | 1 day | 55% | 8 |
   | 1 week | 45% | 16 |
   | 30 days | 35% | 32 |

4. **Choice.** Every 30 seconds, and as soon as the first node is good, at most 100 IPv4 and
   100 IPv6 addresses at random, one per network group (an IPv4 /16, an IPv6 /32), or as many as
   `--max-per-group` says.
5. **Answer.** At most 20 of them at random, with a TTL of 60 seconds. `NS` and `SOA` are answered
   for the zone; other names in it do not exist, and names outside it are refused.

If no node is good any more the last choice stays: the seeder's own connection failing is likelier
than every node going down. After such an outage the answers are narrow for up to as long as the
outage lasted, since the waits had grown.

## 4. How it fits the nodes

Nodes announce their own address, dial addresses from their book, and ask seeds, so the seeder finds
nodes by gossip and nodes find each other through it:

- A node tells a visitor nothing before the visitor asks, so the first `Addr` is the answer and never
  the node's announcement of itself.
- A node takes at most 32 addresses of one seed's answer. IPv4 and IPv6 answers hold at most 20 each.
- A node dials every address of an answer at the port of its `--dns-seed`, which must be the
  seeder's `--node-port`.
- A node does not ask a seed again, until it restarts, if the seed has no address for it. So a seeder
  that has just started serves its first good node at once, and an outage of every seed can leave a
  new node without peers.
- A node records all addresses of one answer as reported by one source, so one seed fills no more of
  a book than one peer can. Bitcoin's reason for several seeds holds here too.

Limits of a small network:

- A node shares at most 23% of its book, so one that knows fewer than 5 addresses shares none. A
  very small network is found from the operator's seeds and not by gossip.
- On the internet a node gives everyone who asks within about a day the same addresses. Asking it
  every 10 minutes tells the seeder nothing new, so the seeder learns of nodes by asking many, and
  slowly while there are few.
- With one address per /16, a network whose nodes are all in one cloud region may be served as one
  address. That is right for safety and poor for a first testnet: raise `--max-per-group`, to
  about 4, while most nodes are run by parties we know, and set it back to 1 as others join.
- A devnet's nodes keep to the internet's address rules, so they record none of each other's private
  addresses. `--private-network` lifts this in the seeder alone.

## 5. Abuse

| Threat | Answer |
|---|---|
| Made-up addresses | At most 2,000 unanswered ones per network group that told them, 100,000 nodes in all, three tries each |
| One party runs many nodes | One address per group in a choice, unless `--max-per-group` is raised; 1,000 nodes tracked per group |
| A node lies about its work or version | Not caught yet: `--min-work` only filters honest nodes that are behind. Phase 3 checks a block |
| The seeder is steered to connect to a victim | Three connections, minutes apart, each time an address that does not answer is told. Any node that dials gossip can be steered so |
| A node sends without end | 4 MiB and 20 seconds per visit |
| Forged UDP queries, to flood a victim with answers | 10 answers a second per IPv4 address or IPv6 /64, and none over 1,232 bytes. Past that a client gets its question back, no longer than it came |
| Forged UDP queries in a client's name, or from 50,000 addresses a second, to have the seeder ignore real clients | A client over the limit is told to ask over TCP (the truncation bit), which a forged source cannot |
| TCP connections held open | 64 at once, 5 seconds a query, 10 queries each. UDP is not affected |
| The seeder itself is malicious or taken over | It could hand out only its own nodes. A node asks only when its book is empty or it has under 2 peers from it, and takes 32 addresses at most. Still needed: several operators and fixed addresses |

## 6. Secrets and what must not be published

This repository is public once merged, so the seeder is built to need no secret:

- It holds no key, signs nothing and reads no credential. Its flags are all public values.
- **DNSSEC keys never enter this process or this repository.** If a zone is to be signed, a DNS
  server made for it signs, and holds the key where the operator keeps secrets. DNSSEC protects
  against a forged answer, not against a dishonest seeder, and the peer protocol trusts no address
  either way.
- Examples use `example.com` names and documentation addresses. Real names, addresses, zone files
  and cloud projects stay with the operator's deployment.
- The state file lists nodes' public addresses. It is not a secret, but it is data about other
  people's machines, so `.gitignore` refuses it, together with key and `.env` files in `seeder/`.
- Queries and clients are never logged, at any level.
- CI's `secrets` job (gitleaks) scans every commit. GitHub's push protection, which refuses a push
  that holds a known kind of credential, is worth turning on for the repository: CI sees a secret
  only after it was pushed.

## 7. Running one

`seeder/README.md` has the commands. An operator follows Bitcoin's policy: serve a fair sample
without favorites, a TTL of a minute or more, no log of who asked, a published contact, and no
handing over of the name without telling the project.

The seeder should run apart from any producer, as a user without privileges, and hold only the port
it answers on.

## 8. Plan

1. **Seeder (built).** Crawler, scores, DNS over UDP and TCP, state file, a workspace and a CI
   workflow of its own.
2. **First real run.** The container image (`seeder/Dockerfile`) and the deployment
   (`deploy/helm/starknet-l1`, `seeder.enabled`) are built. To come: metrics (nodes known, good and
   served; visits; queries answered and refused, without clients) and an alert when nothing is
   good. Run against the testnet, compare the answers with the nodes known to run.
3. **Better judgment.** Ask a node for the header of a recent block that the operator pinned, as
   `bitcoin-seeder` now does, so that a claim of work counts for something. A node on `main` treats a
   request that starts from a block it does not know as misconduct, so this comes after `GetAddr`
   and only for nodes that claim enough work.
4. **Built-in seeds.** Nodes take seeds from the command line today. The testnet's rules, and later a
   mainnet's, name theirs, from at least two independent operators before a mainnet, with fixed
   addresses for when no seed answers. A change to `WORKING_DESIGN.md` goes with this one.
5. **If needed.** A signed zone (section 6), and groups by autonomous system in place of prefixes.

## 9. Open decisions

- Who runs the seeders beside us, and under which names. One operator is a single point of failure
  and of trust.
- Whether seed addresses should be authenticated. An HTTPS seeder like Decred's hides the query and
  proves who answered, but its certificates are classical, it has no resolver caches in front of it,
  and each node reveals itself to the operator. DNS first; HTTPS can serve the same choice later.
- `--min-work` for each network, and who raises it.
- The testnet's `--max-per-group`, and when it goes back to 1.

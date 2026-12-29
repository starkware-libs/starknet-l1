#!/usr/bin/env bash
# Starts one process of a Starknet L1 devnet in a pod, by ROLE: a block producer, which serves
# the API too, or a node that only syncs (`spq-devnet`, in the node image), the miner beside a
# producer (`spq-miner`) or the transaction simulator (`spq-tx-simulator`), both in the
# devnet-tools image, or the prover or one of its proving workers (`spq-prover`, in the prover
# image, prover/Dockerfile).
#
# Producers are the pods of one StatefulSet, so producer <i> is reachable by the others at
# <PRODUCER_PREFIX>-<i>.<PEER_DOMAIN>:<PORT>, whatever its address is after a restart. Producer
# <i> dials the producers before it; the transaction simulator, a syncing node and the prover
# dial all of them. A proving worker has no node: it dials the prover's port for workers,
# <PROVER_PREFIX>-0.<PROVER_DOMAIN>:<PROVER_WORKERS_PORT>. A miner has no node either: it runs
# in its producer's pod and calls the mining calls the producer serves there, on
# 127.0.0.1:9550, with the cookie the producer writes to its data directory.
#
# A network spread over several clusters has no one StatefulSet to name its producers by: each
# cluster runs one producer, numbered by PRODUCER_NUMBER, whose peers in the other clusters are
# addresses, given in PEERS (deploy/helm/starknet-l1). Unset, the names above are used.
#
# Environment:
#   ROLE              producer | miner | tx-simulator | sync | prover | prover-worker
#   POD_NAME          (producer, miner, tx-simulator) the pod's name; its ordinal + 1 is the
#                     producer's number, of the producer and of the miner in its pod. The
#                     simulator uses the unchanged pod ordinal as the low 16 bits of its ID.
#   PRODUCER_NUMBER   (producer, miner, tx-simulator) the producer's number, 1 to PRODUCERS, in
#                     place of the one POD_NAME gives: the producer dials the ones before it,
#                     and the miner beside it pays its reward address by default. A simulator
#                     uses the cluster number as the high 16 bits of its ID.
#   PEERS             (every node) the peers to dial, space-separated host:port or IPv4:port, in
#                     place of the producers' names. Set but empty: none. Unset: the names
#   PRODUCERS         number of producers in the network
#   DEVNET            (every node) true: the network is a development network (`--devnet`),
#                     whose settings are those marked "with DEVNET=true only" below. false
#                     (default): the node joins the testnet, and does not start if one of them
#                     is set. The same in every process
#   CHAIN_ID, GENESIS_TIMESTAMP, BLOCK_INTERVAL_SECS, DIFFICULTY, MIN_PRICE, MAX_PRICE
#                     (every node, with DEVNET=true only) the chain ID, genesis timestamp
#                     (Unix seconds), block interval, starting difficulty, and minimum bid and
#                     maximum transfer and policy bid in base units per gas, the same in every
#                     process. Unset: a development network's default
#   LOG_CONNECTIONS   (every node) true to write the node's connections after each status
#                     line: each one's address, who opened it and what it is for (default
#                     false)
#   ADDRESS_POLICY, ADDRESS_FORWARD_SECS, SELF_ANNOUNCEMENT_SECS, FEELER_SECS
#                     (every node, with DEVNET=true only) for testing peer discovery: which
#                     addresses a node keeps, tells and dials (internet, the default, or
#                     private, every address that can be dialed, as a cluster's pods have),
#                     and the mean seconds between two Addr messages of forwarded addresses
#                     to a peer, two announcements of a node's own address and two feeler
#                     connections. Unset: the node's own
#   PRODUCER_PREFIX   the producers' StatefulSet name (default producer)
#   PEER_DOMAIN       the producers' headless Service (default producers)
#   PORT              the port every node listens on (default 9000)
#   DATA_DIR          where the chain and the state are kept (default /data)
#   STATUS_SECS       seconds between status lines (default 30)
#   METRICS_PORT      the port that answers GET /metrics for Prometheus (default 9464); 0 for
#                     no metrics endpoint
#   MINING_COOKIE_FILE
#                     (miner) the producer's cookie file, which it writes at every start and
#                     the miner reads before every call (default DATA_DIR/.cookie)
#   REWARD_ADDRESS    (miner) the address the miner's blocks pay, 64 hex digits (default:
#                     the reward address of its producer, PRODUCER_NUMBER or its pod's
#                     ordinal + 1)
#   MINER_THREADS     (miner) hashing threads (default 1)
#   TXS_PER_BLOCK     (tx-simulator) payments per block interval (default 5) only when
#                     SIMULATOR_SETTINGS is unset
#   SPLIT_ACCOUNTS    (tx-simulator) true: each account's payments go to one producer
#                     (default true)
#   SIMULATOR_SETTINGS (tx-simulator) path of the live load file
#   SOURCE_KEY_FILE   (tx-simulator) path of the file that holds the private key of the genesis
#                     account that funds the simulator, from which it derives all its other
#                     keys (required on the testnet; default on a devnet: none, and anyone
#                     can derive its keys, see docs/DEVNET.md)
#   API_PORT          (producer) the port that serves the JSON-RPC API, POST /v0 and
#                     /v0/submit, and GET /health (default 9545)
#   PROOFS            (every role but miner) the proof format: standard or none (a node that
#                     verifies no proof and asks for none; not for the prover or its
#                     workers). Every node of a network must agree. With standard the nodes
#                     keep every body: the producer needs RETENTION archive or full-archive,
#                     and the transaction simulator and the syncer are archive nodes. Unset
#                     or empty: no flag, and the node's default: a pruned node, as a node is
#                     by default, has no verifier, and a node that keeps every body verifies
#                     the standard format. The prover and its workers need standard named, so
#                     that they make no proof the nodes do not verify
#   REPLACE_SIGNATURES
#                     (producer, tx-simulator, sync) true (default): a node with a proof
#                     verifier drops the signatures its proven chain covers; false: it keeps
#                     them (`--keep-signatures`). A node with no verifier, as a pruned node
#                     is, holds no proof to replace them by, whatever the setting; with
#                     PROOFS=none the flag is left out.
#   RETENTION         (producer) what the producer's node keeps of the blocks behind its head:
#                     pruned (`--pruned`, which the node takes with PROOFS=none only), archive
#                     or full-archive. Unset or empty: no flag, and the node is pruned, as a
#                     node is by default
#   FINALITY_DEPTH    (producer) the number of blocks after which a block is final,
#                     `--finality-depth`, 1 or more. Unset or empty: the binary's, 180
#   PRUNE_BATCH_TXS   (producer) the most transactions the node deletes in one batch of its
#                     pruning by depth, a batch a second, `--prune-batch-txs`, 1 or more; the
#                     node refuses fewer than the network's full blocks add a second. Unset
#                     or empty: the binary's, 384 or that number where it is more
#   PROVER_WORKERS_PORT
#                     (prover, prover-worker) the prover's port that its proving workers
#                     connect to (default 9100)
#   RANGE_SIGNATURES, RANGE_BLOCKS, RANGE_DEPTH, RANGES_IN_FLIGHT, REORG_DEPTH
#                     (prover) `spq-prover prove`'s --range-signatures, --range-blocks,
#                     --range-depth, --ranges-in-flight and --reorg-depth (default: the
#                     binary's)
#   PROVER_PREFIX     (prover-worker) the prover's StatefulSet name (default prover)
#   PROVER_DOMAIN     (prover-worker) the prover's headless Service (default provers)
#   SPQ_PRINT_COMMAND 1: print the command line and exit, to check a configuration
set -euo pipefail

role=${ROLE:?ROLE must be producer, miner, tx-simulator, sync, prover or prover-worker}
producers=${PRODUCERS:?PRODUCERS must be the number of producers}
prefix=${PRODUCER_PREFIX:-producer}
domain=${PEER_DOMAIN:-producers}
port=${PORT:-9000}
data_dir=${DATA_DIR:-/data}

# A flag from the variable named <variable>, when it is set and not empty: unset, the
# binary's default holds.
optional_flag() {
    local flag=$1 variable=$2
    if [ -n "${!variable:-}" ]; then
        args+=("$flag" "${!variable}")
    fi
}

# Every node's pod is dialed and probed on its port, and a binary given no --listen may keep to
# localhost.
args=(--data-dir "$data_dir" --status-secs "${STATUS_SECS:-30}" --listen "0.0.0.0:$port")
# A node joins the testnet unless DEVNET says it is a development network's, whose settings a
# pod passes only where it wants other values than the defaults. The node refuses a setting
# without DEVNET=true.
devnet=${DEVNET:-false}
case "$devnet" in
true) args+=(--devnet) ;;
false) ;;
*)
    echo "DEVNET must be true or false, got $devnet" >&2
    exit 1
    ;;
esac
# The node's connections after each status line, for whoever tests peer discovery.
log_connections=${LOG_CONNECTIONS:-false}
case "$log_connections" in
true) args+=(--log-connections) ;;
false) ;;
*)
    echo "LOG_CONNECTIONS must be true or false, got $log_connections" >&2
    exit 1
    ;;
esac
optional_flag --chain-id CHAIN_ID
optional_flag --genesis-timestamp GENESIS_TIMESTAMP
optional_flag --block-interval-secs BLOCK_INTERVAL_SECS
optional_flag --difficulty DIFFICULTY
optional_flag --min-price MIN_PRICE
optional_flag --max-price MAX_PRICE
optional_flag --address-policy ADDRESS_POLICY
optional_flag --address-forward-secs ADDRESS_FORWARD_SECS
optional_flag --self-announcement-secs SELF_ANNOUNCEMENT_SECS
optional_flag --feeler-secs FEELER_SECS
metrics_port=${METRICS_PORT:-9464}
if [ "$metrics_port" != 0 ]; then
    args+=(--metrics-listen "0.0.0.0:$metrics_port")
fi

peer() {
    args+=(--peer "$prefix-$1.$domain:$port")
}

# The peers PEERS names, when it is set, even to none: each host:port or IPv4:port.
peers=()
peers_given=false
if [ -n "${PEERS+set}" ]; then
    peers_given=true
    # Every whitespace-separated word, newlines included.
    read -r -d '' -a peers <<<"$PEERS" || true
    for address in ${peers[@]+"${peers[@]}"}; do
        if ! [[ "$address" =~ ^[^:]+:[0-9]+$ ]]; then
            echo "PEERS must be host:port or IPv4:port separated by spaces, got $address" >&2
            exit 1
        fi
    done
fi

# A node's peers: those PEERS names, or else producers <first> to <last - 1> by name.
dial_peers() {
    if [ "$peers_given" = true ]; then
        for address in ${peers[@]+"${peers[@]}"}; do
            args+=(--peer "$address")
        done
    else
        for ((i = $1; i < $2; i++)); do
            peer "$i"
        done
    fi
}

# The producer's number PRODUCER_NUMBER gives, when it is set: 1 to PRODUCERS.
producer_number=
if [ -n "${PRODUCER_NUMBER:-}" ]; then
    if ! [[ "$PRODUCER_NUMBER" =~ ^[1-9][0-9]{0,8}$ ]] || [ "$PRODUCER_NUMBER" -gt "$producers" ]; then
        echo "PRODUCER_NUMBER must be one of the $producers producers, 1 to $producers, got $PRODUCER_NUMBER" >&2
        exit 1
    fi
    producer_number=$PRODUCER_NUMBER
fi

# Sets `number` to the number of the producer of this pod, by which the producer dials the ones
# before it and the miner beside it pays that producer's reward address: PRODUCER_NUMBER, or
# else its pod's ordinal + 1.
number_of_pod_producer() {
    if [ -n "$producer_number" ]; then
        number=$producer_number
    else
        local pod=${POD_NAME:?POD_NAME must be the pod name, or PRODUCER_NUMBER set}
        local ordinal=${pod##*-}
        if ! [[ "$ordinal" =~ ^[0-9]+$ ]] || [ "$ordinal" -ge "$producers" ]; then
            echo "pod $pod is not one of the $producers producers $prefix-0..$prefix-$((producers - 1))" >&2
            exit 1
        fi
        number=$((ordinal + 1))
    fi
}

# The proof format, which every node of the network must agree on. A miner is no node.
proofs=${PROOFS:-}
case "$proofs" in
"" | standard | none) ;;
*)
    echo "PROOFS must be standard or none, got $proofs" >&2
    exit 1
    ;;
esac
proof_format() {
    [ "$proofs" != none ] || args+=(--no-proofs)
}
# A node with a verifier reads the transaction lists of old blocks, so it keeps every body,
# which a pruned node, as a node is by default, does not. The producer says what it keeps
# (RETENTION); a node that does not is an archive node beside a verifier.
archive_beside_proofs() {
    [ "$proofs" != standard ] || args+=(--archive)
}

# Whether a node with a proof verifier drops the signatures its proven chain covers, as such
# a node does by default. Not the prover's, which keeps them all. A node with no verifier, as
# a pruned node is, holds no proof and replaces nothing, with the flag or without: with
# PROOFS=none it is given none.
replace=${REPLACE_SIGNATURES:-true}
case "$replace" in
true | false) ;;
*)
    echo "REPLACE_SIGNATURES must be true or false, got $replace" >&2
    exit 1
    ;;
esac
replace_signatures() {
    [ "$replace" = true ] || keep_signatures
}
keep_signatures() {
    [ "$proofs" = none ] || args+=(--keep-signatures)
}

# What the producer's node keeps of the blocks behind its head, how deep a block is final, and
# how many transactions it deletes in a batch. A value that is none of a setting's stops the
# pod here. No other role reads them, so the shared configuration may set them for the
# producers alone.
retention() {
    case "${RETENTION:-}" in
    "" | pruned)
        if [ "$proofs" = standard ]; then
            echo "PROOFS=$proofs: a pruned producer has no proof verifier, set RETENTION to" \
                "archive or full-archive, or PROOFS to none" >&2
            exit 1
        fi
        ;;
    archive | full-archive) ;;
    *)
        echo "RETENTION must be pruned, archive or full-archive, got $RETENTION" >&2
        exit 1
        ;;
    esac
    if [ -n "${RETENTION:-}" ]; then
        args+=("--$RETENTION")
    fi
    if [ -n "${FINALITY_DEPTH:-}" ]; then
        if ! [[ "$FINALITY_DEPTH" =~ ^[1-9][0-9]{0,18}$ ]]; then
            echo "FINALITY_DEPTH must be a number of blocks, 1 or more, got $FINALITY_DEPTH" >&2
            exit 1
        fi
        args+=(--finality-depth "$FINALITY_DEPTH")
    fi
    if [ -n "${PRUNE_BATCH_TXS:-}" ]; then
        if ! [[ "$PRUNE_BATCH_TXS" =~ ^[1-9][0-9]{0,18}$ ]]; then
            echo "PRUNE_BATCH_TXS must be a number of transactions, 1 or more, got $PRUNE_BATCH_TXS" >&2
            exit 1
        fi
        args+=(--prune-batch-txs "$PRUNE_BATCH_TXS")
    fi
}

# The prover and its workers make proofs, so they need the format named: with none set the
# nodes are pruned and verify no proof.
needs_proofs() {
    if [ "$proofs" != standard ]; then
        echo "PROOFS=$proofs: a $role makes proofs, set PROOFS to standard" >&2
        exit 1
    fi
}

binary=spq-devnet

case "$role" in
producer)
    number_of_pod_producer
    command=run
    proof_format
    replace_signatures
    retention
    # The API for wallets and explorers. The mining calls are served on 127.0.0.1:9550 by
    # default, behind the cookie in the data directory, for the miner in the pod.
    # Let the load balancer retire a kept connection first, after its 600 seconds.
    args+=(--api-listen "0.0.0.0:${API_PORT:-9545}" --api-idle-timeout-secs 620)
    # The producers before it, by name, unless PEERS names its peers.
    dial_peers 0 "$((number - 1))"
    ;;
miner)
    number_of_pod_producer
    binary=spq-miner
    command=
    # Not a node: none of the node's flags. It mines on the producer of its pod, at the mining
    # calls' default address, 127.0.0.1:9550, with the cookie on the volume the two share. Its
    # blocks pay that producer's reward address (its number in 64 hex digits), unless told
    # another.
    args=(--mining-cookie-file "${MINING_COOKIE_FILE:-$data_dir/.cookie}"
        --reward-address "${REWARD_ADDRESS:-$(printf '%064x' "$number")}"
        --threads "${MINER_THREADS:-1}" --status-secs "${STATUS_SECS:-30}")
    # Its hashes, proofs and failed polls, on METRICS_PORT, which is not its producer's in a
    # pod the two share.
    if [ "$metrics_port" != 0 ]; then
        args+=(--metrics-listen "0.0.0.0:$metrics_port")
    fi
    ;;
tx-simulator)
    # A node, with the node's flags, of its own binary, which takes no command word.
    binary=spq-tx-simulator
    command=
    proof_format
    archive_beside_proofs
    replace_signatures
    if [ "${SPLIT_ACCOUNTS:-true}" = true ]; then
        args+=(--split-accounts)
    fi
    # Each cluster and StatefulSet ordinal owns a disjoint group of keys.
    cluster=${PRODUCER_NUMBER:-1}
    pod=${POD_NAME:-tx-simulator-0}
    ordinal=${pod##*-}
    if ! [[ "$cluster" =~ ^[1-9][0-9]{0,4}$ && "$ordinal" =~ ^(0|[1-9][0-9]{0,4})$ ]] \
        || (( cluster > 65535 || ordinal > 65535 )); then
        echo "invalid simulator cluster or pod ordinal" >&2
        exit 1
    fi
    args+=(--simulator-id "$((cluster << 16 | ordinal))")
    if [ -n "${SIMULATOR_SETTINGS:-}" ]; then
        args+=(--simulator-settings "$SIMULATOR_SETTINGS")
    elif [ -n "${TXS_PER_BLOCK:-}" ]; then
        args+=(--txs-per-block "$TXS_PER_BLOCK")
    fi
    optional_flag --source-key-file SOURCE_KEY_FILE
    dial_peers 0 "$producers"
    ;;
sync)
    # A node no miner calls and that serves nothing: it syncs from its volume on, from proofs
    # where its peers hold them, and follows the chain.
    command=run
    proof_format
    archive_beside_proofs
    replace_signatures
    dial_peers 0 "$producers"
    ;;
prover)
    needs_proofs
    binary=spq-prover
    command=prove
    args+=(--workers-listen "0.0.0.0:${PROVER_WORKERS_PORT:-9100}")
    optional_flag --range-signatures RANGE_SIGNATURES
    optional_flag --range-blocks RANGE_BLOCKS
    optional_flag --range-depth RANGE_DEPTH
    optional_flag --ranges-in-flight RANGES_IN_FLIGHT
    optional_flag --reorg-depth REORG_DEPTH
    dial_peers 0 "$producers"
    ;;
prover-worker)
    needs_proofs
    binary=spq-prover
    command=work
    # A worker is not a node: none of the node's flags.
    args=(--prover "${PROVER_PREFIX:-prover}-0.${PROVER_DOMAIN:-provers}:${PROVER_WORKERS_PORT:-9100}")
    ;;
*)
    echo "ROLE must be producer, miner, tx-simulator, sync, prover or prover-worker, got $role" >&2
    exit 1
    ;;
esac

if [ "${SPQ_PRINT_COMMAND:-}" = 1 ]; then
    echo "$binary" ${command:+"$command"} "${args[@]}"
    exit 0
fi
# exec: the process must receive the pod's SIGTERM itself to stop cleanly. The miner and the
# transaction simulator have no command word: `spq-miner` and `spq-tx-simulator` take their
# flags alone.
exec "$binary" ${command:+"$command"} "${args[@]}"

#!/usr/bin/env bash
# Runs a development network of block producers on localhost: N producers (default 3), each serving
# the mining calls on 127.0.0.1:BASE_PORT+40+<i> with its cookie in devnet-logs/producer-<i>.cookie,
# MINERS miners, the transaction simulator, which sends signed payments to the first
# TX_SIMULATOR_PEERS of the producers (the others learn the transactions from those), and after a
# minute a late joiner that no miner calls. Every node produces for the miners that call it. A
# miner is no node: miner <i> is given the port and the cookie of producer <i modulo N>, and mines
# there for blocks that pay the reward address numbered <i modulo N> + 1. Each producer logs to
# devnet-logs/producer-<i>.log, each miner to devnet-logs/miner-<i>.log, and the transaction
# simulator to devnet-logs/tx-simulator.log (status lines and logs together).
#
#   scripts/devnet.sh [N]
#
# Environment: CHAIN_ID (default SNL1_DEVNET), BLOCK_INTERVAL_SECS (the block interval the difficulty is adjusted to, default
# 10), DIFFICULTY (expected hashes per block at the start, default 90000000 for one miner; the
# adjustment corrects it for more), MIN_PRICE and MAX_PRICE (base units per gas),
# MINERS (default N, one on each producer; 0 makes no blocks;
# with fewer than N, the producers without a miner make none), MINER_THREADS (threads each miner
# hashes on, default 1), BASE_PORT (default 9000), RUN_SECS (0 = until this script is interrupted, default 0), LATE_JOINER_AFTER_SECS
# (default 60, 0 for none), TXS_PER_BLOCK (payments the transaction simulator sends per block
# interval, default 5, 0 for no transaction simulator), TX_SIMULATOR_PEERS (producers the
# simulator connects to, default 1), SPLIT_ACCOUNTS (1: the simulator announces each account's
# payments to one of its producers only, default 0), TX_SIMULATOR_ACCOUNTS (number of workers),
# SIMULATOR_ID (stable instance number), SIMULATOR_SETTINGS (live JSON settings path),
# API_PORT (the first producer serves the JSON-RPC API on 127.0.0.1:API_PORT; unset = no API), DATA_DIR (a directory
# where every node keeps its chain and state, in a subdirectory of its own, and continues
# from them on the next run; unset = in memory, every run starts from genesis). The genesis block
# is stamped with the time of the run that starts the chain, which DATA_DIR keeps in the file
# genesis-timestamp for the runs that continue it.
#
# Written for bash 3.2, the one macOS ships: no negative array indices, and arrays that may be
# empty are expanded as ${array[@]+"${array[@]}"}, which `set -u` allows.
set -euo pipefail

# First of all, so that a relative DATA_DIR is one directory for this script and the nodes.
cd "$(dirname "$0")/.."

count=${1:-3}
data_dir=${DATA_DIR:-}
genesis_timestamp=$(date +%s)
if [ -n "$data_dir" ]; then
    genesis_file="$data_dir/genesis-timestamp"
    if [ -s "$genesis_file" ]; then
        genesis_timestamp=$(cat "$genesis_file")
    else
        mkdir -p "$data_dir"
        echo "$genesis_timestamp" >"$genesis_file"
    fi
fi
network_args=(--devnet --chain-id "${CHAIN_ID:-SNL1_DEVNET}" --genesis-timestamp "$genesis_timestamp"
    --difficulty "${DIFFICULTY:-90000000}"
    --block-interval-secs "${BLOCK_INTERVAL_SECS:-10}")
if [ -n "${MIN_PRICE:-}" ]; then
    network_args+=(--min-price "$MIN_PRICE")
fi
if [ -n "${MAX_PRICE:-}" ]; then
    network_args+=(--max-price "$MAX_PRICE")
fi
miner_count=${MINERS:-$count}
base_port=${BASE_PORT:-9000}
run_secs=${RUN_SECS:-0}
late_joiner_after=${LATE_JOINER_AFTER_SECS:-60}
txs_per_block=${TXS_PER_BLOCK:-5}
tx_simulator_peer_count=${TX_SIMULATOR_PEERS:-1}
miner_threads=${MINER_THREADS:-1}
# How long a producer may take to write its cookie file.
cookie_wait_secs=30
# The mining ports are BASE_PORT+40 and up, the late joiner's at BASE_PORT+40+N included: its peer
# port, BASE_PORT+N, must stay below them, and they below the transaction simulator, on
# BASE_PORT+99.
if [ "$count" -gt 39 ]; then
    echo "39 producers at most: their mining ports would reach others' ports" >&2
    exit 1
fi
if [ "$tx_simulator_peer_count" -lt 1 ] || [ "$tx_simulator_peer_count" -gt "$count" ]; then
    echo "TX_SIMULATOR_PEERS must be between 1 and $count" >&2
    exit 1
fi

cargo build --release -p starknet-pq-devnet -p starknet-pq-tx-simulator
node_bin=target/release/spq-devnet
miner_bin=target/release/spq-miner
tx_simulator_bin=target/release/spq-tx-simulator
mkdir -p devnet-logs

pids=()
cleanup() {
    kill "${pids[@]}" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

start_node() {
    # start_node <index> <mined: 1 for a node the miners call, which writes a cookie for them,
    # or 0> <extra args...>
    local index=$1 mined=$2
    shift 2
    local args=(run --listen "127.0.0.1:$((base_port + index))" \
        "${network_args[@]}" --run-secs "$run_secs")
    if [ -n "$data_dir" ]; then
        args+=(--data-dir "$data_dir/producer-$index")
    fi
    if [ "$index" -eq 0 ] && [ -n "${API_PORT:-}" ]; then
        args+=(--api-listen "127.0.0.1:$API_PORT")
    fi
    if [ "$mined" -eq 0 ] && [ -n "$data_dir" ]; then
        # A node with a data directory serves the mining calls on 127.0.0.1:9550 by default:
        # a port of this run's own leaves that one to other nodes on the machine.
        args+=(--mining-listen "127.0.0.1:$((base_port + 40 + index))")
    elif [ "$mined" -eq 1 ]; then
        # A cookie an earlier run left would be read before this run's replaces it.
        rm -f "devnet-logs/producer-$index.cookie"
        args+=(--mining-listen "127.0.0.1:$((base_port + 40 + index))" \
            --mining-cookie-file "devnet-logs/producer-$index.cookie")
    fi
    "$node_bin" "${args[@]}" "$@" >"devnet-logs/producer-$index.log" 2>&1 &
    pids+=($!)
    if [ "$mined" -eq 1 ]; then
        echo "producer-$index: pid $! on 127.0.0.1:$((base_port + index))"
    else
        echo "producer-$index: pid $! on 127.0.0.1:$((base_port + index)), no miner calls it"
    fi
}

for ((i = 0; i < count; i++)); do
    peers=()
    if [ "$i" -gt 0 ]; then
        peers+=(--peer "127.0.0.1:$base_port")
    fi
    if [ "$i" -gt 1 ]; then
        peers+=(--peer "127.0.0.1:$((base_port + i - 1))")
    fi
    start_node "$i" 1 ${peers[@]+"${peers[@]}"}
done

# wait_for_cookie <producer index>: until the producer wrote its cookie file, which a miner
# reads before every call, so that the miner's first calls do not fail. Fails if the producer
# exits or the wait passes cookie_wait_secs.
wait_for_cookie() {
    local index=$1 deadline=$((SECONDS + cookie_wait_secs))
    until [ -s "devnet-logs/producer-$index.cookie" ]; do
        if ! kill -0 "${pids[$index]}" 2>/dev/null; then
            echo "producer-$index exited before it wrote its cookie;" \
                "see devnet-logs/producer-$index.log" >&2
            exit 1
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            echo "producer-$index wrote no cookie in ${cookie_wait_secs}s;" \
                "see devnet-logs/producer-$index.log" >&2
            exit 1
        fi
        sleep 1
    done
}

for ((i = 0; i < miner_count; i++)); do
    # No node: the miner asks one producer for work and hands its proofs in there.
    mined_producer=$((i % count))
    wait_for_cookie "$mined_producer"
    # The reward address numbered p is p in 64 hex digits.
    reward_address=$(printf '%064x' "$((mined_producer + 1))")
    "$miner_bin" --mining-rpc "http://127.0.0.1:$((base_port + 40 + mined_producer))/" \
        --mining-cookie-file "devnet-logs/producer-$mined_producer.cookie" \
        --reward-address "$reward_address" \
        --threads "$miner_threads" --run-secs "$run_secs" \
        >"devnet-logs/miner-$i.log" 2>&1 &
    pids+=($!)
    echo "miner-$i: pid $! on the mining calls of producer-$mined_producer," \
        "paid at its reward address 0x$reward_address"
done

if [ "$txs_per_block" -gt 0 ]; then
    # As the deployed simulators.
    tx_simulator_args=(--pruned)
    for ((i = 0; i < tx_simulator_peer_count; i++)); do
        tx_simulator_args+=(--peer "127.0.0.1:$((base_port + i))")
    done
    if [ -n "$data_dir" ]; then
        tx_simulator_args+=(--data-dir "$data_dir/tx-simulator")
    fi
    if [ "${SPLIT_ACCOUNTS:-0}" = 1 ]; then
        tx_simulator_args+=(--split-accounts)
    fi
    if [ -n "${TX_SIMULATOR_ACCOUNTS:-}" ]; then
        tx_simulator_args+=(--tx-simulator-accounts "$TX_SIMULATOR_ACCOUNTS")
    fi
    tx_simulator_args+=(--simulator-id "${SIMULATOR_ID:-0}")
    load="$txs_per_block payments per block"
    if [ -n "${SIMULATOR_SETTINGS:-}" ]; then
        load="load from $SIMULATOR_SETTINGS"
        tx_simulator_args+=(--simulator-settings "$SIMULATOR_SETTINGS")
    fi
    "$tx_simulator_bin" --listen "127.0.0.1:$((base_port + 99))" \
        "${network_args[@]}" --run-secs "$run_secs" --txs-per-block "$txs_per_block" \
        "${tx_simulator_args[@]}" >devnet-logs/tx-simulator.log 2>&1 &
    pids+=($!)
    echo "tx-simulator: pid $! on 127.0.0.1:$((base_port + 99)), $load" \
        "to the first $tx_simulator_peer_count producer(s)"
fi

if [ "$late_joiner_after" -gt 0 ]; then
    sleep "$late_joiner_after"
    start_node "$count" 0 --peer "127.0.0.1:$base_port"
fi

echo "logs in devnet-logs/; Ctrl-C stops every process"
wait

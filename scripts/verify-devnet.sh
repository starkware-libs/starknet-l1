#!/usr/bin/env bash
# Smoke test of the real binary, for a developer or an agent before a commit. Not run by CI:
# the flows it covers have tests of their own in crates/starknet-pq-devnet/tests, and the
# executor's tests cover the recovery (crates/starknet-pq-p2p/src/tx_execution_test.rs).
#
# Starts two block producers, a miner on the first one's mining calls and the transaction simulator
# on localhost, in memory, and checks from the nodes' metrics endpoints and the miner's status lines
# that the chain grows, the miner's proofs made its blocks and they pay its producer, the
# simulator's payments are included and its delayed ones wait, both producers are on the same head,
# and no process judged a signature or a block invalid; and from the second producer's JSON-RPC API
# that it answers its health check and names a head at that height, and that the account the
# simulator has its guardian recover has that recovery pending. A devnet's delays are minutes, so
# the run sees no delay out: the executor's tests follow delayed transfers to their release, cancel
# or drop, and a recovery into force. Prints one line per step, so a failure names the step that
# failed, and then the last lines of every log. A process of this run that exits fails the run at
# once, so the figures read always come from the processes started here, never from an earlier run
# still holding the ports.
#
#   scripts/verify-devnet.sh
#
# Environment: BASE_PORT (default 19000; the script uses BASE_PORT to BASE_PORT+199),
# STEP_TIMEOUT_SECS (how long each step may take, default 60).
set -euo pipefail

base_port=${BASE_PORT:-19000}
step_timeout_secs=${STEP_TIMEOUT_SECS:-60}
target_height=10
target_confirmed_payments=5
# Every wait in this script is bounded by a step timeout, so the processes need no longer.
run_secs=$((step_timeout_secs * 6))

cd "$(dirname "$0")/.."
# Cargo says where it put the binary: the target directory and a build target (CARGO_TARGET_DIR,
# CARGO_BUILD_TARGET or a config file) both move it. Compiler messages still go to the terminal.
build_messages=$(cargo build --release -p starknet-pq-devnet -p starknet-pq-tx-simulator --message-format=json-render-diagnostics)
node_bin=$(sed -n 's/.*"executable":"\([^"]*spq-devnet\)".*/\1/p' <<<"$build_messages" | tail -n 1)
miner_bin=$(sed -n 's/.*"executable":"\([^"]*spq-miner\)".*/\1/p' <<<"$build_messages" | tail -n 1)
tx_simulator_bin=$(sed -n 's/.*"executable":"\([^"]*spq-tx-simulator\)".*/\1/p' <<<"$build_messages" | tail -n 1)
for binary in "$node_bin" "$miner_bin" "$tx_simulator_bin"; do
    if [ ! -x "$binary" ]; then
        echo "FAIL  the build reported no spq-devnet, spq-miner or spq-tx-simulator binary" \
            "(got '$node_bin', '$miner_bin', '$tx_simulator_bin')"
        exit 1
    fi
done
log_dir=$(mktemp -d)

pids=()
cleanup() {
    kill "${pids[@]}" 2>/dev/null || true
}
trap cleanup EXIT
# An interrupt stops the script; the EXIT trap then stops the processes.
trap 'exit 130' INT
trap 'exit 143' TERM

# Blocks about every second on a development machine, where the miner's one thread computes
# about 9 million hashes a second; the difficulty adjustment is off so the pace does not change
# during the run.
common=(--devnet --network 4242 --difficulty 9000000 --fixed-difficulty --block-interval-secs 1
    --status-secs 2 --run-secs "$run_secs")
names=(producer-0 producer-1 tx-simulator miner)
metrics_ports=("$((base_port + 100))" "$((base_port + 101))" "$((base_port + 199))")
api_port=$((base_port + 150))
mining_port=$((base_port + 140))
cookie_file=$log_dir/producer-0.cookie
# The processes with a metrics endpoint are the first of `names`: all but the miner, which is
# no node and whose figures are read from the status lines it prints.
num_with_metrics=3

"$node_bin" run --listen "127.0.0.1:$base_port" \
    --mining-listen "127.0.0.1:$mining_port" --mining-cookie-file "$cookie_file" \
    --metrics-listen "127.0.0.1:${metrics_ports[0]}" "${common[@]}" \
    >"$log_dir/producer-0.log" 2>&1 &
pids+=($!)
"$node_bin" run --listen "127.0.0.1:$((base_port + 1))" \
    --peer "127.0.0.1:$base_port" --api-listen "127.0.0.1:$api_port" \
    --metrics-listen "127.0.0.1:${metrics_ports[1]}" "${common[@]}" \
    >"$log_dir/producer-1.log" 2>&1 &
pids+=($!)
"$tx_simulator_bin" --listen "127.0.0.1:$((base_port + 99))" --peer "127.0.0.1:$base_port" \
    --tx-simulator-accounts 16 --txs-per-block 4 \
    --metrics-listen "127.0.0.1:${metrics_ports[2]}" "${common[@]}" \
    >"$log_dir/tx-simulator.log" 2>&1 &
pids+=($!)
# The miner reads the cookie before every call, so it may start first, but each of its calls
# fails until the producer writes the cookie: start it once the file is there.
cookie_deadline=$((SECONDS + step_timeout_secs))
until [ -s "$cookie_file" ]; do
    if ! kill -0 "${pids[0]}" 2>/dev/null || [ "$SECONDS" -ge "$cookie_deadline" ]; then
        echo "FAIL  the first producer writes its mining cookie (no file at $cookie_file)"
        echo "--- last lines of producer-0.log"
        tail -n 15 "$log_dir/producer-0.log" || true
        echo "logs kept in $log_dir"
        exit 1
    fi
    sleep 1
done
# One thread. Its blocks pay the reward address numbered 1.
"$miner_bin" --mining-rpc "http://127.0.0.1:$mining_port/" \
    --mining-cookie-file "$cookie_file" --reward-address "$(printf '%064x' 1)" \
    --threads 1 --status-secs 2 --run-secs "$run_secs" \
    >"$log_dir/miner.log" 2>&1 &
pids+=($!)

# metric <process index> <metric name, with labels if it has any>: the sample's value, or
# nothing when the endpoint does not answer or has no such sample.
metric() {
    curl --silent --max-time 2 --noproxy '*' "http://127.0.0.1:${metrics_ports[$1]}/metrics" \
        | awk -v name="$2" '$1 == name { print $2; exit }' || true
}

fail() {
    echo "FAIL  $1"
    for name in "${names[@]}"; do
        echo "--- last lines of $name.log"
        tail -n 15 "$log_dir/$name.log" || true
    done
    echo "logs kept in $log_dir"
    exit 1
}

# Fails the run if a process this script started is no longer running.
require_all_running() {
    local index
    for index in 0 1 2 3; do
        if ! kill -0 "${pids[$index]}" 2>/dev/null; then
            fail "$1 (${names[$index]} exited)"
        fi
    done
}

# step <description> <function>: polls the function until it succeeds or the step times out.
# The function leaves what it last saw in `seen`, which the failure line reports.
step() {
    local description=$1 check=$2 deadline=$((SECONDS + step_timeout_secs))
    seen=""
    while :; do
        require_all_running "$description"
        if "$check"; then
            break
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            fail "$description (after ${step_timeout_secs}s: $seen)"
        fi
        sleep 1
    done
    # The figures count only if the processes that gave them are this run's.
    require_all_running "$description"
    echo "ok    $description ($seen)"
}

all_answer() {
    seen=""
    local index height answered=0
    for ((index = 0; index < num_with_metrics; index++)); do
        height=$(metric "$index" spq_chain_height)
        seen+="${names[$index]}=${height:-no answer} "
        [ -n "$height" ] && answered=$((answered + 1))
    done
    [ "$answered" -eq "$num_with_metrics" ]
}

chain_grows() {
    seen=""
    local index height reached=0
    for ((index = 0; index < num_with_metrics; index++)); do
        height=$(metric "$index" spq_chain_height)
        seen+="${names[$index]} height=${height:-?} "
        [ "${height:-0}" -ge "$target_height" ] && reached=$((reached + 1))
    done
    [ "$reached" -eq "$num_with_metrics" ]
}

# The miner on the mining calls, by the last status line it printed:
# `miner: hashes H | proofs accepted A refused R failed F | polls failed P`. Every block
# needed one of its proofs, and none was refused; the miner hands them in to the first producer,
# which counts the blocks it stored from them as its own.
miner_proofs_accepted() {
    local status accepted refused own_blocks
    status=$(grep '^miner: hashes ' "$log_dir/miner.log" | tail -n 1 || true)
    accepted=$(printf '%s' "$status" | sed -n 's/.* proofs accepted \([0-9][0-9]*\) .*/\1/p')
    refused=$(printf '%s' "$status" | sed -n 's/.* refused \([0-9][0-9]*\) .*/\1/p')
    own_blocks=$(metric 0 spq_chain_own_blocks)
    seen="${status:-no status line yet}, producer-0 own blocks=${own_blocks:-?}"
    [ "${accepted:-0}" -ge "$target_height" ] && [ "${refused:-1}" -eq 0 ] \
        && [ "${own_blocks:-0}" -ge "$target_height" ]
}

payments_included() {
    local confirmed sent
    confirmed=$(metric 2 spq_tx_simulator_txs_confirmed)
    sent=$(metric 2 spq_tx_simulator_txs_sent_total)
    seen="tx-simulator sent=${sent:-?} confirmed=${confirmed:-?}"
    [ "${confirmed:-0}" -ge "$target_confirmed_payments" ]
}

# Every other worker account's payments wait at least 10 minutes, longer than the run: the
# transaction simulator saw one included and waiting for its release.
delayed_payments_wait() {
    local waiting
    waiting=$(metric 2 spq_tx_simulator_transfers_waiting)
    seen="waiting: tx-simulator ${waiting:-?}"
    [ "${waiting:-0}" -ge 1 ]
}

# One worker account has recovery on: at the nonce after setup the transaction simulator sends a
# recovery its guardian signs alone, which makes the account's recovery key its one key at its
# block's timestamp plus exactly 10 minutes. The
# simulator logs the account's address, the public key and the recovery's nonce when it starts. The
# second producer's API shows the account at the nonce past the recovery's, a key other than the
# recovery key in force, and the recovery pending: a change its guardian signed alone, not due yet.
recovery_line=""
recovery_pending() {
    local address public_key recovery_nonce account nonce in_force proposed triplet_index
    [ -n "$recovery_line" ] \
        || recovery_line=$(grep 'the transaction simulator recovers this account' \
            "$log_dir/tx-simulator.log" || true)
    address=$(printf '%s' "$recovery_line" | sed -n 's/.* address=\([0-9a-f]*\).*/\1/p')
    public_key=$(printf '%s' "$recovery_line" | sed -n 's/.* recovery_public_key=\([0-9a-f]*\).*/\1/p')
    recovery_nonce=$(printf '%s' "$recovery_line" | sed -n 's/.* nonce=\([0-9][0-9]*\).*/\1/p')
    if [ -z "$address" ] || [ -z "$public_key" ] || [ -z "$recovery_nonce" ]; then
        seen="the transaction simulator logged no account it recovers"
        return 1
    fi
    account=$(curl --silent --max-time 2 --noproxy '*' --header 'Content-Type: application/json' \
        --data "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"spq_getAccount\",\"params\":{\"address\":\"0x$address\"}}" \
        "http://127.0.0.1:$api_port/v0" || true)
    nonce=$(printf '%s' "$account" | grep -o '"nonce":"[0-9]*"' | head -n 1 | cut -d'"' -f4 || true)
    in_force=$(printf '%s' "$account" | sed -n 's/.*"in_force":{"keys":\[\[{"scheme":"[a-z0-9_]*","public_key":"0x\([0-9a-f]*\)".*/\1/p')
    proposed=$(printf '%s' "$account" | sed -n 's/.*"proposed_policy":{"keys":\[\[{"scheme":"[a-z0-9_]*","public_key":"0x\([0-9a-f]*\)".*/\1/p')
    triplet_index=$(printf '%s' "$account" | sed -n 's/.*"pending_change":{"triplet_index":\([0-9]*\).*/\1/p')
    seen="account 0x$address, recovery at nonce $recovery_nonce, nonce=$nonce, pending triplet=$triplet_index"
    [ -n "$in_force" ] && [ "$in_force" != "$public_key" ] && [ "$proposed" = "$public_key" ] \
        && [ "$triplet_index" = 1 ] && [ "$nonce" = "$((recovery_nonce + 1))" ]
}

# Two samples of one producer are not atomic, so the head is read as (height, hash prefix) and
# compared only when both producers report the same height.
producers_agree() {
    local height_0 height_1 head_0 head_1
    height_0=$(metric 0 spq_chain_height)
    head_0=$(metric 0 spq_chain_head_hash_prefix)
    height_1=$(metric 1 spq_chain_height)
    head_1=$(metric 1 spq_chain_head_hash_prefix)
    seen="producer-0 height=${height_0:-?} head=${head_0:-?}, producer-1 height=${height_1:-?} head=${head_1:-?}"
    [ -n "$head_0" ] && [ "$height_0" = "$height_1" ] && [ "$head_0" = "$head_1" ]
}

nothing_invalid() {
    seen=""
    local index name value total=0
    for ((index = 0; index < num_with_metrics; index++)); do
        for name in spq_signatures_invalid_total \
            'spq_blocks_invalid_total{validation="stateless"}' \
            'spq_blocks_invalid_total{validation="state"}'; do
            value=$(metric "$index" "$name")
            if [ -z "$value" ]; then
                seen="${names[$index]} did not report $name"
                return 1
            fi
            total=$((total + value))
        done
    done
    seen="invalid signatures and blocks on the $num_with_metrics processes with metrics: $total"
    [ "$total" -eq 0 ]
}

# The second producer's API: the health check passes, and spq_getHead names a head at the target
# height or above.
api_answers() {
    local health head height
    health=$(curl --silent --max-time 2 --noproxy '*' --output /dev/null \
        --write-out '%{http_code}' "http://127.0.0.1:$api_port/health" || true)
    head=$(curl --silent --max-time 2 --noproxy '*' --header 'Content-Type: application/json' \
        --data '{"jsonrpc":"2.0","id":1,"method":"spq_getHead"}' \
        "http://127.0.0.1:$api_port/v0" || true)
    height=$(printf '%s' "$head" | sed -n 's/.*"height":"\([0-9][0-9]*\)".*/\1/p')
    seen="health check: HTTP ${health:-no answer}; spq_getHead: ${head:-no answer}"
    [ "$health" = 200 ] && [ -n "$height" ] && [ "$height" -ge "$target_height" ]
}

step "every process answers on its metrics endpoint" all_answer
step "the chain reaches height $target_height on every process" chain_grows
step "the second producer's API passes its health check and names the head" api_answers
step "the miner's proofs were accepted for the chain's blocks, which pay its producer" \
    miner_proofs_accepted
step "the transaction simulator's payments are included in blocks" payments_included
step "the transaction simulator's delayed payments wait for their release" delayed_payments_wait
step "the transaction simulator's recovery is pending, signed by the guardian, and its key not yet in force" \
    recovery_pending
step "both producers are on the same head" producers_agree
step "no signature or block was judged invalid" nothing_invalid

rm -rf "$log_dir"
echo "PASS"

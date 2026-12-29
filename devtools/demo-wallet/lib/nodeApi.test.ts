import { describe, expect, it } from "vitest";

import {
  EDGE_REFUSED,
  type AccountState,
  MAX_BLOCK_RELEASES,
  MAX_GUARDIAN_SIGNATURES,
  MAX_KEYS,
  MAX_NODE_TEXT,
  MAX_WATCHERS,
  NodeApi,
  NodeApiError,
  accountIn,
  delayedFeeLeft,
  TIMED_OUT,
  parseAccount,
  parseBlock,
  parseBlockTx,
  withOwnerKey,
  parsePolicy,
  parseNetwork,
  parseStatus,
  transfersBlocked,
  parseSubmit,
  parseHead,
  submitEndpoint,
} from "./nodeApi";

type SentCall = { id: number; method: string; params?: Record<string, unknown> };

/**
 * A fetch that answers each JSON-RPC call with `answer(method, params)`: a batch with a batch,
 * one call alone with one answer, as the node does. `batches` holds each request's calls,
 * one alone as a list of one, and `alone` whether each request was one call outside a batch.
 */
function nodeFetch(answer: (method: string, params: Record<string, unknown> | undefined) => unknown) {
  const batches: SentCall[][] = [];
  const alone: boolean[] = [];
  const urls: string[] = [];
  const fetchImpl = (async (url: string | URL | Request, init?: RequestInit) => {
    urls.push(String(url));
    const sent = JSON.parse(String(init?.body)) as SentCall | SentCall[];
    const calls = Array.isArray(sent) ? sent : [sent];
    batches.push(calls);
    alone.push(!Array.isArray(sent));
    const answers = calls.map((call) => ({ jsonrpc: "2.0", id: call.id, ...(answer(call.method, call.params) as object) }));
    return new Response(JSON.stringify(Array.isArray(sent) ? answers : answers[0]), { status: 200 });
  }) as typeof fetch;
  return { batches, alone, urls, fetchImpl };
}

const hash = "0x" + "ab".repeat(32);
const endpoint = "https://node.test/v0";

const row = { guardian_required: false, owner_threshold: 1, delay_level: 0 };
const slot = { scheme: "slh_blake2s_128s", public_key: hash };
const policy = {
  keys: [[slot, null]], transfer_triplets: [row], change_policy_triplets: [row],
  guardian: null, watchers: [], threshold_as_guardian: 1, threshold_as_watcher: null,
  delayed_fee_cap: "100000000000000000000",
};
const policy_state = { history_watchers: [], in_force: policy, pending_change: null };
/** An account as `spq_getAccount` gives it, with `fields` in place of its own. */
function accountAnswer(fields: Record<string, unknown> = {}): Record<string, unknown> {
  return { head: { hash, height: "1234" }, exists: true, balance: "10", nonce: "1", waiting_fees: "0", policy_state, alert: null, ...fields };
}
/** That account as the wallet reads it at `address`. */
function accountRead(address: string) {
  return {
    address, exists: true, balance: "10", nonce: 1, waitingFees: "0", headHeight: 1234, headHash: hash,
    policyState: { historyWatchers: [], inForce: parsePolicy(policy), pendingChange: undefined }, alert: undefined,
  };
}
/** A network as `spq_getNetwork` gives it. */
const network = {
  api_version: "0.2.0",
  chain_id: "SNL1_DEVNET",
  genesis_hash: hash,
  unsafe_schemes: [],
  tx_versions: [1],
  block_interval_seconds: "60",
  max_future_timestamp_seconds: "60",
  funded_accounts: "512",
  node_commit: "1697780",
  fee_params: { max_price: "10", min_price: "1" },
};

describe("response formats in docs/API.md", () => {
  it("read the network, with null for what a node does not know", () => {
    expect(parseNetwork(network)).toEqual({
      apiVersion: "0.2.0",
      chainId: "SNL1_DEVNET",
      genesisHash: hash,
      unsafeSchemes: [],
      txVersions: [1],
      blockIntervalSeconds: 60,
      maxFutureTimestampSeconds: 60,
      fundedAccounts: 512,
      nodeCommit: "1697780",
      feeParams: { maxPrice: "10", minPrice: "1" },
    });
    const offDevnet = parseNetwork({ ...network, funded_accounts: null, node_commit: null });
    expect(offDevnet.fundedAccounts).toBeUndefined();
    expect(offDevnet.nodeCommit).toBeUndefined();
  });

  it("requires a list of known unsafe schemes", () => {
    const unsafe_schemes = ["slh_dsa_sha2_128s", "slh_blake2s_128s", "slh_blake2s_128f", "slh_dsa_sha2_128f"];
    expect(parseNetwork({ ...network, unsafe_schemes }).unsafeSchemes).toEqual([
      "SLH-DSA-SHA2-128s", "SLH-BLAKE2s-128s", "SLH-BLAKE2s-128f", "SLH-DSA-SHA2-128f",
    ]);
    expect(() => parseNetwork({ ...network, unsafe_schemes: [...unsafe_schemes, "slh_dsa_sha2_128s"] })).toThrow(
      "the node lists 5 unsafe schemes, above the 4 it may",
    );
    for (const refusedList of [undefined, ["slh_blake2s_256s"]]) {
      expect(() => parseNetwork({ ...network, unsafe_schemes: refusedList })).toThrow(/unsafe scheme/);
    }
  });

  it("requires a strictly increasing list of one-byte transaction versions", () => {
    expect(() => parseNetwork({ ...network, tx_versions: undefined })).toThrow(/transaction versions/);
    const allVersions = Array.from({ length: 256 }, (_, index) => index);
    expect(parseNetwork({ ...network, tx_versions: allVersions }).txVersions).toEqual(allVersions);
    for (const versions of [1, null, ["1"], [-1], [1.5], [256], [1, 1], [2, 1], [...allVersions, 256]]) {
      expect(() => parseNetwork({ ...network, tx_versions: versions })).toThrow(NodeApiError);
    }
  });

  it("read a head", () => {
    expect(parseHead({ hash, height: "1234", timestamp: "1764750000" })).toEqual({
      hash,
      height: 1234,
      timestamp: 1764750000,
    });
  });

  it("read a 64-bit integer only from its canonical decimal string, up to the largest a number holds exactly", () => {
    const head = { hash, height: "1234", timestamp: "1764750000" };
    const largestSafe = "9007199254740991";
    expect(parseHead({ ...head, height: largestSafe }).height).toBe(Number.MAX_SAFE_INTEGER);
    expect(parseHead({ ...head, height: "0" }).height).toBe(0);
    for (const height of ["9007199254740992", "9007199254740993", "18446744073709551615"]) {
      expect(() => parseHead({ ...head, height })).toThrow("the node's head height is larger than this wallet can hold");
    }
    // A JSON number, a decimal that is not canonical, and one longer than any u64 are not read.
    for (const height of [1234, "07", "00", "+7", "-1", "1e3", "1.0", " 7", "", "0x10", null, undefined, "1".repeat(21)]) {
      expect(() => parseHead({ ...head, height })).toThrow("the node's head height is not a whole number in decimal");
    }
    expect(() => parseHead({ ...head, timestamp: 1764750000 })).toThrow(
      "the node's head timestamp is not a whole number in decimal",
    );
  });

  it("rejects malformed chain IDs", () => {
    for (const chain_id of [1, "", "a", "DEV-1", "X".repeat(33)]) {
      expect(() => parseNetwork({ ...network, chain_id })).toThrow("Invalid chain ID");
    }
  });

  it("refuse a network that lacks a field the node always sends, or holds a malformed one", () => {
    for (const missing of ["api_version", "genesis_hash", "block_interval_seconds", "max_future_timestamp_seconds", "fee_params"]) {
      expect(() => parseNetwork({ ...network, [missing]: undefined })).toThrow(NodeApiError);
      expect(() => parseNetwork({ ...network, [missing]: null })).toThrow(NodeApiError);
    }
    for (const block_interval_seconds of [60, "060", "9007199254740993"]) {
      expect(() => parseNetwork({ ...network, block_interval_seconds })).toThrow(/the node's block interval is/);
    }
    // Only null says that the network has no demo accounts.
    for (const funded_accounts of [undefined, 2, "02", "many"]) {
      expect(() => parseNetwork({ ...network, funded_accounts })).toThrow(
        "the node's number of funded accounts is not a whole number in decimal",
      );
    }
    expect(parseNetwork({ ...network, funded_accounts: null }).fundedAccounts).toBeUndefined();
  });

  it("refuse an account without its head or its policy", () => {
    expect(() => parseAccount("0x01", accountAnswer({ head: undefined }))).toThrow("the node's account head is not an object");
    expect(() => parseAccount("0x01", accountAnswer({ head: { hash } }))).toThrow(
      "the node's head height is not a whole number in decimal",
    );
    expect(() => parseAccount("0x01", accountAnswer({ head: { hash, height: 1234 } }))).toThrow(
      "the node's head height is not a whole number in decimal",
    );
    expect(() => parseAccount("0x01", accountAnswer({ head: { height: "1234" } }))).toThrow("the node's head hash is not 0x hex");
    for (const absent of [undefined, null]) {
      expect(() => parseAccount("0x01", accountAnswer({ policy_state: absent }))).toThrow(
        "the node's account policy is not an object",
      );
    }
  });

  it("rejects a different account or an invalid existence flag instead of reporting an unknown address", () => {
    expect(() => parseAccount(hash, accountAnswer({ address: "0x" + "cd".repeat(32) }))).toThrow("different account address");
    expect(() => parseAccount(hash, accountAnswer({ exists: null }))).toThrow("existence flag");
  });

  it("read the canonical account at its head", () => {
    expect(parseAccount("0x01", accountAnswer({ address: "0x01", balance: "1000000", nonce: "7" }))).toEqual({
      ...accountRead("0x01"),
      balance: "1000000",
      nonce: 7,
    });
    expect(parseAccount("0x02", accountAnswer({ exists: false, balance: "0", nonce: "0" })).exists).toBe(false);
  });

  it("read a watchtower's alert, and none for an account that never raised one", () => {
    const account = accountAnswer({ alert: undefined });
    expect(parseAccount("0x01", { ...account, alert: { level: 3, level_set_at: "1000" } }).alert).toEqual({
      level: 3,
      levelSetAt: 1_000,
    });
    expect(parseAccount("0x01", { ...account, alert: { level: 9, level_set_at: "1000" } }).alert).toEqual({
      level: 9,
      levelSetAt: 1_000,
    });
    expect(parseAccount("0x01", { ...account, alert: null }).alert).toBeUndefined();
    expect(parseAccount("0x01", account).alert).toBeUndefined();
  });

  it("refuse an alert outside levels 3 to 9 or a non-integer level", () => {
    const account = accountAnswer({ alert: undefined });
    const alertOf = (level: unknown) => parseAccount("0x01", { ...account, alert: { level, level_set_at: "1000" } });
    for (const level of [0, 2, 10, 11]) {
      expect(() => alertOf(level)).toThrow("invalid alert level");
    }
    for (const level of [3.5, "3", "two_hours", null]) {
      expect(() => alertOf(level)).toThrow("the node's alert level is not a whole number");
    }
  });

  it("reads the fees of waiting transfers, and what the policy's cap leaves for the next one", () => {
    const account = parseAccount("0x01", accountAnswer({ waiting_fees: "99999999999999999999" }));
    expect(account.waitingFees).toBe("99999999999999999999");
    expect(delayedFeeLeft(account)).toBe(1n);
    const initialPolicyState = { ...policy_state, in_force: null };
    expect(delayedFeeLeft(parseAccount("0x01", accountAnswer({ policy_state: initialPolicyState })))).toBe(0n);
    // A policy change that kept the waiting transfers can lower the cap below their fees.
    const overCap = parseAccount("0x01", accountAnswer({ waiting_fees: "100000000000000000001" }));
    expect(overCap.waitingFees).toBe("100000000000000000001");
    expect(delayedFeeLeft(overCap)).toBe(0n);
    expect(() => parseAccount("0x01", accountAnswer({ waiting_fees: "1", policy_state: initialPolicyState })))
      .toThrow("waiting fees under the initial policy");
    for (const waiting_fees of [undefined, null, 5, "0x5", "-1"]) {
      expect(() => parseAccount("0x01", accountAnswer({ waiting_fees }))).toThrow(NodeApiError);
    }
  });

  it("refuse an account whose amounts are not decimal strings", () => {
    expect(() => parseAccount("0x01", accountAnswer({ balance: "1e15", nonce: "0" }))).toThrow(
      "the node's balance is not a decimal amount",
    );
    expect(() => parseAccount("0x01", accountAnswer({ balance: 1000, nonce: "0" }))).toThrow(
      "the node's balance is not a decimal amount",
    );
    expect(() => parseAccount("0x01", accountAnswer({ balance: "01", nonce: "0" }))).toThrow(
      "the node's balance is not a decimal amount",
    );
    expect(() => parseAccount("0x01", accountAnswer({ balance: "5", nonce: "-1" }))).toThrow(
      "the node's nonce is not a whole number in decimal",
    );
  });

  it("separates submission feedback from canonical inclusion", () => {
    expect(parseStatus({ head: { hash, height: "1" }, inclusion: null })).toEqual({ kind: "absent", headHash: hash });
    expect(() => parseStatus({ head: 7, inclusion: null })).toThrow("the node's status head is not an object");
    expect(() => parseStatus({ head: { hash: "nope" }, inclusion: null })).toThrow("the node's head hash is not 0x hex");
    expect(() => parseStatus({ head: { hash: "0x12" }, inclusion: { hash } })).toThrow("the node's head hash is not 32 bytes");
    expect(parseStatus({ head: { hash }, inclusion: { hash, height: "1230", position: 3, depth: "5" }, delayed: null })).toEqual({
      kind: "included", headHash: hash, blockHash: hash, height: 1230, position: 3, depth: 5,
    });
    expect(parseSubmit({ hash, status: "included" })).toEqual({ kind: "accepted", hash, where: "included" });
    expect(() => parseSubmit({ hash, status: "waiting" })).toThrow(NodeApiError);
    expect(() => parseSubmit({ hash, status: "refused" })).toThrow(NodeApiError);
  });

  it("reads a delayed request and rejects inconsistent outcomes", () => {
    const inclusion = { hash, height: "12", position: 3, depth: "5" };
    const delayed = { outcome: null, reason: null, release_at: "7", release_block: null };
    const includedStatus = { kind: "included", headHash: hash, blockHash: hash, height: 12, position: 3, depth: 5 };
    expect(parseStatus({ head: { hash }, inclusion, delayed })).toEqual({
      ...includedStatus,
      delayed: { state: "waiting", releaseAt: 7, reason: undefined },
    });
    const release = { hash, height: "15", depth: "2" };
    const dropped = { ...delayed, outcome: "dropped", reason: "insufficient_funds", release_block: release };
    expect(parseStatus({ head: { hash }, inclusion, delayed: dropped })).toEqual({
      ...includedStatus,
      delayed: { state: "dropped", reason: "insufficient_funds", releaseAt: 7, blockHeight: 15 },
    });
    expect(() => parseStatus({ head: { hash }, inclusion, delayed: { ...dropped, release_block: 7 } })).toThrow(
      "the node's release block is not an object",
    );
    for (const invalid of [
      { ...dropped, release_block: { depth: "2" } },
      { ...dropped, release_block: { height: "-1" } },
      { ...dropped, release_block: { height: 15 } },
      { ...dropped, release_at: 7 },
      { ...dropped, release_at: "07" },
      { ...dropped, reason: null },
      { ...dropped, outcome: "released" },
      { ...dropped, release_block: null },
      { ...dropped, outcome: "bounced", reason: null },
      { ...dropped, reason: "unknown" },
    ]) {
      expect(() => parseStatus({ head: { hash }, inclusion, delayed: invalid })).toThrow(NodeApiError);
    }
  });

  it("requires the watchtowers used to resolve policy history", () => {
    const answer = (history_watchers: unknown) => accountAnswer({ policy_state: { ...policy_state, history_watchers } });
    expect(parseAccount(hash, answer([hash])).policyState.historyWatchers).toEqual([hash]);
    expect(() => parseAccount(hash, answer(undefined))).toThrow("history watchers");
    expect(() => parseAccount(hash, answer(Array(7).fill(hash)))).toThrow("history watchers");
  });

  it("supplies the initial policy for a null in force, its key locally, and keeps stored keys", () => {
    const initial = parseAccount(hash, accountAnswer({ policy_state: { history_watchers: [], in_force: null, pending_change: null } })).policyState.inForce;
    const stored = parsePolicy(policy);
    expect(initial).toEqual({ ...stored, keys: null, delayedFeeCap: null });
    // The first proposal brings the default cap, 10,000 STRK.
    expect(withOwnerKey(initial, { schemeType: 2, publicKey: hash })).toEqual({ ...stored, delayedFeeCap: "10000000000000000000000" });
    expect(withOwnerKey(stored, { schemeType: 3, publicKey: hash })).toEqual(stored);
    expect(stored.thresholdAsWatcher).toBeNull();
    expect(stored.transferTriplets).toEqual([{ guardianRequired: false, ownerThreshold: 1, delayLevel: 0 }]);
    expect(() => parsePolicy({ ...policy, keys: null })).toThrow("the node's keys is not a list");
  });

  it("reads a full pending proposal, its index, whether it cancels transfers and both deadlines", () => {
    const pending = {
      triplet_index: 0, stop_actions: true, proposed_policy: policy, requested_at: "100", own_due_at: "700",
      expected_activation_at: "7300",
    };
    const stateOf = (change: unknown) =>
      parseAccount(hash, accountAnswer({ policy_state: { history_watchers: [], in_force: policy, pending_change: change } })).policyState;
    const parsed = { tripletIndex: 0, proposedPolicy: parsePolicy(policy), requestedAt: 100, ownDueAt: 700, expectedActivationAt: 7300 };
    expect(stateOf(pending)).toEqual({
      historyWatchers: [],
      inForce: parsePolicy(policy),
      pendingChange: { ...parsed, stopActions: true },
    });
    // Only a pending change that cancels transfers blocks the account's transfers.
    expect(transfersBlocked(stateOf(pending))).toBe(true);
    const keeping = stateOf({ ...pending, stop_actions: false });
    expect(keeping.pendingChange).toEqual({ ...parsed, stopActions: false });
    expect(transfersBlocked(keeping)).toBe(false);
    expect(transfersBlocked(stateOf(null))).toBe(false);
    for (const stop_actions of [undefined, null, 1, "true"]) {
      expect(() => stateOf({ ...pending, stop_actions })).toThrow("the node's pending change does not say whether it cancels transfers");
    }
    expect(() => parseAccount(hash, accountAnswer({ policy_state: { history_watchers: [], in_force: policy, pending_change: { ...pending, proposed_policy: { ...policy, keys: null } } } }))).toThrow("the node's keys is not a list");
  });

  it("requires ordered positive price bounds", () => {
    for (const fee_params of [[], { min_price: "1" }, { max_price: "2" }, { min_price: "0", max_price: "10" }, { min_price: "2", max_price: "1" }]) {
      expect(() => parseNetwork({ ...network, fee_params })).toThrow(NodeApiError);
    }
    expect(parseNetwork({ ...network, fee_params: { min_price: "3", max_price: "3" } }).feeParams)
      .toEqual({ minPrice: "3", maxPrice: "3" });
  });

  it("bounds each policy list, scheme slot and mandatory threshold", () => {
    for (const fields of [
      { keys: Array(MAX_KEYS + 1).fill(policy.keys[0]) }, { watchers: Array(MAX_WATCHERS + 1).fill(hash) },
      { keys: [] }, { transfer_triplets: Array(7).fill(row) },
      { change_policy_triplets: [] }, { guardian: hash + "00" }, { threshold_as_guardian: 0 },
      { threshold_as_watcher: 2 }, { transfer_triplets: [{ ...row, delay_level: 9 }] },
      { delayed_fee_cap: undefined }, { delayed_fee_cap: 100 }, { delayed_fee_cap: "-1" },
    ]) expect(() => parsePolicy({ ...policy, ...fields })).toThrow(NodeApiError);
    // A transfer waits at most a week.
    expect(parsePolicy({ ...policy, transfer_triplets: [{ ...row, delay_level: 8 }] }).transferTriplets).toEqual([
      { guardianRequired: false, ownerThreshold: 1, delayLevel: 8 },
    ]);
  });

  it("refuses an owner or watcher threshold above the policy's keys, and a guardian threshold above six signatures", () => {
    const sevenKeys = ["01", "02", "03", "04", "05", "06", "07"].map((byte) => [{ ...slot, public_key: `0x${byte.repeat(32)}` }, null]);
    const sevenKeyPolicy = { ...policy, keys: sevenKeys };
    expect(parsePolicy({ ...sevenKeyPolicy, threshold_as_guardian: MAX_GUARDIAN_SIGNATURES }).thresholdAsGuardian).toBe(6);
    expect(() => parsePolicy({ ...sevenKeyPolicy, threshold_as_guardian: MAX_GUARDIAN_SIGNATURES + 1 })).toThrow(
      "invalid role threshold",
    );
    // With fewer keys than six signatures, the keys bound the guardian threshold.
    expect(() => parsePolicy({ ...policy, threshold_as_guardian: 2 })).toThrow("invalid role threshold");
    expect(parsePolicy({ ...sevenKeyPolicy, threshold_as_watcher: 7 }).thresholdAsWatcher).toBe(7);
    expect(() => parsePolicy({ ...sevenKeyPolicy, threshold_as_watcher: 8 })).toThrow("invalid role threshold");
    for (const [nodeName, walletName] of [
      ["transfer_triplets", "transferTriplets"], ["change_policy_triplets", "changePolicyTriplets"],
    ] as const) {
      const withOwnerThreshold = (ownerThreshold: number) => ({
        ...sevenKeyPolicy, [nodeName]: [{ ...row, owner_threshold: ownerThreshold }],
      });
      expect(parsePolicy(withOwnerThreshold(7))[walletName]).toEqual([{ guardianRequired: false, ownerThreshold: 7, delayLevel: 0 }]);
      expect(() => parsePolicy(withOwnerThreshold(8))).toThrow("invalid policy keys or signing rules");
    }
  });

  it("read a logical key as one slot when its second is null and two when it is set, each scheme as its tag", () => {
    const keyOf = (scheme: string, byte: string) => ({ scheme, public_key: `0x${byte.repeat(32)}` });
    const keys = [
      [keyOf("slh_dsa_sha2_128s", "01"), keyOf("slh_blake2s_128s", "02")],
      [keyOf("slh_blake2s_128f", "03"), null],
      [keyOf("slh_dsa_sha2_128f", "04"), null],
    ];
    expect(parsePolicy({ ...policy, keys }).keys).toEqual([
      { slots: [{ schemeType: 1, publicKey: `0x${"01".repeat(32)}` }, { schemeType: 2, publicKey: `0x${"02".repeat(32)}` }] },
      { slots: [{ schemeType: 3, publicKey: `0x${"03".repeat(32)}` }] },
      { slots: [{ schemeType: 4, publicKey: `0x${"04".repeat(32)}` }] },
    ]);
  });

  it("refuse a key of a scheme it does not know, and a logical key that is not a pair of keys", () => {
    for (const scheme of ["slh_blake2s_256s", "SLH-BLAKE2s-128s", 2, null]) {
      for (const key of [[{ ...slot, scheme }, null], [slot, { ...slot, scheme }]]) {
        expect(() => parsePolicy({ ...policy, keys: [key] })).toThrow(
          `the node's signature scheme is not one the wallet knows: ${String(scheme)}`,
        );
      }
    }
    for (const key of [{ first: slot, second: null }, [], [slot], [slot, null, null], null]) {
      expect(() => parsePolicy({ ...policy, keys: [key] })).toThrow("the node's logical key is not a pair");
    }
    for (const key of [[null, null], [null, slot], [[slot], null]]) {
      expect(() => parsePolicy({ ...policy, keys: [key] })).toThrow("the node's key slot is not an object");
    }
  });

  it("reads numeric change levels through 11 and rejects malformed or missing levels", () => {
    const change = (rule: unknown) => parsePolicy({ ...policy, change_policy_triplets: [rule] });
    for (const delayLevel of [0, 3, 11]) {
      expect(change({ ...row, delay_level: delayLevel }).changePolicyTriplets).toEqual([
        { guardianRequired: false, ownerThreshold: 1, delayLevel },
      ]);
    }
    for (const delay_level of [-1, 1.5, 12, "0", "zero", null, undefined]) {
      expect(() => change({ ...row, delay_level })).toThrow(NodeApiError);
    }
    expect(() => change({ guardian_required: false, owner_threshold: 1, delay: 0 })).toThrow(NodeApiError);
  });
});

describe("NodeApi", () => {
  it("posts reads to the endpoint and a submission alone to its own path, with params by name", async () => {
    const { batches, alone, urls, fetchImpl } = nodeFetch((method) =>
      method === "spq_getHead"
        ? { result: { hash, height: "1", timestamp: "2" } }
        : { result: { hash, status: "pool" } },
    );
    const api = new NodeApi(endpoint, fetchImpl);
    await api.head();
    expect(await api.submit("0xabcd")).toEqual({ kind: "accepted", hash, where: "pool" });
    expect(urls).toEqual([endpoint, `${endpoint}/submit`]);
    expect(alone).toEqual([false, true]);
    expect(batches[0]?.[0]).not.toHaveProperty("params");
    expect(batches[1]).toEqual([
      { jsonrpc: "2.0", id: 2, method: "spq_submitTransaction", params: { transaction: "0xabcd" } },
    ]);
  });

  it("finds the submission path beside an endpoint with or without a trailing slash", () => {
    expect(submitEndpoint("https://node.test/v0")).toBe("https://node.test/v0/submit");
    expect(submitEndpoint("https://node.test/v0/")).toBe("https://node.test/v0/submit");
  });

  it("pins account reads to the requested head and rejects a mismatched response", async () => {
    const { batches, fetchImpl } = nodeFetch(() => ({ result: accountAnswer() }));
    const api = new NodeApi(endpoint, fetchImpl);
    expect(await api.account("0x01", hash)).toEqual(accountRead("0x01"));
    expect(batches[0]?.[0]?.params).toEqual({ address: "0x01", at: hash });
    await expect(api.account("0x01", "0x" + "ff".repeat(32))).rejects.toThrow("The head changed");
  });

  it("requests the watcher delay only for the sender in the account batch", async () => {
    const { batches, fetchImpl } = nodeFetch((_method, params) => ({
      result: accountAnswer(params?.include_watcher_delay_level ? {
        policy_state: { ...policy_state, in_force: { ...policy, watchers: [hash] } },
        watcher_delay_level: 9, watcher_alert_levels: [9],
      } : {}),
    }));
    const accounts = await new NodeApi(endpoint, fetchImpl).accounts(["0x01", "0x02"], hash, "0x02");
    expect(batches.map(batch => batch.map(call => call.params))).toEqual([[
      { address: "0x01", at: hash },
      { address: "0x02", at: hash, include_watcher_delay_level: true },
    ]]);
    expect(accountIn(accounts, "0x02").watcherDelayLevel).toBe(9);
    expect(accountIn(accounts, "0x01").watcherDelayLevel).toBeUndefined();
  });

  it("distinguishes idle watchers from a missing or malformed requested level", () => {
    const read = (level: unknown) => parseAccount(hash, accountAnswer({
      watcher_delay_level: level, watcher_alert_levels: [],
    }), true);
    expect(read(0).watcherDelayLevel).toBe(0);
    for (const level of [undefined, null, -1, 1, 2, 3.5, 10, "3"]) {
      expect(() => read(level)).toThrow(NodeApiError);
    }
  });

  it("rejects missing, invalid or inconsistent watcher details", () => {
    const read = (levels: unknown) => parseAccount(hash, accountAnswer({
      policy_state: { ...policy_state, in_force: { ...policy, watchers: [hash] } },
      watcher_delay_level: 3, watcher_alert_levels: levels,
    }), true);
    expect(read([3]).watcherAlertLevels).toEqual([3]);
    for (const levels of [undefined, [], [1], [4], [3, 0], Array(MAX_WATCHERS + 1).fill(3)]) {
      expect(() => read(levels)).toThrow(NodeApiError);
    }
  });

  it("reads every account of a list in one batch", async () => {
    const { batches, fetchImpl } = nodeFetch((_method, params) =>
      params?.address === "0x02"
        ? { error: { code: -32602, message: "not an address" } }
        : { result: accountAnswer() },
    );
    const accounts = await new NodeApi(endpoint, fetchImpl).accounts(["0x01", "0x02"]);
    expect(batches).toHaveLength(1);
    expect(batches[0]?.map((call) => call.params)).toEqual([{ address: "0x01" }, { address: "0x02" }]);
    expect(accounts.get("0x01")).toEqual(accountRead("0x01"));
    const failed = accounts.get("0x02");
    expect(failed).toBeInstanceOf(NodeApiError);
    expect((failed as NodeApiError).code).toBe(-32602);
  });

  it("takes a refusal as an answer, with its name and fields", async () => {
    const expired = nodeFetch(() => ({
      error: { code: 10, message: "NONCE_TOO_LOW", data: { expected_nonce: "7" } },
    }));
    expect(await new NodeApi(endpoint, expired.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason: "the account already used this nonce: its next is 7 (NONCE_TOO_LOW)",
      code: "NONCE_TOO_LOW",
      expectedNonce: 7,
    });
    // A nonce that is not a canonical decimal string is left out of the outcome and of its text.
    const numberNonce = nodeFetch(() => ({
      error: { code: 10, message: "NONCE_TOO_LOW", data: { expected_nonce: 7 } },
    }));
    expect(await new NodeApi(endpoint, numberNonce.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason: "the account already used this nonce: its next is (NONCE_TOO_LOW)",
      code: "NONCE_TOO_LOW",
    });
    const margin = nodeFetch(() => ({
      error: { code: 26, message: "REPLACEMENT_UNDERPRICED", data: { pool_tx_hash: hash } },
    }));
    expect(await new NodeApi(endpoint, margin.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason: "the account already has a transaction in the pool, and this one does not outbid it (REPLACEMENT_UNDERPRICED)",
      code: "REPLACEMENT_UNDERPRICED",
      poolTxHash: hash,
    });
    const refusal = async (error: { code: number; message: string; data?: unknown }) =>
      new NodeApi(endpoint, nodeFetch(() => ({ error })).fetchImpl).submit("0x00");
    for (const [code, message] of [[14, "ARITHMETIC_OVERFLOW"], [16, "ZERO_TRANSFER_AMOUNT"]] as const) {
      expect(await refusal({ code, message })).toMatchObject({ kind: "refused", code: message });
    }
    for (const [code, message] of [
      [3, "DUPLICATE_SIGNER"], [5, "SIGNATURE_COUNT_MISMATCH"], [8, "ROLE_DISABLED"], [17, "TRANSFER_BLOCKED"],
      [19, "CHANGE_DELAY_LONGER_THAN_PENDING"], [20, "CHANGE_REPLACEMENT_TOO_EARLY"], [22, "ALERT_LEVEL_UNCHANGED"],
      [23, "ALERT_LOWERING_TOO_EARLY"], [28, "HEAD_MOVED"],
      [29, "SELF_TRANSFER"], [30, "DUPLICATE_RECIPIENT"], [31, "INVALID_RECIPIENT_ORDER"],
      [13, "PRICE_ABOVE_MAXIMUM"], [33, "PRICE_BELOW_MINIMUM"],
    ] as const) expect(await refusal({ code, message })).toMatchObject({ kind: "refused", code: message });
    expect(await refusal({ code: 36, message: "DELAYED_FEE_CAP_EXCEEDED" })).toMatchObject({
      reason: "the fees of the account's waiting transfers would exceed its delayed fee cap (DELAYED_FEE_CAP_EXCEEDED)",
      code: "DELAYED_FEE_CAP_EXCEEDED",
    });
    expect(await refusal({ code: 38, message: "STOP_ACTIONS_REQUIRED" })).toMatchObject({
      reason: "The pending change stops transfers, and the change that replaces it must stop them too.",
      code: "STOP_ACTIONS_REQUIRED",
    });
    const unknownCode = nodeFetch(() => ({ error: { code: 77, message: "something new" } }));
    expect(await new NodeApi(endpoint, unknownCode.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason: "something new",
      code: undefined,
    });
  });

  it("reads the node's own answers: a refusal's detail in data, and a params error's", async () => {
    const malformed = nodeFetch(() => ({
      error: { code: 1, message: "MALFORMED_TRANSACTION" },
    }));
    expect(await new NodeApi(endpoint, malformed.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason: "the transaction does not decode (MALFORMED_TRANSACTION)",
      code: "MALFORMED_TRANSACTION",
    });
    const ahead = nodeFetch(() => ({ error: { code: 11, message: "NONCE_TOO_HIGH", data: { expected_nonce: "3" } } }));
    expect(await new NodeApi(endpoint, ahead.fetchImpl).submit("0x00")).toEqual({
      kind: "refused",
      reason:
        "the nonce is ahead of the account's 3: an account has one transaction in flight at a time (NONCE_TOO_HIGH)",
      code: "NONCE_TOO_HIGH",
      expectedNonce: 3,
    });
    const badParams = nodeFetch(() => ({
      error: {
        code: -32602,
        message: "Invalid params",
        data: "character 0 after 0x is not a lowercase hex digit at line 1 column 80",
      },
    }));
    await expect(new NodeApi(endpoint, badParams.fetchImpl).account("0xEB")).rejects.toThrow(
      "Invalid params: character 0 after 0x is not a lowercase hex digit at line 1 column 80",
    );
  });

  it("maps a malformed result to that address alone", async () => {
    const { fetchImpl } = nodeFetch((_method, params) =>
      params?.address === "0x02"
        ? { result: accountAnswer({ balance: "1e15" }) }
        : { result: accountAnswer() },
    );
    const accounts = await new NodeApi(endpoint, fetchImpl).accounts(["0x01", "0x02", "0x03"]);
    expect((accounts.get("0x01") as { balance: string }).balance).toBe("10");
    expect(accounts.get("0x02")).toBeInstanceOf(NodeApiError);
    expect((accounts.get("0x02") as NodeApiError).message).toBe("the node's balance is not a decimal amount");
    expect((accounts.get("0x03") as { balance: string }).balance).toBe("10");
  });

  it("reads the status head and distinguishes an absent transaction from an invalid lookup", async () => {
    const head = { hash, height: "14" };
    const inclusion = { hash, height: "12", position: 3, depth: "3" };
    const { batches, fetchImpl } = nodeFetch((_method, params) => ({
      result: { head, inclusion: params?.hash === hash ? inclusion : null, delayed: null },
    }));
    const api = new NodeApi(endpoint, fetchImpl);
    expect(await api.transactionStatus(hash)).toEqual({
      headHeight: 14, status: { kind: "included", headHash: hash, blockHash: hash, height: 12, position: 3, depth: 3 },
    });
    expect(batches[0]).toEqual([expect.objectContaining({ method: "spq_getTransactionStatus", params: { hash } })]);
    expect(await api.transactionStatus("0x" + "12".repeat(32))).toEqual({
      headHeight: 14, status: { kind: "absent", headHash: hash },
    });
    inclusion.position = 0xffff_ffff;
    expect((await api.transactionStatus(hash)).status).toMatchObject({ position: 0xffff_ffff });
    inclusion.position++;
    await expect(api.transactionStatus(hash)).rejects.toThrow("Invalid transaction position");
    inclusion.position = 3;
    inclusion.depth = "2";
    await expect(api.transactionStatus(hash)).rejects.toThrow("depth does not match");
  });

  it("leaves out a status whose read failed or whose result is malformed", async () => {
    const other = "0x" + "cd".repeat(32);
    const third = "0x" + "ef".repeat(32);
    const { fetchImpl } = nodeFetch((_method, params) =>
      params?.hash === hash
        ? { error: { code: -32603, message: "busy" } }
        : params?.hash === other
          ? { result: { head: { hash }, inclusion: { hash, height: "not a number" }, delayed: null } }
          : { result: { head: { hash, height: "1" }, inclusion: null } },
    );
    const statuses = await new NodeApi(endpoint, fetchImpl).statuses([hash, other, third]);
    expect([...statuses.keys()]).toEqual([third]);
    expect(statuses.get(third)).toEqual({ kind: "absent", headHash: hash });
  });

  it("reads the release height from status without a second block lookup", async () => {
    const { batches, fetchImpl } = nodeFetch(() => ({
      result: {
        head: { hash, height: "31" },
        inclusion: { hash, height: "12", position: 0, depth: "20" },
        delayed: {
          outcome: "released", reason: null, release_at: "1000",
          release_block: { height: "30", depth: "2" },
        },
      },
    }));
    const statuses = await new NodeApi(endpoint, fetchImpl).statuses([hash]);
    expect(statuses.get(hash)).toEqual({
      kind: "included", headHash: hash, blockHash: hash, height: 12, position: 0, depth: 20,
      delayed: { state: "released", releaseAt: 1_000, reason: undefined, blockHeight: 30 },
    });
    expect(batches).toEqual([[expect.objectContaining({ method: "spq_getTransactionStatus" })]]);
  });

  it("splits a long list into batches of at most 50 calls, keeping the order", async () => {
    const { batches, fetchImpl } = nodeFetch((_method, params) => ({
      result: accountAnswer({ balance: String(params?.address).slice(2) }),
    }));
    const addresses = Array.from({ length: 120 }, (_, index) => `0x${index + 1}`);
    const accounts = await new NodeApi(endpoint, fetchImpl).accounts(addresses);
    expect(batches.map((batch) => batch.length)).toEqual([50, 50, 20]);
    expect([...accounts.values()].map((account) => (account as { balance: string }).balance)).toEqual(
      addresses.map((address) => address.slice(2)),
    );
  });

  it("throws the node's error for a single call", async () => {
    const { fetchImpl } = nodeFetch(() => ({ error: { code: -32601, message: "Method not found" } }));
    await expect(new NodeApi(endpoint, fetchImpl).head()).rejects.toThrow("Method not found");
  });

  it("says when the endpoint refuses this network", async () => {
    const forbidden = (async () => new Response("Forbidden", { status: 403 })) as typeof fetch;
    await expect(new NodeApi(endpoint, forbidden).head()).rejects.toThrow(
      "the node's endpoint refused this request (403): it may answer only some networks",
    );
  });

  it("maps an error with no id to every call of the batch", async () => {
    const fetchImpl = (async () =>
      new Response(JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } }), {
        status: 200,
      })) as typeof fetch;
    const api = new NodeApi(endpoint, fetchImpl);
    await expect(api.head()).rejects.toThrow("Parse error");
    const statuses = await api.statuses([hash]);
    expect(statuses.size).toBe(0);
  });
  it("gives up on a node that does not answer in time", async () => {
    const hanging = ((_url: string | URL | Request, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(init.signal?.reason));
      })) as typeof fetch;
    const api = new NodeApi(endpoint, hanging, 20);
    const failure = await api.head().catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(NodeApiError);
    expect((failure as NodeApiError).code).toBe(TIMED_OUT);
    expect((failure as NodeApiError).message).toBe("the node did not answer within 0.02 s");
  });
});

describe("NodeApi.submitSigned", () => {
  const raw = "0xabcd";

  it("keeps the hash for confirmation when the node reports an internal error", async () => {
    const failed = nodeFetch(() => ({ error: { code: -32603, message: "Internal error" } }));
    expect(await new NodeApi(endpoint, failed.fetchImpl).submitSigned(raw, hash)).toEqual({
      kind: "unconfirmed",
      hash,
      reason: "Internal error",
    });
  });

  it("passes an acceptance and a refusal through", async () => {
    const accepted = nodeFetch(() => ({ result: { hash, status: "pool" } }));
    expect(await new NodeApi(endpoint, accepted.fetchImpl).submitSigned(raw, hash)).toEqual({
      kind: "accepted",
      hash,
      where: "pool",
    });
    const refused = nodeFetch(() => ({ error: { code: 12, message: "INSUFFICIENT_FUNDS" } }));
    expect(await new NodeApi(endpoint, refused.fetchImpl).submitSigned(raw, hash)).toEqual({
      kind: "refused",
      reason: "the balance does not cover the fee and immediate payments (INSUFFICIENT_FUNDS)",
      code: "INSUFFICIENT_FUNDS",
    });
  });

  it("keeps at most MAX_NODE_TEXT characters of the node's error text", async () => {
    const longText = "x".repeat(10_000);
    // A malformed answer whose text goes into the error, kept as an unconfirmed outcome's reason.
    const unknownPlace = nodeFetch(() => ({ result: { hash, status: longText } }));
    const unconfirmed = await new NodeApi(endpoint, unknownPlace.fetchImpl).submitSigned(raw, hash);
    expect(unconfirmed).toEqual({
      kind: "unconfirmed",
      hash,
      reason: `${`the node put the transaction in an unknown place: ${longText}`.slice(0, MAX_NODE_TEXT)}…`,
    });
    const unknownCode = nodeFetch(() => ({ error: { code: 99, message: longText } }));
    expect(await new NodeApi(endpoint, unknownCode.fetchImpl).submitSigned(raw, hash)).toEqual({
      kind: "refused",
      reason: `${"x".repeat(MAX_NODE_TEXT)}…`,
    });
    const replacement = nodeFetch(() => ({ error: { code: 27, message: "REPLACEMENT_NOT_ALLOWED", data: { pool_tx_hash: longText } } }));
    const outcome = await new NodeApi(endpoint, replacement.fetchImpl).submitSigned(raw, hash);
    expect(outcome.kind === "refused" && outcome.poolTxHash).toBe("x".repeat(MAX_NODE_TEXT) + "…");
  });

  it("takes a lost answer as unconfirmed, since the node may hold the transaction", async () => {
    const lost = (async () => {
      throw new TypeError("Failed to fetch");
    }) as typeof fetch;
    expect(await new NodeApi(endpoint, lost).submitSigned(raw, hash)).toEqual({
      kind: "unconfirmed",
      hash,
      reason: "Failed to fetch",
    });
    const hanging = ((_url: string | URL | Request, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(init.signal?.reason));
      })) as typeof fetch;
    expect(await new NodeApi(endpoint, hanging, 20).submitSigned(raw, hash)).toEqual({
      kind: "unconfirmed",
      hash,
      reason: "the node did not answer within 0.02 s",
    });
  });

  it("throws when the network refused the request before any node saw it", async () => {
    const forbidden = (async () => new Response("Forbidden", { status: 403 })) as typeof fetch;
    const failure = await new NodeApi(endpoint, forbidden).submitSigned(raw, hash).catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(NodeApiError);
    expect((failure as NodeApiError).code).toBe(EDGE_REFUSED);
  });
  it("takes an answer that names no request as unconfirmed, not as a refusal", async () => {
    const noId = (async () =>
      new Response(JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32603, message: "upstream timed out" } }), {
        status: 200,
      })) as typeof fetch;
    expect(await new NodeApi(endpoint, noId).submitSigned(raw, hash)).toEqual({
      kind: "unconfirmed",
      hash,
      reason: "upstream timed out",
    });
    const otherId = (async () =>
      new Response(JSON.stringify([{ jsonrpc: "2.0", id: 999, result: { hash, status: "pool" } }]), {
        status: 200,
      })) as typeof fetch;
    expect(await new NodeApi(endpoint, otherId).submitSigned(raw, hash)).toEqual({
      kind: "unconfirmed",
      hash,
      reason: "no answer to spq_submitTransaction",
    });
  });
});

describe("NodeApi.account", () => {
  it("reads one account, and throws the node's error for it", async () => {
    const { fetchImpl } = nodeFetch((_method, params) =>
      params?.address === "0x02"
        ? { error: { code: -32602, message: "not an address" } }
        : { result: accountAnswer() },
    );
    const api = new NodeApi(endpoint, fetchImpl);
    expect(await api.account("0x01")).toEqual(accountRead("0x01"));
    const failure = await api.account("0x02").catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(NodeApiError);
    expect((failure as NodeApiError).message).toBe("not an address");
  });
});

const txHash = hash;
const PAYMENT = {
  version: 1,
  triplet_index: 0,
  sender: "0xfb4339ff0ef353c21c54172a49d29729a6460a05c386211f3ca9c4be1f0d4aa9",
  nonce: "0",
  price: "2",
  action: "transfer",
  token_id: 0,
  transfers: [{ recipient: "0xfd3c701871f975836fd8fcfa5567c515a3cf80557a9f14fb2331aa7de19feabc", amount: "10000000" }],

  metadata: null,
};

const entry = (body: unknown) => ({ tx_hash: txHash, sender_signers: [slotForPayment], guardian_signers: [], body });
const slotForPayment = { scheme: "slh_blake2s_128s", public_key: hash };

function parsedTx(body: typeof PAYMENT) {
  const { sender, nonce, price, action, transfers } = body;
  return { sender, nonce: Number(nonce), price, action, transfers, hash: txHash };
}

const BLOCK_1 = {
  hash: "0xf59f2339cdf0034575f2364b4a1fb3c9b030bbcd91f640b2674398e3684a8a31",
  height: "1",
  parent_hash: "0xb7ef3561cd8fd4e74b8469edfe95c1d090149e9866e9d454f21f84ebe608da93",
  timestamp: "1796841337",
  gas_used: "78408",
  reward_address: "0x0000000000000000000000000000000000000000000000000000000000000001",
  tx_list_commitment: "0xc81dccc17ad39cd05e3b6b41b8a933dd8e56cfbe4bdcc2c5c36e83bd15858c3f",
  tx_entries: [entry(PAYMENT)],
};

describe("parseBlockTx", () => {
  it("reads a payment as the node answers it", () => {
    expect(parseBlockTx(entry(PAYMENT))).toEqual(parsedTx(PAYMENT));
  });

  it("refuses to display an unknown token as STRK", () => {
    for (const token_id of [1, 256]) {
      expect(() => parseBlockTx(entry({ ...PAYMENT, token_id }))).toThrow("only supports STRK");
    }
    expect(() => parseBlockTx(entry({ ...PAYMENT, token_id: 1, tokenId: 0 }))).toThrow("only supports STRK");
  });

  it("requires a numeric token_id even when tokenId is present", () => {
    const { token_id, ...withoutToken } = PAYMENT;
    for (const body of [
      withoutToken,
      { ...withoutToken, tokenId: 0 },
      { ...PAYMENT, token_id: "0" },
      { ...PAYMENT, token_id: null },
    ]) {
      expect(() => parseBlockTx(entry(body))).toThrow("the node's token ID is not a whole number");
    }
  });

  it("accepts an absent, paid or delayed transfer effect and rejects an unknown value", () => {
    expect(parseBlockTx(entry(PAYMENT))).not.toHaveProperty("effect");
    for (const effect of ["paid", "delayed"]) {
      expect(parseBlockTx({ ...entry(PAYMENT), effect }).effect).toBe(effect);
    }
    expect(() => parseBlockTx({ ...entry(PAYMENT), effect: "waiting" })).toThrow(NodeApiError);
  });

  it("rejects a transfer effect on an alert", () => {
    const { transfers, token_id, ...base } = PAYMENT;
    const alert = entry({ ...base, action: "alert", level: 3 });
    expect(() => parseBlockTx({ ...alert, effect: "paid" })).toThrow("unexpected effect on this action");
  });

  it("reads a transaction's metadata, and none for one that carries none", () => {
    const metadata = "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";
    expect(parseBlockTx(entry({ ...PAYMENT, metadata }))).toEqual({ ...parsedTx(PAYMENT), metadata });
    // None is `null`; a node of before the field leaves it out.
    expect("metadata" in parseBlockTx(entry(PAYMENT))).toBe(false);
    expect("metadata" in parseBlockTx(entry({ ...PAYMENT, metadata: undefined }))).toBe(false);
    // 32 zero bytes are metadata, not none.
    const zeros = `0x${"00".repeat(32)}`;
    expect(parseBlockTx(entry({ ...PAYMENT, metadata: zeros })).metadata).toBe(zeros);
    // Any action carries it.
    const { transfers, token_id, ...base } = PAYMENT;
    const alert = { ...base, action: "alert", level: 3, metadata };
    expect(parseBlockTx(entry(alert)).metadata).toBe(metadata);
    // It is 32 bytes of hex: 31 and 33 are refused, and so is what is not hex.
    expect(() => parseBlockTx(entry({ ...PAYMENT, metadata: metadata.slice(0, -2) }))).toThrow(
      "the node's metadata is not 32 bytes",
    );
    expect(() => parseBlockTx(entry({ ...PAYMENT, metadata: `${metadata}60` }))).toThrow(
      "the node's metadata is longer than 32 bytes",
    );
    expect(() => parseBlockTx(entry({ ...PAYMENT, metadata: "0x" }))).toThrow("the node's metadata is not 32 bytes");
    expect(() => parseBlockTx(entry({ ...PAYMENT, metadata: 7 }))).toThrow("the node's metadata is not 0x hex");
  });

  it("reads an alert and a policy proposal without transfers", () => {
    const { transfers, token_id, ...base } = PAYMENT;
    for (const action of ["alert", "change_policy"]) {
      expect(parseBlockTx(entry({ ...base, action }))).toMatchObject({ action, transfers: [] });
    }
  });

  it("requires the hash on the enclosing entry", () => {
    expect(() => parseBlockTx({ body: PAYMENT })).toThrow(NodeApiError);
  });

  it("refuses an action it does not know", () => {
    for (const action of ["stake", null, {}, { transfers: [] }]) {
      expect(() => parseBlockTx(entry({ ...PAYMENT, action }))).toThrow(NodeApiError);
    }
  });

  it("refuses a body that lacks a field or whose fields are malformed", () => {
    expect(() => parseBlockTx(entry({ ...PAYMENT, sender: null }))).toThrow("the node's sender is not 0x hex");
    expect(() => parseBlockTx(entry({ ...PAYMENT, nonce: null }))).toThrow(
      "the node's nonce is not a whole number in decimal",
    );
    expect(() => parseBlockTx(entry({ ...PAYMENT, price: null }))).toThrow("the node's price is not a decimal amount");
    // The largest u128 is accepted; one more, of the same 39 digits, and a 40-digit value are refused.
    const largestU128 = (2n ** 128n - 1n).toString();
    expect(parseBlockTx(entry({ ...PAYMENT, price: largestU128 })).price).toBe(largestU128);
    for (const tooLarge of [(2n ** 128n).toString(), `${largestU128}0`]) {
      expect(() => parseBlockTx(entry({ ...PAYMENT, price: tooLarge }))).toThrow("the node's price is not a decimal amount");
    }
    expect(() => parseBlockTx(entry({ ...PAYMENT, action: "alert" }))).toThrow("unexpected transfers");
    expect(() => parseBlockTx(entry({ ...PAYMENT, transfers: "none" }))).toThrow(NodeApiError);
  });
});

describe("NodeApi.blockByHash", () => {
  it("requests the exact hash with bodies and releases and checks the response identity", async () => {
    const results = [BLOCK_1, null, { ...BLOCK_1, hash: BLOCK_1.parent_hash }];
    const api = new NodeApi(endpoint, async (_url, init) => {
      const [call] = JSON.parse(String(init?.body)) as SentCall[];
      expect(call).toMatchObject({ method: "spq_getBlock", params: { block_id: BLOCK_1.hash, bodies: true, releases: true } });
      return Response.json([{ id: call!.id, result: results.shift() }]);
    });
    expect(await api.blockByHash(BLOCK_1.hash)).toEqual(parseBlock(BLOCK_1));
    expect(await api.blockByHash(BLOCK_1.hash)).toBeUndefined();
    await expect(api.blockByHash(BLOCK_1.hash)).rejects.toThrow(/different block hash/);
  });
});

describe("NodeApi.blocks", () => {
  const tooLarge = { id: null, error: { code: -32011, message: "The batch response was too large" } };

  it("recovers a window of twenty blocks with two smaller reads in request order", async () => {
    const sizes: number[] = [];
    const api = new NodeApi(endpoint, async (_url, init) => {
      const calls = [JSON.parse(String(init?.body))].flat() as SentCall[];
      sizes.push(calls.length);
      return Response.json(calls.length > 10 ? tooLarge : calls.reverse().map((call) => ({
        id: call.id, result: { ...BLOCK_1, height: call.params?.block_id },
      })));
    });
    const heights = Array.from({ length: 20 }, (_, index) => index + 1);
    const reads = await api.blocks(heights, true);
    expect(sizes).toEqual([20, 10, 10]);
    expect([...reads.blocks.keys()]).toEqual(heights);
    expect(reads.failed).toEqual([]);
  });

  it("splits only the oversized half and reports a single block that still fails", async () => {
    const batches: number[][] = [];
    const api = new NodeApi(endpoint, async (_url, init) => {
      const calls = [JSON.parse(String(init?.body))].flat() as SentCall[];
      const heights = calls.map((call) => Number(call.params?.block_id));
      batches.push(heights);
      return Response.json(heights.includes(4) ? tooLarge : calls.map((call) => ({
        id: call.id, result: call.params?.block_id === "1" ? BLOCK_1 : null,
      })));
    });
    const reads = await api.blocks([1, 2, 3, 4], true);
    expect(batches).toEqual([[1, 2, 3, 4], [1, 2], [3, 4], [3], [4]]);
    expect([...reads.blocks.keys()]).toEqual([1]);
    expect(reads.missing).toEqual([2, 3]);
    expect(reads.failed).toEqual([4]);
    expect(reads.problem).toBe("block 4: The batch response was too large");
  });

  it("keeps the other half when a split read fails in transit", async () => {
    const api = new NodeApi(endpoint, async (_url, init) => {
      const calls = [JSON.parse(String(init?.body))].flat() as SentCall[];
      if (calls.length > 1) return Response.json(tooLarge);
      if (calls[0]?.params?.block_id === "2") throw new Error("connection lost");
      return Response.json([{ id: calls[0]?.id, result: BLOCK_1 }]);
    });
    const reads = await api.blocks([2, 1], true);
    expect([...reads.blocks.keys()]).toEqual([1]);
    expect(reads.failed).toEqual([2]);
    expect(reads.problem).toBe("block 2: connection lost");
  });

  it("does not replay a submission or calls that got individual errors", async () => {
    const methods: string[] = [];
    const api = new NodeApi(endpoint, async (_url, init) => {
      const calls = [JSON.parse(String(init?.body))].flat() as SentCall[];
      methods.push(...calls.map((call) => call.method));
      return Response.json(calls[0]?.method === "spq_submitTransaction"
        ? tooLarge
        : calls.map((call) => ({ ...tooLarge, id: call.id })));
    });
    expect((await api.blocks([1, 2], true)).failed).toEqual([1, 2]);
    await expect(api.submit("0xab")).rejects.toMatchObject({ code: -32011 });
    expect(methods).toEqual(["spq_getBlock", "spq_getBlock", "spq_submitTransaction"]);
  });

  it("reads a block with its bodies, as the node answers it", () => {
    expect(parseBlock(BLOCK_1)).toEqual({
      hash: BLOCK_1.hash,
      height: 1,
      parentHash: BLOCK_1.parent_hash,
      timestamp: 1796841337,
      // The payment's 58,408 and 20,000 for its recipient's new record.
      gas: 78_408,

      rewardAddress: BLOCK_1.reward_address,
      txHashes: [txHash],
      transactions: [parsedTx(PAYMENT)],
      // Not asked for.
      releases: undefined,
    });
    // One body that is malformed fails the block's read.
    expect(() => parseBlock({ ...BLOCK_1, tx_entries: [entry({ ...PAYMENT, action: "vote" })] })).toThrow("vote");
    expect(parseBlock({ ...BLOCK_1, tx_entries: [entry(undefined)] }).transactions).toBeUndefined();
    expect(parseBlock({ ...BLOCK_1, tx_entries: [entry(null)] }).transactions).toEqual([null]);
    const partial = parseBlock({
      ...BLOCK_1,
      tx_entries: [{ ...entry(null), tx_hash: hash }, { ...entry(PAYMENT), effect: "paid" }],
    });
    expect(partial.txHashes).toEqual([hash, txHash]);
    expect(partial.transactions).toEqual([null, { ...parsedTx(PAYMENT), effect: "paid" }]);
    expect(() => parseBlock({ ...BLOCK_1, tx_entries: "0x01" })).toThrow("expected a transaction list");
  });

  it("reads final release hashes and outcomes in commitment order", () => {
    const release = (outcome: string) => ({ tx_hash: txHash, outcome });
    const releases = ["released", "dropped"].map(release);
    expect(parseBlock({ ...BLOCK_1, releases }).releases).toEqual([
      { hash: txHash, outcome: "released" },
      { hash: txHash, outcome: "dropped" },
    ]);
    expect(parseBlock({ ...BLOCK_1, releases: null }).releases).toBeUndefined();
    expect(() => parseBlock({ ...BLOCK_1, releases: [release("rescheduled")] })).toThrow(
      "the node's release outcome is not one the wallet knows: rescheduled",
    );
    expect(() => parseBlock({ ...BLOCK_1, releases: [{ ...release("released"), tx_hash: "0x" + "12".repeat(40) }] })).toThrow(
      "the node's released transaction hash is longer than 32 bytes",
    );
    // A list longer than any block's release gas pays for is refused before its entries are read.
    expect(() =>
      parseBlock({ ...BLOCK_1, releases: Array.from({ length: MAX_BLOCK_RELEASES + 1 }, () => null) }),
    ).toThrow(`the node lists ${MAX_BLOCK_RELEASES + 1} releases, above the ${MAX_BLOCK_RELEASES} the wallet reads`);
  });

  it("asks for each height by name in one batch, and tells a missing block from a failed read", async () => {
    const { batches, fetchImpl } = nodeFetch((_method, params) => {
      switch (params?.block_id) {
        case "1":
          return { result: BLOCK_1 };
        case "2":
          return { result: null };
        case "3":
          return { error: { code: -32603, message: "Internal error" } };
        default:
          // An answer for another height than the one asked.
          return { result: BLOCK_1 };
      }
    });
    const reads = await new NodeApi(endpoint, fetchImpl).blocks([1, 2, 3, 4], true);
    expect(batches).toHaveLength(1);
    expect(batches[0]?.map((call) => call.params)).toEqual([
      { block_id: "1", bodies: true, releases: true },
      { block_id: "2", bodies: true, releases: true },
      { block_id: "3", bodies: true, releases: true },
      { block_id: "4", bodies: true, releases: true },
    ]);
    expect([...reads.blocks.keys()]).toEqual([1]);
    expect(reads.blocks.get(1)?.hash).toBe(BLOCK_1.hash);
    // A null answer is a block the node does not have; an error or another height is a failed read.
    expect(reads.missing).toEqual([2]);
    expect(reads.failed).toEqual([3, 4]);
    expect(reads.problem).toBe("block 3: Internal error");
  });
});

describe("accountIn", () => {
  it("gives the state read for an address, and throws for one the node erred on or left out", () => {
    const state = { balance: "5" } as AccountState;
    const refusal = new NodeApiError(-32602, "INVALID_PARAMS", undefined);
    const states = new Map<string, AccountState | NodeApiError>([
      ["0x01", state],
      ["0x02", refusal],
    ]);
    expect(accountIn(states, "0x01")).toBe(state);
    expect(() => accountIn(states, "0x02")).toThrow(refusal);
    expect(() => accountIn(states, "0x03")).toThrow("the node answered no result");
  });
});

it("sends both fork bounds as decimal strings and leaves them out for live reads", async () => {
  const { batches, fetchImpl } = nodeFetch(() => ({ result: {
    head: { height: "0", hash }, current: [{ height: "0", hash, parent_hash: "0x" + "00".repeat(32) }],
    blocks: [], older_height: null, newer_height: null, truncated: false,
  } }));
  const api = new NodeApi(endpoint, fetchImpl);
  await api.forks();
  await api.forks({ fromHeight: 0, toHeight: 255 });
  expect(batches).toEqual([
    [{ jsonrpc: "2.0", method: "spq_getForks", id: 1 }],
    [{ jsonrpc: "2.0", method: "spq_getForks", id: 2, params: { from_height: "0", to_height: "255" } }],
  ]);
});

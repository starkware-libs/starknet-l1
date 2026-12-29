// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { renderToString } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { POLL_MS } from "@/lib/chain";
import { NodeApi, type TxStatus } from "@/lib/nodeApi";
import { WalletApp } from "./WalletApp";

/** The fake chain's head hash. */
let headHash = "0x" + "22".repeat(32);
const watchedAddress = "0x" + "ab".repeat(32);
/** The transaction versions the fake node accepts. */
let txVersions = [1];
/** The schemes the fake node answers are unsafe in its next block. */
let unsafeSchemes: string[] = [];
/** The scheme of each seed key `FundedKeysFailWorker` or `BytesKeysWorker` was asked to load, in order. */
let seedSchemesLoaded: string[] = [];
/** Whether the fake node answers spq_getBlock with its blocks, a minute apart. */
let servesBlocks = false;
/** Whether the fake node's block reads fail, while every other read answers. */
let blocksDown = false;
/** Whether the fake node answers each block read in a batch with an error, the batch itself answering. */
let blockItemsFail = false;
/** How long the fake node takes to answer a block read, in milliseconds. */
let blockReadMs = 0;
/** The fake chain's head height; its head block holds the one transaction, paying `watchedAddress`. */
let chainHead = 10;
/** Alternate parent hash for the head block. */
let otherParent: string | undefined;
const sender = "0x" + "cc".repeat(32);
/** The balance the fake node gives every account. */
let accountBalance = "250000";
let accountActivity = { nonce: "0", waiting_fees: "0" };
/**
 * When set, the height of the block that includes `delayedHash`, a transfer to `releaseRecipient`
 * that waits, which the head block releases in place of holding the usual payment.
 */
let delayedAt: number | undefined;
let releaseRecipient = watchedAddress;
/** What the fake node answers for the status of `delayedHash`: included, absent, or an error. */
let delayedStatus: "included" | "absent" | "fails" = "included";
/** How many more transactions, unknown to the node, the head block lists as released after `delayedHash`. */
let extraReleases = 0;
/** A newer block that lists `crowdReleases` released transactions, unknown to the node, and not `delayedHash`. */
let crowdAt: number | undefined;
/** The block that releases `delayedHash`; the head when unset. */
let releaseHeight: number | undefined;
let crowdReleases = 0;
/** Heights the fake node answers `null` for, as if it had no block there. */
let missingHeights = new Set<number>();
/** The change every account's policy reports waiting, as `spq_getAccount` gives it; `null` for none. */
let pendingChange: Record<string, unknown> | null = null;
/** The watchtowers every account's policy in force follows. */
let followedTowers: string[] = [];
/** Each account's alert, as `spq_getAccount` gives it, by address; `null` for none. */
let alerts: Record<string, { level: number; level_set_at: string }> = {};
/** The addresses whose account reads the fake node answers with an error. */
let failingAccounts = new Set<string>();
/** Each signAction message `FundedKeysWorker` was sent, in order. */
let signRequests: unknown[] = [];
/** The index of each funded key `FundedKeysWorker` was asked for, in order. */
let fundedIndexesLoaded: number[] = [];
/** How many accounts the fake network funds at genesis; `null` off a devnet. */
let fundedAccounts: string | null = "2";
/** Whether every account has a record on the chain. */
let accountExists = true;
const FEE_PARAMS = {
  min_price: "1",
  max_price: "10",
};
const row = { owner_threshold: 1, guardian_required: false, delay_level: 0 };
const policy = {
  keys: [[{ scheme: "slh_blake2s_128s", public_key: sender }, null]],
  transfer_triplets: [row], change_policy_triplets: [row], threshold_as_guardian: 1,
  threshold_as_watcher: null, guardian: null, watchers: [], delayed_fee_cap: "100000000000000000000",
};
let towers = new Set<string>();
/** The public keys an account's policy in force names, by address, in place of `policy`'s. */
let keysInForce: Record<string, string[]> = {};
/**
 * How many owner keys the transfer rule of an account's policy in force asks for, by address, in
 * place of `policy`'s.
 */
let transferOwnerThresholds: Record<string, number> = {};
/** The scheme of the keys `keysInForce` names, as the node names it. */
let schemeInForce = "slh_blake2s_128s";
/** The backup beside each key `keysInForce` names; `null` for none. */
let backupInForce: { scheme: string; public_key: string } | null = null;
/** The wire IDs of the schemes the test worker makes keys of. */
const SCHEME_TYPES: Record<string, number> = { "SLH-DSA-SHA2-128s": 1, "SLH-BLAKE2s-128s": 2, "SLH-BLAKE2s-128f": 3 };
const delayedHash = "0x" + "88".repeat(32);
const RECOVERY_PUBLIC_KEY = "0x" + "0e".repeat(32);

function blockHash(height: number): string {
  return height === chainHead ? headHash : "0x" + height.toString(16).padStart(64, "0");
}

function fakeBlock(height: number): unknown {
  const transactions =
    delayedAt !== undefined
      ? height === delayedAt
        ? [
            {
              hash: delayedHash,
              sender,
              nonce: "3",
              price: "2",
              action: { transfers: [{ recipient: releaseRecipient, amount: "700" }] },
            },
          ]
        : []
      : height === chainHead
      ? [
          {
            hash: "0x" + "77".repeat(32),
            sender,
            nonce: "4",
            price: "2",
            action: { transfers: [{ recipient: watchedAddress, amount: "2500000" }] },
          },
        ]
      : [];
  return {
    hash: blockHash(height),
    height: String(height),
    // Genesis has no parent; its field holds a hash all the same.
    parent_hash: height === 0 ? "0x" + "ff".repeat(32) : (height === chainHead && otherParent) || blockHash(height - 1),
    timestamp: String(Math.floor(Date.now() / 1_000) - (chainHead - height) * 60),
    gas_used: String(53_128 * transactions.length),
    reward_address: "0x" + "00".repeat(31) + "01",
    tx_list_commitment: "0x" + "00".repeat(32),
    tx_entries: transactions.map(({ hash, sender, nonce, price, action }) => ({
      tx_hash: hash, sender_signers: [], guardian_signers: [], effect: hash === delayedHash ? "delayed" : "paid",
      body: { version: 1, sender, nonce, price, action: "transfer", triplet_index: 0, token_id: 0, transfers: action.transfers },
    })),
    releases:
      delayedAt !== undefined && height === crowdAt
        ? Array.from({ length: crowdReleases }, (_, index) => ({
            tx_hash: "0x" + (1_000 + index).toString(16).padStart(64, "0"),
            outcome: "released",
          }))
        : delayedAt !== undefined && height === (releaseHeight ?? chainHead)
        ? [
            { tx_hash: delayedHash, outcome: "released" },
            ...Array.from({ length: extraReleases }, (_, index) => ({
              tx_hash: "0x" + (index + 1).toString(16).padStart(64, "0"),
              outcome: "released",
            })),
          ]
        : [],
  };
}

/** A signer worker that never answers: this flow watches an address and signs nothing. */
class SilentWorker {
  onmessage: unknown = null;
  onerror: unknown = null;
  onmessageerror: unknown = null;
  postMessage(): void {}
  terminate(): void {}
}

/** A signer worker that fails as soon as the page asks it anything. */
class BrokenWorker extends SilentWorker {
  override postMessage(): void {
    (this.onerror as (event: { message: string; preventDefault: () => void }) => void)({
      message: "the wasm did not load",
      preventDefault: () => {},
    });
  }
}

/**
 * A signer worker that cannot load a funded key, and makes keys from seeds: the wallet's
 * account fails to load, and a new one succeeds.
 */
class FundedKeysFailWorker extends SilentWorker {
  override postMessage(sent?: unknown): void {
    const message = sent as { id: number; op: string; key?: { kind: string; scheme?: string } };
    const reply = (data: unknown): void => {
      setTimeout(() => (this.onmessage as (event: { data: unknown }) => void)({ data }), 0);
    };
    switch (message.op) {
      case "seedLength":
        return reply({ id: message.id, ok: true, value: 48 });
      case "loadKey":
        if (message.key?.kind === "funded") return reply({ id: message.id, ok: false, error: "no funded keys here" });
        seedSchemesLoaded.push(message.key?.scheme ?? "");
        return reply({ id: message.id, ok: true, value: { address: "0x" + "aa".repeat(32), publicKey: "0x00", scheme: message.key?.scheme, loadMs: 0 } });
      default:
        return reply({ id: message.id, ok: false, error: `no ${message.op} here` });
    }
  }
}

/**
 * A signer worker that derives funded account `index` at the address `0x` and `index` in 64 hex
 * digits, one of odd index with account 0 as its guardian, as a devnet's.
 */
class FundedKeysWorker extends SilentWorker {
  override postMessage(sent?: unknown): void {
    const message = sent as { id: number; op: string; key?: { kind: string; index?: number } };
    const reply = (data: unknown): void => {
      setTimeout(() => (this.onmessage as (event: { data: unknown }) => void)({ data }), 0);
    };
    if (message.op === "previewAction") {
      return reply({
        id: message.id, ok: true,
        value: {
          waits: false, bodyBytes: 120, gas: 60_000, maxGas: 80_000, totalAmount: "1", maxFee: "120000",
          estimatedFee: "60000", balanceAfter: "130000",
        },
      });
    }
    if (message.op === "signAction") {
      signRequests.push(sent);
      return reply({ id: message.id, ok: true, value: { hash: delayedHash, raw: "0x01", signingMs: 25 } });
    }
    if (message.op === "loadKey" && message.key?.kind === "seed") {
      // A recovery key: its own address is one no account here uses.
      return reply({
        id: message.id,
        ok: true,
        value: { address: "0x" + "ee".repeat(32), keySlot: { schemeType: 2, publicKey: RECOVERY_PUBLIC_KEY }, publicKey: RECOVERY_PUBLIC_KEY, scheme: "SLH-BLAKE2s-128s", guardian: null, setup: null, loadMs: 0 },
      });
    }
    if (message.op === "loadKey" && message.key?.kind === "funded" && message.key.index !== undefined) {
      fundedIndexesLoaded.push(message.key.index);
      const address = "0x" + message.key.index.toString(16).padStart(64, "0");
      const guardian = message.key.index % 2 === 1 ? "0x" + "0".repeat(64) : null;
      const setup = guardian && {
        guardian, transferTriplets: [{ delayLevel: 1, ownerThreshold: 1, guardianRequired: true }],
        changePolicyTriplets: [{ delayLevel: 1, ownerThreshold: 1, guardianRequired: false }],
      };
      return reply({
        id: message.id,
        ok: true,
        value: { address, keySlot: { schemeType: 2, publicKey: address }, publicKey: address, scheme: "SLH-BLAKE2s-128s", guardian, setup, loadMs: 0 },
      });
    }
    reply({ id: message.id, ok: false, error: `no ${message.op} here` });
  }
}

/**
 * A worker on which each seed of 48 bytes gives a key and an address of its own bytes: the key its
 * first 32 bytes, the address its last 32. A seed of another length does not load.
 */
class BytesKeysWorker extends FundedKeysWorker {
  override postMessage(sent?: unknown): void {
    const message = sent as { id: number; op: string; key?: { kind: string; seed?: string; scheme?: string } };
    if (message.op !== "loadKey" || message.key?.kind !== "seed") return super.postMessage(sent);
    const seed = message.key.seed ?? "";
    const publicKey = "0x" + seed.slice(2, 66);
    const scheme = message.key.scheme ?? "SLH-BLAKE2s-128s";
    seedSchemesLoaded.push(scheme);
    const answer = seed.length !== 2 + 96
      ? { id: message.id, ok: false, error: "the seed is not 48 bytes" }
      : {
        id: message.id, ok: true,
        value: {
          address: "0x" + seed.slice(34, 98), keySlot: { schemeType: SCHEME_TYPES[scheme]!, publicKey }, publicKey,
          scheme, guardian: null, setup: null, loadMs: 0,
        },
      };
    setTimeout(() => (this.onmessage as (event: { data: unknown }) => void)({ data: answer }), 0);
  }
}

/**
 * A node at height 10 whose account and network reads fail while `accountsDown` and `networkDown`
 * are set, and which answers the network read only once `networkGate` resolves.
 */
function fakeNode(networkGate: Promise<void> = Promise.resolve()) {
  const node = { accountsDown: true, networkDown: false, networkReads: 0, accountReads: 0, statusReads: 0, blockReads: 0, blockReadsInFlight: 0, mostBlockReadsInFlight: 0 };
  const fetchImpl = (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as {
      id: number;
      method: string;
      params?: Record<string, unknown>;
    }[];
    if (calls.some((call) => call.method === "spq_getNetwork")) {
      node.networkReads += 1;
      if (node.networkDown) throw new TypeError("Failed to fetch");
      await networkGate;
    }
    const readsBlocks = calls.some((call) => call.method === "spq_getBlock");
    if (blocksDown && readsBlocks) {
      throw new TypeError("Failed to fetch");
    }
    if (readsBlocks) {
      node.blockReads += 1;
      node.blockReadsInFlight += 1;
      node.mostBlockReadsInFlight = Math.max(node.mostBlockReadsInFlight, node.blockReadsInFlight);
      // Slow enough for a second read to be asked for while this one runs.
      await new Promise((resolve) => setTimeout(resolve, blockReadMs));
      node.blockReadsInFlight -= 1;
    }
    node.statusReads += calls.filter((call) => call.method === "spq_getTransactionStatus").length;
    if (calls.some((call) => call.method === "spq_getAccount")) {
      node.accountReads += 1;
      if (node.accountsDown) throw new TypeError("Failed to fetch");
    }
    const answers = calls.map((call) =>
      (blockItemsFail && call.method === "spq_getBlock") ||
      (delayedStatus === "fails" && call.method === "spq_getTransactionStatus") ||
      (call.method === "spq_getAccount" && failingAccounts.has(String(call.params?.address)))
        ? { jsonrpc: "2.0", id: call.id, error: { code: -32603, message: "Internal error" } }
        : { jsonrpc: "2.0", id: call.id, result: answer(call.method, call.params) },
    );
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
  return { node, fetchImpl };
}

function answer(method: string, params: Record<string, unknown> | undefined): unknown {
  switch (method) {
    case "spq_getNetwork":
      return {
        api_version: "0.2.0",
        chain_id: "SNL1_DEVNET",
        genesis_hash: "0x" + "11".repeat(32),
        unsafe_schemes: unsafeSchemes,
        tx_versions: txVersions,
        block_interval_seconds: "60",
        max_future_timestamp_seconds: "60",
        funded_accounts: fundedAccounts,
        node_commit: null,
        fee_params: FEE_PARAMS,
      };
    case "spq_getHead":
      return { hash: headHash, height: String(chainHead), timestamp: String(Math.floor(Date.now() / 1_000)) };
    case "spq_getAccount": {
      const levels = followedTowers.map(address => alerts[address]?.level ?? 0);
      return {
        head: { hash: headHash, height: String(chainHead) },
        address: params?.address,
        exists: accountExists,
        balance: accountBalance,
        ...accountActivity,
        alert: alerts[String(params?.address)] ?? null,
        ...(params?.include_watcher_delay_level
          ? { watcher_delay_level: Math.max(0, ...levels), watcher_alert_levels: levels }
          : {}),
        policy_state: {
          pending_change: pendingChange,
          history_watchers: [],
          in_force: {
            ...policy,
            ...(keysInForce[String(params?.address)] === undefined
              ? {}
              : { keys: keysInForce[String(params?.address)]!.map((public_key) => [{ scheme: schemeInForce, public_key }, backupInForce]) }),
            transfer_triplets: [
              { ...row, owner_threshold: transferOwnerThresholds[String(params?.address)] ?? row.owner_threshold },
            ],
            watchers: followedTowers, threshold_as_watcher: towers.has(String(params?.address)) ? 1 : null },
        },
      };
    }
    case "spq_getTransactionStatus":
      return delayedAt !== undefined && delayedStatus === "included" && params?.hash === delayedHash
        ? { head: { hash: headHash, height: String(chainHead) }, inclusion: { hash: blockHash(delayedAt), height: String(delayedAt), position: 0, depth: String(chainHead - delayedAt + 1) }, delayed: { release_at: "1000", release_block: { height: String(releaseHeight ?? chainHead), hash: blockHash(releaseHeight ?? chainHead), depth: "1" }, outcome: "released", reason: null } }
        : { head: { hash: headHash, height: String(chainHead) }, inclusion: null };
    case "spq_getBlock": {
      // A height is asked for as its decimal string; a number is no block id.
      const blockId = params?.block_id;
      const height = typeof blockId === "string" && /^(0|[1-9][0-9]*)$/.test(blockId) ? Number(blockId) : undefined;
      // Unless asked for, no blocks: the chain panel stays empty, which most flows do not look at.
      return servesBlocks && height !== undefined && height <= chainHead && !missingHeights.has(height)
        ? fakeBlock(height)
        : null;
    }
    default:
      throw new Error(`the fake node has no ${method}`);
  }
}

/** Store two accounts whose addresses the byte-pattern worker can reproduce. */
function storeBrowserAccounts() {
  const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
  const accounts = ["0a", "0b"].map((byte, index) => ({
    label: `My account ${index + 1}`, scheme: "SLH-BLAKE2s-128s", seed: "0x" + byte.repeat(48),
    address: "0x" + byte.repeat(32), createdAt: index + 1,
  }));
  window.localStorage.setItem(`${network}:own-accounts`, JSON.stringify(accounts));
  vi.stubGlobal("Worker", BytesKeysWorker);
  return [accounts[0]!.address, accounts[1]!.address] as const;
}

function switchAccount(address: string) {
  fireEvent.click(screen.getByRole("button", { name: "Switch account" }));
  fireEvent.click(within(screen.getByRole("menu")).getByTitle(address));
}

describe("WalletApp", () => {
  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    vi.stubGlobal("Worker", SilentWorker);
    vi.stubEnv("NEXT_PUBLIC_SPQ_FAUCET_URL", "");
    window.localStorage.clear();
    txVersions = [1];
    unsafeSchemes = [];
    backupInForce = null;
    seedSchemesLoaded = [];
    servesBlocks = false;
    blocksDown = false;
    blockReadMs = 0;
    chainHead = 10;
    otherParent = undefined;
    blockItemsFail = false;
    accountBalance = "250000";
    accountActivity = { nonce: "0", waiting_fees: "0" };
    delayedAt = undefined;
    // Ordinary extensions keep the head's hash when it becomes a parent.
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    delayedStatus = "included";
    extraReleases = 0;
    crowdAt = undefined;
    crowdReleases = 0;
    releaseHeight = undefined;
    missingHeights = new Set();
    towers = new Set();
    keysInForce = {};
    transferOwnerThresholds = {};
    schemeInForce = "slh_blake2s_128s";
    pendingChange = null;
    followedTowers = [];
    alerts = {};
    failingAccounts = new Set();
    signRequests = [];
    fundedIndexesLoaded = [];
    fundedAccounts = "2";
    accountExists = true;
  });
  afterEach(() => {
    cleanup();
    history.replaceState(null, "", location.pathname);
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("offers no theme action in the static page before the browser reads preferences", () => {
    const html = renderToString(<WalletApp />);
    expect(html).not.toMatch(/Switch to (light|dark) mode/);
  });

  it("follows the device, remembers a one-click override and resumes following on the return click", async () => {
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    const media = Object.assign(new EventTarget(), { matches: true });
    vi.stubGlobal("matchMedia", () => media);
    const { unmount } = render(<WalletApp />);
    const light = () => screen.getByRole("button", { name: "Switch to light mode" });
    const dark = () => screen.getByRole("button", { name: "Switch to dark mode" });
    expect(document.documentElement.dataset.theme).toBeUndefined();
    fireEvent.click(light());
    expect(document.documentElement.dataset.theme).toBe("light");
    unmount();
    render(<WalletApp />);
    expect(document.documentElement.dataset.theme).toBe("light");
    fireEvent.click(dark());
    expect(document.documentElement.dataset.theme).toBeUndefined();
    expect(light()).toBeDefined();
    act(() => {
      media.matches = false;
      media.dispatchEvent(new Event("change"));
    });
    fireEvent.click(dark());
    expect(document.documentElement.dataset.theme).toBe("dark");
    fireEvent.click(light());
    expect(document.documentElement.dataset.theme).toBeUndefined();
  });

  it("opens Send with no balance and Alert without a watcher role only with checks off", async () => {
    const [first] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: first }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    accountBalance = "0";
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    const send = await screen.findByRole("button", { name: "Send" });
    expect(send).toHaveProperty("disabled", true);
    expect(screen.queryByRole("button", { name: "Alert" })).toBeNull();
    fireEvent.click(screen.getByRole("switch", { name: "Checks" }));
    await waitFor(() => expect(send).toHaveProperty("disabled", false));
    expect(screen.getByRole("button", { name: "Alert" })).toHaveProperty("disabled", false);
  });

  it("turns the checks off until the page reloads, with a band that says so", async () => {
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    const band = /^Checks off\. Faults can be signed and submitted/;
    const { unmount } = render(<WalletApp />);
    const checks = screen.getByRole("switch", { name: "Checks", checked: true });
    expect(screen.queryByText(band)).toBeNull();

    fireEvent.click(checks);
    expect(checks.getAttribute("aria-checked")).toBe("false");
    expect(screen.getByText(band)).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
    expect(screen.queryByText(band)).toBeNull();

    expect(checks.getAttribute("aria-checked")).toBe("true");
    // Off, then the page reloads: the checks are on again.
    fireEvent.click(checks);
    unmount();
    render(<WalletApp />);
    expect(screen.queryByText(band)).toBeNull();
  });

  it("shows a failed read of a new watch entry, and reads it again at the next poll", async () => {
    const { node, fetchImpl } = fakeNode();
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    // The first poll reads the network and the head; nothing is watched, so no account.
    await screen.findByRole("button", { name: /Block 10/ });
    expect(node.accountReads).toBe(0);

    fireEvent.click(screen.getByText("Watching", { selector: "summary" }));
    fireEvent.change(screen.getByLabelText("Account to watch"), { target: { value: watchedAddress } });
    fireEvent.click(screen.getByRole("button", { name: "Watch" }));
    await screen.findByText("Cannot read the node: Failed to fetch");
    expect(node.accountReads).toBe(1);

    // The head has not moved, and the next poll reads the account all the same.
    node.accountsDown = false;
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    await screen.findByText("0.00000000000025 STRK");
    expect(node.accountReads).toBe(2);
    expect(screen.queryByText("Cannot read the node: Failed to fetch")).toBeNull();
  });

  it("shows a new head and its balances when the network read fails, and reads the network again at the next poll", async () => {
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${network}:watched`, JSON.stringify([{ address: watchedAddress, label: "" }]));
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await screen.findByText("0.00000000000025 STRK");
    expect(node.networkReads).toBe(1);

    node.networkDown = true;
    chainHead += 1;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    accountBalance = "260000";
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    await screen.findByText("Cannot read the node: Failed to fetch");
    await screen.findByText("Block 11 is unavailable.");
    await screen.findByText("0.00000000000026 STRK");
    expect(node.networkReads).toBe(2);

    // The head has not moved, and the next poll reads the network all the same.
    node.networkDown = false;
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(node.networkReads).toBe(3);
    expect(screen.queryByText("Cannot read the node: Failed to fetch")).toBeNull();
  });

  it("offers creation without demo accounts before and after loading the network", async () => {
    let releaseNetwork = () => {};
    const { fetchImpl } = fakeNode(new Promise<void>((resolve) => (releaseNetwork = resolve)));
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    const panel = within(screen.getByRole("region", { name: "Account" }));
    const create = panel.getByRole("button", { name: "Create an account" });
    expect(create).toHaveProperty("disabled", true);
    expect(panel.queryByRole("button", { name: "Or open an existing account" })).toBeNull();
    releaseNetwork();
    await screen.findByRole("button", { name: /Block 10/ });
    await waitFor(() => expect(create).toHaveProperty("disabled", false));
    expect(panel.queryByRole("button", { name: "Or open an existing account" })).toBeNull();
    fireEvent.click(screen.getByText("Watching", { selector: "summary" }));
    expect(screen.getByLabelText("Account to watch")).toHaveProperty("placeholder", "Account address");
  });

  it("renames only the selected browser account and keeps the name on reload", async () => {
    storeBrowserAccounts();
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    const view = render(<WalletApp />);
    fireEvent.click(await screen.findByRole("button", { name: "Or open an existing account" }));
    fireEvent.click(screen.getAllByRole("menuitemradio")[0]!);
    fireEvent.click(await screen.findByLabelText("Rename account"));
    const input = screen.getByLabelText("Account name");
    const change = (value: string) => fireEvent.change(input, { target: { value } });
    change("   ");
    expect(screen.getByText("Save")).toHaveProperty("disabled", true);
    change("My account 2");
    expect(screen.getByText("Save")).toHaveProperty("disabled", true);
    change("a".repeat(65));
    expect(screen.getByText("Save")).toHaveProperty("disabled", true);
    change(" Account 500 ");
    expect(screen.getByText("Save")).toHaveProperty("disabled", true);
    const key = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:own-accounts`;
    const stored = JSON.parse(localStorage.getItem(key)!);
    stored[1] = { ...stored[1], label: "Daily", renamedAt: Date.now() };
    localStorage.setItem(key, JSON.stringify(stored));
    change("daily");
    fireEvent.click(screen.getByText("Save"));
    await screen.findByText("Another account already uses this name.");
    change("  Travel  ");
    fireEvent.click(screen.getByText("Save"));
    await screen.findByText("Travel");
    view.unmount();
    render(<WalletApp />);
    await screen.findByText("Travel");
    fireEvent.click(screen.getByLabelText("Switch account"));
    expect(screen.getByText("Daily")).toBeTruthy();
  });

  it("shows only browser accounts with their address and marks the active one", async () => {
    const accounts = storeBrowserAccounts();
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    fireEvent.click(await screen.findByRole("button", { name: "Or open an existing account" }));
    const options = () => screen.getAllByRole("menuitemradio");
    expect(options().map((item) => item.title)).toEqual(accounts);
    fireEvent.click(options()[1]!);
    const button = await screen.findByRole("button", { name: "Switch account" });
    expect(screen.queryByRole("menu")).toBeNull();
    expect(screen.getByRole("button", { name: "New account" })).toHaveProperty("disabled", false);
    fireEvent.keyDown(button, { key: "ArrowDown" });
    expect(options().map((item) => item.title)).toEqual(accounts);
    expect(screen.getByRole("menuitemradio", { checked: true })).toBe(options()[1]);
    expect(document.activeElement).toBe(options()[1]);
    fireEvent.keyDown(options()[1]!, { key: "ArrowUp" });
    expect(document.activeElement).toBe(options()[0]);
    fireEvent.keyDown(options()[0]!, { key: "Escape" });
    expect(document.activeElement).toBe(button);
    expect(screen.queryByRole("menu")).toBeNull();
    fireEvent.click(button);
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("menu")).toBeNull();
    expect(await screen.findByTitle(accounts[1])).toHaveProperty("hash", "#account/" + accounts[1]);
    fireEvent.click(screen.getByLabelText("Rename account"));
    fireEvent.click(button);
    fireEvent.click(options()[0]!);
    expect(document.activeElement).toBe(button);
    expect(screen.queryByLabelText("Account name")).toBeNull();
  });

  it("drops a stored choice of the faucet, which the devnet does not offer a person", async () => {
    const choiceKey = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`;
    window.localStorage.setItem(choiceKey, JSON.stringify({ kind: "funded", index: 0 }));
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);

    await screen.findByRole("button", { name: /Block 10/ });
    // Dropped from storage as well, so the next read of the network does not choose it again.
    await vi.waitFor(() => expect(window.localStorage.getItem(choiceKey)).toBeNull());
    await screen.findByText("Start with an account");
    expect(screen.queryByLabelText("Switch account")).toBeNull();
  });

  it.each(["accepted", "unconfirmed"] as const)("holds an %s policy change across reload until a successful status read allows retry", async (kind) => {
    const prefix = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${prefix}:choice`, JSON.stringify({ kind: "funded", index: 503 }));
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const submit = vi.spyOn(NodeApi.prototype, "submitSigned").mockResolvedValue(
      kind === "accepted" ? { kind, hash: delayedHash, where: "pool" } : { kind, hash: delayedHash, reason: "timeout" },
    );
    // An unavailable read leaves setup in flight even if the account still has nonce zero.
    delayedStatus = "fails";
    const app = render(<WalletApp />);
    const policy = await screen.findByRole("button", { name: "Policy" });
    await waitFor(() => expect(policy).toHaveProperty("disabled", false));
    fireEvent.click(policy);
    fireEvent.click(screen.getByRole("button", { name: "Security" }));
    fireEvent.click(screen.getByRole("button", { name: /Use Account 0 preset/ }));
    await screen.findByLabelText("Co-sign transfers");
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    fireEvent.click(await screen.findByRole("button", { name: "Done" }));
    await screen.findByText("Policy change pending");
    await waitFor(() => expect(window.localStorage.getItem(`${prefix}:sent`)).toContain(delayedHash));
    app.unmount();
    const readsBeforeReload = node.statusReads;
    render(<WalletApp />);
    await waitFor(() => expect(node.statusReads).toBeGreaterThan(readsBeforeReload));
    const pending = await screen.findByRole("button", { name: "Policy" });
    expect(pending).toHaveProperty("disabled", true);
    fireEvent.click(pending);
    expect(submit).toHaveBeenCalledTimes(1);
    expect(screen.getByText("Policy change pending")).toBeDefined();
    expect(screen.queryByText(/Submitting again may replace/)).toBeNull();

    // Once a poll confirms no inclusion, an evicted setup can be submitted again.
    delayedStatus = "absent";
    chainHead = 11;
    headHash = "0x" + "23".repeat(32);
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    const retry = await screen.findByRole("button", { name: "Policy" });
    expect(retry).toHaveProperty("disabled", false);
    expect(screen.queryByText(/Submitting again may replace/)).toBeNull();
    expect(submit).toHaveBeenCalledTimes(1);
  });

  it.each([0, 20, undefined])("rebuilds Activity across a reversed payment with a credit of %s", async (credit) => {
    const prefix = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${prefix}:choice`, JSON.stringify({ kind: "funded", index: 502 }));
    vi.stubGlobal("Worker", FundedKeysWorker);
    servesBlocks = true;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    headHash = "0x" + "22".repeat(32);
    const oldHash = headHash;
    if (credit !== undefined) {
      // Block 9 is the last shared balance.
      headHash = blockHash(9);
      chainHead = 9;
      accountBalance = "1000";
    } else {
      // Start on the replaced block 10 without a shared baseline.
      accountBalance = "900";
    }
    render(<WalletApp />);
    if (credit !== undefined) {
      await screen.findByText("0.000000000000001");
      chainHead = 10;
      headHash = oldHash;
      accountBalance = "900";
      await act(() => vi.advanceTimersByTimeAsync(5_000));
    }
    await screen.findByText("0.0000000000000009");
    // Block 11 points to a different block 10. The old payment of 100 never settled.
    headHash = blockHash(11);
    chainHead = 11;
    accountBalance = String(1000 + (credit ?? 0));
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    const activity = within(screen.getByRole("region", { name: "Activity" }));
    expect(activity.queryByText(/^\+(100|120)$/)).toBeNull();
    if (credit === undefined) {
      expect(activity.getByText(/Activity is incomplete/)).toBeDefined();
    } else if (credit === 0) {
      expect(activity.queryByRole("listitem")).toBeNull();
      expect(activity.queryByText(/Activity is incomplete/)).toBeNull();
    } else {
      expect(activity.getByText("+0.00000000000000002 STRK")).toBeDefined();
    }
  });

  it.each([
    "old head", "new head", "ongoing read", "other parent", "shared parent", "late parent",
    "head advances", "account read fails", "missing until next poll", "parent hash only",
  ])("retains Activity on rollback with a missing block (%s)", async (missing) => {
    const prefix = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${prefix}:choice`, JSON.stringify({ kind: "funded", index: 502 }));
    vi.stubGlobal("Worker", FundedKeysWorker);
    servesBlocks = true;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    chainHead = 8;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    accountBalance = "990";
    render(<WalletApp />);
    await screen.findByText("0.00000000000000099");
    const advance = async (height: number, balance: string) => {
      chainHead = height;
      headHash = height === 11 ? "0x" + "22".repeat(32) : "0x" + height.toString(16).padStart(64, "0");
      accountBalance = balance;
      await act(() => vi.advanceTimersByTimeAsync(5_000));
    };
    if (missing === "parent hash only") missingHeights.add(9);
    await advance(9, "1000");
    // The previous head at 11 or the rollback head at 10 is absent from the held window.
    if (missing === "ongoing read") blockReadMs = 6_500;
    else missingHeights.add(missing === "old head" ? 11 : 10);
    if (missing === "other parent") otherParent = "0x" + "55".repeat(32);
    await advance(11, "900");
    missingHeights.clear();
    blockReadMs = 0;
    otherParent = undefined;
    if (missing === "other parent" || missing === "shared parent" || missing === "late parent") {
      // Block 11 is replaced. The new block 10 links it to our last shared read at 9.
      headHash = "0x" + "33".repeat(32);
      accountBalance = "1020";
      if (missing === "late parent") {
        // The shared parent is missing in the first response and arrives in the next round.
        missingHeights.add(10);
        blockReadMs = 1_000;
        await act(() => vi.advanceTimersByTimeAsync(6_500));
        missingHeights.clear();
      } else {
        await act(() => vi.advanceTimersByTimeAsync(5_000));
      }
    } else if (missing === "missing until next poll" || missing === "parent hash only") {
      if (missing === "parent hash only") missingHeights.add(9);
      missingHeights.add(10);
      await advance(10, "1020");
      expect(screen.getByText(/Activity is incomplete/)).toBeDefined();
      missingHeights.delete(10);
      await act(() => vi.advanceTimersByTimeAsync(5_000));
    } else if (missing === "head advances") {
      // The rollback read is still in flight when a poll extends the new branch.
      blockReadMs = 6_500;
      await advance(10, "1020");
      blockReadMs = 0;
      await advance(12, "1020");
    } else if (missing === "account read fails") {
      // Keep the balance from the rollback poll. Its follow-up cannot read it again.
      blockReadMs = 1_000;
      await advance(10, "1020");
      node.accountsDown = true;
    } else {
      await advance(10, "1020");
    }
    await act(() => vi.advanceTimersByTimeAsync(2_000));
    const activity = within(screen.getByRole("region", { name: "Activity" }));
    expect(activity.queryByText(/Activity is incomplete/)).toBeNull();
    expect(activity.getByText("+0.00000000000000001 STRK")).toBeDefined();
    expect(activity.getByText("+0.00000000000000002 STRK")).toBeDefined();
    expect(activity.queryByText("+0.00000000000000012 STRK")).toBeNull();
  });

  it.each(["included", "released", "dropped"])("rechecks an affected %s receipt and resumes tracking it if absent", async (state) => {
    const key = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:sent`;
    headHash = "0x" + "22".repeat(32);
    const originalHead = headHash;
    const inclusion = (height: number) => ({ kind: "included", height, blockHash: blockHash(height), position: 0, depth: 1 });
    const receipt = state === "included" ? inclusion(10) : {
      ...inclusion(4),
      delayed: { state, releaseAt: 1000, blockHeight: 10, reason: state === "dropped" ? "canceled" : undefined },
    };
    const transfer = {
      kind: "transfer", hash: delayedHash, fromLabel: "Account 503", from: sender, nonce: 3,
      transfers: [{ to: watchedAddress, amount: "700" }], amount: "700", gas: 60_000,
      maxFee: "120000", sentAt: 100, signingMs: 25, answer: { kind: "accepted", hash: delayedHash, where: "pool" },
    };
    const earlier = { ...transfer, hash: "0x" + "77".repeat(32), status: inclusion(3), sentAt: 50 };
    const log = [{ ...transfer, status: receipt }];
    if (state !== "included") log.push(earlier);
    window.localStorage.setItem(key, JSON.stringify(log));
    const stored = () => JSON.parse(window.localStorage.getItem(key)!)[0].status;
    servesBlocks = true;
    const { node, fetchImpl } = fakeNode();
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await waitFor(() => expect(node.blockReads).toBe(1));
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(node.statusReads).toBe(0);

    // Replace block 10, or roll back to its parent without replacing any held block.
    if (state === "dropped") {
      headHash = blockHash(9);
      chainHead = 9;
    } else {
      headHash = "0x" + (10).toString(16).padStart(64, "0");
    }
    // A changed head proves a fork even if the block read fails.
    blocksDown = state === "included";
    delayedStatus = "fails";
    // The poll that notices the fork requests the receipt before the next interval.
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    await waitFor(() => expect(node.statusReads).toBe(1));
    expect(stored()).toEqual(receipt);
    if (state === "included") {
      // A receipt arrives on the new head before we can read its block. When the
      // original head returns, the cached block already matches it.
      delayedAt = 4;
      delayedStatus = "included";
      await act(() => vi.advanceTimersByTimeAsync(5_000));
      expect(stored()).toMatchObject({ kind: "included", delayed: { state: "released", blockHeight: 10 } });
      headHash = originalHead;
    }
    delayedStatus = "absent";
    const failedReads = node.statusReads;
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(stored()).toEqual({ kind: "absent", headHash });
    // With a known common ancestor, the unaffected receipt in block 3 stays closed.
    expect(node.statusReads).toBe(failedReads + 1);

    chainHead += 1;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    delayedAt = 4;
    delayedStatus = "included";
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(stored()).toMatchObject({ kind: "included", height: 4, delayed: { state: "released", blockHeight: chainHead } });
    // Once the release is final again, ordinary head advances no longer trigger reads.
    chainHead += 1;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(node.statusReads).toBe(failedReads + 2);
  });

  it.each([
    { transfers: [{ to: watchedAddress, amount: "700" }, { to: sender, amount: "100" }], amount: "800" },
    { transfers: [], amount: "0" },
  ])("reviews a delayed transfer of $amount and cancels only on confirmation", async ({ transfers, amount }) => {
    accountActivity = { nonce: "1", waiting_fees: "60000" };
    const prefix = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const address = "0x" + (502).toString(16).padStart(64, "0");
    const hash = "0x" + "33".repeat(32);
    const transfer = {
      kind: "transfer", hash, fromLabel: "Account 502", from: address, nonce: 0,
      transfers, amount,
      gas: 60_000, maxFee: "120000", sentAt: 100, signingMs: 25, answer: { kind: "accepted", hash, where: "pool" },
      status: { kind: "included", headHash, height: 4, blockHash: blockHash(4), position: 0, depth: 7,
        delayed: { state: "waiting", releaseAt: 1000 } },
    };
    window.localStorage.setItem(prefix + ":choice", JSON.stringify({ kind: "funded", index: 502 }));
    window.localStorage.setItem(prefix + ":sent", JSON.stringify([transfer]));
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const statuses = vi.spyOn(NodeApi.prototype, "statuses").mockResolvedValue(new Map());
    const submit = vi.spyOn(NodeApi.prototype, "submitSigned").mockResolvedValue({
      kind: "accepted", hash: delayedHash, where: "pool",
    });
    render(<WalletApp />);
    const cancelAll = await screen.findByRole("button", { name: "Cancel all" });
    await waitFor(() => expect(cancelAll).toHaveProperty("disabled", false));
    fireEvent.click(cancelAll);
    const dialog = within(await screen.findByRole("dialog", { name: "Cancel all waiting transfers?" }));
    if (transfers.length === 0) {
      expect(dialog.getByRole("listitem").textContent).toContain("Transfer without recipients · Nonce 0");
    } else {
      expect(dialog.getAllByRole("listitem").map(item => item.querySelector("strong")?.textContent)).toEqual([
        "0.0000000000000007 STRK", "0.0000000000000001 STRK",
      ]);
    }
    expect(dialog.getByText("Cancellation adds no extra delay")).toBeDefined();
    expect(dialog.getByText(/missing from this list or marked Uncertain/)).toBeDefined();
    expect(dialog.getByText(/Your usual transfer rules still apply, including any delay/)).toBeDefined();
    fireEvent.click(dialog.getByRole("button", { name: "Back" }));
    expect(signRequests).toHaveLength(0);
    expect(submit).not.toHaveBeenCalled();
    fireEvent.click(cancelAll);
    fireEvent.click(await screen.findByRole("button", { name: "Sign and cancel all" }));
    await waitFor(() => expect(submit).toHaveBeenCalledExactlyOnceWith("0x01", delayedHash));
    expect(signRequests).toHaveLength(1);
    expect(signRequests[0]).toMatchObject({ request: { action: {
      kind: "changePolicy", tripletIndex: 0, proposedPolicy: {
        keys: [{ slots: [{ schemeType: 2, publicKey: sender }] }],
        changePolicyTriplets: [{ ownerThreshold: 1, guardianRequired: false, delayLevel: 0 }],
      },
    } } });
    expect(cancelAll).toHaveProperty("disabled", true);
    expect(screen.getByText("Cancellation pending")).toBeTruthy();
    expect(screen.getByText("Canceling transfers")).toBeTruthy();

    // The queue still reports a wait after the policy change has canceled it.
    chainHead++;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    accountActivity = { nonce: "2", waiting_fees: "0" };
    const receipt = { kind: "included", headHash, blockHash: blockHash(4), height: 4, position: 0, depth: 8 } as const;
    const waitingStatus = { state: "waiting", releaseAt: 1000, reason: undefined } as const;
    statuses.mockResolvedValue(new Map<string, TxStatus>([
      [hash, { ...receipt, delayed: waitingStatus }],
      [delayedHash, { ...receipt, blockHash: headHash, height: chainHead, depth: 1 }],
    ]));
    await act(() => vi.advanceTimersByTimeAsync(POLL_MS));
    expect(screen.getByText("Cancellation included")).toBeTruthy();
    const canceledRow = within(screen.getByText("Canceled").closest("li")!);
    fireEvent.click(canceledRow.getByRole("button", { name: "Show details" }));
    expect(canceledRow.getByText(/A policy change canceled this transfer/)).toBeTruthy();
    expect(canceledRow.queryByText(/eligible for release/)).toBeNull();
    expect(screen.queryByText("Delayed")).toBeNull();
    expect(screen.queryByText("Awaiting release block")).toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel all" })).toBeNull();

    chainHead++;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    statuses.mockResolvedValue(new Map([[hash, {
      ...receipt, headHash, depth: 9, delayed: { ...waitingStatus, state: "dropped", reason: "canceled", blockHeight: chainHead },
    }]]));
    await act(() => vi.advanceTimersByTimeAsync(POLL_MS));
    expect(statuses).toHaveBeenLastCalledWith([delayedHash, hash]);
    expect(screen.getByText("Dropped")).toBeTruthy();
    expect(screen.queryByText("Canceled")).toBeNull();
  });

  it("links a pending transfer to the explorer without duplicating the review warning", async () => {
    const prefix = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${prefix}:choice`, JSON.stringify({ kind: "funded", index: 503 }));
    const transfer = {
      kind: "transfer", hash: delayedHash, fromLabel: "Account 503", from: "0x" + (503).toString(16).padStart(64, "0"),
      nonce: 0, transfers: [{ to: "0x" + "12".repeat(32), amount: "1" }], amount: "1",
      gas: 60_000, maxFee: "120000", sentAt: 100, signingMs: 25,
      answer: { kind: "accepted", hash: delayedHash, where: "pool" },
    };
    window.localStorage.setItem(`${prefix}:sent`, JSON.stringify([transfer]));
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    delayedStatus = "absent";
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("Transfer pending");
    expect(screen.queryByRole("button", { name: "Cancel all" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Sent" }));
    fireEvent.click(screen.getByRole("button", { name: "Show details" }));
    expect(screen.queryByText(/Submitting again may replace/)).toBeNull();
    vi.stubGlobal("scrollTo", vi.fn());
    fireEvent.click(screen.getByRole("link", { name: "View transaction" }));
    await screen.findByRole("region", { name: "Chain" });
    expect(screen.getByRole("button", { name: "Transaction" })).toHaveProperty("ariaPressed", "true");
    expect(screen.queryByRole("region", { name: "Activity" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Back to wallet" }));
    expect(screen.getByRole("button", { name: "Sent", pressed: true })).toBeDefined();
    expect(screen.getByRole("button", { name: "Hide details" })).toBeDefined();
  });

  it("offers Send and Policy immediately to a fresh odd account", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 503 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    const send = await screen.findByRole("button", { name: "Send" });
    await waitFor(() => expect(send).toHaveProperty("disabled", false));
    expect(screen.getByRole("button", { name: "Policy" })).toHaveProperty("disabled", false);
    expect(screen.queryByText("Set up guardian")).toBeNull();
  });

  it("names a funded watchtower in the change that waits before Policy opens", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 502 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const now = Math.floor(Date.now() / 1_000);
    pendingChange = {
      triplet_index: 0,
      stop_actions: true,
      proposed_policy: { ...policy, watchers: ["0x" + (504).toString(16).padStart(64, "0")] },
      requested_at: String(now),
      own_due_at: String(now + 600),
      expected_activation_at: String(now + 600),
    };
    render(<WalletApp />);
    const note = await screen.findByText((_, element) => element?.tagName === "P" && /^Pending change/.test(element.textContent ?? ""));
    await waitFor(() => expect(note.textContent).toContain("Watchers · Account 504"));
    expect(within(note).getByRole("link", { name: "Account 504" }).getAttribute("href"))
      .toBe("#account/0x" + (504).toString(16).padStart(64, "0"));
  });

  it("drops a review of one account's change when another account becomes the active one", async () => {
    const [first, second] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: first }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    const policyButton = async () => {
      const policyButton = (await screen.findByRole("button", { name: "Policy" })) as HTMLButtonElement;
      await waitFor(() => expect(policyButton.disabled).toBe(false));
      return policyButton;
    };
    // Both accounts read once, so neither is missing its state when the other becomes active.
    await policyButton();
    switchAccount(second);
    await policyButton();
    switchAccount(first);
    fireEvent.click(await policyButton());
    fireEvent.click(await screen.findByRole("button", { name: /Policy changes/ }));
    fireEvent.click(screen.getByRole("button", { name: /Edit Policy changes rule 1/ }));
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "1" } });
    fireEvent.click(screen.getByRole("button", { name: "Save rule" }));
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    await screen.findByRole("button", { name: "Confirm" });
    switchAccount(second);
    await within(screen.getByRole("region", { name: "Account" })).findByTitle(second);
    // The second account must not inherit the first account's review.
    await waitFor(() => expect(screen.queryByRole("button", { name: "Confirm" })).toBeNull());
  });

  it("shows each active watcher and the maximum delay without requesting watcher accounts", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 502 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    const fetchSpy = vi.fn(fetchImpl);
    vi.stubGlobal("fetch", fetchSpy);
    const tower = "0x" + "77".repeat(32);
    const other = "0x" + "88".repeat(32);
    followedTowers = ["0x" + "66".repeat(32), tower, other];
    alerts = { [tower]: { level: 4, level_set_at: "1000" }, [other]: { level: 3, level_set_at: "1001" } };
    render(<WalletApp />);
    await screen.findByText("0.00000000000025");
    const note = await screen.findByText(/Transfers and policy changes wait at least 6 h/);
    expect(note.textContent).toContain("Level 4 · 6 h");
    expect(note.textContent).toContain("Level 3 · 2 h");
    expect(within(note).getAllByRole("link").map(link => link.getAttribute("href"))).toEqual([
      `#account/${tower}`, `#account/${other}`,
    ]);
    const requests = fetchSpy.mock.calls.flatMap(([, init]) => [JSON.parse(String(init?.body))].flat());
    expect(requests.filter(call => call.method === "spq_getAccount").map(call => call.params)).toEqual([
      { address: "0x" + (502).toString(16).padStart(64, "0"), include_watcher_delay_level: true },
    ]);
  });

  it("keeps showing the last watcher alert when the active account read fails", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 502 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const tower = "0x" + "77".repeat(32);
    followedTowers = [tower];
    const now = Math.floor(Date.now() / 1_000);
    alerts = { [tower]: { level: 3, level_set_at: String(now) } };
    render(<WalletApp />);
    // An unsuccessful poll must keep the alert with the last good sender state.
    await screen.findByText("0.00000000000025");
    const nextHead = async (height: number) => {
      chainHead = height;
      headHash = "0x" + height.toString(16).padStart(64, "0");
      await act(() => vi.advanceTimersByTimeAsync(5_000));
      await screen.findByRole("button", { name: new RegExp(`Block ${height}`) });
    };
    await nextHead(11);
    await screen.findByText(/Level 3 · 2 h/);
    failingAccounts = new Set(["0x" + (502).toString(16).padStart(64, "0")]);
    const reads = node.accountReads;
    await nextHead(12);
    await waitFor(() => expect(node.accountReads).toBeGreaterThan(reads));
    // A failed read is no news that the alert ended.
    expect(screen.getByText(/Level 3 · 2 h/)).toBeTruthy();
  });

  it("drops a review of one watchtower's alert when another account becomes the active one", async () => {
    const [first, second] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: first }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    towers = new Set([first, second]);
    render(<WalletApp />);
    const alertButton = async () => {
      const alert = (await screen.findByRole("button", { name: "Alert" })) as HTMLButtonElement;
      await waitFor(() => expect(alert.disabled).toBe(false));
      return alert;
    };
    // Both watchtowers read once, so neither is missing its state when the other becomes active.
    await alertButton();
    switchAccount(second);
    await alertButton();
    switchAccount(first);
    fireEvent.click(await alertButton());
    fireEvent.click(await screen.findByRole("button", { name: "Review" }));
    await screen.findByRole("button", { name: "Confirm" });
    switchAccount(second);
    await within(screen.getByRole("region", { name: "Account" })).findByTitle(second);
    // The second account must not inherit the first account's alert review.
    await waitFor(() => expect(screen.queryByRole("button", { name: "Confirm" })).toBeNull());
  });

  it("asks for a new review of an alert once the unsafe schemes changed", async () => {
    const [tower] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: tower }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    towers = new Set([tower]);
    render(<WalletApp />);
    const alertButton = await screen.findByRole("button", { name: "Alert" });
    await waitFor(() => expect(alertButton).toHaveProperty("disabled", false));
    fireEvent.click(alertButton);
    fireEvent.click(await screen.findByRole("button", { name: "Review" }));
    const confirmButton = await screen.findByRole("button", { name: "Confirm" });
    unsafeSchemes = ["slh_blake2s_128s"];
    fireEvent.click(confirmButton);
    expect(await screen.findByText("The network’s unsafe signature schemes changed. Start a new review.")).toBeTruthy();
    expect(signRequests).toEqual([]);
  });

  it("does not show a guardian based on the stored account index", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 503 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);

    await screen.findByText("Account 503");
    expect(screen.queryByText(/Guardian: Account 0/)).toBeNull();
    expect(screen.getByTitle("0x" + (503).toString(16).padStart(64, "0"))).toBeDefined();
  });

  it("signs for a recovered account with its recovery key once the policy in force names it, and not before", async () => {
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const recovered = "0x" + (503).toString(16).padStart(64, "0");
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "funded", index: 503 }));
    window.localStorage.setItem(
      `${network}:replacement-keys`,
      JSON.stringify([{ address: recovered, scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0e".repeat(48), createdAt: 1 }]),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await screen.findByText("Account 503");
    expect(screen.queryByText(/Guardian: Account 0/)).toBeNull();
    // The recovery has not come into force: the account's policy names neither key the wallet holds.
    await waitFor(() => expect(node.accountReads).toBeGreaterThan(0));
    expect(screen.queryByText("A replacement, made in this browser")).toBeNull();

    keysInForce = { [recovered]: [RECOVERY_PUBLIC_KEY] };
    // The wallet reads accounts again on a new head.
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(await screen.findByText("A replacement, made in this browser")).toBeTruthy();
    expect(screen.getByTitle(recovered)).toHaveProperty("hash", "#account/" + recovered);
  });

  it("signs for an account made in this browser with its replacement key once the policy in force names it", async () => {
    vi.stubGlobal("Worker", BytesKeysWorker);
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const mine = "0x" + "0a".repeat(32);
    window.localStorage.setItem(
      `${network}:own-accounts`,
      JSON.stringify([{ label: "My account 1", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0a".repeat(48), address: mine, createdAt: 1 }]),
    );
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address: mine }));
    window.localStorage.setItem(
      `${network}:replacement-keys`,
      JSON.stringify([{ address: mine, scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0b".repeat(48), createdAt: 2 }]),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const { container } = render(<WalletApp />);
    await waitFor(() => expect(container.querySelector(".account-name")?.textContent).toBe("My account 1"));
    // The rotation has not come into force: the account's policy names neither key the wallet holds.
    await waitFor(() => expect(node.accountReads).toBeGreaterThan(0));
    expect(screen.queryByText("A replacement, made in this browser")).toBeNull();

    keysInForce = { [mine]: ["0x" + "0b".repeat(32)] };
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(await screen.findByText("A replacement, made in this browser")).toBeTruthy();
  });

  it("signs with the account's own key and a key added in this browser once the policy in force names both", async () => {
    vi.stubGlobal("Worker", BytesKeysWorker);
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const mine = "0x" + "0a".repeat(32);
    window.localStorage.setItem(
      `${network}:own-accounts`,
      JSON.stringify([{ label: "My account 1", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0a".repeat(48), address: mine, createdAt: 1 }]),
    );
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address: mine }));
    window.localStorage.setItem(
      `${network}:replacement-keys`,
      JSON.stringify([{ address: mine, scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0b".repeat(48), createdAt: 2 }]),
    );
    // The change that adds the key is not in force yet: the policy names the account's own key and
    // one this browser does not hold.
    keysInForce = { [mine]: [mine, "0x" + "0d".repeat(32)] };
    transferOwnerThresholds = { [mine]: 2 };
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    const send = await screen.findByRole("button", { name: "Send" });
    await waitFor(() => expect(send).toHaveProperty("disabled", false));
    fireEvent.click(send);
    fireEvent.change(screen.getByLabelText("To"), { target: { value: "0x" + "0c".repeat(32) } });
    fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0.000000000000000001" } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText("This rule needs 2 owner keys. This wallet holds 1 of the account’s keys.")).toBeTruthy();
    expect(screen.queryByText("Owner keys")).toBeNull();

    keysInForce = { [mine]: [mine, "0x" + "0b".repeat(32)] };
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(await screen.findByText("2 in this browser")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Sign with 2 keys" }));
    // The account's own key still signs first, for its own account: no replacement stands in for it.
    expect(screen.queryByText("A replacement, made in this browser")).toBeNull();
    await waitFor(() => expect(signRequests).toHaveLength(1));
    expect(signRequests[0]).toMatchObject({
      signers: {
        owners: [
          { kind: "seed", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0a".repeat(48) },
          { kind: "seed", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0b".repeat(48) },
        ],
        guardians: [],
      },
    });
    expect(signRequests[0]).not.toHaveProperty("request.sender");
  });

  it("signs with the backup of a key once its first scheme is unsafe, and loads no key again while the list stays", async () => {
    const [mine] = storeBrowserAccounts();
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const backup = { address: mine, scheme: "SLH-DSA-SHA2-128s", seed: "0x" + "0b".repeat(48), createdAt: 2 };
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address: mine }));
    window.localStorage.setItem(`${network}:replacement-keys`, JSON.stringify([backup]));
    keysInForce = { [mine]: [mine] };
    backupInForce = { scheme: "slh_dsa_sha2_128s", public_key: "0x" + "0b".repeat(32) };
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const nextHead = async () => {
      chainHead += 1;
      headHash = "0x" + chainHead.toString(16).padStart(64, "0");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
    };
    const { container } = render(<WalletApp />);
    await waitFor(() => expect(container.querySelector(".account-name")?.textContent).toBe("My account 1"));
    await nextHead();
    expect(screen.queryByText("A replacement, made in this browser")).toBeNull();

    // The keys the wallet holds stay, even where storage does not keep them.
    window.localStorage.clear();
    unsafeSchemes = ["slh_blake2s_128s"];
    await nextHead();
    expect(await screen.findByText("A replacement, made in this browser")).toBeTruthy();

    const loadedBefore = [...seedSchemesLoaded];
    await nextHead();
    expect(node.networkReads).toBe(4);
    expect(seedSchemesLoaded).toEqual(loadedBefore);

    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    fireEvent.change(screen.getByLabelText("To"), { target: { value: "0x" + "0c".repeat(32) } });
    fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0.000000000000000001" } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(signRequests).toHaveLength(1));
    expect(signRequests[0]).toMatchObject({
      signers: { owners: [{ kind: "seed", scheme: backup.scheme, seed: backup.seed }], guardians: [] },
    });
  });

  it("names the scheme of a replacement key of another scheme once the policy in force names it", async () => {
    vi.stubGlobal("Worker", BytesKeysWorker);
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const mine = "0x" + "0a".repeat(32);
    window.localStorage.setItem(
      `${network}:own-accounts`,
      JSON.stringify([{ label: "My account 1", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0a".repeat(48), address: mine, createdAt: 1 }]),
    );
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address: mine }));
    window.localStorage.setItem(
      `${network}:replacement-keys`,
      JSON.stringify([{ address: mine, scheme: "SLH-BLAKE2s-128f", seed: "0x" + "0b".repeat(48), createdAt: 2 }]),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await waitFor(() => expect(node.accountReads).toBeGreaterThan(0));
    // Every scheme is offered for new accounts too: the scheme the wallet signs in is its fact's value.
    const signingScheme = () => screen.getByText("Active key scheme").nextElementSibling?.textContent;
    await waitFor(() => expect(signingScheme()).toBe("SLH-BLAKE2s-128s"));

    keysInForce = { [mine]: ["0x" + "0b".repeat(32)] };
    schemeInForce = "slh_blake2s_128f";
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    await screen.findByText("A replacement, made in this browser");
    expect(signingScheme()).toBe("SLH-BLAKE2s-128f");
  });

  it("names who sent a transfer that waited, from the block that includes it, once it is released", async () => {
    const account502 = "0x" + (502).toString(16).padStart(64, "0");
    window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`, JSON.stringify({ kind: "funded", index: 502 }));
    vi.stubGlobal("Worker", FundedKeysWorker);
    servesBlocks = true;
    delayedAt = 4;
    releaseRecipient = account502;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await screen.findByText("0.00000000000025");

    // Block 11 releases the transfer block 4 included: the account gains its 700.
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    accountBalance = "250700";
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    const row = await screen.findByText("Received from");
    const item = row.closest("li") as HTMLElement;
    await within(item).findByTitle(sender);
    expect(within(item).getByText("block 11").getAttribute("href")).toBe("#block/11");
    fireEvent.click(within(item).getByRole("button", { name: "Show details" }));
    expect(within(item).getByText("Released in block")).toBeDefined();
    expect(within(item).getByRole("link", { name: /^4 · position 0/ })).toBeDefined();
    expect(within(item).queryByText(/may have been replaced/)).toBeNull();
  });

  for (const [status, readsAtNextHead, note] of [
    // A transaction the node says no block includes, as after a restart: given up after one read.
    ["absent", 1, "No transfer to this account was found in its block: it may have been replaced since."],
    // A failed read: asked again once per head, not in a loop.
    ["fails", 2, "Reading the block for who sent it…"],
  ] as const) {
    it(`asks for a released transaction whose status read ${status === "fails" ? "fails" : "is not included"} at most once per head`, async () => {
      const account502 = "0x" + (502).toString(16).padStart(64, "0");
      window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`, JSON.stringify({ kind: "funded", index: 502 }));
      vi.stubGlobal("Worker", FundedKeysWorker);
      servesBlocks = true;
      delayedAt = 4;
      delayedStatus = status;
      releaseRecipient = account502;
      const { node, fetchImpl } = fakeNode();
      node.accountsDown = false;
      vi.stubGlobal("fetch", fetchImpl);
      render(<WalletApp />);
      await screen.findByText("0.00000000000025");

      chainHead = 11;
      headHash = "0x" + chainHead.toString(16).padStart(64, "0");
      accountBalance = "250700";
      await act(() => vi.advanceTimersByTimeAsync(5_000));
      await waitFor(() => expect(node.statusReads).toBe(1));
      // Polls at the same head ask no more; this fixed wait shows that nothing more happens.
      await act(() => vi.advanceTimersByTimeAsync(15_000));
      expect(node.statusReads).toBe(1);
      const item = (await screen.findAllByText("+0.0000000000000007 STRK")).map((element) => element.closest("li")).find(Boolean) as HTMLElement;
      expect(within(item).getByText("Received")).toBeDefined();
      fireEvent.click(within(item).getByRole("button", { name: "Show details" }));
      expect(within(item).getByText(note)).toBeDefined();

      chainHead = 12;
      headHash = "0x" + "24".repeat(32);
      await act(() => vi.advanceTimersByTimeAsync(5_000));
      await waitFor(() => expect(node.statusReads).toBe(readsAtNextHead));
      // And no more after it; again a fixed wait to show nothing happens.
      await act(() => vi.advanceTimersByTimeAsync(15_000));
      expect(node.statusReads).toBe(readsAtNextHead);
    });
  }

  /** Account 502 of this browser, before block 11 releases `delayedHash` to it. */
  async function renderBeforeRelease() {
    window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`, JSON.stringify({ kind: "funded", index: 502 }));
    vi.stubGlobal("Worker", FundedKeysWorker);
    servesBlocks = true;
    delayedAt = 4;
    releaseRecipient = "0x" + (502).toString(16).padStart(64, "0");
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    await screen.findByText("0.00000000000025");
    return node;
  }

  function releaseAtBlock11() {
    chainHead = 11;
    headHash = "0x" + chainHead.toString(16).padStart(64, "0");
    accountBalance = "250700";
  }

  it("follows at most RELEASED_LOOKUPS released transactions, newest change first", async () => {
    extraReleases = 60;
    const node = await renderBeforeRelease();
    releaseAtBlock11();
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    const item = (await screen.findAllByText("+0.0000000000000007 STRK")).map((element) => element.closest("li")).find(Boolean) as HTMLElement;
    await within(item).findByText("Received from");
    // The first 50 of the 61, among them the one that paid this account; the rest given up.
    expect(node.statusReads).toBe(50);
    // At the next head, the ones the node gave no height for are given up, not read again.
    chainHead = 12;
    headHash = "0x" + "24".repeat(32);
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(node.statusReads).toBe(50);
  });

  it("opens Policy once the account and the network are read", async () => {
    await renderBeforeRelease();
    const policyButton = (await screen.findByRole("button", { name: "Policy" })) as HTMLButtonElement;
    await waitFor(() => expect(policyButton.disabled).toBe(false));
  });

  it("keeps a sender it read when newer releases fill RELEASED_LOOKUPS", async () => {
    releaseHeight = 11;
    await renderBeforeRelease();
    releaseAtBlock11();
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    const item = () => (screen.getAllByText("+0.0000000000000007 STRK").map((element) => element.closest("li")).find(Boolean) as HTMLElement);
    await waitFor(() => expect(within(item()).getByText("Received from")).toBeDefined());
    // A newer received change whose block lists 60 releases: the one of block 11 falls past the cap.
    crowdAt = 12;
    crowdReleases = 60;
    chainHead = 12;
    headHash = "0x" + (12).toString(16).padStart(64, "0");
    accountBalance = "250800";
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    await screen.findAllByText("+0.0000000000000001 STRK");
    // Polls after it; a fixed wait to show the sender stays.
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(within(item()).getByText("Received from")).toBeDefined();
  });

  it("reads a wanted block the node does not have once per poll, not back to back", async () => {
    // The block that includes the released transaction is not there to read.
    missingHeights = new Set([4]);
    const node = await renderBeforeRelease();
    releaseAtBlock11();
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    await waitFor(() => expect(node.statusReads).toBe(1));
    const readsBefore = node.blockReads;
    // Twelve polls at the same head, 5 s apart; a fixed wait to show how many reads happen.
    await act(() => vi.advanceTimersByTimeAsync(60_000));
    // One read per poll, and one when the release's block was asked for: no read that stores
    // no block starts another.
    expect(node.blockReads - readsBefore).toBeLessThanOrEqual(13);
  });

  it("keeps the stored account once the network read lands", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 504 }),
    );
    vi.stubGlobal("Worker", FundedKeysWorker);
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);

    await screen.findByText("Account 504");
    expect(screen.queryByLabelText("Switch account")).toBeNull();
    expect(screen.getByRole("button", { name: "New account" })).toHaveProperty("disabled", false);
  });

  it("says why a funded account could not be watched, and keeps what was typed", async () => {
    vi.stubGlobal("Worker", BrokenWorker);
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    await screen.findByRole("button", { name: /Block 10/ });

    fireEvent.click(screen.getByText("Watching", { selector: "summary" }));
    const input = screen.getByLabelText("Account to watch");
    fireEvent.change(input, { target: { value: "503" } });
    fireEvent.click(screen.getByRole("button", { name: "Watch" }));
    await screen.findByText("Could not derive account 503: the signer did not load: the wasm did not load");
    expect(input).toHaveProperty("value", "503");
  });

  it("inspects demo account numbers and custom addresses without switching or watching accounts", async () => {
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    vi.stubGlobal("Worker", FundedKeysWorker);
    render(<WalletApp />);
    fireEvent.click(await screen.findByRole("button", { name: /Block 10/ }));
    const explorer = within(screen.getByRole("region", { name: "Chain" }));
    fireEvent.click(explorer.getByRole("button", { name: "Account" }));
    const search = (value: string) => {
      fireEvent.change(explorer.getByRole("textbox"), { target: { value } });
      fireEvent.click(explorer.getByRole("button", { name: "Find account" }));
    };
    search("#512");
    await explorer.findByText("Enter a full account address.");
    expect(node.accountReads).toBe(0);
    search("#511");
    await explorer.findByText("0x" + (511).toString(16).padStart(64, "0"));
    search(watchedAddress);
    await explorer.findByText(watchedAddress);
    expect(node.accountReads).toBe(2);
    expect(screen.queryByRole("navigation", { name: "Recent blocks" })).toBeNull();
    fireEvent.change(explorer.getByRole("textbox"), { target: { value: "503" } });
    fireEvent.click(screen.getByRole("button", { name: "Wallet" }));
    expect(screen.queryByRole("region", { name: "Chain" })).toBeNull();
    expect(screen.getByText("Start with an account")).toBeDefined();
    expect(screen.queryByLabelText("Switch account")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Explorer" }));
    expect(explorer.getByRole("textbox")).toHaveProperty("value", "503");
    expect(explorer.getByRole("button", { name: "Account", pressed: true })).toBeDefined();
    await explorer.findByText(watchedAddress);
    vi.stubGlobal("scrollTo", vi.fn());
    vi.stubGlobal("scrollY", 240);
    fireEvent.scroll(window);
    fireEvent.click(screen.getByRole("button", { name: /Block 10/ }));
    expect(window.scrollTo).toHaveBeenCalledWith({ top: 0 });
    expect(explorer.getByRole("navigation", { name: "Recent blocks" })).toBeDefined();
    expect(explorer.getByRole("heading", { name: "Block 10" })).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Wallet" }));
    const watching = within(screen.getByRole("region", { name: "Watching" }));
    expect(watching.getByText("0").closest("summary")).toBeTruthy();
  });

  it("looks up the same exact block again after returning to the wallet", async () => {
    const hash = "0x" + "fe".repeat(32);
    const address = "#block/" + hash;
    const lookup = vi.spyOn(NodeApi.prototype, "blockByHash").mockResolvedValue(undefined);
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    history.replaceState(null, "", address);
    render(<WalletApp />);
    await screen.findByText("No block found for this hash.");
    expect(lookup).toHaveBeenCalledWith(hash);
    fireEvent.click(screen.getByRole("button", { name: "Wallet" }));
    history.pushState(null, "", address);
    fireEvent(window, new HashChangeEvent("hashchange"));
    await screen.findByText("No block found for this hash.");
    expect(lookup).toHaveBeenCalledTimes(2);
  });

  it("opens the chain panel from the status strip, at the head block", async () => {
    servesBlocks = true;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    const strip = await screen.findByRole("button", { name: /Block 10/ });
    expect(screen.getByRole("button", { name: "Wallet", pressed: true })).toBeDefined();
    fireEvent.click(strip);
    expect(screen.getByRole("button", { name: "Explorer", pressed: true })).toBeDefined();

    const chain = screen.getByRole("region", { name: "Chain" });
    expect(await within(chain).findByRole("button", { name: "Block 10, 1 transaction", pressed: true })).toBeDefined();
    fireEvent.click(within(chain).getByRole("button", { name: "Network stats" }));
    expect(within(chain).getByText(/1 transaction over/)).toBeDefined();
    expect(within(chain).getByText("Most transactions")).toBeDefined();
    expect(within(chain).getByText("Average block time").nextElementSibling?.textContent).toBe("60.0 s");
    fireEvent.click(within(chain).getByRole("button", { name: "Block details" }));
    expect(within(chain).getByText("0.0000000000025 STRK")).toBeDefined();
    fireEvent.click(within(chain).getByRole("button", { name: /Transactions 1/ }));
    fireEvent.click(within(chain).getByText("0.0000000000025 STRK").closest(".transaction")!.querySelector("button[aria-expanded]")!);
    expect(within(chain).getByRole("button", { name: "Copy sender address" })).toBeDefined();
    // Block 9 is one click back.
    fireEvent.click(within(chain).getByRole("button", { name: "Previous block" }));
    expect(within(chain).getByText("This block contains only its reward. No transactions.")).toBeDefined();
  });

  it("opens guardian approval directly while backup stays closed and the devnet warning stays visible", async () => {
    const [address] = storeBrowserAccounts();
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address }));
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
    const approve = await screen.findByRole("button", { name: "Approve as guardian" });
    expect(approve.closest("details")).toBeNull();
    const backup = screen.getByText("Account backup").closest("details");
    expect(backup).toHaveProperty("open", false);
    expect(screen.getByText("Devnet only.").closest("details")).toBeNull();
    fireEvent.click(approve);
    const dialog = await screen.findByRole("dialog", { name: "Approve as guardian" });
    expect(within(dialog).getByRole("button", { name: "Open request" })).toHaveProperty("disabled", false);
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(backup).toHaveProperty("open", false);
  });

  it("exports the accounts this browser holds, and imports a file of them into another", async () => {
    vi.stubGlobal("Worker", BytesKeysWorker);
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    const mine = { label: "My account 1", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0a".repeat(48), address: "0x" + "0a".repeat(32), createdAt: 1 };
    const key = { address: mine.address, scheme: "SLH-BLAKE2s-128s", seed: "0x" + "0b".repeat(48), createdAt: 2 };
    window.localStorage.setItem(`${network}:own-accounts`, JSON.stringify([mine]));
    window.localStorage.setItem(`${network}:watched`, JSON.stringify([{ address: watchedAddress, index: 504 }]));
    window.localStorage.setItem(`${network}:replacement-keys`, JSON.stringify([key]));
    const blobs: Blob[] = [];
    vi.stubGlobal("URL", Object.assign(URL, {
      createObjectURL: (blob: Blob) => (blobs.push(blob), "blob:cast"),
      revokeObjectURL: () => {},
    }));
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    const watching = await screen.findByRole("region", { name: "Watching" });
    await within(watching).findByTitle(watchedAddress);
    // Another tab makes an account after this one has read storage: the file has it too.
    const theirs = { ...mine, label: "My account 2", seed: "0x" + "0c".repeat(48), address: "0x" + "0c".repeat(32), createdAt: 3 };
    window.localStorage.setItem(`${network}:own-accounts`, JSON.stringify([mine, theirs]));
    // And keeps a replacement key: the file has it too.
    const theirKey = { ...key, seed: "0x" + "0c".repeat(48), createdAt: key.createdAt + 1 };
    window.localStorage.setItem(`${network}:replacement-keys`, JSON.stringify([key, theirKey]));
    const backup = screen.getByText("Account backup");
    fireEvent.click(backup);
    expect(backup.closest("details")).toHaveProperty("open", true);
    const controls = within(backup.closest("details")!);
    expect(controls.getByText(/Clearing site data deletes your local keys/)).toBeDefined();
    expect(controls.getByText(/Exports contain your account seeds/)).toBeDefined();
    fireEvent.click(controls.getByRole("button", { name: "Export accounts" }));
    const [blob] = blobs;
    const exported = JSON.parse(await blob!.text());
    expect(exported).toEqual({
      ownAccounts: [mine, theirs], watched: [{ address: watchedAddress, index: 504 }], replacementKeys: [key, theirKey],
    });
    const file = { ...exported, ownAccounts: [mine], replacementKeys: [key] };

    // Another browser, which holds none of them, on a node that has not answered the network read yet.
    cleanup();
    window.localStorage.clear();
    let releaseNetwork = () => {};
    vi.stubGlobal("fetch", fakeNode(new Promise<void>((resolve) => (releaseNetwork = resolve))).fetchImpl);
    render(<WalletApp />);
    await screen.findByRole("region", { name: "Watching" });
    fireEvent.click(screen.getByText("Account backup"));
    const input = screen.getByLabelText("Import accounts file") as HTMLInputElement;
    const importButton = screen.getByRole("button", { name: "Import accounts" });
    const sidebar = within(importButton.closest("aside")!);
    const importStatus = sidebar.getByRole("status");
    expect(importStatus.textContent).toBe("");
    expect(importButton).toHaveProperty("disabled", true);
    expect(screen.getByRole("button", { name: "Export accounts" })).toHaveProperty("disabled", true);
    // Import is off until the wallet has read its storage, which waits for the network: what it
    // added would be replaced by that read.
    expect(input.disabled).toBe(true);
    fireEvent.change(input, { target: { files: [new File([JSON.stringify(file)], "accounts.json")] } });
    await waitFor(() => expect(importStatus.textContent).toBe("The wallet is not ready yet."));
    releaseNetwork();
    await waitFor(() => expect(input.disabled).toBe(false));
    const openFile = vi.spyOn(input, "click");
    fireEvent.click(importButton);
    expect(openFile).toHaveBeenCalledTimes(1);
    // A file whose account's seed gives another address is refused whole.
    const forged = { ...file, ownAccounts: [{ ...mine, address: "0x" + "0f".repeat(32) }] };
    fireEvent.change(input, { target: { files: [new File([JSON.stringify(forged)], "accounts.json")] } });
    // Closing the backup controls while the file is checked must not hide the result.
    fireEvent.click(sidebar.getByText("Account backup"));
    await screen.findByText("Not imported: the seed of My account 1 gives another address than its own.");
    expect(importStatus.closest("details")).toBeNull();
    expect(importStatus.textContent).toMatch(/^Not imported:/);
    fireEvent.click(sidebar.getByText("Account backup"));
    expect(window.localStorage.getItem(`${network}:own-accounts`)).toBe("[]");

    // So is one whose replacement key's seed does not load.
    const badKey = { ...file, replacementKeys: [{ ...key, seed: "0x0b0b" }] };
    fireEvent.change(input, { target: { files: [new File([JSON.stringify(badKey)], "accounts.json")] } });
    await screen.findByText("Not imported: the seed is not 48 bytes");
    expect(window.localStorage.getItem(`${network}:replacement-keys`)).toBe("[]");

    fireEvent.change(input, { target: { files: [new File([JSON.stringify(file)], "accounts.json")] } });
    await screen.findByText("Added 1 accounts, 1 watched and 1 replacement keys.");
    await waitFor(() => expect(JSON.parse(window.localStorage.getItem(`${network}:own-accounts`) ?? "null")).toEqual([mine]));
    expect(JSON.parse(window.localStorage.getItem(`${network}:watched`) ?? "null")).toEqual([{ address: watchedAddress, index: 504 }]);
    expect(JSON.parse(window.localStorage.getItem(`${network}:replacement-keys`) ?? "null")).toEqual([key]);

    // Another tab stores an account after this one has read storage: a file account of its seed
    // keeps the stored entry, and one of another seed does not take its label.
    const stored = { ...mine, label: "Alice", seed: "0x" + "0d".repeat(48), address: "0x" + "0d".repeat(32), createdAt: 4 };
    window.localStorage.setItem(`${network}:own-accounts`, JSON.stringify([mine, stored]));
    const clash = { ...mine, label: "Alice", seed: "0x" + "0e".repeat(48), address: "0x" + "0e".repeat(32), createdAt: 5 };
    const both = { ...file, ownAccounts: [{ ...stored, label: "Bob", createdAt: 9 }, clash] };
    fireEvent.change(input, { target: { files: [new File([JSON.stringify(both)], "accounts.json")] } });
    await screen.findByText("Added 1 accounts, 0 watched and 0 replacement keys.");
    await waitFor(() => expect(JSON.parse(window.localStorage.getItem(`${network}:own-accounts`) ?? "null")).toEqual([
      mine, stored, { ...clash, label: "My account 3" },
    ]));

    // The same file again adds nothing, and a key of a held seed keeps its entry, address and all,
    // though the file marks it refused.
    const moved = { ...file, replacementKeys: [{ ...key, address: "0x" + "0f".repeat(32), refused: true }] };
    fireEvent.change(input, { target: { files: [new File([JSON.stringify(moved)], "accounts.json")] } });
    await screen.findByText("Added 0 accounts, 0 watched and 0 replacement keys.");
    expect(JSON.parse(window.localStorage.getItem(`${network}:replacement-keys`) ?? "null")).toEqual([key]);
  });

  it("shows explicitly watched browser accounts, including the active one, across reload", async () => {
    const [first, second] = storeBrowserAccounts();
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    window.localStorage.setItem(`${network}:choice`, JSON.stringify({ kind: "own", address: first }));
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    const { unmount } = render(<WalletApp />);
    await screen.findByTitle(first);
    const watching = within(screen.getByRole("region", { name: "Watching" }));
    fireEvent.click(watching.getByText("Watching", { selector: "summary" }));
    expect(watching.queryByTitle(first)).toBeNull();
    expect(watching.queryByTitle(second)).toBeNull();
    const input = watching.getByLabelText("Account to watch");
    for (const address of [first, second]) {
      fireEvent.change(input, { target: { value: address } });
      fireEvent.click(watching.getByRole("button", { name: "Watch" }));
      expect(await watching.findByTitle(address)).toHaveProperty("hash", "#account/" + address);
    }
    expect(watching.getByText("My account 1")).toBeDefined();
    expect(watching.getByText("My account 2")).toBeDefined();
    expect(watching.getByText("2")).toBeDefined();
    unmount();
    render(<WalletApp />);
    const restored = within(await screen.findByRole("region", { name: "Watching" }));
    expect(restored.getByRole("heading", { name: "Watching", level: 2 }).closest("details")).toBeNull();
    const count = await restored.findByText("2");
    expect(count.closest("summary")).toBeTruthy();
    expect(count.closest("details")).toHaveProperty("open", false);
    fireEvent.click(count);
    expect(count.closest("details")).toHaveProperty("open", true);
    await restored.findByTitle(first);
    fireEvent.click(restored.getByRole("button", { name: "Stop watching My account 1" }));
    expect(restored.queryByTitle(first)).toBeNull();
    expect(restored.getByTitle(second)).toBeDefined();
    fireEvent.click(restored.getByText("Watching", { selector: "summary" }));
    expect(restored.getByText("1").closest("details")).toHaveProperty("open", false);
    const account = within(screen.getByRole("region", { name: "Account" }));
    expect(await account.findByTitle(first)).toHaveProperty("hash", "#account/" + first);
  });

  it("labels a shared demo account watched by its full address", async () => {
    vi.stubGlobal("Worker", FundedKeysWorker);
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    await screen.findByRole("button", { name: /Block 10/ });
    const watching = within(screen.getByRole("region", { name: "Watching" }));
    fireEvent.click(watching.getByText("Watching", { selector: "summary" }));
    const address = "0x" + (511).toString(16).padStart(64, "0");
    fireEvent.change(watching.getByLabelText("Account to watch"), { target: { value: address } });
    fireEvent.click(watching.getByRole("button", { name: "Watch" }));
    await watching.findByText("Account 511");
    expect(watching.getByTitle(address)).toHaveProperty("hash", "#account/" + address);
  });

  it("watches full hex addresses, explains duplicates and rejects shortened display text", async () => {
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    vi.stubGlobal("Worker", FundedKeysWorker);
    render(<WalletApp />);
    await screen.findByRole("button", { name: /Block 10/ });
    const watching = within(screen.getByRole("region", { name: "Watching" }));
    fireEvent.click(watching.getByText("Watching", { selector: "summary" }));
    const input = watching.getByLabelText("Account to watch");
    const add = (value: string) => {
      fireEvent.change(input, { target: { value } });
      fireEvent.keyDown(input, { key: "Enter" });
    };
    add("0xabcd…1234");
    await watching.findByText("Copy the full address using the copy button beside it.");
    expect(input).toHaveProperty("value", "0xabcd…1234");
    add("  " + watchedAddress.slice(2).toUpperCase() + " ");
    await watching.findByTitle(watchedAddress);
    expect(input).toHaveProperty("value", "");
    add(watchedAddress.toUpperCase());
    await watching.findByText("Already watching this account.");
    expect(watching.getAllByRole("button", { name: /^Stop watching/ })).toHaveLength(1);
    expect(input).toHaveProperty("value", watchedAddress.toUpperCase());
    add("#511");
    await watching.findByText("Account 511");
    expect(watching.getByText("2")).toBeDefined();
  });

  it("acts as no account once one whose seed gives another address is chosen", async () => {
    // The signer derives "0xaa…" from the seed, not the address the account is stored under.
    class SeedKeysWorker extends FundedKeysWorker {
      override postMessage(sent?: unknown): void {
        const message = sent as { id: number; op: string; key?: { kind: string } };
        if (message.op !== "loadKey" || message.key?.kind !== "seed") return super.postMessage(sent);
        const value = { address: "0x" + "aa".repeat(32), publicKey: "0x00", scheme: "SLH-BLAKE2s-128s", loadMs: 0 };
        setTimeout(() => (this.onmessage as (event: { data: unknown }) => void)({ data: { id: message.id, ok: true, value } }), 0);
      }
    }
    vi.stubGlobal("Worker", SeedKeysWorker);
    const genesis = "0x" + "11".repeat(32);
    const storedAddress = "0x" + "0d".repeat(32);
    const stored = [{ label: "My account 1", scheme: "SLH-BLAKE2s-128s", seed: "0x" + "09".repeat(48), address: storedAddress, createdAt: 1 }];
    window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${genesis}:own-accounts`, JSON.stringify(stored));
    window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${genesis}:choice`, JSON.stringify({ kind: "funded", index: 504 }));
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    const { container } = render(<WalletApp />);
    const accountName = () => container.querySelector(".account-name")?.textContent;

    await waitFor(() => expect(accountName()).toBe("Account 504"));
    switchAccount(storedAddress);
    // Neither the account chosen nor the one the wallet acted as before.
    await waitFor(() => expect(accountName()).toBe("Loading…"));
    expect(JSON.parse(window.localStorage.getItem(`spq-demo-wallet:SNL1_DEVNET:${genesis}:own-accounts`) ?? "null")).toEqual(stored);
  });

  it("warns when none of the node's transaction versions match the wallet's", async () => {
    txVersions = [2, 3];
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    await screen.findByText(/This node does not accept transaction version 1.*The wallet needs an update/);
  });

  it("shows no update notice when the node accepts the wallet's version among others", async () => {
    txVersions = [0, 1, 2];
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);
    await screen.findByRole("button", { name: /Block 10/ });
    expect(screen.queryByText(/The wallet needs an update/)).toBeNull();
  });

  it("shows a signer failure as the wallet's own, not as a node that does not answer", async () => {
    vi.stubGlobal("Worker", BrokenWorker);
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 504 }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("The signer failed: the signer did not load: the wasm did not load");
    expect(screen.getByRole("button", { name: /Block 10/ })).toBeDefined();
    expect(screen.queryByText("No answer from the node")).toBeNull();
  });

  it("says when blocks cannot be read, though the node answers everything else", async () => {
    blocksDown = true;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("Cannot read blocks: Failed to fetch");
    expect(screen.getByRole("button", { name: /Block 10/ })).toBeDefined();
    blocksDown = false;
    servesBlocks = true;
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(screen.queryByText("Cannot read blocks: Failed to fetch")).toBeNull();
  });

  it("makes a new account's key of the scheme picked", async () => {
    vi.stubGlobal("Worker", FundedKeysFailWorker);
    const network = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}`;
    vi.stubGlobal("fetch", fakeNode().fetchImpl);
    render(<WalletApp />);

    const picker = (await screen.findByLabelText("Signature scheme")) as HTMLSelectElement;
    // The Node section offers the same choice once an account is selected.
    expect(screen.queryByLabelText("Scheme of new accounts")).toBeNull();
    expect([...picker.options].map((option) => option.value)).toEqual([
      "SLH-DSA-SHA2-128s", "SLH-BLAKE2s-128s", "SLH-BLAKE2s-128f", "SLH-DSA-SHA2-128f",
    ]);
    expect(picker.value).toBe("SLH-BLAKE2s-128s");
    fireEvent.change(picker, { target: { value: "SLH-BLAKE2s-128f" } });
    const footer = screen.getByRole("contentinfo");
    expect(screen.getByRole("main").contains(footer)).toBe(false);
    fireEvent.click(within(footer).getByText("Node"));
    expect(within(footer).getByText("New account scheme").nextElementSibling?.textContent).toBe(picker.value);
    fireEvent.click(screen.getByRole("button", { name: "Create an account" }));
    await screen.findByText("My account 1");
    await waitFor(() => expect(JSON.parse(window.localStorage.getItem(`${network}:own-accounts`) ?? "[]")).toMatchObject([
      { label: "My account 1", scheme: "SLH-BLAKE2s-128f" },
    ]));
    // The signer made the key of that scheme: the first seed it loaded is the new account's.
    expect(seedSchemesLoaded[0]).toBe("SLH-BLAKE2s-128f");
    // The pick stays for the next account, and the Node section can change it.
    expect(within(footer).getByText("60 s")).toBeDefined();
    const nextScheme = within(footer).getByLabelText("Scheme of new accounts");
    expect(nextScheme).toHaveProperty("value", "SLH-BLAKE2s-128f");
    fireEvent.change(nextScheme, { target: { value: "SLH-BLAKE2s-128s" } });
    expect(nextScheme).toHaveProperty("value", "SLH-BLAKE2s-128s");
    expect(within(footer).getByText("Active key scheme").nextElementSibling?.textContent).toBe("SLH-BLAKE2s-128f");
  });

  it("clears a signer failure once the signer works again", async () => {
    vi.stubGlobal("Worker", FundedKeysFailWorker);
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "funded", index: 504 }),
    );
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("The signer failed: no funded keys here");
    fireEvent.click(screen.getByRole("button", { name: "New account" }));
    await screen.findByText("My account 1");
    expect(screen.queryByLabelText("Switch account")).toBeNull();
    expect(screen.queryByText("The signer failed: no funded keys here")).toBeNull();
  });

  it("reads blocks one batch at a time, and reads a block picked during a read right after it", async () => {
    servesBlocks = true;
    blockReadMs = 50;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    const strip = await screen.findByRole("button", { name: /Block 10/ });
    fireEvent.click(strip);
    const chain = screen.getByRole("region", { name: "Chain" });
    await within(chain).findByRole("button", { name: /Transactions / });
    // Back to block 1 while reads run: each pick asks for a read, as the poll does.
    for (let step = 0; step < 9; step++) fireEvent.click(within(chain).getByRole("button", { name: "Previous block" }));
    await within(chain).findByRole("heading", { name: "Block 1" });
    await within(chain).findByText("This block contains only its reward. No transactions.");
    expect(node.mostBlockReadsInFlight).toBe(1);
  });

  it("reads a block picked below the window at once, not at the next poll", async () => {
    servesBlocks = true;
    chainHead = 25;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    fireEvent.click(await screen.findByRole("button", { name: /Block 25/ }));
    const chain = screen.getByRole("region", { name: "Chain" });
    await within(chain).findByRole("button", { name: /Transactions / });
    // The window is blocks 6 to 25; block 5 is read only when picked. Time is not advanced to the
    // next poll (5 s), so only the read the pick starts can bring it.
    for (let step = 0; step < 20; step++) fireEvent.click(within(chain).getByRole("button", { name: "Previous block" }));
    await within(chain).findByRole("heading", { name: "Block 5" });
    await within(chain).findByText("This block contains only its reward. No transactions.");
  });

  it("says it is connecting, not that the node is down, before the first answer", async () => {
    let releaseNetwork = () => {};
    const { node, fetchImpl } = fakeNode(new Promise<void>((resolve) => (releaseNetwork = resolve)));
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    expect(screen.getByRole("button", { name: "Connecting to the node…" })).toBeDefined();
    expect(screen.queryByText("No answer from the node")).toBeNull();
    releaseNetwork();
    await screen.findByRole("button", { name: /Block 10/ });
  });

  it("shows a block read that failed for each block as an error, not as blocks the chain lost", async () => {
    blockItemsFail = true;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("Cannot read block 10: Internal error");
    expect(screen.getByRole("button", { name: /Block 10/ })).toBeDefined();
  });

  it("reads accounts without waiting for a slow block read", async () => {
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:watched`,
      JSON.stringify([{ address: watchedAddress, index: undefined }]),
    );
    servesBlocks = true;
    // Far longer than the wait below: only a poll that does not wait on it shows the balance.
    blockReadMs = 4_000;
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);

    await screen.findByText("0.00000000000025 STRK", {}, { timeout: 1_000 });
    expect(node.blockReadsInFlight).toBe(1);
  });

  function renderWallet(networkGate?: Promise<void>) {
    const { node, fetchImpl } = fakeNode(networkGate);
    node.accountsDown = false;
    vi.stubGlobal("fetch", fetchImpl);
    render(<WalletApp />);
  }

  /** Renders the wallet acting as an account made in this browser, until its actions are ready. */
  async function renderWithOwnAccount() {
    const [account] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: account }),
    );
    renderWallet();
    await waitFor(() => expect(screen.getByRole("button", { name: "Policy" })).toHaveProperty("disabled", false));
  }

  describe.each([
    ["an account on the chain", true, ["Use Mint to add tokens from the faucet."], []],
    [
      "an account not on the chain yet",
      false,
      ["No on-chain record yet. Use Mint to add tokens."],
      ["No on-chain record yet."],
    ],
  ])("Mint for %s with no balance", (_account, exists, notesWithMint, notesWithoutMint) => {
    beforeEach(() => {
      accountExists = exists;
      accountBalance = "0";
    });

    it.each([
      ["is offered on a devnet without a faucet service", "2", undefined, 1],
      ["is hidden without demo accounts or a faucet service", null, undefined, 0],
      ["is offered without demo accounts by a faucet service", null, "https://faucet.test/v0", 1],
    ])("%s", async (_name, funded, faucetUrl, numMintButtons) => {
      fundedAccounts = funded;
      if (faucetUrl !== undefined) vi.stubEnv("NEXT_PUBLIC_SPQ_FAUCET_URL", faucetUrl);
      await renderWithOwnAccount();
      expect(screen.queryAllByRole("button", { name: "Mint" })).toHaveLength(numMintButtons);
      const notes = screen.queryAllByText(/No on-chain record|Use Mint/).map((note) => note.textContent);
      expect(notes).toEqual(numMintButtons === 0 ? notesWithoutMint : notesWithMint);
    });
  });

  describe("on a network without demo accounts", () => {
    beforeEach(() => {
      fundedAccounts = null;
      vi.stubGlobal("Worker", FundedKeysWorker);
    });

    function findInExplorer(value: string) {
      fireEvent.click(screen.getByRole("button", { name: "Explorer" }));
      const explorer = within(screen.getByRole("region", { name: "Chain" }));
      fireEvent.click(explorer.getByRole("button", { name: "Account" }));
      fireEvent.change(explorer.getByRole("textbox"), { target: { value } });
      fireEvent.click(explorer.getByRole("button", { name: "Find account" }));
      return explorer;
    }

    it("refuses account numbers in the watch list and the Explorer, and loads no demo key", async () => {
      renderWallet();
      await screen.findByRole("button", { name: /Block 10/ });
      const watching = within(screen.getByRole("region", { name: "Watching" }));
      fireEvent.change(watching.getByLabelText("Account to watch"), { target: { value: "0" } });
      fireEvent.click(watching.getByRole("button", { name: "Watch" }));
      await watching.findByText("Enter an address.");
      await findInExplorer("#0").findByText("Enter an address.");
      expect(fundedIndexesLoaded).toEqual([]);
    });

    it("drops a stored choice of a demo account without loading its key", async () => {
      const choiceKey = `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`;
      window.localStorage.setItem(choiceKey, JSON.stringify({ kind: "funded", index: 503 }));
      renderWallet();
      await screen.findByRole("button", { name: /Block 10/ });
      await waitFor(() => expect(window.localStorage.getItem(choiceKey)).toBeNull());
      await screen.findByText("Start with an account");
      expect(screen.queryByText(/Use Mint/)).toBeNull();
      expect(fundedIndexesLoaded).toEqual([]);
    });

    it("refuses account numbers in Send and loads no demo key", async () => {
      await renderWithOwnAccount();
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
      fireEvent.change(screen.getByLabelText("To"), { target: { value: "0" } });
      fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0.000000000000000001" } });
      fireEvent.click(screen.getByRole("button", { name: "Review" }));
      await screen.findByText("Enter an address.");
      expect(fundedIndexesLoaded).toEqual([]);
    });

    it("refuses account numbers in Policy and loads no demo key", async () => {
      await renderWithOwnAccount();
      fireEvent.click(screen.getByRole("button", { name: "Policy" }));
      fireEvent.click(screen.getByRole("button", { name: "Security" }));
      fireEvent.change(screen.getByLabelText("Guardian address"), { target: { value: "0" } });
      fireEvent.click(screen.getByRole("button", { name: "Use" }));
      await screen.findByText("Enter an address.");
      expect(fundedIndexesLoaded).toEqual([]);
    });

    it("loads no key and does not refuse the number before the network is read", async () => {
      renderWallet(new Promise(() => {}));
      await findInExplorer("0").findByText("The signer is not ready yet.");
      expect(fundedIndexesLoaded).toEqual([]);
    });
  });
});

describe("WalletApp with a faucet service", () => {
  const FAUCET_URL = "https://faucet.test/v0";
  const firstHash = "0x" + "d1".repeat(32);
  const secondHash = "0x" + "d2".repeat(32);
  const queued = { state: "queued", hash: null, nonce: null };
  const sentAs = (hash: string) => ({ state: "sent", hash, nonce: "4" });
  const includedAs = (hash: string) => ({ state: "included", hash, nonce: "4" });
  /** What the faucet answers for any address's payout: a payout, `null`, an error code or nothing. */
  let faucetAnswer: Record<string, unknown> | null | number | "down";
  /** How long the faucet takes to answer about a payout, in milliseconds. */
  let payoutAnswerMs: number;
  /** What the faucet waits for before it answers a request for a payout. */
  let requestGate: Promise<void> | undefined;
  /** The methods the faucet was called with, in order. */
  let faucetCalls: string[];
  /** The hash of the payout the node has in the head block. */
  let includedHash: string | undefined;
  let account: string;
  let otherAccount: string;

  function answerFaucet(method: string) {
    if (method === "faucet_getInfo") {
      return { result: { address: sender, payout: "10000000000000000000", payout_interval_seconds: "86400" } };
    }
    return typeof faucetAnswer === "number"
      ? { error: { code: faucetAnswer, message: "REFUSED" } }
      : { result: faucetAnswer };
  }

  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    window.localStorage.clear();
    chainHead = 10;
    headHash = "0x" + "22".repeat(32);
    accountBalance = "250000";
    accountExists = true;
    fundedAccounts = "2";
    fundedIndexesLoaded = [];
    signRequests = [];
    faucetAnswer = queued;
    payoutAnswerMs = 0;
    requestGate = undefined;
    faucetCalls = [];
    includedHash = undefined;
    [account, otherAccount] = storeBrowserAccounts();
    window.localStorage.setItem(
      `spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:choice`,
      JSON.stringify({ kind: "own", address: account }),
    );
    vi.stubEnv("NEXT_PUBLIC_SPQ_FAUCET_URL", FAUCET_URL);
    const { node, fetchImpl } = fakeNode();
    node.accountsDown = false;
    vi.stubGlobal("fetch", (async (url: string | URL | Request, init?: RequestInit) => {
      const calls = JSON.parse(String(init?.body)) as { id: number; method: string; params?: { hash?: string } }[];
      if (String(url) === FAUCET_URL) {
        faucetCalls.push(...calls.map((call) => call.method));
        if (faucetAnswer === "down") throw new TypeError("Failed to fetch");
        // The faucet answers what holds when it is asked, however late that arrives.
        const answers = JSON.stringify(calls.map(({ id, method }) => ({ jsonrpc: "2.0", id, ...answerFaucet(method) })));
        if (calls.some((call) => call.method === "faucet_getPayout") && payoutAnswerMs > 0) {
          await new Promise((resolve) => setTimeout(resolve, payoutAnswerMs));
        }
        if (calls.some((call) => call.method === "faucet_requestPayout")) await requestGate;
        return new Response(answers);
      }
      if (calls.every((call) => call.method === "spq_getTransactionStatus")) {
        const head = { hash: headHash, height: String(chainHead) };
        const inclusion = { hash: headHash, height: String(chainHead), position: 0, depth: "1" };
        return new Response(JSON.stringify(calls.map(({ id, params }) => ({
          jsonrpc: "2.0", id, result: { head, inclusion: params?.hash === includedHash ? inclusion : null, delayed: null },
        }))));
      }
      return fetchImpl(url, init);
    }) as typeof fetch);
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  async function openMint(): Promise<HTMLElement> {
    const mint = await screen.findByRole("button", { name: "Mint" });
    await waitFor(() => expect(mint).toHaveProperty("disabled", false));
    fireEvent.click(mint);
    const sheet = await screen.findByRole("dialog", { name: "Mint" });
    await within(sheet).findByText("10 STRK, once a day");
    return sheet;
  }
  const ask = (sheet: HTMLElement) => fireEvent.click(within(sheet).getByRole("button", { name: "Mint" }));
  /** Lets `count` block intervals of the fake network pass. */
  const passIntervals = (count = 1) => act(() => vi.advanceTimersByTimeAsync(count * 60_000));
  const activity = () => screen.getByRole("region", { name: "Activity" });
  const shownHashes = () =>
    [firstHash, secondHash].filter((hash) => activity().innerHTML.includes(hash));
  const pollCount = () => faucetCalls.filter((method) => method === "faucet_getPayout").length;

  it("follows a payout to its block in one row, through a new transaction and a reload", async () => {
    const { unmount } = render(<WalletApp />);
    const sheet = await openMint();
    expect(within(sheet).queryByLabelText("Amount (STRK)")).toBeNull();
    ask(sheet);
    await within(sheet).findByText("You're in line");
    expect(within(activity()).queryAllByRole("listitem")).toEqual([]);

    faucetAnswer = sentAs(firstHash);
    await passIntervals();
    expect(within(sheet).getByText("Sent")).toBeDefined();
    expect(within(sheet).getByText(firstHash)).toBeDefined();
    expect(within(activity()).getAllByRole("listitem")).toHaveLength(1);
    expect(shownHashes()).toEqual([firstHash]);

    // The faucet puts the payout back in its queue, then pays it with another transaction.
    fireEvent.click(within(sheet).getByRole("button", { name: "Done" }));
    faucetAnswer = queued;
    await passIntervals();
    expect(within(activity()).queryAllByRole("listitem")).toEqual([]);
    faucetAnswer = sentAs(secondHash);
    await passIntervals();
    expect(within(activity()).getAllByRole("listitem")).toHaveLength(1);
    expect(shownHashes()).toEqual([secondHash]);

    unmount();
    render(<WalletApp />);
    await screen.findByText("Minting from the faucet");
    expect(within(activity()).getAllByRole("listitem")).toHaveLength(1);
    expect(shownHashes()).toEqual([secondHash]);

    faucetAnswer = includedAs(secondHash);
    includedHash = secondHash;
    accountBalance = "10000000000000250000";
    chainHead = 11;
    headHash = "0x" + "33".repeat(32);
    await passIntervals();
    expect(within(activity()).getByText("Minted from the faucet")).toBeDefined();
    expect(within(activity()).getAllByRole("listitem")).toHaveLength(1);
    const pollsUntilIncluded = pollCount();
    await passIntervals(3);
    expect(pollCount()).toBe(pollsUntilIncluded);

    // A reorg takes the block off the chain, and the faucet pays with another transaction.
    includedHash = undefined;
    headHash = "0x" + "44".repeat(32);
    faucetAnswer = sentAs(firstHash);
    await passIntervals();
    await passIntervals();
    expect(within(activity()).getAllByText("Minting from the faucet")).toHaveLength(1);
    expect(within(activity()).queryByText("Minted from the faucet")).toBeNull();
    expect(shownHashes()).toEqual([firstHash]);
    expect(signRequests).toEqual([]);
  });

  /** Stores a log in which a payout to `account` is on its way, by each of `hashes`. */
  function storePayouts(...hashes: string[]) {
    const log = hashes.map((hash) => ({
      kind: "mint", hash, fromLabel: "Faucet", from: sender, nonce: 4, transfers: [{ to: account, amount: "1" }],
      amount: "1", sentAt: 1, signingMs: 0, answer: { kind: "accepted", hash, where: "pool" },
      status: { kind: "absent", headHash }, payout: "current",
    }));
    window.localStorage.setItem(`spq-demo-wallet:SNL1_DEVNET:${"0x" + "11".repeat(32)}:sent`, JSON.stringify(log));
  }

  it.each([
    ["the hash the faucet named before", [firstHash]],
    ["two hashes, as another tab can leave them", [firstHash, secondHash]],
  ])("asks at once after a reload and shows one row when the log holds %s", async (_what, hashes) => {
    storePayouts(...hashes);
    faucetAnswer = sentAs(secondHash);
    // Long enough for the page to render what the faucet pays before it learns of the payout.
    payoutAnswerMs = 50;
    render(<WalletApp />);
    await screen.findByRole("region", { name: "Activity" });
    await waitFor(() => expect(shownHashes()).toEqual([secondHash]));
    expect(within(activity()).getAllByRole("listitem")).toHaveLength(1);
    expect(pollCount()).toBe(1);
  });

  it("shows the transaction of a payout from earlier today, and adds no row for it", async () => {
    faucetAnswer = includedAs(firstHash);
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(sheet).findByText("You already got today's 10 STRK");
    expect(within(sheet).getByText(firstHash)).toBeDefined();
    await passIntervals(2);
    expect(within(activity()).queryAllByRole("listitem")).toEqual([]);
    expect(pollCount()).toBe(0);
  });

  it("sends one request at a time, says why the faucet refuses, and asks again on the next click", async () => {
    faucetAnswer = 2;
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    expect(within(sheet).getByRole("button", { name: "Asking…" })).toHaveProperty("disabled", true);
    await within(sheet).findByText("The faucet is busy. Try again in a few minutes.");
    faucetAnswer = 3;
    ask(sheet);
    await within(sheet).findByText("Your network asked for too many payouts in the last day. Try again later.");
    faucetAnswer = queued;
    ask(sheet);
    await within(sheet).findByText("You're in line");
    expect(within(sheet).queryByRole("alert")).toBeNull();
  });

  it("drops the row of a payout the faucet has forgotten, and says that it may still arrive", async () => {
    faucetAnswer = sentAs(firstHash);
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(activity()).findByText("Minting from the faucet");
    faucetAnswer = null;
    await passIntervals();
    expect(within(sheet).getByText("The faucet no longer has this payout. It may have arrived or still arrive: check your balance before you ask again.")).toBeDefined();
    expect(within(activity()).queryAllByRole("listitem")).toEqual([]);
    expect(within(sheet).getByRole("button", { name: "Mint" })).toBeDefined();
  });

  it("still says that the faucet forgot a payout when that happened with the sheet closed", async () => {
    faucetAnswer = sentAs(firstHash);
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    fireEvent.click(await within(sheet).findByRole("button", { name: "Done" }));
    faucetAnswer = null;
    await passIntervals();
    const reopened = await openMint();
    expect(within(reopened).getByText("The faucet no longer has this payout. It may have arrived or still arrive: check your balance before you ask again.")).toBeDefined();
    faucetAnswer = queued;
    ask(reopened);
    await within(reopened).findByText("You're in line");
    expect(within(reopened).queryByRole("alert")).toBeNull();
  });

  it("offers Mint again when the sheet is reopened after a payout arrived", async () => {
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(sheet).findByText("You're in line");
    faucetAnswer = includedAs(firstHash);
    includedHash = firstHash;
    await passIntervals();
    expect(within(sheet).getByText("10 STRK arrived")).toBeDefined();
    fireEvent.click(within(sheet).getByRole("button", { name: "Done" }));
    const reopened = await openMint();
    expect(within(reopened).getByRole("button", { name: "Mint" })).toBeDefined();
    expect(within(reopened).queryByText("10 STRK arrived")).toBeNull();
  });

  it("drops the answer of a poll that the person's request overtook, and polls no more meanwhile", async () => {
    storePayouts(firstHash);
    faucetAnswer = null;
    payoutAnswerMs = 20_000;
    render(<WalletApp />);
    const sheet = await openMint();
    expect(pollCount()).toBe(1);
    faucetAnswer = sentAs(secondHash);
    ask(sheet);
    await within(sheet).findByText(secondHash);
    expect(pollCount()).toBe(1);
    // The poll's answer, that there is no payout, arrives now.
    await act(() => vi.advanceTimersByTimeAsync(payoutAnswerMs));
    expect(within(sheet).getByText(secondHash)).toBeDefined();
    expect(within(sheet).queryByRole("alert")).toBeNull();
    expect(shownHashes()).toEqual([secondHash]);
  });

  it("starts no poll while one waits for its answer", async () => {
    storePayouts(firstHash);
    faucetAnswer = sentAs(firstHash);
    payoutAnswerMs = 20_000;
    render(<WalletApp />);
    await waitFor(() => expect(pollCount()).toBe(1));
    act(() => void document.dispatchEvent(new Event("visibilitychange")));
    expect(pollCount()).toBe(1);
    await act(() => vi.advanceTimersByTimeAsync(payoutAnswerMs));
    act(() => void document.dispatchEvent(new Event("visibilitychange")));
    expect(pollCount()).toBe(2);
  });

  it("asks and polls for one account while the request for another waits", async () => {
    requestGate = new Promise(() => {});
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(sheet).findByRole("button", { name: "Asking…" });
    fireEvent.click(within(sheet).getByRole("button", { name: "Cancel" }));
    switchAccount(otherAccount);
    await screen.findByText("My account 2");
    requestGate = undefined;
    const otherSheet = await openMint();
    ask(otherSheet);
    await within(otherSheet).findByText("You're in line");
    await passIntervals();
    expect(pollCount()).toBe(1);
  });

  it("asks at once about the payout of an account the person comes back to", async () => {
    render(<WalletApp />);
    const sheet = await openMint();
    faucetAnswer = sentAs(firstHash);
    ask(sheet);
    await within(sheet).findByText("Sent");
    fireEvent.click(within(sheet).getByRole("button", { name: "Done" }));
    switchAccount(otherAccount);
    await screen.findByText("My account 2");
    // The faucet pays with another transaction meanwhile.
    faucetAnswer = sentAs(secondHash);
    expect(pollCount()).toBe(0);
    switchAccount(account);
    await waitFor(() => expect(shownHashes()).toEqual([secondHash]));
    expect(pollCount()).toBe(1);
  });

  it("goes on asking while the faucet does not answer, and says so after three misses", async () => {
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(sheet).findByText("You're in line");
    faucetAnswer = "down";
    await passIntervals(2);
    expect(within(sheet).queryByText("The faucet doesn't answer. Still trying.")).toBeNull();
    await passIntervals();
    expect(within(sheet).getByText("The faucet doesn't answer. Still trying.")).toBeDefined();
    faucetAnswer = sentAs(firstHash);
    await passIntervals();
    expect(within(sheet).getByText("Waiting for a block to include it.")).toBeDefined();
  });

  it("does not ask while the tab is hidden, and asks at once when it is shown again", async () => {
    render(<WalletApp />);
    const sheet = await openMint();
    ask(sheet);
    await within(sheet).findByText("You're in line");
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    await passIntervals(3);
    expect(pollCount()).toBe(0);
    hidden.mockReturnValue(false);
    faucetAnswer = sentAs(firstHash);
    act(() => void document.dispatchEvent(new Event("visibilitychange")));
    await within(sheet).findByText("Sent");
    expect(pollCount()).toBe(1);
  });
});

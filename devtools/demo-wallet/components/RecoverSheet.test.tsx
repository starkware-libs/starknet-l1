// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveAccount, KeyRef, ReplacementKey } from "@/lib/accounts";
import { type FeeParams, NodeApi, parseAccount, parseNetwork } from "@/lib/nodeApi";
import type { SentTransaction } from "@/lib/sentLog";
import type { ActionPreview, KeyInfo, SignedAction } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { RecoverSheet } from "./RecoverSheet";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const scheme = "SLH-BLAKE2s-128s";
const ME = "0x" + "aa".repeat(32);
const GUARDIAN = "0x" + "00".repeat(32);
const NEW_PUBLIC_KEY = "0x" + "bb".repeat(32);
const guardianKey = { kind: "seed" as const, scheme, seed: "0x" + "01".repeat(48) };
const guarded: ActiveAccount = {
  label: "Account 5",
  badge: "5",
  address: ME,
  keySlot: { schemeType: 2, publicKey: ME },
  key: { kind: "funded", chainId: "SNL1_DEVNET", schemes: [scheme], index: 5 },
  ownerKeys: [{ kind: "funded", chainId: "SNL1_DEVNET", schemes: [scheme], index: 5 }],
  guardian: { address: GUARDIAN, label: "Account 0", keys: [guardianKey] },
};
const OTHER_SCHEME = "SLH-BLAKE2s-128f";
const PARAMS: FeeParams = { minPrice: "1", maxPrice: "10" };
/** The network as the node writes it. */
const networkJson = {
  api_version: "1", chain_id: "SNL1_DEVNET", genesis_hash: ME, schemes: ["slh_blake2s_128s"], unsafe_schemes: [],
  tx_versions: [1], block_interval_seconds: "2", max_future_timestamp_seconds: "60", funded_accounts: "512",
  node_commit: null, fee_params: { min_price: PARAMS.minPrice, max_price: PARAMS.maxPrice },
};
const newKey: KeyInfo = {
  address: "0x" + "cc".repeat(32),
  publicKey: NEW_PUBLIC_KEY,
  scheme,
  guardian: null,
  setup: null,
  keySlot: { schemeType: 2, publicKey: NEW_PUBLIC_KEY },
  loadMs: 0,
};

/** The guarded account's policy as the node writes it: a ten-minute owner rule, and a guardian-only one when `recovery`. */
function accountJson(recovery: boolean) {
  const owner = { guardian_required: false, owner_threshold: 1, delay_level: 1 };
  return {
    head: { hash: "0x" + "22".repeat(32), height: "119" },
    exists: true,
    balance: "1000000000",
    nonce: "4", waiting_fees: "0",
    policy_state: {
      history_watchers: [],
      in_force: {
        keys: [[{ scheme: "slh_blake2s_128s", public_key: ME }, null]],
        transfer_triplets: [{ guardian_required: true, owner_threshold: 1, delay_level: 1 }],
        change_policy_triplets: recovery ? [owner, { guardian_required: true, owner_threshold: 0, delay_level: 1 }] : [owner],
        threshold_as_guardian: 1, threshold_as_watcher: null, watchers: [],
        guardian: GUARDIAN, delayed_fee_cap: "100000000000000000000",
      },
      pending_change: null,
    },
  };
}

/** A policy in force of three keys whose transfer rule asks two and whose role thresholds are two and three. */
const threeKeys = {
  keys: ["0d", "0e", "0f"].map((byte) => [{ scheme: "slh_blake2s_128s", public_key: "0x" + byte.repeat(32) }, null]),
  transfer_triplets: [{ guardian_required: true, owner_threshold: 2, delay_level: 1 }],
  threshold_as_guardian: 2,
  threshold_as_watcher: 3,
};
/** The public key the test signer gives a key made from `seed`: its first 32 bytes. */
const publicKeyOfSeed = (seed: string) => "0x" + seed.slice(2, 66);
/** A key the test signer loads: one whose public key comes from its seed, so each new key differs. */
const keyOfSeed = async (ref: KeyRef): Promise<KeyInfo> => {
  const publicKey = publicKeyOfSeed(ref.kind === "seed" ? ref.seed : "");
  return { ...newKey, publicKey, keySlot: { schemeType: 2, publicKey } };
};

const preview: ActionPreview = {
  signersPending: false, newAccountGas: 0,
  waits: false, bodyBytes: 100, gas: 60_000, maxGas: 80_000, totalAmount: "0",
  maxFee: "120000", estimatedFee: "120000",
  balanceAfter: "999880000",
};
const signed: SignedAction = { hash: "0x" + "cd".repeat(32), raw: "0x0a0b0c", bodyBytes: 100, transactionBytes: 8_000, signingMs: 260 };

/** What `onKeepReplacementKey` had been called with when the recovery was submitted. */
let keptAtSubmit: unknown[] | undefined;
let onKeep: ReturnType<typeof vi.fn> | undefined;

function node(account: unknown, error?: { code: number; message: string }, edgeRefusesSubmit = false): typeof fetch {
  return (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string }[];
    // The network's edge refuses the submission before any node sees it.
    if (edgeRefusesSubmit && calls.some((call) => call.method === "spq_submitTransaction")) {
      return new Response("Forbidden", { status: 403 });
    }
    const answers = calls.map((call) => {
      if (call.method === "spq_getNetwork") return { jsonrpc: "2.0", id: call.id, result: networkJson };
      if (call.method === "spq_getHead") {
        return { jsonrpc: "2.0", id: call.id, result: { hash: "0x" + "22".repeat(32), height: "119", timestamp: "1050" } };
      }
      if (call.method === "spq_submitTransaction") {
        keptAtSubmit = onKeep?.mock.calls.map((each) => each[0]);
        return error === undefined
          ? { jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }
          : { jsonrpc: "2.0", id: call.id, error };
      }
      return { jsonrpc: "2.0", id: call.id, result: account };
    });
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
}

function renderSheet(
  recovery: boolean,
  options: {
    checksOff?: boolean; error?: { code: number; message: string }; edgeRefusesSubmit?: boolean; schemes?: string[]; secondRule?: boolean; external?: boolean;
    /** Fields of the policy in force, as the node writes them, in place of `accountJson`'s. */
    inForce?: Record<string, unknown>;
  } = {},
) {
  const nodeAccount = accountJson(recovery);
  Object.assign(nodeAccount.policy_state.in_force, options.inForce);
  if (options.secondRule) nodeAccount.policy_state.in_force.change_policy_triplets.push({
    guardian_required: true, owner_threshold: 0, delay_level: 2,
  });
  const previewAction = vi.fn<SignerClient["previewAction"]>(async () => preview);
  const signAction = vi.fn<SignerClient["signAction"]>(async () => signed);
  const seedLength = vi.fn<SignerClient["seedLength"]>(async () => 48);
  const loadKey = vi.fn<SignerClient["loadKey"]>(async () => newKey);
  const api = new NodeApi("https://node.test/v0", node(nodeAccount, options.error, options.edgeRefusesSubmit));
  const signer = {
    unsignedAction: async () => ({ hash: signed.hash, raw: "0x01" }),
    decodeTransaction: async () => ({
      version: 1, hash: signed.hash, signaturesVerify: true, senderSigners: [],
      guardianSigners: [{ scheme, publicKey: ME, keyHash: GUARDIAN }],
    }),
    seedLength,
    loadKey,
    previewAction,
    signAction,
  } as unknown as SignerClient;
  const onSent = vi.fn<(sent: SentTransaction) => void>();
  const onKeepReplacementKey = vi.fn<(key: ReplacementKey) => void>();
  const onDropReplacementKey = vi.fn<(key: ReplacementKey) => void>();
  onKeep = onKeepReplacementKey;
  keptAtSubmit = undefined;
  const sheet = (me: ActiveAccount) => (
    <RecoverSheet
      api={api}
      guardians={options.external ? {
        api, signer,
        network: parseNetwork(networkJson),
        resolve: async () => ({ address: GUARDIAN, label: "External", keys: [], threshold: 1 }),
      } : undefined}
      signer={signer}
      chainId="SNL1_DEVNET"
      scheme={scheme}
      schemes={options.schemes ?? [scheme, OTHER_SCHEME]}
      feeParams={PARAMS}
      me={me}
      myAccount={parseAccount(ME, nodeAccount)}
      checksOff={options.checksOff ?? false}
      onClose={() => {}}
      onSent={onSent}
      onKeepReplacementKey={onKeepReplacementKey}
      onDropReplacementKey={onDropReplacementKey}
    />
  );
  const { rerender } = render(sheet(guarded));
  return {
    previewAction, signAction, onSent, onKeepReplacementKey, onDropReplacementKey, seedLength, loadKey,
    rerender: (me: ActiveAccount) => rerender(sheet(me)),
  };
}

describe("RecoverSheet", () => {
  it("lets the guardian use a later recovery rule and previews its wait", async () => {
    const { previewAction } = renderSheet(true, { secondRule: true });
    fireEvent.change(screen.getByLabelText("Recovery rule"), { target: { value: "2" } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText(/waits 30 min from the block that includes it/);
    expect(previewAction.mock.calls[0]?.[1].action).toMatchObject({ tripletIndex: 2 });
  });

  it("has the guardian alone sign the recovery rule's change to a new key, and keeps the key for the account", async () => {
    const { previewAction, signAction, onSent, onKeepReplacementKey, onDropReplacementKey } = renderSheet(true);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText(/waits 10 min from the block that includes it/);
    const request = previewAction.mock.calls[0]![1];
    // Priced for the recovered account, which the request names, with the guardian's one signature.
    expect(previewAction.mock.calls[0]![0]).toEqual(guarded.key);
    expect(previewAction.mock.calls[0]![2]).toMatchObject({ numOwnerSignatures: 0, numGuardianSignatures: 1 });
    expect(request).toEqual({
      chainId: "SNL1_DEVNET",
      nonce: 4,
      price: "1",
      signingMode: "guardian",
      sender: ME,
      action: {
        kind: "changePolicy",
        tripletIndex: 1,
        proposedPolicy: {
          keys: [{ slots: [{ schemeType: 2, publicKey: NEW_PUBLIC_KEY }] }],
          transferTriplets: [{ guardianRequired: true, ownerThreshold: 1, delayLevel: 1 }],
          changePolicyTriplets: [
            { guardianRequired: false, ownerThreshold: 1, delayLevel: 1 },
            { guardianRequired: true, ownerThreshold: 0, delayLevel: 1 },
          ],
          guardian: GUARDIAN,
          watchers: [],
          thresholdAsGuardian: 1,
          thresholdAsWatcher: null,
          delayedFeeCap: "100000000000000000000",
        },
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "Sign as the guardian" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signAction).toHaveBeenCalledWith(guarded.key, request, { owners: [], guardians: [guardianKey] });
    expect(onKeepReplacementKey).toHaveBeenCalledTimes(1);
    const kept = onKeepReplacementKey.mock.calls[0]![0];
    // Kept before the node was asked: a tab closed while it answers keeps the key.
    expect(keptAtSubmit).toEqual([kept]);
    expect(onDropReplacementKey).not.toHaveBeenCalled();
    expect({ address: kept.address, scheme: kept.scheme }).toEqual({ address: ME, scheme });
    expect(kept.seed).toMatch(/^0x[0-9a-f]{96}$/);
    expect(onSent.mock.calls[0]![0]).toMatchObject({ kind: "change", from: ME, nonce: 4, hash: signed.hash });
  });

  it("shows the single primary and still offers a backup", () => {
    renderSheet(true, { schemes: [scheme] });
    expect(screen.getByLabelText("Primary signature scheme")).toHaveProperty("disabled", true);
    expect(screen.getByLabelText("Backup scheme")).toHaveProperty("value", "");
  });

  it("clears an incompatible backup when the primary family changes and stores both recovery slots", async () => {
    const sha = "SLH-DSA-SHA2-128f";
    const { loadKey, onSent, onKeepReplacementKey, previewAction } = renderSheet(true, { schemes: [scheme, sha] });
    const backup = screen.getByLabelText("Backup scheme");
    fireEvent.change(backup, { target: { value: sha } });
    fireEvent.change(screen.getByLabelText("Primary signature scheme"), { target: { value: sha } });
    expect(backup).toHaveProperty("value", "");
    fireEvent.change(backup, { target: { value: scheme } });
    loadKey.mockResolvedValueOnce({ ...newKey, scheme: sha, keySlot: { schemeType: 4, publicKey: ME } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText(`Keys · one new ${sha} key with ${scheme} backup, made in this browser`);
    expect(previewAction.mock.calls[0]![1].action).toMatchObject({
      proposedPolicy: { keys: [{ slots: [{ schemeType: 4, publicKey: ME }, newKey.keySlot] }] },
    });
    fireEvent.click(screen.getByRole("button", { name: "Sign as the guardian" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(onKeepReplacementKey.mock.calls.map(([key]) => key.scheme)).toEqual([sha, scheme]);
  });

  it("makes the new key of another scheme the network accepts, when picked", async () => {
    const { seedLength, loadKey, onSent, onKeepReplacementKey } = renderSheet(true);
    const picker = screen.getByLabelText("Primary signature scheme") as HTMLSelectElement;
    expect(picker.value).toBe(scheme);
    fireEvent.change(picker, { target: { value: OTHER_SCHEME } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText("Keys · one new SLH-BLAKE2s-128f key, made in this browser")).toBeTruthy();
    expect(seedLength).toHaveBeenCalledWith(OTHER_SCHEME);
    expect(loadKey.mock.calls[0]![0]).toMatchObject({ kind: "seed", scheme: OTHER_SCHEME });
    fireEvent.click(screen.getByRole("button", { name: "Sign as the guardian" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(onKeepReplacementKey.mock.calls[0]![0]).toMatchObject({ address: ME, scheme: OTHER_SCHEME });
    expect(onSent.mock.calls[0]![0].change).toContain("Keys · one new SLH-BLAKE2s-128f key, made in this browser");
  });

  it("turns Confirm off, and says why, when the wallet loses the guardian's key after Review", async () => {
    const { signAction, rerender } = renderSheet(true);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    const confirm = await screen.findByRole("button", { name: "Sign as the guardian" });
    expect(confirm).toHaveProperty("disabled", false);
    // The guardian in force is now another account, whose key the wallet cannot derive.
    rerender({ ...guarded, guardian: { address: "0x" + "0f".repeat(32), label: "0x0f0f…", keys: [] } });
    expect(screen.getByText(/The guardian in force changed: this wallet cannot sign as it/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Sign as the guardian" })).toHaveProperty("disabled", true);
    expect(signAction).not.toHaveBeenCalled();
  });

  it("drops the kept key when the network refuses the submission before any node sees it", async () => {
    const { onSent, onKeepReplacementKey, onDropReplacementKey } = renderSheet(true, { edgeRefusesSubmit: true });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Sign as the guardian" }));
    await waitFor(() => expect(onDropReplacementKey).toHaveBeenCalledTimes(1));
    expect(onDropReplacementKey).toHaveBeenCalledWith(onKeepReplacementKey.mock.calls[0]![0]);
    expect(onSent).not.toHaveBeenCalled();
  });

  it.each([false, true])("retains a shared recovery key if our submit fails (edge refusal %s)", async (edgeRefusesSubmit) => {
    vi.stubGlobal("URL", class extends URL {
      static createObjectURL() { return "blob:request"; }
      static revokeObjectURL() {}
    });
    const download = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    const { onSent, onKeepReplacementKey, onDropReplacementKey, previewAction } = renderSheet(true, {
      external: true, edgeRefusesSubmit, error: { code: 5, message: "NONCE_TOO_LOW" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText("Awaiting signing keys")).toBeDefined();
    expect(previewAction).not.toHaveBeenCalled();
    expect(screen.queryByText("Estimated fee")).toBeNull();
    fireEvent.click(await screen.findByRole("button", { name: "Request approval" }));
    const input = await screen.findByLabelText("Import approval file");
    expect(onKeepReplacementKey).toHaveBeenCalledTimes(1);
    expect(onKeepReplacementKey.mock.invocationCallOrder[0]).toBeLessThan(download.mock.invocationCallOrder[0]!);
    const reply = { size: 120, text: async () => JSON.stringify({ chainId: "SNL1_DEVNET", genesis: ME, raw: "0x02" }) };
    fireEvent.change(input, { target: { files: [reply] } });
    expect(await screen.findByText("Estimated fee")).toBeDefined();
    expect(screen.queryByText("Awaiting signing keys")).toBeNull();
    fireEvent.click(await screen.findByRole("button", { name: "Submit approval" }));
    if (edgeRefusesSubmit) {
      await screen.findByText(/403/);
      expect(onSent).not.toHaveBeenCalled();
    } else {
      await screen.findByText(/keeps the new key in case another wallet submits/);
      expect(onSent.mock.calls[0]?.[0].answer.kind).toBe("refused");
    }
    expect(onDropReplacementKey).not.toHaveBeenCalled();
  });

  it("replaces each of the account's keys by a new one, so that its thresholds above one still hold", async () => {
    const { previewAction, onSent, loadKey } = renderSheet(true, { inForce: threeKeys });
    loadKey.mockImplementation(keyOfSeed);
    expect(screen.getByText(/replaces the account's 3 keys with 3 new keys/)).toBeTruthy();
    expect(screen.getByLabelText("Primary signature scheme")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText("Keys · 3 new SLH-BLAKE2s-128s keys, made in this browser")).toBeTruthy();
    const seeds = loadKey.mock.calls.map(([ref]) => (ref.kind === "seed" ? ref.seed : ""));
    expect(seeds).toHaveLength(3);
    // The account's rules and thresholds stay as they are, each met by the new keys.
    expect(previewAction.mock.calls[0]![1].action).toEqual({
      kind: "changePolicy",
      tripletIndex: 1,
      proposedPolicy: {
        keys: seeds.map(publicKeyOfSeed).sort().map((publicKey) => ({ slots: [{ schemeType: 2, publicKey }] })),
        transferTriplets: [{ guardianRequired: true, ownerThreshold: 2, delayLevel: 1 }],
        changePolicyTriplets: [
          { guardianRequired: false, ownerThreshold: 1, delayLevel: 1 },
          { guardianRequired: true, ownerThreshold: 0, delayLevel: 1 },
        ],
        guardian: GUARDIAN,
        watchers: [],
        thresholdAsGuardian: 2,
        thresholdAsWatcher: 3,
        delayedFeeCap: "100000000000000000000",
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "Sign as the guardian" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    // Every new key is kept before the node is asked.
    expect(keptAtSubmit).toEqual(seeds.map((seed) => expect.objectContaining({ address: ME, scheme, seed })));
    expect(onSent.mock.calls[0]![0].change).toEqual([
      "Recovery · signed by the guardian alone, Account 0",
      "Keys · 3 new SLH-BLAKE2s-128s keys, made in this browser",
    ]);
  });

  it("keeps every new key of a recovery before sharing its request with another wallet", async () => {
    vi.stubGlobal("URL", class extends URL {
      static createObjectURL() { return "blob:request"; }
      static revokeObjectURL() {}
    });
    const download = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    const { onKeepReplacementKey, loadKey } = renderSheet(true, { external: true, inForce: threeKeys });
    loadKey.mockImplementation(keyOfSeed);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Request approval" }));
    await screen.findByLabelText("Import approval file");
    const seeds = loadKey.mock.calls.map(([ref]) => (ref.kind === "seed" ? ref.seed : ""));
    expect(seeds).toHaveLength(3);
    expect(onKeepReplacementKey.mock.calls.map(([key]) => key.seed)).toEqual(seeds);
    expect(Math.max(...onKeepReplacementKey.mock.invocationCallOrder)).toBeLessThan(download.mock.invocationCallOrder[0]!);
  });

  it("stops a recovery of an account with no recovery rule", async () => {
    const { previewAction } = renderSheet(false);
    expect(screen.getByText(/No change rule of this account lets the guardian sign alone/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText("No change rule of this account lets the guardian sign alone: Policy adds one.")).toBeTruthy();
    expect(previewAction).not.toHaveBeenCalled();
  });

  it("with the checks off, signs for the owner rule, expects SIGNATURE_COUNT_MISMATCH, and keeps no key the node refused", async () => {
    const { previewAction, onSent, onKeepReplacementKey, onDropReplacementKey } = renderSheet(false, {
      checksOff: true,
      error: { code: 5, message: "SIGNATURE_COUNT_MISMATCH" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    // Once as the warning, once as what the node is expected to answer.
    expect(await screen.findAllByText("No change rule of this account lets the guardian sign alone: Policy adds one.")).toHaveLength(2);
    expect(previewAction.mock.calls[0]![1].action).toMatchObject({ kind: "changePolicy", tripletIndex: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(onSent.mock.calls[0]![0].answer).toMatchObject({ kind: "refused", code: "SIGNATURE_COUNT_MISMATCH" });
    // The node answered as the wallet predicted.
    expect(screen.getByText("As expected")).toBeTruthy();
    expect(screen.getByText(/The wallet will not sign with the new key/)).toBeTruthy();
    // Kept while the node answered, then dropped on its refusal.
    expect(onDropReplacementKey).toHaveBeenCalledWith(onKeepReplacementKey.mock.calls[0]![0]);
  });
});

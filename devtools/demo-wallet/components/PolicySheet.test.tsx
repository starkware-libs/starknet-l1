// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveAccount, ReplacementKey } from "@/lib/accounts";
import type { GuardianWallet } from "@/lib/guardian";
import { type AccountState, type FeeParams, NodeApi, parseAccount, withOwnerKey } from "@/lib/nodeApi";
import type { SentTransaction } from "@/lib/sentLog";
import type { ActionPreview, SignedAction } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { PolicySheet, PendingNote } from "./PolicySheet";

afterEach(cleanup);

const scheme = "SLH-BLAKE2s-128s";
const OTHER_SCHEME = "SLH-BLAKE2s-128f";
const ME = "0x" + "aa".repeat(32);
const GUARDIAN = "0x" + "00".repeat(32);
const TOWER = "0x" + "0b".repeat(32);
const waitingTransactions = [{ nonce: 2, transfers: [{ to: TOWER, amount: "10" }] }];
const guardianKey = { kind: "seed" as const, scheme, seed: "0x" + "01".repeat(48) };
const alone: ActiveAccount = {
  label: "My account 1",
  badge: "M1",
  address: ME,
  keySlot: { schemeType: 2, publicKey: ME },
  key: { kind: "seed", scheme, seed: "0x" + "09".repeat(48) },
  ownerKeys: [{ kind: "seed", scheme, seed: "0x" + "09".repeat(48) }],
};
const guarded: ActiveAccount = { ...alone, guardian: { address: GUARDIAN, label: "Account 0", keys: [guardianKey] } };

const PARAMS: FeeParams = {
  minPrice: "1",
  maxPrice: "10",
};

/** A key as the node writes it. */
type NodeKey = { scheme: string; public_key: string };

/** A policy as the node writes it, with the given delay level. */
function policyJson(guardian: string | null, delayLevel: number) {
  return {
    keys: [[{ scheme: "slh_blake2s_128s", public_key: ME }, null] as [NodeKey, NodeKey | null]],
    transfer_triplets: [{ guardian_required: guardian !== null, owner_threshold: 1, delay_level: delayLevel }],
    change_policy_triplets: [{ guardian_required: guardian !== null, owner_threshold: 1, delay_level: delayLevel }],
    threshold_as_guardian: 1, threshold_as_watcher: null as number | null, watchers: [] as string[],
    guardian, delayed_fee_cap: "100000000000000000000",
  };
}

/** An account as the node writes it, at timestamp 1,050, with `pending` the change it requested last. */
function accountJson(guardian: string | null, delayLevel: number, pending: unknown = null) {
  return {
    head: { hash: "0x" + "22".repeat(32), height: "119" },
    exists: true,
    balance: "1000000000",
    nonce: "4", waiting_fees: "0",
    policy_state: {
      history_watchers: [],
      in_force: policyJson(guardian, delayLevel),
      pending_change: pending,
    },
  };
}

const preview: ActionPreview = {
  signersPending: false, newAccountGas: 0,
  waits: false,
  bodyBytes: 100,
  gas: 60_000,
  maxGas: 80_000,
  totalAmount: "0",
  maxFee: "120000",
  estimatedFee: "120000",
  balanceAfter: "999880000",
};
const signed: SignedAction = { hash: "0x" + "cd".repeat(32), raw: "0x0a0b0c", bodyBytes: 100, transactionBytes: 8_000, signingMs: 260 };

/** A node where `me` and account 0 are `account`; its submit answers with `error` when given one. */
function node(account: unknown, error?: { code: number; message: string; data?: unknown }): typeof fetch {
  return (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string; params?: { address?: string } }[];
    const answers = calls.map((call) => {
      if (call.method === "spq_getHead") {
        return { jsonrpc: "2.0", id: call.id, result: { hash: "0x" + "22".repeat(32), height: "119", timestamp: "1050" } };
      }
      if (call.method === "spq_getTransactionStatus") {
        return { jsonrpc: "2.0", id: call.id, result: { head: { hash: "0x" + "22".repeat(32), height: "119" }, inclusion: null } };
      }
      if (call.method === "spq_submitTransaction") {
        return error === undefined
          ? { jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }
          : { jsonrpc: "2.0", id: call.id, error };
      }
      return {
        jsonrpc: "2.0",
        id: call.id,
        result: call.params?.address === GUARDIAN ? accountJson(null, 0) : account,
      };
    });
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
}

function sheetProps(
  signer: Partial<SignerClient>,
  account: ActiveAccount,
  nodeAccount: ReturnType<typeof accountJson>,
  options: { checksOff?: boolean; hasDemoAccounts?: boolean; error?: { code: number; message: string; data?: unknown } } = {},
) {
  const onSent = vi.fn<(sent: SentTransaction) => void>();
  const myAccount: AccountState = parseAccount(ME, nodeAccount);
  return {
    api: new NodeApi("https://node.test/v0", node(nodeAccount, options.error)),
    signer: signer as SignerClient,
    chainId: "SNL1_DEVNET",
    scheme,
    timestamp: 1_050,
    watcherChoices: [TOWER],

    feeParams: PARAMS,
    maxTxGas: 1000,
    me: account,
    myAccount,
    checksOff: options.checksOff ?? false,
    hasDemoAccounts: options.hasDemoAccounts ?? true,
    labelOf: (address: string) => (address === TOWER ? "Account 252" : address === GUARDIAN ? "Account 0" : address),
    onClose: () => {},
    onSent,
    onKeepReplacementKey: vi.fn<(key: ReplacementKey) => void>(),
    onDropReplacementKey: vi.fn<(key: ReplacementKey) => void>(),
  };
}

function renderSheet(...args: Parameters<typeof sheetProps>) {
  const props = sheetProps(...args);
  render(<PolicySheet {...props} />);
  return props.onSent;
}

const pending = {
  proposed_policy: policyJson(null, 1), requested_at: "1000", own_due_at: "1600",
  triplet_index: 0, stop_actions: true, expected_activation_at: "8200",
};

function signerMock() {
  return {
    encodeInvalidPolicy: vi.fn<SignerClient["encodeInvalidPolicy"]>().mockResolvedValue({
      raw: "0x0102", expected: "INVALID_ACCOUNT_POLICY",
    }),
    checkPolicy: vi.fn<SignerClient["checkPolicy"]>().mockResolvedValue(null),
    previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview),
    signAction: vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed),
  };
}

function click(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function select(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

function cancelAndReview() {
  click("Cancel transfers");
  click("Review cancellation");
}

const NEW_PUBLIC_KEY = "0x" + "0b".repeat(32);

/** A signer that also makes keys: each seed gives the key `NEW_PUBLIC_KEY`. */
function rotatingSignerMock(newScheme = scheme) {
  return {
    ...signerMock(),
    seedLength: vi.fn<SignerClient["seedLength"]>().mockResolvedValue(48),
    loadKey: vi.fn<SignerClient["loadKey"]>().mockResolvedValue({
      address: "0x" + "ee".repeat(32), keySlot: { schemeType: newScheme === scheme ? 2 : 3, publicKey: NEW_PUBLIC_KEY }, publicKey: NEW_PUBLIC_KEY,
      scheme: newScheme, guardian: null, setup: null, loadMs: 0,
    }),
  };
}

describe("PendingNote", () => {
  it("shows the activation estimate including watcher extensions", () => {
    const account = parseAccount(ME, accountJson(null, 1, pending));
    render(<PendingNote pending={account.policyState?.pendingChange} labelOf={String} />);
    expect(screen.getByText(/Pending change/).textContent).toContain("Transfers blocked until activation (02:16:40 UTC)");
  });

  it("says that transfers stay open under a change that keeps them", () => {
    const account = parseAccount(ME, accountJson(null, 1, { ...pending, stop_actions: false }));
    render(<PendingNote pending={account.policyState?.pendingChange} labelOf={String} />);
    expect(screen.getByText(/Pending change/).textContent).toContain("Transfers stay open until activation (02:16:40 UTC)");
  });
});

describe("PolicySheet", () => {
  it("shows the actual rules, alert opt-in and what to send, in words", () => {
    renderSheet({}, alone, accountJson(null, 0));
    expect(screen.getByRole("button", { name: "Rules", pressed: true })).toBeDefined();
    expect(screen.getByRole("button", { name: "Cancel transfers", pressed: false })).toBeDefined();
    click("Security");
    expect(screen.getByLabelText("Send alerts")).toHaveProperty("checked", false);
    click("Current policy");
    expect(screen.getAllByText("1 owner · immediate")).toHaveLength(2);
  });

  it("configures an address, keeps the switches independent and signs with the current policy", async () => {
    const signer = signerMock();
    renderSheet(signer, alone, accountJson(null, 0));
    click("Security");
    const input = screen.getByLabelText("Guardian address");
    fireEvent.change(input, { target: { value: ME } });
    click("Use");
    expect(await screen.findByText(/cannot be its own guardian/)).toBeTruthy();
    fireEvent.change(input, { target: { value: TOWER } });
    click("Use");
    fireEvent.click(await screen.findByLabelText("Co-sign transfers"));
    expect(screen.getByLabelText("Co-sign policy changes")).toHaveProperty("checked", false);
    expect(screen.getByLabelText("Guardian recovery")).toHaveProperty("checked", false);
    click("Change");
    expect(screen.queryByText("Remove guardian")).toBeNull();
    click("edit the rules that require it");
    expect(screen.getByText(/Guardian Account 252/)).toBeTruthy();
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(signer.previewAction.mock.calls[0]?.[1]).toMatchObject({
      signingMode: "owner",
      action: { proposedPolicy: {
        guardian: TOWER,
        transferTriplets: [{ guardianRequired: true, ownerThreshold: 1 }],
        changePolicyTriplets: [{ guardianRequired: false, ownerThreshold: 1 }],
      } },
    });
  });

  it("proposes the delayed fee cap typed in STRK, and shows it beside the one in force", async () => {
    const signer = signerMock();
    renderSheet(signer, alone, accountJson(null, 0));
    const input = screen.getByLabelText("Delayed fee cap (STRK)");
    expect(input).toHaveProperty("value", "100");
    fireEvent.change(input, { target: { value: "7.5" } });
    click("Review changes");
    expect((await screen.findByText("Delayed fee cap")).parentElement!.textContent).toBe("Delayed fee capCurrent 100 STRKProposed 7.5 STRK");
    expect(signer.previewAction.mock.calls[0]?.[1]).toMatchObject({
      action: { proposedPolicy: { delayedFeeCap: "7500000000000000000" } },
    });
  });

  it("holds Review while the delayed fee cap is not an amount, or is 0 and a transfer can wait", () => {
    renderSheet(signerMock(), alone, accountJson(null, 0));
    const input = screen.getByLabelText("Delayed fee cap (STRK)");
    const review = () => screen.getByRole("button", { name: "Review changes" });
    fireEvent.change(input, { target: { value: "7" } });
    expect(review()).toHaveProperty("disabled", false);
    fireEvent.change(input, { target: { value: "" } });
    click("Edit Transfers rule 1, 1 owner · immediate");
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "1" } });
    click("Save rule");
    expect(screen.getByText("1 change")).toBeTruthy();
    click("Security");
    expect(screen.getByText("Delayed fee cap: Enter an amount.")).toBeTruthy();
    expect(review()).toHaveProperty("disabled", true);
    click("Rules");
    fireEvent.change(screen.getByLabelText("Delayed fee cap (STRK)"), { target: { value: "0" } });
    expect(screen.getByText(/^Delayed fee cap: Enter more than 0/)).toBeTruthy();
    expect(review()).toHaveProperty("disabled", true);
    click("Edit Transfers rule 1, 1 owner · 10 min");
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "0" } });
    click("Save rule");
    expect(screen.queryByText(/Delayed fee cap: /)).toBeNull();
    expect(review()).toHaveProperty("disabled", false);
  });

  it("tests a zero fee cap that a transfer could wait under with checks off", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("the delayed fee cap is zero");
    renderSheet(signer, alone, accountJson(null, 1), { checksOff: true });
    fireEvent.change(screen.getByLabelText("Delayed fee cap (STRK)"), { target: { value: "0" } });
    click("Review changes");
    expect(await screen.findByText("Expected rejection")).toBeTruthy();
    expect(signer.checkPolicy.mock.calls[0]![0].delayedFeeCap).toBe("0");
  });

  it("repeats the fee cap warnings in the review, wherever the draft brings them in", async () => {
    const signer = signerMock();
    renderSheet(signer, guarded, accountJson(GUARDIAN, 1));
    expect(screen.queryByText(/can also/)).toBeNull();
    click("Security");
    fireEvent.click(screen.getByLabelText("Send alerts"));
    expect(screen.queryByText(/can also/)).toBeNull();
    click("Review changes");
    expect(await screen.findByText(/can also send alerts alone/)).toBeTruthy();
  });

  it("warns in the form and in the review that the largest fee is over the cap", async () => {
    renderSheet(signerMock(), alone, accountJson(null, 1));
    const warning = /A transfer can cost up to 0\.000000000000001 STRK at the minimum price/;
    expect(screen.queryByText(warning)).toBeNull();
    fireEvent.change(screen.getByLabelText("Delayed fee cap (STRK)"), { target: { value: "0.000000000000000001" } });
    expect(screen.getByText(warning)).toBeTruthy();
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(screen.getByText(warning)).toBeTruthy();
  });

  it("gives no fee cap warning when the review only cancels the waiting transfers", async () => {
    renderSheet(signerMock(), alone, accountJson(null, 1));
    expect(screen.getByText(/can also change this policy alone/)).toBeTruthy();
    cancelAndReview();
    await screen.findByRole("button", { name: "Confirm" });
    expect(screen.queryByText(/can also/)).toBeNull();
  });

  it("shows the fee cap an account's first policy brings, even when nothing else changes", async () => {
    const account = accountJson(null, 0);
    const initial = { ...account, policy_state: { ...account.policy_state, in_force: null } };
    renderSheet(signerMock(), alone, initial as unknown as typeof account);
    cancelAndReview();
    const cap = (await screen.findByText("Delayed fee cap")).parentElement!;
    expect(cap.textContent).toBe("Delayed fee capCurrent NoneProposed 10,000 STRK");
    expect(screen.getByRole("button", { name: "Changes 1", pressed: true })).toBeDefined();
  });

  it("counts the same changes to an initial policy in the form and in the review", async () => {
    const account = accountJson(null, 0);
    const initial = { ...account, policy_state: { ...account.policy_state, in_force: null } };
    renderSheet(signerMock(), alone, initial as unknown as typeof account);
    expect(screen.getByText("1 change")).toBeDefined();
    click("Security");
    fireEvent.click(screen.getByLabelText("Send alerts"));
    expect(screen.getByText("2 changes")).toBeDefined();
    click("Review changes");
    expect(await screen.findByRole("button", { name: "Changes 2", pressed: true })).toBeDefined();
  });

  it("resolves the proposed guardian at the sender's fresh review head", async () => {
    const account = accountJson(null, 0);
    const props = sheetProps(signerMock(), alone, account);
    const guardians: GuardianWallet = {
      api: props.api, signer: props.signer,
      network: {
        apiVersion: "1", chainId: "SNL1_DEVNET", genesisHash: ME, unsafeSchemes: [], txVersions: [1],
        blockIntervalSeconds: 20, maxFutureTimestampSeconds: 60, fundedAccounts: 2,
        feeParams: PARAMS, nodeCommit: undefined,
      },
      resolve: vi.fn().mockResolvedValue({ address: TOWER, label: "Tower", keys: [], threshold: 1 }),
    };
    const previousAccount = { ...props.myAccount, headHash: "0x" + "21".repeat(32) };
    render(<PolicySheet {...props} myAccount={previousAccount} guardians={guardians} />);
    click("Security");
    fireEvent.change(screen.getByLabelText("Guardian address"), { target: { value: TOWER } });
    click("Use");
    fireEvent.click(await screen.findByLabelText("Co-sign transfers"));
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(guardians.resolve).toHaveBeenCalledWith(TOWER, undefined, account.head.hash);
  });

  it("changes a guardian with the previous guardian's signature", async () => {
    const signer = signerMock();
    renderSheet(signer, guarded, accountJson(GUARDIAN, 1));
    click("Security");
    click("Change");
    fireEvent.change(screen.getByLabelText("Guardian address"), { target: { value: TOWER } });
    click("Use");
    click("Review changes");
    fireEvent.click(await screen.findByRole("button", { name: "Sign with both keys" }));
    await waitFor(() => expect(signer.signAction).toHaveBeenCalledTimes(1));
    expect(signer.signAction.mock.calls[0]?.[2]).toEqual({ owners: [guarded.key], guardians: [guardianKey] });
    expect(signer.signAction.mock.calls[0]?.[1].action).toMatchObject({ proposedPolicy: { guardian: TOWER } });
  });

  it("adds a recovery rule for an account with a guardian, and offers none without one", async () => {
    const signer = signerMock();
    renderSheet(signer, guarded, accountJson(GUARDIAN, 1));
    click("Security");
    fireEvent.click(screen.getByLabelText("Guardian recovery"));
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    await screen.findByText("Policy rule 2");
    expect(screen.getByText("+ Guardian · 10 min")).toBeTruthy();
    expect(screen.queryByText("Policy rule 1")).toBeNull();
    expect(signer.previewAction.mock.calls[0]?.[1].action).toMatchObject({
      proposedPolicy: { changePolicyTriplets: [
        { guardianRequired: true, ownerThreshold: 1, delayLevel: 1 },
        { guardianRequired: true, ownerThreshold: 0, delayLevel: 1 },
      ] },
    });
    cleanup();
    renderSheet({}, alone, accountJson(null, 0));
    click("Security");
    expect(screen.getByLabelText("Guardian recovery")).toHaveProperty("disabled", true);
  });

  it("says a recovery rule added waits as the first policy rule, and one already there keeps its own delay", () => {
    renderSheet({}, guarded, accountJson(GUARDIAN, 1));
    click("Security");
    expect(screen.getByText(/Adds a policy rule with the first rule’s delay/)).toBeTruthy();
    cleanup();
    const withRecovery = accountJson(GUARDIAN, 1);
    withRecovery.policy_state.in_force.change_policy_triplets.push({ guardian_required: true, owner_threshold: 0, delay_level: 2 });
    renderSheet({}, guarded, withRecovery);
    click("Security");
    expect(screen.getByText(/Recovery delay is 30 min/)).toBeTruthy();
    fireEvent.click(screen.getByLabelText("Guardian recovery"));
    expect(screen.getByText("This change removes the recovery rule.")).toBeTruthy();
    cleanup();
    const recoveryFirst = accountJson(GUARDIAN, 1);
    recoveryFirst.policy_state.in_force.change_policy_triplets.unshift({ guardian_required: true, owner_threshold: 0, delay_level: 2 });
    renderSheet({}, guarded, recoveryFirst);
    click("Security");
    expect(screen.getByText(/Recovery delay is 30 min/)).toBeTruthy();
  });

  it("shares the scheme choices across new keys and keeps each primary and backup as one owner", async () => {
    const signer = rotatingSignerMock();
    const backup = "SLH-DSA-SHA2-128f";
    signer.loadKey.mockImplementation(async ref => {
      if (ref.kind !== "seed") throw new Error("Expected a generated key");
      const publicKey = "0x" + ref.seed.slice(2, 66);
      const keySlot = { schemeType: ref.scheme === backup ? 4 : 2, publicKey };
      return { address: ME, keySlot, publicKey, scheme: ref.scheme, guardian: null, setup: null, loadMs: 0 };
    });
    const props = sheetProps(signer, alone, accountJson(null, 0));
    render(<PolicySheet {...props} />);
    click("Security");
    select("Add keys made in this browser", "2");
    const picker = screen.getByLabelText("Backup scheme") as HTMLSelectElement;
    expect([...picker.options].map(option => option.value)).toEqual(["", "SLH-DSA-SHA2-128s", backup]);
    select("Backup scheme", backup);
    expect((screen.getByLabelText("Watcher threshold") as HTMLSelectElement).options).toHaveLength(4);
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(screen.getAllByRole("button", { name: /Copy proposed public key .*Backup/ })).toHaveLength(2);
    expect(screen.queryByRole("button", { name: /Copy current public key/ })).toBeNull();
    const action = signer.previewAction.mock.calls[0]![1].action;
    if (action.kind !== "changePolicy") throw new Error("Expected a policy change");
    expect(action.proposedPolicy.keys.map(key => key.slots.map(slot => slot.schemeType)).sort()).toEqual([[2], [2, 4], [2, 4]]);
    click("Confirm");
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    const kept = props.onKeepReplacementKey.mock.calls.map(([key]) => key);
    expect(kept.map(key => key.scheme)).toEqual([scheme, backup, scheme, backup]);
    expect(new Set(kept.map(key => key.seed)).size).toBe(4);
  });

  it("rotates the account's key to one made at Review, kept before it is sent", async () => {
    const signer = rotatingSignerMock();
    const props = sheetProps(signer, alone, accountJson(null, 0));
    let keptAtSubmit = 0;
    props.api.submitSigned = vi.fn(async () => {
      keptAtSubmit = props.onKeepReplacementKey.mock.calls.length;
      return { kind: "accepted" as const, hash: signed.hash, where: "pool" as const };
    });
    render(<PolicySheet {...props} />);
    click("Security");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    await screen.findByRole("button", { name: "Copy current public key" });
    expect(screen.getByText(ME)).toBeTruthy();
    expect(screen.getByText(NEW_PUBLIC_KEY)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Copy proposed public key" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Changes 1", pressed: true })).toBeTruthy();
    expect(screen.queryByText("Transfer rule 1")).toBeNull();
    const generated = signer.loadKey.mock.calls[0]![0];
    if (generated.kind !== "seed") throw new Error("Expected a generated key");
    expect(document.body.textContent).not.toContain(generated.seed);
    click("Full policy");
    expect(screen.queryByText(ME)).toBeNull();
    expect(screen.getByText(NEW_PUBLIC_KEY)).toBeTruthy();
    expect(screen.getByText("Transfer rule 1")).toBeTruthy();
    expect(document.body.textContent).not.toContain(generated.seed);
    expect(signer.loadKey).toHaveBeenCalledTimes(1);
    const request = signer.previewAction.mock.calls[0]![1];
    expect(request.action).toMatchObject({
      kind: "changePolicy", tripletIndex: 0,
      proposedPolicy: { keys: [{ slots: [{ schemeType: 2, publicKey: NEW_PUBLIC_KEY }] }] },
    });
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    const seed = signer.loadKey.mock.calls[0]![0];
    expect(seed).toMatchObject({ kind: "seed", scheme });
    expect(props.onKeepReplacementKey).toHaveBeenCalledWith(
      expect.objectContaining({ address: ME, scheme, seed: (seed as { seed: string }).seed }),
    );
    expect(keptAtSubmit).toBe(1);
    expect(props.onDropReplacementKey).not.toHaveBeenCalled();
    expect(props.onSent.mock.calls[0]![0].change).toContain("Keys · one new SLH-BLAKE2s-128s key, made in this browser");
  });

  it("adds keys made at Review beside the account's key, in the ledger's order, and offers thresholds up to the keys", async () => {
    // Each seed gives the key of its first 32 bytes.
    const loadKey = vi.fn<SignerClient["loadKey"]>(async (ref) => {
      const publicKey = "0x" + (ref.kind === "seed" ? ref.seed : "").slice(2, 66);
      return { address: "0x" + "ee".repeat(32), keySlot: { schemeType: 2, publicKey }, publicKey, scheme, guardian: null, setup: null, loadMs: 0 };
    });
    const signer = { ...signerMock(), seedLength: vi.fn<SignerClient["seedLength"]>().mockResolvedValue(48), loadKey };
    const props = sheetProps(signer, alone, accountJson(null, 0));
    let keptAtSubmit = 0;
    props.api.submitSigned = vi.fn(async () => {
      keptAtSubmit = props.onKeepReplacementKey.mock.calls.length;
      return { kind: "accepted" as const, hash: signed.hash, where: "pool" as const };
    });
    render(<PolicySheet {...props} />);
    click("Security");
    expect(screen.queryByLabelText("Guardian threshold")).toBeNull();
    const added = screen.getByLabelText("Add keys made in this browser") as HTMLSelectElement;
    // The account's one key leaves room for eleven more.
    expect([...added.options].map((option) => option.value)).toEqual(Array.from({ length: 12 }, (_, count) => String(count)));
    select("Add keys made in this browser", "2");
    const options = (label: string) => [...(screen.getByLabelText(label) as HTMLSelectElement).options].map((option) => option.value);
    expect(options("Guardian threshold")).toEqual(["", "1", "2", "3"]);
    expect(options("Watcher threshold")).toEqual(["", "1", "2", "3"]);
    select("Guardian threshold", "3");
    expect(screen.getByLabelText("Primary signature scheme")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    const confirm = await screen.findByRole("button", { name: "Confirm" });
    const newKeys = loadKey.mock.calls.map(([ref]) => ref);
    const publicKeys = [ME, ...newKeys.map((ref) => "0x" + (ref.kind === "seed" ? ref.seed : "").slice(2, 66))].sort();
    expect(signer.previewAction.mock.calls[0]?.[1].action).toMatchObject({
      kind: "changePolicy",
      proposedPolicy: { keys: publicKeys.map((publicKey) => ({ slots: [{ schemeType: 2, publicKey }] })), thresholdAsGuardian: 3 },
    });
    fireEvent.click(confirm);
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(keptAtSubmit).toBe(2);
    expect(props.onSent.mock.calls[0]![0].change).toContain(
      "Keys · 2 new SLH-BLAKE2s-128s keys, made in this browser, beside the keys in force",
    );
    expect(props.onKeepReplacementKey.mock.calls.map(([key]) => key)).toEqual(
      newKeys.map((ref) => expect.objectContaining({ address: ME, scheme, seed: ref.kind === "seed" ? ref.seed : "" })),
    );
    expect(props.onDropReplacementKey).not.toHaveBeenCalled();
  });

  it("holds Review while a threshold asks more keys than a rotation leaves, until it is lowered", async () => {
    const signer = rotatingSignerMock();
    const props = sheetProps(signer, alone, accountJson(null, 0));
    render(<PolicySheet {...props} />);
    click("Security");
    select("Add keys made in this browser", "1");
    select("Guardian threshold", "2");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    // A rotation to one key and one more: two keys in all, so the threshold of two stays offered.
    expect((screen.getByLabelText("More new keys, beside the new key") as HTMLSelectElement).value).toBe("1");
    const review = screen.getByRole("button", { name: "Review changes" }) as HTMLButtonElement;
    expect(review.disabled).toBe(false);
    select("More new keys, beside the new key", "0");
    expect(screen.getByText("A threshold asks more keys than the proposed policy holds. Lower it, or keep more keys.")).toBeTruthy();
    expect(review.disabled).toBe(true);
    // The threshold the one key cannot meet shows as it is, offered no more.
    const threshold = screen.getByLabelText("Guardian threshold") as HTMLSelectElement;
    expect(threshold.value).toBe("2");
    expect([...threshold.options].map((option) => [option.value, option.disabled])).toEqual([
      ["", false],
      ["1", false],
      ["2", true],
    ]);
    select("Guardian threshold", "1");
    expect(review.disabled).toBe(false);
    fireEvent.click(review);
    await screen.findByRole("button", { name: "Confirm" });
    expect(signer.previewAction.mock.calls[0]![1].action).toMatchObject({
      proposedPolicy: { thresholdAsGuardian: 1, keys: [{ slots: [{ publicKey: NEW_PUBLIC_KEY }] }] },
    });
  });

  it("turns alerts back on at one signature when a rotation leaves one key", async () => {
    const signer = rotatingSignerMock();
    const account = accountJson(null, 0);
    const inForce = account.policy_state.in_force;
    inForce.keys.push([{ scheme: "slh_blake2s_128s", public_key: "0x" + "bb".repeat(32) }, null]);
    inForce.threshold_as_watcher = 2;
    renderSheet(signer, alone, account);
    click("Security");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    select("Watcher threshold", "");
    const sendAlerts = screen.getByLabelText("Send alerts");
    expect(sendAlerts).toHaveProperty("checked", false);
    fireEvent.click(sendAlerts);
    expect(screen.getByLabelText("Send alerts")).toHaveProperty("checked", true);
    expect(screen.queryByText("A threshold asks more keys than the proposed policy holds. Lower it, or keep more keys.")).toBeNull();
    const review = screen.getByRole("button", { name: "Review changes" });
    expect(review).toHaveProperty("disabled", false);
    fireEvent.click(review);
    await screen.findByRole("button", { name: "Confirm" });
    expect(signer.previewAction.mock.calls[0]![1].action).toMatchObject({
      proposedPolicy: { thresholdAsWatcher: 1, keys: [{ slots: [{ publicKey: NEW_PUBLIC_KEY }] }] },
    });
  });

  it("signs a change under a rule of two owner keys with both keys held, and offers no rule of more", async () => {
    const signer = signerMock();
    const secondKey = { kind: "seed" as const, scheme, seed: "0x" + "0c".repeat(48) };
    const account = accountJson(null, 0);
    const inForce = account.policy_state.in_force;
    inForce.keys.push(
      [{ scheme: "slh_blake2s_128s", public_key: "0x" + "bb".repeat(32) }, null],
      [{ scheme: "slh_blake2s_128s", public_key: "0x" + "cc".repeat(32) }, null],
    );
    inForce.change_policy_triplets = [
      { guardian_required: false, owner_threshold: 3, delay_level: 0 },
      { guardian_required: false, owner_threshold: 2, delay_level: 0 },
    ];
    const onSent = renderSheet(signer, { ...alone, ownerKeys: [alone.key, secondKey] }, account);
    const rule = screen.getByLabelText("Authorize this change") as HTMLSelectElement;
    expect([...rule.options].map((option) => option.disabled)).toEqual([true, false]);
    expect(rule.value).toBe("1");
    cancelAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Sign with 2 keys" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signer.previewAction.mock.calls[0]?.[2]).toMatchObject({ numOwnerSignatures: 2, numGuardianSignatures: 0 });
    expect(signer.signAction.mock.calls[0]?.[2]).toEqual({ owners: [alone.key, secondKey], guardians: [] });
  });

  it("offers co-signing for a rule of two owner keys and names how many guardian keys this browser holds", async () => {
    const signer = signerMock();
    const secondGuardianKey = { kind: "seed" as const, scheme, seed: "0x" + "02".repeat(48) };
    const account = accountJson(GUARDIAN, 1);
    const inForce = account.policy_state.in_force;
    inForce.keys.push([{ scheme: "slh_blake2s_128s", public_key: "0x" + "bb".repeat(32) }, null]);
    inForce.transfer_triplets[0]!.owner_threshold = 2;
    const me = { ...alone, guardian: { address: GUARDIAN, label: "Account 0", keys: [guardianKey, secondGuardianKey] } };
    renderSheet(signer, me, account);
    click("Security");
    expect(screen.getByText("2 keys in this browser")).toBeTruthy();
    const coSign = screen.getByLabelText("Co-sign transfers");
    expect(coSign).toHaveProperty("checked", true);
    fireEvent.click(coSign);
    click("Review changes");
    await screen.findByRole("button", { name: "Sign with 3 keys" });
    expect(signer.previewAction.mock.calls[0]![1].action).toMatchObject({
      proposedPolicy: { transferTriplets: [{ ownerThreshold: 2, guardianRequired: false, delayLevel: 1 }] },
    });
  });

  it("warns that this wallet cannot sign future policy changes once a change rule asks more keys than it will hold", () => {
    const warning = "With these rules this wallet cannot sign future policy changes as the owner.";
    renderSheet({}, alone, accountJson(null, 0));
    click("Security");
    select("Add keys made in this browser", "1");
    click("Rules");
    click(/Policy changes/);
    click(/Edit Policy changes rule 1/);
    select("Owner signatures", "2");
    click("Save rule");
    // The account's key and the one added: two keys held, as the rule asks.
    expect(screen.queryByText(warning)).toBeNull();
    click("Security");
    select("Add keys made in this browser", "0");
    expect(screen.getByText(warning)).toBeTruthy();
  });

  it("rotates the account's key to one of another scheme, when picked", async () => {
    const signer = rotatingSignerMock(OTHER_SCHEME);
    const props = sheetProps(signer, alone, accountJson(null, 0));
    render(<PolicySheet {...props} />);
    expect(screen.queryByLabelText("Primary signature scheme")).toBeNull();
    click("Security");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    const picker = screen.getByLabelText("Primary signature scheme") as HTMLSelectElement;
    expect(picker.value).toBe(scheme);
    expect(screen.getByLabelText("Backup scheme")).toHaveProperty("value", "");
    fireEvent.change(picker, { target: { value: OTHER_SCHEME } });
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    await screen.findByRole("button", { name: "Copy proposed public key" });
    expect(screen.getByText(scheme)).toBeTruthy();
    expect(screen.getByText(OTHER_SCHEME)).toBeTruthy();
    expect(signer.seedLength).toHaveBeenCalledWith(OTHER_SCHEME);
    const seed = signer.loadKey.mock.calls[0]![0];
    expect(seed).toMatchObject({ kind: "seed", scheme: OTHER_SCHEME });
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(props.onKeepReplacementKey).toHaveBeenCalledWith(
      expect.objectContaining({ address: ME, scheme: OTHER_SCHEME, seed: (seed as { seed: string }).seed }),
    );
  });

  it("marks the new key refused when the node refuses the rotation, and says the wallet will not use it", async () => {
    const signer = rotatingSignerMock();
    const props = sheetProps(signer, alone, accountJson(null, 0), { error: { code: 18, message: "INVALID_ACCOUNT_POLICY" } });
    render(<PolicySheet {...props} />);
    click("Security");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await screen.findByText(/The wallet will not sign with the new key/);
    expect(props.onDropReplacementKey).toHaveBeenCalledWith(props.onKeepReplacementKey.mock.calls[0]![0]);
  });

  it("names the account a recovery key signs for as the change's sender", async () => {
    const signer = signerMock();
    const onSent = renderSheet(signer, { ...alone, sender: ME }, accountJson(null, 0));
    cancelAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signer.previewAction.mock.calls[0]?.[1]).toMatchObject({ sender: ME });
    expect(signer.signAction.mock.calls[0]?.[1]).toMatchObject({ sender: ME });
  });

  it("signs with the key the review was built for, though the account's key changes before Confirm", async () => {
    const signer = signerMock();
    const props = sheetProps(signer, alone, accountJson(null, 0));
    const { rerender } = render(<PolicySheet {...props} />);
    cancelAndReview();
    const confirm = await screen.findByRole("button", { name: "Confirm" });
    // A recovery comes into force: the account now signs with its recovery key, of another scheme,
    // naming itself the sender.
    const replacementKey = { kind: "seed" as const, scheme: OTHER_SCHEME, seed: "0x" + "0e".repeat(48) };
    rerender(<PolicySheet {...props} scheme={OTHER_SCHEME} me={{ ...alone, key: replacementKey, sender: ME }} />);
    fireEvent.click(confirm);
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signer.signAction.mock.calls[0]?.[0]).toEqual(alone.key);
    expect(signer.signAction.mock.calls[0]?.[1]).not.toHaveProperty("sender");
    expect(await screen.findByText(/^Signed in .* s with SLH-BLAKE2s-128s$/)).toBeTruthy();
  });

  it("submits a complete proposal with the selected delay, watcher and threshold", async () => {
    const signer = signerMock();
    const onSent = renderSheet(signer, alone, accountJson(null, 0));
    click(/Edit Transfers rule 1/);
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "1" } });
    click("Save rule");
    click("Watchtowers");
    fireEvent.focus(screen.getByRole("combobox"));
    fireEvent.click(screen.getByRole("button", { name: /Account 252/ }));
    click("Security");
    fireEvent.click(screen.getByLabelText("Send alerts"));
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    await screen.findByRole("button", { name: "Changes 3", pressed: true });
    expect(screen.getByText("immediate")).toBeTruthy();
    expect(screen.getByText(/It can take effect in the inclusion block/).textContent).toContain(
      "It can take effect in the inclusion block. A watchtower alert can delay activation.",
    );
    expect(screen.getByText("Estimated fee").closest("details")).toBeNull();
    const fee = screen.getByText("Maximum fee");
    expect(fee.closest("details")).toHaveProperty("open", false);
    fireEvent.click(fee);
    expect(fee.closest("details")).toHaveProperty("open", true);
    expect(screen.getByText("Balance after")).toBeTruthy();
    expect(screen.getByText("10 min")).toBeTruthy();
    expect(screen.getByText("+ Account 252")).toBeTruthy();
    expect(screen.getByText("Off")).toBeTruthy();
    expect(screen.queryByText("Policy rule 1")).toBeNull();
    expect(screen.queryByText(ME)).toBeNull();
    fireEvent.click(screen.getByText("Watchtowers"));
    expect(screen.getByText(TOWER)).toBeTruthy();
    click("Full policy");
    expect(screen.getByText("Policy rule 1")).toBeTruthy();
    expect(screen.getByText("1 owner · 10 min")).toBeTruthy();
    expect(screen.getByText(ME)).toBeTruthy();
    expect(screen.queryByText("Off")).toBeNull();
    const request = signer.previewAction.mock.calls[0]?.[1];
    expect(request).toMatchObject({
      nonce: 4, signingMode: "owner",
      action: { kind: "changePolicy", tripletIndex: 0, proposedPolicy: {
        keys: [{ slots: [alone.keySlot] }], watchers: [TOWER], thresholdAsWatcher: 1,
        transferTriplets: [{ delayLevel: 1 }], changePolicyTriplets: [{ delayLevel: 0 }],
      } },
    });
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signer.signAction).toHaveBeenCalledWith(alone.key, request, { owners: [alone.key], guardians: [] });
  });

  it("signs the same request when the network props change after review", async () => {
    const signer = signerMock();
    const props = sheetProps(signer, alone, accountJson(null, 0));
    const { rerender } = render(<PolicySheet {...props} />);
    cancelAndReview();
    await screen.findByRole("button", { name: "Confirm" });
    rerender(<PolicySheet {...props} feeParams={{ minPrice: "5", maxPrice: "10" }} />);
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signer.signAction.mock.calls[0]?.[1]).toBe(signer.previewAction.mock.calls[0]?.[1]);
    expect(signer.signAction.mock.calls[0]?.[1]).toMatchObject({ price: "1" });
  });

  it("accepts a full address and a demo account number outside suggestions, catching duplicate and incomplete input", async () => {
    const signer = rotatingSignerMock();
    renderSheet(signer, alone, accountJson(null, 0));
    click("Watchtowers");
    const input = screen.getByRole("combobox");
    const enter = (value: string) => {
      fireEvent.change(input, { target: { value } });
      fireEvent.keyDown(input, { key: "Enter" });
    };
    enter("0x12");
    expect(screen.getByText(/64 hex digits/)).toBeTruthy();
    enter("0x" + "AB".repeat(32));
    enter("0x" + "ab".repeat(32));
    expect(screen.getByText(/Already following/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Review changes" })).toHaveProperty("disabled", true);
    enter("#7");
    await screen.findByText("Account 7");
    expect(signer.loadKey).toHaveBeenCalledWith(expect.objectContaining({ index: 7 }));
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(signer.previewAction.mock.calls[0]?.[1].action).toMatchObject({
      proposedPolicy: { watchers: ["0x" + "ab".repeat(32), "0x" + "ee".repeat(32)] },
    });
  });

  it("refuses account numbers and hides the preset on a network without demo accounts, and loads no key", async () => {
    const signer = rotatingSignerMock();
    const setup = withOwnerKey(parseAccount(ME, accountJson(GUARDIAN, 1)).policyState.inForce, alone.keySlot);
    renderSheet(signer, { ...alone, setup }, accountJson(null, 0), { hasDemoAccounts: false });
    click("Watchtowers");
    const watchtower = screen.getByRole("combobox");
    fireEvent.change(watchtower, { target: { value: "#0" } });
    fireEvent.keyDown(watchtower, { key: "Enter" });
    expect(screen.getByRole("alert").textContent).toBe("Enter an address.");
    fireEvent.change(watchtower, { target: { value: "" } });

    click("Security");
    expect(screen.queryByRole("button", { name: /Use Account 0 preset/ })).toBeNull();
    const guardian = screen.getByLabelText("Guardian address");
    fireEvent.change(guardian, { target: { value: "0" } });
    fireEvent.keyDown(guardian, { key: "Enter" });
    expect((await screen.findByRole("alert")).textContent).toBe("Enter an address.");
    expect(signer.loadKey).not.toHaveBeenCalled();
  });

  it("edits both sets of rules, rejects duplicates and authorizes under a current rule", async () => {
    const signer = signerMock();
    const account = accountJson(null, 0);
    account.policy_state.in_force.change_policy_triplets.push({ owner_threshold: 1, guardian_required: false, delay_level: 2 });
    renderSheet(signer, alone, account);
    click("Add rule");
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "0" } });
    expect(screen.getByText(/already exists/)).toBeDefined();
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "3" } });
    click("Add rule");
    click(/Policy changes/);
    click(/Edit Policy changes rule 2/);
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "11" } });
    click("Save rule");
    fireEvent.change(screen.getByLabelText("Authorize this change"), { target: { value: "1" } });
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    expect(screen.getByRole("button", { name: "Changes 2" })).toBeTruthy();
    expect(screen.getByText("+ 1 owner · 2 h")).toBeTruthy();
    expect(screen.getByText("30 min")).toBeTruthy();
    expect(screen.getByText("56 days")).toBeTruthy();
    expect(screen.getByText(/It waits 30 min from the block that includes it/)).toBeTruthy();
    expect(screen.queryByText(/It can take effect in the inclusion block/)).toBeNull();
    expect(screen.queryByText("Policy rule 1")).toBeNull();
    expect(signer.previewAction.mock.calls[0]?.[1].action).toMatchObject({
      tripletIndex: 1,
      proposedPolicy: { transferTriplets: [{ delayLevel: 0 }, { delayLevel: 3 }], changePolicyTriplets: [{ delayLevel: 0 }, { delayLevel: 11 }] },
    });
  });

  it.each(["Travel", "1"])("adds the visible browser match for %s on Enter", (value) => {
    const props = sheetProps({}, alone, accountJson(null, 0));
    render(<PolicySheet {...props} labelOf={() => "Travel 1"} />);
    click("Watchtowers");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByRole("button", { name: "Remove Travel 1" })).toBeTruthy();
  });

  it("offers address entry without a dropdown when there are no other browser accounts", () => {
    const props = sheetProps({}, alone, accountJson(null, 0));
    render(<PolicySheet {...props} watcherChoices={[]} />);
    click("Watchtowers");
    const input = screen.getByRole("combobox", { name: "Watchtower address" });
    fireEvent.focus(input);
    expect(input).toHaveProperty("placeholder", "0x address");
    expect(screen.queryByRole("grid")).toBeNull();
    fireEvent.change(input, { target: { value: TOWER } });
    click("Add");
    expect(screen.getByRole("button", { name: "Remove Account 252" })).toBeTruthy();
  });

  it("ignores Enter on a blank watcher query and still allows picking a suggestion", () => {
    renderSheet({}, alone, accountJson(null, 0));
    click("Watchtowers");
    const input = screen.getByRole("combobox");
    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: "   " } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(input.getAttribute("aria-invalid")).toBe("false");
    fireEvent.click(screen.getByRole("button", { name: /Account 252/ }));
    expect(screen.getByRole("button", { name: "Remove Account 252" })).toBeTruthy();
  });

  it("caps the watcher selection at six", () => {
    const ids = Array.from({ length: 7 }, (_, i) => "0x" + String(i).repeat(64));
    const props = sheetProps({}, alone, accountJson(null, 0));
    render(<PolicySheet {...props} watcherChoices={ids} labelOf={String} />);
    click("Watchtowers");
    const input = screen.getByRole("combobox");
    for (const id of ids.slice(0, 6)) {
      fireEvent.change(input, { target: { value: id } });
      click("Add");
    }
    expect(input).toHaveProperty("disabled", true);
    fireEvent.click(screen.getAllByRole("button", { name: /Remove / })[0]!);
    expect(input).toHaveProperty("disabled", false);
  });

  it("keeps shifted rules out of Changes and renumbers them in Full policy", async () => {
    const account = accountJson(null, 0);
    account.policy_state.in_force.transfer_triplets.push({ owner_threshold: 1, guardian_required: false, delay_level: 1 });
    renderSheet(signerMock(), alone, account);
    click(/Edit Transfers rule 1/);
    click("Remove");
    click("Review changes");
    await screen.findByText("− 1 owner · immediate");
    expect(screen.queryByText(/10 min/)).toBeNull();
    click("Full policy");
    expect(screen.getByText("Transfer rule 1")).toBeTruthy();
    expect(screen.getByText(/1 owner · 10 min/)).toBeTruthy();
    expect(screen.queryByText("Transfer rule 2")).toBeNull();
  });

  it("shows removed rules only in Changes and unchanged rules only in Full policy", async () => {
    const account = accountJson(null, 0);
    account.policy_state.in_force.transfer_triplets.push({ owner_threshold: 1, guardian_required: false, delay_level: 1 });
    renderSheet(signerMock(), alone, account);
    click(/Edit Transfers rule 2/);
    click("Remove");
    click("Review changes");
    await screen.findByText("− 1 owner · 10 min");
    expect(screen.queryByText("Transfer rule 1")).toBeNull();
    click("Full policy");
    expect(screen.getByText("Transfer rule 1")).toBeTruthy();
    expect(screen.queryByText("Transfer rule 2")).toBeNull();
  });

  it("shows only changed watchtowers, then the complete proposed list with copyable addresses", async () => {
    const account = accountJson(null, 0);
    const kept = "0x" + "cd".repeat(32);
    const added = "0x" + "fe".repeat(32);
    account.policy_state.in_force.watchers = [TOWER, kept];
    renderSheet(signerMock(), alone, account);
    click("Watchtowers");
    click("Remove Account 252");
    fireEvent.change(screen.getByRole("combobox"), { target: { value: added } });
    click("Add");
    click("Review changes");
    await screen.findByText("− Account 252");
    expect(screen.getByText("+ " + added)).toBeTruthy();
    expect(document.body.textContent).not.toContain(kept);
    fireEvent.click(screen.getByText("Watchtowers"));
    expect(screen.getByText(TOWER)).toBeTruthy();
    expect(screen.getByText(added)).toBeTruthy();
    click("Full policy");
    expect(screen.getByText(kept)).toBeTruthy();
    expect(screen.getByText(added)).toBeTruthy();
    expect(screen.queryByText(TOWER)).toBeNull();
  });

  it("keeps the reviewed key slots across polls, including every key the rotation drops", async () => {
    const signer = rotatingSignerMock();
    const account = accountJson(null, 0);
    const other = "0x" + "53".repeat(32);
    const second = "0x" + "ad".repeat(32);
    const keys = account.policy_state.in_force.keys;
    keys[0]![1] = { scheme: "slh_dsa_sha2_128s", public_key: other };
    keys.push([{ scheme: "slh_blake2s_128f", public_key: second }, null]);
    const props = sheetProps(signer, alone, account);
    const { rerender } = render(<PolicySheet {...props} />);
    click("Security");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    click("Review changes");
    await screen.findByRole("button", { name: "Confirm" });
    rerender(<PolicySheet {...props} myAccount={parseAccount(ME, accountJson(null, 0))} />);
    for (const key of [ME, other, second, NEW_PUBLIC_KEY]) expect(screen.getByText(key)).toBeTruthy();
    for (const name of ["SLH-DSA-SHA2-128s", "SLH-BLAKE2s-128f"]) expect(document.body.textContent).toContain(name);
    expect(document.body.textContent).not.toMatch(/Scheme \d/);
    click("Full policy");
    for (const key of [ME, other, second]) expect(screen.queryByText(key)).toBeNull();
    expect(screen.getByText(NEW_PUBLIC_KEY)).toBeTruthy();
    click("Changes 1");
    expect(screen.getByText(other)).toBeTruthy();
    click("Confirm");
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signer.signAction.mock.calls[0]?.[1]).toBe(signer.previewAction.mock.calls[0]?.[1]);
  });

  it("refreshes the form when the active policy changes", () => {
    const props = sheetProps({}, alone, accountJson(null, 0));
    const { rerender } = render(<PolicySheet {...props} />);
    click(/Edit Transfers rule 1/);
    fireEvent.change(screen.getByLabelText("Delay"), { target: { value: "3" } });
    rerender(<PolicySheet {...sheetProps({}, alone, accountJson(null, 2))} />);
    click(/Edit Transfers rule 1/);
    expect(screen.getByLabelText("Delay")).toHaveProperty("value", "2");
  });

  it("refuses a stale Activity cancellation if the queue emptied before review", async () => {
    const signer = signerMock();
    const props = sheetProps(signer, alone, accountJson(null, 1));
    render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    await screen.findByText("No transfers are still waiting. There is nothing to cancel.");
    expect(signer.previewAction).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Sign and cancel all" })).toBeNull();
  });

  it.each(["nonce", "waiting fees"])("stops before quoting if the %s changed since Activity", async field => {
    const signer = signerMock();
    const account = { ...accountJson(null, 1), waiting_fees: "120000" };
    const props = sheetProps(signer, alone, account);
    if (field === "nonce") account.nonce = "6";
    else account.waiting_fees = "60000";
    render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    await screen.findByText("The account or watchtower delay changed. Review the cancellation again.");
    expect(signer.previewAction).not.toHaveBeenCalled();
  });

  it("uses the selected policy-change delay and stops offering cancellation when Activity empties", async () => {
    const signer = signerMock();
    const account = { ...accountJson(null, 1), waiting_fees: "120000" };
    account.policy_state.in_force.change_policy_triplets.push({ owner_threshold: 1, guardian_required: false, delay_level: 3 });
    const props = sheetProps(signer, alone, account);
    const { rerender } = render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    select("Authorize this change", "1");
    click("Review cancellation");
    await screen.findByText("Outgoing transfers will be blocked for 2 hours");
    expect(signer.previewAction.mock.calls[0]?.[1].action).toMatchObject({
      tripletIndex: 1, proposedPolicy: props.myAccount.policyState.inForce,
    });
    rerender(<PolicySheet {...props} waitingTransactions={[]} />);
    expect(screen.getByRole("button", { name: "Sign and cancel all" })).toHaveProperty("disabled", true);
    expect(signer.signAction).not.toHaveBeenCalled();
  });

  it("includes watchtower delays in cancellation and asks for another review if the alert changes", async () => {
    const signer = signerMock();
    const account = { ...accountJson(null, 1), waiting_fees: "120000", watcher_delay_level: 4, watcher_alert_levels: [4] };
    account.policy_state.in_force.watchers = [TOWER];
    const props = sheetProps(signer, alone, account);
    render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    await screen.findByText("Outgoing transfers will be blocked for 6 hours");
    expect(screen.getByText(/A watchtower alert sets this delay/)).toBeTruthy();
    account.watcher_alert_levels = [0];
    account.watcher_delay_level = 0;
    click("Sign and cancel all");
    await screen.findByText(/The account or watchtower delay changed/);
    expect(signer.signAction).not.toHaveBeenCalled();
    click("Review cancellation");
    await screen.findByText("Outgoing transfers will be blocked for 10 minutes");
    click("Sign and cancel all");
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signer.signAction.mock.calls[0]?.[1].action).toEqual({
      kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy: props.myAccount.policyState.inForce,
    });
  });

  it.each(["nonce", "active policy", "waiting fees"])("refuses to sign when only the %s changes after reviewing Cancel all", async field => {
    const signer = signerMock();
    const account = { ...accountJson(null, 1), waiting_fees: "120000" };
    const props = sheetProps(signer, alone, account);
    render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    await screen.findByText("Outgoing transfers will be blocked for 10 minutes");
    if (field === "nonce") account.nonce = "5";
    else if (field === "waiting fees") account.waiting_fees = "0";
    else account.policy_state.in_force = policyJson(null, 2);
    click("Sign and cancel all");
    await screen.findByText(/The account or watchtower delay changed/);
    expect(signer.signAction).not.toHaveBeenCalled();
    expect(props.onSent).not.toHaveBeenCalled();
  });

  it("warns about replacement and refuses to sign if a pending same-policy cancellation activates", async () => {
    const signer = signerMock();
    // At review time (1050), the five-minute wait to replace it has passed but activation is still ahead.
    const account = accountJson(null, 1, {
      ...pending, requested_at: "600", own_due_at: "1200", expected_activation_at: "1200",
    });
    account.waiting_fees = "120000";
    const props = sheetProps(signer, alone, account);
    render(<PolicySheet {...props} waitingTransactions={waitingTransactions} />);
    await screen.findByText("This also replaces your pending policy change.");
    // Activation clears the pending change without changing the policy or the nonce.
    account.policy_state.pending_change = null;
    click("Sign and cancel all");
    await screen.findByText(/The account or watchtower delay changed/);
    expect(signer.signAction).not.toHaveBeenCalled();
    expect(props.onSent).not.toHaveBeenCalled();
  });

  it("uses an unchanged proposal to cancel and co-signs when the row requires it", async () => {
    const signer = signerMock();
    const onSent = renderSheet(signer, guarded, accountJson(GUARDIAN, 1));
    cancelAndReview();
    await screen.findByText("Your policy stays the same.");
    expect(screen.getByRole("button", { name: "Changes 0" })).toBeTruthy();
    expect(screen.queryByText("Signing key")).toBeNull();
    fireEvent.click(await screen.findByRole("button", { name: "Sign with both keys" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    const call = signer.signAction.mock.calls[0]!;
    expect(call[1].signingMode).toBe("both");
    expect(call[1].action).toMatchObject({ proposedPolicy: signer.previewAction.mock.calls[0]?.[2].policy });
    expect(call[2]).toEqual({ owners: [guarded.key], guardians: [guardianKey] });
  });

  it("blocks an equal delay during the five minute spacing", async () => {
    renderSheet({}, alone, accountJson(null, 1, pending));
    cancelAndReview();
    expect(await screen.findByText(/Wait five minutes/)).toBeTruthy();
  });

  it("allows one extra key and duplicate watchtowers with checks off, removing one occurrence at a time", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("watchtowers must be strictly increasing");
    renderSheet(signer, alone, accountJson(null, 0), { checksOff: true });
    click("Security");
    expect((screen.getByLabelText("Add keys made in this browser") as HTMLSelectElement).options).toHaveLength(13);
    click("Watchtowers");
    for (let i = 0; i < 7; i++) {
      fireEvent.change(screen.getByRole("combobox"), { target: { value: TOWER } });
      click("Add");
    }
    expect(screen.getByRole("combobox")).toHaveProperty("disabled", true);
    fireEvent.click(screen.getAllByRole("button", { name: "Remove Account 252" })[0]!);
    expect(screen.getByRole("combobox")).toHaveProperty("disabled", false);
    click("Review changes");
    await screen.findByText("Expected rejection");
    expect(signer.checkPolicy.mock.calls[0]![0].watchers).toEqual(Array(6).fill(TOWER));
    expect(screen.getAllByText("+ Account 252")).toHaveLength(6);
  });

  it.each(["Broken signature", "Truncated bytes"])("names the skipped %s fault on unsigned tests", async label => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("each action needs a triplet");
    renderSheet(signer, alone, accountJson(null, 0), {
      checksOff: true, error: { code: 18, message: "INVALID_ACCOUNT_POLICY" },
    });
    fireEvent.click(screen.getByLabelText(new RegExp(label)));
    click(/Edit Transfers rule 1/);
    click("Remove");
    click("Review changes");
    const warning = `This unsigned test skips the “${label}” fault.`;
    await screen.findByText(warning);
    click("Send unchecked");
    await screen.findByText("As expected");
    expect(screen.getByText(warning)).toBeTruthy();
    expect(screen.getByText("Invalid policy")).toBeTruthy();
    expect(screen.getByText("INVALID_ACCOUNT_POLICY · each action needs a triplet")).toBeTruthy();
    expect(signer.signAction).not.toHaveBeenCalled();
  });

  it("sends a draft with no transfer rules only on request and shows the actual refusal without signing", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("each action needs a triplet");
    const account = accountJson(null, 0);
    account.policy_state.in_force.transfer_triplets.push({ owner_threshold: 1, guardian_required: false, delay_level: 1 });
    const props = sheetProps(signer, alone, account, { checksOff: true, error: { code: 18, message: "INVALID_ACCOUNT_POLICY" } });
    const submit = vi.spyOn(props.api, "submit").mockRejectedValueOnce(new Error("Offline"));
    render(<PolicySheet {...props} />);
    for (let i = 0; i < 2; i++) {
      click(/Edit Transfers rule 1/);
      click("Remove");
    }
    click("Review changes");
    await screen.findByText("Expected rejection");
    expect(signer.encodeInvalidPolicy).toHaveBeenCalledWith(expect.objectContaining({
      sender: ME, nonce: 4, action: expect.objectContaining({
        proposedPolicy: expect.objectContaining({ transferTriplets: [] }),
      }),
    }));
    expect(submit).not.toHaveBeenCalled();
    click("Send unchecked");
    await screen.findByText("Offline");
    click("Send unchecked");
    await screen.findByText("As expected");
    expect(submit.mock.calls).toEqual([["0x0102"], ["0x0102"]]);
    expect(screen.queryByRole("button", { name: "Send unchecked" })).toBeNull();
    expect(signer.signAction).not.toHaveBeenCalled();
    expect(props.onSent).not.toHaveBeenCalled();
    expect(props.onKeepReplacementKey).not.toHaveBeenCalled();
    click("Edit policy");
    expect(screen.queryByRole("button", { name: /Edit Transfers rule/ })).toBeNull();
  });

  it("checks zero owners without adding a guardian and offers to submit the draft", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValueOnce("a triplet must require at least one signer");
    const props = sheetProps(signer, alone, accountJson(null, 0), { checksOff: true });
    const { rerender } = render(<PolicySheet {...props} />);
    click(/Edit Transfers rule 1/);
    expect(screen.getByRole("option", { name: "0" })).toHaveProperty("disabled", false);
    select("Owner signatures", "0");
    expect(screen.getByLabelText("Guardian")).toHaveProperty("value", "0");
    click("Save rule");
    expect(screen.getByRole("button", { name: /Edit Transfers rule 1, 0 owners/ })).toBeTruthy();
    click("Review changes");
    await screen.findByText("a triplet must require at least one signer");
    expect(signer.checkPolicy.mock.calls[0]![0].transferTriplets).toEqual([
      { ownerThreshold: 0, guardianRequired: false, delayLevel: 0 },
    ]);
    expect(screen.getByText("0 owners")).toBeTruthy();
    expect(screen.queryByText(/cancels all waiting/)).toBeNull();
    expect(screen.getByRole("button", { name: "Send unchecked" })).toBeTruthy();
    expect(signer.previewAction).not.toHaveBeenCalled();
    expect(signer.signAction).not.toHaveBeenCalled();
    click("Edit policy");
    click(/Edit Transfers rule 1/);
    expect(screen.getByLabelText("Owner signatures")).toHaveProperty("value", "0");

    rerender(<PolicySheet {...props} checksOff={false} />);
    click(/Edit Transfers rule 1/);
    expect(screen.getByLabelText("Owner signatures")).toHaveProperty("value", "1");
    expect(screen.getByRole("option", { name: "0" })).toHaveProperty("disabled", true);
    expect(screen.getByRole("option", { name: "Required" })).toHaveProperty("disabled", true);
    expect(screen.queryByRole("option", { name: "2" })).toBeNull();
    expect(screen.queryByRole("option", { name: "14 days" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
  });

  it("keeps an explicit zero distinct from disabling a role, then submits a corrected policy", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValueOnce("role threshold 0 is outside 1..=1");
    renderSheet(signer, alone, accountJson(null, 0), { checksOff: true });
    click("Security");
    select("Watcher threshold", "0");
    select("Guardian threshold", "0");
    click("Review changes");
    await screen.findByText("role threshold 0 is outside 1..=1");
    expect(screen.getAllByText("0 owners")).toHaveLength(2);
    expect(signer.checkPolicy.mock.calls[0]![0]).toMatchObject({ thresholdAsWatcher: 0, thresholdAsGuardian: 0 });
    click("Edit policy");
    select("Watcher threshold", "1");
    select("Guardian threshold", "");
    click("Review changes");
    fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));
    await screen.findByText("Sent");
    const proposedPolicy = signer.checkPolicy.mock.calls[1]![0];
    expect(proposedPolicy).toMatchObject({ thresholdAsWatcher: 1, thresholdAsGuardian: null });
    expect(signer.signAction.mock.calls[0]![1].action).toMatchObject({ proposedPolicy });
  });

  it("checks a role that needs more keys than a rotation leaves, without keeping the new key", async () => {
    const signer = rotatingSignerMock();
    signer.checkPolicy.mockResolvedValueOnce("role threshold 2 is outside 1..=1");
    const props = sheetProps(signer, alone, accountJson(null, 0), { checksOff: true });
    render(<PolicySheet {...props} />);
    click("Security");
    select("Guardian threshold", "2");
    fireEvent.click(screen.getByLabelText("Replace signing key"));
    click("Review changes");
    await screen.findByText("role threshold 2 is outside 1..=1");
    expect(screen.getByText(NEW_PUBLIC_KEY)).toBeTruthy();
    expect(signer.checkPolicy.mock.calls[0]![0].thresholdAsGuardian).toBe(2);
    expect(props.onKeepReplacementKey).not.toHaveBeenCalled();
  });

  it("keeps duplicate rules, unavailable guardians, excessive owner counts and long transfer delays in the draft", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("owner threshold 13 exceeds the logical key limit of 12");
    renderSheet(signer, alone, accountJson(null, 0), { checksOff: true });
    click("Add rule");
    select("Delay", "0");
    click("Add rule");
    click("Add rule");
    select("Owner signatures", "13");
    select("Guardian", "1");
    select("Delay", "9");
    click("Add rule");
    click("Review changes");
    await screen.findByText("Expected rejection");
    const original = { ownerThreshold: 1, guardianRequired: false, delayLevel: 0 };
    expect(signer.checkPolicy.mock.calls[0]![0].transferTriplets).toEqual([
      original, original, { ownerThreshold: 13, guardianRequired: true, delayLevel: 9 },
    ]);
  });

  it("allows an empty proposed policy rule list while keeping recovery from reading a missing rule", async () => {
    const signer = signerMock();
    signer.checkPolicy.mockResolvedValue("each action needs a triplet");
    renderSheet(signer, guarded, accountJson(GUARDIAN, 1), { checksOff: true });
    click(/Policy changes/);
    click(/Edit Policy changes rule 1/);
    click("Remove");
    click("Security");
    expect(screen.getByLabelText("Guardian recovery")).toHaveProperty("disabled", true);
    click("Review changes");
    await screen.findByText("each action needs a triplet");
    expect(signer.checkPolicy.mock.calls[0]![0].changePolicyTriplets).toEqual([]);
    expect(screen.getByText("− 1 owner and guardian · 10 min")).toBeTruthy();
  });

  it("shows the expected refusal when sending a self guardian fault", async () => {
    const signer = signerMock();
    renderSheet(signer, alone, accountJson(null, 0), {
      checksOff: true, error: { code: 18, message: "INVALID_ACCOUNT_POLICY" },
    });
    fireEvent.click(screen.getByLabelText(/Names itself/));
    cancelAndReview();
    await screen.findByText("Guardian");
    expect(signer.checkPolicy.mock.calls[0]![0].guardian).toBe(ME);
    expect(screen.queryByText("Your policy stays the same.")).toBeNull();
    expect(screen.getByRole("button", { name: "Copy proposed guardian address", hidden: true }).parentElement?.textContent).toBe(ME);
    fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));
    expect(await screen.findByText("As expected")).toBeTruthy();
    expect(signer.signAction.mock.calls[0]?.[1].action).toMatchObject({ proposedPolicy: { guardian: ME } });
  });

  it("uses the pending index for a spacing fault with the guardian", async () => {
    const signer = signerMock();
    renderSheet(signer, guarded, accountJson(GUARDIAN, 1, pending), { checksOff: true });
    fireEvent.click(screen.getByLabelText(/Inside the spacing/));
    cancelAndReview();
    await screen.findByRole("button", { name: "Send unchecked" });
    expect(signer.previewAction.mock.calls[0]?.[1]).toMatchObject({ signingMode: "both", action: { tripletIndex: 0 } });
  });

  it("stops when the active account and the reviewed guardian disagree", async () => {
    renderSheet({}, alone, accountJson(GUARDIAN, 1));
    cancelAndReview();
    expect(await screen.findByText(/The guardian changed/)).toBeTruthy();
  });

  it("distinguishes accidental no-op edits from deliberate cancellation", async () => {
    renderSheet({}, alone, accountJson(null, 0));
    expect(screen.getByRole("button", { name: "Review changes" })).toHaveProperty("disabled", true);
    click("Cancel transfers");
    expect(screen.getByRole("button", { name: "Review cancellation" })).toHaveProperty("disabled", false);
  });
});

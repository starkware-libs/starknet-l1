// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveAccount } from "@/lib/accounts";
import { type AccountState, type FeeParams, NodeApi, parseAccount } from "@/lib/nodeApi";
import type { SentTransaction } from "@/lib/sentLog";
import type { ActionPreview, SignedAction } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { AlertSheet } from "./AlertSheet";

afterEach(cleanup);

const scheme = "SLH-BLAKE2s-128s";
const TOWER = "0x" + "0b".repeat(32);
const tower: ActiveAccount = {
  label: "Account 252",
  badge: "252",
  address: TOWER,
  keySlot: { schemeType: 2, publicKey: TOWER },
  key: { kind: "seed", scheme, seed: "0x" + "09".repeat(48) },
  ownerKeys: [{ kind: "seed", scheme, seed: "0x" + "09".repeat(48) }],
};

const PARAMS: FeeParams = {
  minPrice: "1",
  maxPrice: "10",
};

/** The watchtower as the node writes it, at timestamp 1,050, with `alert` the one it raised last. */
function accountJson(alert: unknown = null) {
  const row = { owner_threshold: 1, guardian_required: false, delay: "zero" };
  const policy = {
    keys: [[{ scheme: "slh_blake2s_128s", public_key: TOWER }, null]],
    transfer_triplets: [row], change_policy_triplets: [row],
    threshold_as_guardian: 1, threshold_as_watcher: 1 as number | null, watchers: [], guardian: null,
  };
  return {
    head: { hash: "0x" + "22".repeat(32), height: "119" },
    exists: true,
    balance: "1000000000",
    nonce: "4",
    policy_state: {
      history_watchers: [],
      in_force: policy,
      pending_change: null,
    },
    alert,
  };
}

const preview: ActionPreview = {
  signersPending: false, newAccountGas: 0,
  waits: false,
  bodyBytes: 60,
  gas: 40_000,
  maxGas: 40_000,
  totalAmount: "0",
  maxFee: "80000",
  estimatedFee: "80000",
  balanceAfter: "999920000",
};
const signed: SignedAction = { hash: "0x" + "cd".repeat(32), raw: "0x0a0b0c", bodyBytes: 60, transactionBytes: 8_000, signingMs: 260 };

function node(account: unknown, error?: { code: number; message: string; data?: unknown }): typeof fetch {
  return (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string }[];
    const answers = calls.map((call) =>
      call.method === "spq_submitTransaction"
        ? error === undefined
          ? { jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }
          : { jsonrpc: "2.0", id: call.id, error }
        : call.method === "spq_getHead"
          ? { jsonrpc: "2.0", id: call.id, result: { hash: "0x" + "22".repeat(32), height: "119", timestamp: "2000" } }
          : { jsonrpc: "2.0", id: call.id, result: account },
    );
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
}

function sheetProps(
  signer: Partial<SignerClient>,
  nodeAccount: ReturnType<typeof accountJson>,
  options: { checksOff?: boolean; error?: { code: number; message: string; data?: unknown } } = {},
) {
  const myAccount: AccountState = parseAccount(TOWER, nodeAccount);
  return {
    api: new NodeApi("https://node.test/v0", node(nodeAccount, options.error)),
    signer: signer as SignerClient,
    networkId: 1,
    scheme,
    feeParams: PARAMS,
    timestamp: 2_000,
    me: tower,
    myAccount,
    checksOff: options.checksOff ?? false,
    onClose: () => {},
    onSent: vi.fn<(sent: SentTransaction) => void>(),
  };
}

function renderSheet(
  signer: Partial<SignerClient>,
  nodeAccount: ReturnType<typeof accountJson>,
  options: { checksOff?: boolean; error?: { code: number; message: string; data?: unknown } } = {},
) {
  const props = sheetProps(signer, nodeAccount, options);
  render(<AlertSheet {...props} />);
  return props.onSent;
}

describe("AlertSheet", () => {
  it("raises an alert, signed by the watchtower alone, and explains the minimum duration", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, accountJson());

    expect(screen.getByText("No active alert.")).toBeTruthy();
    fireEvent.click(screen.getByLabelText("Level 4 · 6 h"));
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Set alert to Level 4 · 6 h");
    expect(screen.getByText(/minimum duration starts/)).toBeTruthy();
    const request = previewAction.mock.calls[0]?.[1];
    expect(request).toEqual({
      network: 1,
      nonce: 4,
      price: "1",
      signingMode: "owner",
      action: { kind: "alert", level: 4 },
    });

    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signAction).toHaveBeenCalledWith(tower.key, request, { owners: [tower.key], guardians: [] });
    expect(onSent.mock.calls[0]?.[0]).toMatchObject({ kind: "alert", nonce: 4, alertLevel: 4, transfers: [], amount: "0" });
  });

  it("signs the request it reviewed, at the price shown, when the network props change before Confirm", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const props = sheetProps({ previewAction, signAction }, accountJson());
    const { rerender } = render(<AlertSheet {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Set alert to Level 3 · 2 h");
    rerender(<AlertSheet {...props} feeParams={{ minPrice: "5", maxPrice: "10" }} />);
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[1]).toBe(previewAction.mock.calls[0]?.[1]);
    expect(signAction.mock.calls[0]?.[1]).toMatchObject({ price: "1" });
  });

  it("signs with the key the review was built for, though the account's key changes before Confirm", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const props = sheetProps({ previewAction, signAction }, accountJson());
    const { rerender } = render(<AlertSheet {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Set alert to Level 3 · 2 h");
    // A recovery comes into force: the account now signs with its recovery key, of another scheme,
    // naming itself the sender.
    const replacementKey = { kind: "seed" as const, scheme: "SLH-BLAKE2s-128f", seed: "0x" + "0e".repeat(48) };
    rerender(<AlertSheet {...props} scheme="SLH-BLAKE2s-128f" me={{ ...tower, key: replacementKey, sender: TOWER }} />);
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[0]).toEqual(tower.key);
    expect(signAction.mock.calls[0]?.[1]).not.toHaveProperty("sender");
    expect(await screen.findByText(/^Signed in .* s with SLH-BLAKE2s-128s$/)).toBeTruthy();
  });

  it("rejects a request after the account disables the role", async () => {
    const account = accountJson();
    account.policy_state.in_force.threshold_as_watcher = null;
    renderSheet({}, account);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByText(/Enable alerts/)).toBeTruthy();
  });

  it("blocks repeats and early lowering while allowing an increase", () => {
    renderSheet({}, accountJson({ level: "six_hours", level_set_at: "1000" }));
    expect(screen.getByLabelText("Clear alert")).toHaveProperty("disabled", true);
    expect(screen.getByLabelText(/Level 3/)).toHaveProperty("disabled", true);
    expect(screen.getByLabelText(/Level 4/)).toHaveProperty("disabled", true);
    expect(screen.getByLabelText(/Level 5/)).toHaveProperty("checked", true);
  });

  it("offers no level when a new alert is already at the maximum", () => {
    renderSheet({}, accountJson({ level: "two_weeks", level_set_at: "1000" }));
    expect(screen.getByRole("button", { name: "Review" })).toHaveProperty("disabled", true);
  });

  it("shows the rejection of an early clear when sending unchecked", async () => {
    const previewAction = vi.fn().mockResolvedValue(preview);
    const signAction = vi.fn().mockResolvedValue(signed);
    renderSheet({ previewAction, signAction }, accountJson({ level: "two_hours", level_set_at: "1000" }), {
      checksOff: true, error: { code: 23, message: "ALERT_LOWERING_TOO_EARLY" },
    });
    fireEvent.click(screen.getByRole("radio", { name: "Clear alert" }));
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));
    expect(await screen.findByText("As expected")).toBeTruthy();
  });

  it("signs an explicit clear once the minimum duration has passed", async () => {
    const previewAction = vi.fn().mockResolvedValue(preview);
    const signAction = vi.fn().mockResolvedValue(signed);
    const props = sheetProps({ previewAction, signAction }, accountJson({ level: "two_hours", level_set_at: "1000" }));
    const api = props.api;
    vi.spyOn(api, "head").mockResolvedValue({ hash: "0x" + "22".repeat(32), height: 119, timestamp: 8200 });
    render(<AlertSheet {...props} timestamp={8200} />);
    fireEvent.click(screen.getByLabelText("Clear alert"));
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(props.onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[1].action).toEqual({ kind: "alert", level: 0 });
  });
});

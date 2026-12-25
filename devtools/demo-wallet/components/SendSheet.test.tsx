// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveAccount } from "@/lib/accounts";
import * as guardian from "@/lib/guardian";
import { type AccountState, NodeApi, initialPolicy, parsePolicy } from "@/lib/nodeApi";
import type { SentTransaction } from "@/lib/sentLog";
import { type SignedTransfer, type TransferPreview, paymentAction } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { SendSheet } from "./SendSheet";

afterEach(cleanup);

const scheme = "SLH-BLAKE2s-128s";
const me: ActiveAccount = {
  label: "My account 1",
  keySlot: { schemeType: 2, publicKey: "0x" + "ab".repeat(32) },
  badge: "M1",
  address: "0x" + "aa".repeat(32),
  key: { kind: "seed", scheme, seed: "0x" + "09".repeat(48) },
  ownerKeys: [{ kind: "seed", scheme, seed: "0x" + "09".repeat(48) }],
};
const recipient = "0x" + "bb".repeat(32);
/** An account still on the network's initial policy, as `spq_getAccount` gives it. */
const SINGLE_KEY_POLICY_STATE = { history_watchers: [], in_force: null, pending_change: null };
/** The account as the last poll read it: before its transfer at nonce 1 reached a block. */
const polled: AccountState = {
  address: me.address,
  exists: true,
  balance: "1000000000",
  nonce: 1,
  waitingFees: "0",
  headHeight: 118,
  headHash: "0x" + "21".repeat(32),
  policyState: { historyWatchers: [], inForce: initialPolicy(), pendingChange: undefined },
};

/** One transfer to an account that has a record, from an account past its first transaction. */
const preview: TransferPreview = {
  signersPending: false, newAccountGas: 0,
  waits: false,
  bodyBytes: 109,
  gas: 60_516,
  maxGas: 1_193_516,
  totalAmount: "1",
  maxFee: "1193516",
  estimatedFee: "60516",
  balanceAfter: "999833386",
};
const signed: SignedTransfer = {
  hash: "0x" + "cd".repeat(32),
  raw: "0x0a0b0c",
  bodyBytes: 109,
  transactionBytes: 8_000,
  signingMs: 260,
};

/**
 * A node at height 119, where `me` is at nonce 2; the addresses in
 * `newAccounts` have no record yet.
 */
function node(
  newAccounts: ReadonlySet<string> = new Set(),
  submit: { error?: { code: number; message: string; data?: unknown }; submitted?: string[] } = {},
): typeof fetch {
  return (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as {
      id: number;
      method: string;
      params?: { address?: string; transaction?: string; hash?: string };
    }[];
    const answers = calls.map((call) => {
      if (call.method === "spq_getTransactionStatus") {
        return { jsonrpc: "2.0", id: call.id, result: { head: { hash: "0x" + "22".repeat(32), height: "119" }, inclusion: null } };
      }
      if (call.method === "spq_submitTransaction") {
        submit.submitted?.push(String(call.params?.transaction));
        return submit.error === undefined
          ? { jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }
          : { jsonrpc: "2.0", id: call.id, error: submit.error };
      }
      return {
        jsonrpc: "2.0",
        id: call.id,
        result:
          call.params?.address === me.address
            ? { head: { hash: "0x" + "22".repeat(32), height: "119" }, exists: true, balance: "999893903", nonce: "2", waiting_fees: "0", watcher_delay_level: 0, watcher_alert_levels: [], policy_state: SINGLE_KEY_POLICY_STATE }
            : newAccounts.has(String(call.params?.address))
              ? { head: { hash: "0x" + "22".repeat(32), height: "119" }, exists: false, balance: "0", nonce: "0", waiting_fees: "0", policy_state: SINGLE_KEY_POLICY_STATE }
              : { head: { hash: "0x" + "22".repeat(32), height: "119" }, exists: true, balance: "5", nonce: "0", waiting_fees: "0", policy_state: SINGLE_KEY_POLICY_STATE },
      };
    });
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
}

function renderSheet(
  signer: Partial<SignerClient>,
  fetchImpl: typeof fetch,
  onSent = vi.fn(),
  checksOff = false,
  myAccount: AccountState = polled,
  account: ActiveAccount = me,
  submission?: Pick<SentTransaction, "nonce" | "status">,
  hasDemoAccounts = true,
) {
  render(
    <SendSheet
      api={new NodeApi("https://node.test/v0", fetchImpl)}
      signer={signer as SignerClient}
      chainId="SNL1_DEVNET"
      scheme={scheme}
      schemes={[scheme]}

      me={account}
      myAccount={myAccount}
      feeParams={{ minPrice: "1", maxPrice: "10" }}
      submission={submission}
      hasDemoAccounts={hasDemoAccounts}
      checksOff={checksOff}
      onClose={() => {}}
      onSent={onSent}
    />,
  );
  return onSent;
}

function fillAndReview() {
  fireEvent.change(screen.getByLabelText("To"), { target: { value: recipient } });
  fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0.000000000000000001" } });
  fireEvent.click(screen.getByRole("button", { name: "Review" }));
}

describe("SendSheet", () => {
  it("signs at the nonce and balance the node has now, not at the last poll's", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, node());

    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));

    // Priced for the sending account's own key, with no new recipient, at the balance read now.
    expect(previewAction.mock.calls[0]).toEqual([
      me.key,
      signAction.mock.calls[0]?.[1],
      {
        numWatchers: 0, signers: { owners: [me.key], guardians: [] }, newRecipients: [], balance: "999893903",
        numOwnerSignatures: 1, numGuardianSignatures: 0,
      },
    ]);
    expect(signAction.mock.calls[0]?.[0]).toEqual(me.key);
    expect(signAction.mock.calls[0]?.[1]).toEqual(
      paymentAction({
        chainId: "SNL1_DEVNET",
        nonce: 2,
        price: "1",
        transfers: [{ recipient, amount: "1" }],
      }),
    );
    // The metadata field was left empty: the body carries none.
    expect(signAction.mock.calls[0]?.[1]).not.toHaveProperty("metadata");
    expect((onSent.mock.calls[0]?.[0] as SentTransaction).nonce).toBe(2);
  });

  it("reviews and signs the exact chosen price, including the network maximum", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({
      ...preview, estimatedFee: "605160", maxFee: "11935160",
    });
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, node());
    const price = () => screen.getByLabelText("Price per gas (STRK)");
    const maximum = "0.000000000000000010";
    fireEvent.change(price(), { target: { value: maximum } });
    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Back" }));
    expect(price()).toHaveProperty("value", maximum);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("0.00000000000000001 STRK");
    expect(screen.getByText("Estimated fee").nextElementSibling?.textContent).toBe("0.00000000000060516 STRK");
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(previewAction.mock.calls.map(([, action]) => action.price)).toEqual(["10", "10"]);
    expect(signAction.mock.calls[0]?.[1].price).toBe("10");
  });

  it("blocks invalid prices before reading accounts and restores the network minimum", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const fetchImpl = vi.fn(node());
    renderSheet({ previewAction }, fetchImpl);
    const price = screen.getByLabelText("Price per gas (STRK)");
    const minimum = "0.000000000000000001";
    expect(price).toHaveProperty("value", minimum);
    for (const value of ["", "1e-18", "0.0000000000000000001", "0", "0.000000000000000011"]) {
      fireEvent.change(price, { target: { value } });
      expect(price.getAttribute("aria-invalid")).toBe("true");
      expect(screen.getByRole("button", { name: "Review" })).toHaveProperty("disabled", true);
    }
    fireEvent.change(price, { target: { value: "9".repeat(22) } });
    expect(screen.getByRole("alert").textContent?.trim()).toBe("That is more than the ledger holds.");
    expect(screen.getByRole("button", { name: "Review" })).toHaveProperty("disabled", true);
    expect(fetchImpl).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Use minimum" }));
    expect(price).toHaveProperty("value", minimum);
    fillAndReview();
    await screen.findByRole("button", { name: "Confirm" });
    expect(previewAction.mock.calls[0]?.[1].price).toBe("1");
  });

  it("names the account a recovery key signs for as the sender of what it prices and signs", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const recovered: ActiveAccount = { ...me, sender: me.address };
    const onSent = renderSheet({ previewAction, signAction }, node(), vi.fn(), false, polled, recovered);

    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    const request = {
      ...paymentAction({ chainId: "SNL1_DEVNET", nonce: 2, price: "1", transfers: [{ recipient, amount: "1" }] }),
      sender: me.address,
    };
    expect(previewAction.mock.calls[0]?.[1]).toEqual(request);
    expect(signAction.mock.calls[0]?.[1]).toEqual(request);
  });

  it("shows the gas, estimate and maximum fee of the payment", async () => {
    renderSheet({ previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview) }, node());
    fillAndReview();
    await screen.findByText("60,516");
    expect(screen.getByText("0.000000000000060516 STRK")).toBeDefined();
    expect(screen.getByText("0.000000000001193516 STRK")).toBeDefined();
  });

  it("prices and signs the metadata typed, in lower case, and shows it in the review", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, node());
    const metadata = "0x" + "4a".repeat(32);

    fireEvent.change(screen.getByLabelText("Metadata, optional"), { target: { value: ` 0x${"4A".repeat(32)} ` } });
    fillAndReview();
    await screen.findByText(metadata);
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));

    const withMetadata = paymentAction({
      chainId: "SNL1_DEVNET",
      nonce: 2,
      price: "1",
      transfers: [{ recipient, amount: "1" }],
      metadata,
    });
    expect(withMetadata.metadata).toBe(metadata);
    expect(previewAction.mock.calls[0]?.[1]).toEqual(withMetadata);
    expect(signAction.mock.calls[0]?.[1]).toEqual(withMetadata);
  });

  it("refuses metadata that is not 32 bytes of hex before it asks the node or the signer", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const fetchImpl = vi.fn(node());
    renderSheet({ previewAction }, fetchImpl);

    fireEvent.change(screen.getByLabelText("Metadata, optional"), { target: { value: "0x" + "4a".repeat(31) } });
    fillAndReview();
    await screen.findByText("Metadata is 0x and 64 hex digits, or left empty for none.");
    expect(fetchImpl).not.toHaveBeenCalled();
    expect(previewAction).not.toHaveBeenCalled();
    // Still on the form, with what was typed.
    expect(screen.getByLabelText("Metadata, optional")).toHaveProperty("value", "0x" + "4a".repeat(31));
  });

  it("keeps the metadata typed across the review and back", async () => {
    renderSheet({ previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview) }, node());
    const metadata = "0x" + "4a".repeat(32);

    fireEvent.change(screen.getByLabelText("Metadata, optional"), { target: { value: metadata } });
    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Back" }));
    expect(screen.getByLabelText("Metadata, optional")).toHaveProperty("value", metadata);
  });

  it("stops before signing when the wallet has submitted the current nonce", async () => {
    const signer: Partial<SignerClient> = {
      previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview),
      signAction: vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed),
    };
    renderSheet(signer, node(), vi.fn(), false, polled, me, { nonce: 2, status: undefined });

    fillAndReview();
    await screen.findByText(
      "This wallet already used this nonce. Submitting again may replace the earlier transaction.",
    );
    expect(signer.previewAction).not.toHaveBeenCalled();
  });

  it("refuses an account number on a network without demo accounts, pasted or typed, and loads no key", async () => {
    const loadKey = vi.fn<SignerClient["loadKey"]>();
    renderSheet({ loadKey }, node(), vi.fn(), false, polled, me, undefined, false);
    fireEvent.change(screen.getByLabelText("To"), { target: { value: "0" } });
    fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "1" } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Enter an address.");

    fireEvent.click(screen.getByRole("button", { name: "Paste a list" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Transfers, one per line" }), { target: { value: `${recipient} 1\n#0 1` } });
    fireEvent.click(screen.getByRole("button", { name: "Use these" }));
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Transfer 2: Enter an address.");
    expect(loadKey).not.toHaveBeenCalled();
  });

  it("combines repeated recipients and sorts before pricing, signing and recording", async () => {
    const account500 = "0x" + "0f94".repeat(16);
    const fresh = "0x" + "01".repeat(32);
    const loadKey = vi.fn<SignerClient["loadKey"]>().mockResolvedValue({
      address: account500,
      publicKey: "0x00", keySlot: { schemeType: 2, publicKey: "0x" + "ab".repeat(32) },
      scheme,
      guardian: null,
      setup: null,
      loadMs: 0,
    });
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({
      ...preview, gas: 1_054_428, newAccountGas: 1_000_000,
    });
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ loadKey, previewAction, signAction }, node(new Set([fresh])));

    fireEvent.change(screen.getByLabelText("To"), { target: { value: "500" } });
    fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0.000000000000001" } });
    fireEvent.click(screen.getByRole("button", { name: "Add recipient" }));
    fireEvent.change(screen.getByLabelText("To, transfer 2"), { target: { value: fresh } });
    fireEvent.change(screen.getByLabelText("Amount (STRK), transfer 2"), { target: { value: "0.00000000000000002" } });
    fireEvent.click(screen.getByRole("button", { name: "Add recipient" }));
    fireEvent.change(screen.getByLabelText("To, transfer 3"), { target: { value: fresh } });
    fireEvent.change(screen.getByLabelText("Amount (STRK), transfer 3"), { target: { value: "0.000000000000000003" } });
    expect(screen.getByText(/3 transfers, 0\.000000000000001023 STRK in all/)).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Review" }));

    await screen.findByText(/Amounts for repeated recipients have been combined/);
    expect(screen.getByText("0.000000000000001023 STRK")).toBeDefined();
    expect(previewAction.mock.calls[0]?.[2].newRecipients).toEqual([fresh]);
    expect(screen.getByText(/1,000,000 of it for a new account/)).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));

    expect(signAction.mock.calls[0]?.[1].action).toMatchObject({ kind: "transfers" });
    expect((signAction.mock.calls[0]?.[1].action as { transfers: unknown }).transfers).toEqual([
      { recipient: fresh, amount: "23" },
      { recipient: account500, amount: "1000" },
    ]);
    const entry = onSent.mock.calls[0]?.[0] as SentTransaction;
    expect(entry.transfers).toEqual([
      { to: fresh, amount: "23" },
      { to: account500, amount: "1000" },
    ]);
    expect(entry.amount).toBe("1023");
  });

  it("takes a pasted list as rows, and names the row that is wrong", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    renderSheet({ previewAction }, node());

    fireEvent.click(screen.getByRole("button", { name: "Paste a list" }));
    fireEvent.change(screen.getByLabelText("Transfers, one per line"), {
      target: { value: `${recipient}, 5\n${me.address}, 7` },
    });
    fireEvent.click(screen.getByRole("button", { name: "Use these" }));
    expect(screen.getByLabelText("To, transfer 2")).toHaveProperty("value", me.address);
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("Transfer 2: That is this account.");
    expect(previewAction).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Remove transfer 2" }));
    fireEvent.click(screen.getByRole("button", { name: "Paste a list" }));
    fireEvent.change(screen.getByLabelText("Transfers, one per line"), { target: { value: "500" } });
    fireEvent.click(screen.getByRole("button", { name: "Use these" }));
    expect(screen.getByText('Line 1 is not a recipient and an amount: "500".')).toBeDefined();
  });

  it.each([true, false])("accepts a typed zero only when checks are off (%s)", async checksOff => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, totalAmount: "0" });
    renderSheet({ previewAction }, node(), vi.fn(), checksOff);
    fireEvent.change(screen.getByLabelText("To"), { target: { value: recipient } });
    fireEvent.change(screen.getByLabelText("Amount (STRK)"), { target: { value: "0" } });
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    if (checksOff) {
      await screen.findByRole("button", { name: "Send unchecked" });
      expect(previewAction.mock.calls[0]![1].action).toMatchObject({
        allowZeroAmounts: true, transfers: [{ recipient, amount: "0" }],
      });
    } else {
      expect(screen.getByText("Send more than 0.")).toBeTruthy();
      expect(previewAction).not.toHaveBeenCalled();
    }
  });

  it("signs an empty transfer only after the last row is removed", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, totalAmount: "0" });
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, node());
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(screen.getByText("Enter an amount.")).toBeDefined();
    expect(previewAction).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Remove transfer 1" }));
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    await screen.findByText("No recipients. Inclusion uses nonce 2 and charges the fee.");
    fireEvent.click(screen.getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[1]).toEqual(
      paymentAction({ chainId: "SNL1_DEVNET", nonce: 2, price: "1", transfers: [] }),
    );
  });

  it("stops adding rows at the most a transaction holds", () => {
    renderSheet({}, node());
    const add = screen.getByRole("button", { name: "Add recipient" });
    for (let row = 1; row < 16; row++) fireEvent.click(add);
    expect(screen.getByLabelText("To, transfer 16")).toBeDefined();
    expect(add).toHaveProperty("disabled", true);
  });

  it("shows no faults while the checks are on", () => {
    renderSheet({}, node());
    expect(screen.queryByRole("group", { name: "Break it" })).toBeNull();
  });
});

describe("SendSheet with the checks off", () => {
  const short: TransferPreview = { ...preview, balanceAfter: null };

  it("sends a transfer the balance does not cover, and shows the node refused it as its rules say", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(short);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const submitted: string[] = [];
    const onSent = renderSheet(
      { previewAction, signAction },
      node(new Set(), { error: { code: 12, message: "INSUFFICIENT_FUNDS", data: null }, submitted }),
      vi.fn(),
      true,
    );

    fillAndReview();
    await screen.findByText("Refused: the balance does not cover the amounts and the fee.");
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));

    await screen.findByText("As expected");
    expect(submitted).toEqual([signed.raw]);
    expect(screen.getByText("INSUFFICIENT_FUNDS")).toBeDefined();
    const entry = onSent.mock.calls[0]?.[0] as SentTransaction;
    expect(entry.answer).toMatchObject({ kind: "refused", code: "INSUFFICIENT_FUNDS" });
    expect(entry.fault).toBeUndefined();
  });

  it("puts the picked fault in the bytes it submits, and records it", async () => {
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const submitted: string[] = [];
    const onSent = renderSheet(
      { previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview), signAction },
      node(new Set(), { error: { code: 2, message: "INVALID_SIGNATURE", data: null }, submitted }),
      vi.fn(),
      true,
    );

    fireEvent.click(screen.getByLabelText(/Broken signature/));
    fillAndReview();
    await screen.findByText("Refused: the signature does not verify.");
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));

    await screen.findByText("As expected");
    // The signer signed the transfer as built; the last bit of its signature, the encoding's last
    // byte (here 0x0c), went out flipped.
    expect(signAction.mock.calls[0]?.[1]).toEqual(
      paymentAction({
        chainId: "SNL1_DEVNET",
        nonce: 2,
        price: "1",
        transfers: [{ recipient, amount: "1" }],
      }),
    );
    expect(submitted).toEqual(["0x0a0a0c"]);
    expect((onSent.mock.calls[0]?.[0] as SentTransaction).fault).toBe("Broken signature");
  });

  it("signs a fault in the body, at the nonce and balance the node has now", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(short);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    renderSheet(
      { previewAction, signAction },
      node(new Set(), { error: { code: 12, message: "INSUFFICIENT_FUNDS", data: null } }),
      vi.fn(),
      true,
    );

    fireEvent.click(screen.getByLabelText(/Amount above the balance/));
    fillAndReview();
    await screen.findByRole("button", { name: "Send unchecked" });
    // The balance read now, 999,893,903, plus 1; not the polled 1,000,000,000.
    const faulted = { chainId: "SNL1_DEVNET", nonce: 2, price: "1", transfers: [{ recipient, amount: "999893904" }] };
    expect(previewAction.mock.calls[0]?.[1]).toEqual(paymentAction(faulted));
    expect(screen.getByText("0.000000000999893904 STRK")).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));
    await screen.findByText("As expected");
    expect(signAction.mock.calls[0]?.[1]).toEqual(paymentAction(faulted));
  });

  it("leaves the metadata in a body it puts a fault in", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(short);
    renderSheet(
      { previewAction },
      node(new Set(), { error: { code: 12, message: "INSUFFICIENT_FUNDS", data: null } }),
      vi.fn(),
      true,
    );
    const metadata = "0x" + "4a".repeat(32);

    fireEvent.click(screen.getByLabelText(/Amount above the balance/));
    fireEvent.change(screen.getByLabelText("Metadata, optional"), { target: { value: metadata } });
    fillAndReview();
    await screen.findByRole("button", { name: "Send unchecked" });
    expect(previewAction.mock.calls[0]?.[1]).toEqual(
      paymentAction({
        chainId: "SNL1_DEVNET",
        nonce: 2,
        price: "1",
        transfers: [{ recipient, amount: "999893904" }],
        metadata,
      }),
    );
    expect(previewAction.mock.calls[0]?.[1].metadata).toBe(metadata);
  });

  it("replaces a pool transaction without outbidding it, which the checks would stop", async () => {
    const poolTxHash = "0x" + "ee".repeat(32);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    renderSheet(
      { previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview), signAction },
      node(new Set(), { error: { code: 26, message: "REPLACEMENT_UNDERPRICED", data: { pool_tx_hash: poolTxHash } } }),
      vi.fn(),
      true,
      { ...polled, nonce: 2 },
      me,
      { nonce: 2, status: { kind: "absent", headHash: "0xaa" } },
    );

    fireEvent.click(screen.getByLabelText(/Replace without outbidding/));
    fillAndReview();
    await screen.findByText(
      "This wallet already used this nonce. Submitting again may replace the earlier transaction.",
    );
    expect(screen.getByText("The node may accept this transaction or refuse it as a replacement for an earlier submission.")).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));

    await screen.findByText("As expected");
    expect(signAction.mock.calls[0]?.[1]).toMatchObject({ nonce: 2, price: "1" });
  });

  it("allows an unchecked retry when the earlier submission is absent from the chain", async () => {
    renderSheet(
      {
        previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview),
        signAction: vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed),
      },
      node(),
      vi.fn(),
      true,
      { ...polled, nonce: 2 },
      me,
      { nonce: 2, status: { kind: "absent", headHash: "0xaa" } },
    );

    fireEvent.click(screen.getByLabelText(/Replace without outbidding/));
    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));

    await screen.findByText("As expected");
  });

  it("does not offer replacement for an older nonce", () => {
    renderSheet({}, node(), vi.fn(), true, { ...polled, nonce: 2 }, me, { nonce: 1, status: undefined });
    expect((screen.getByLabelText(/Replace without outbidding/) as HTMLInputElement).disabled).toBe(true);
  });

  it("offers a fault only where it can apply", () => {
    renderSheet({}, node(), vi.fn(), true, { ...polled, nonce: 0 });
    const radio = (name: RegExp) => screen.getByLabelText(name) as HTMLInputElement;
    expect(radio(/Spent nonce/).disabled).toBe(true);
    expect(screen.getByText("The account has sent nothing yet, so it has no spent nonce.")).toBeDefined();
    expect(radio(/Replace without outbidding/).disabled).toBe(true);
    expect(radio(/Nonce ahead/).disabled).toBe(false);
    expect(radio(/No fault/).checked).toBe(true);
  });

  it("says when the node answers otherwise than its rules", async () => {
    // A spent nonce the node took: the rules say NONCE_TOO_LOW.
    renderSheet(
      {
        previewAction: vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview),
        signAction: vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed),
      },
      node(),
      vi.fn(),
      true,
    );

    fireEvent.click(screen.getByLabelText(/Spent nonce/));
    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));

    await screen.findByText("Not what the rules say");
    expect(screen.getByText("accepted, in the pool")).toBeDefined();
  });
});

describe("SendSheet on an account with a guardian", () => {
  const guardianAddress = "0x" + "00".repeat(32);
  const guardianKey = { kind: "funded", chainId: "SNL1_DEVNET", schemes: [scheme], index: 0 } as const;
  const guarded: ActiveAccount = {
    label: "Account 501",
    keySlot: { schemeType: 2, publicKey: "0x" + "ab".repeat(32) },
    badge: "501",
    address: "0x" + "01f5".repeat(16),
    key: { kind: "funded", chainId: "SNL1_DEVNET", schemes: [scheme], index: 501 },
    ownerKeys: [{ kind: "funded", chainId: "SNL1_DEVNET", schemes: [scheme], index: 501 }],
    guardian: { address: guardianAddress, label: "Account 0", keys: [guardianKey] },
  };
  const policy = (publicKey: string, delayLevel: number, guardian: string | null) => ({
    keys: [[{ scheme: "slh_blake2s_128s", public_key: publicKey }, null]],
    transfer_triplets: [{ guardian_required: guardian !== null, owner_threshold: 1, delay_level: delayLevel }],
    change_policy_triplets: [{ guardian_required: false, owner_threshold: 1, delay_level: delayLevel }],
    threshold_as_guardian: 1, threshold_as_watcher: null, watchers: [], guardian,
    delayed_fee_cap: "100000000000000000000",
  });
  const policyStateOf = (inForce: object) => ({
    timestamp: 1,
    stored: inForce,
    history_watchers: [],
    in_force: inForce,
    pending_change: null,
    transfers_blocked: false,
  });
  const head = { hash: "0x" + "22".repeat(32), height: "119" };

  const guardedPolicy = policy("0x" + "aa".repeat(32), 1, guardianAddress);
  const guardedPoll = { ...polled, policyState: { ...polled.policyState, inForce: parsePolicy(guardedPolicy) } };

  /** A node where the guarded account waits 10 min and its waiting transfers paid `waitingFees`. */
  function guardedNode(
    submit: { error?: { code: number; message: string; data?: unknown } } = {},
    current = guardedPolicy,
    waitingFees = "0",
  ) {
    return (async (_url: string | URL | Request, init?: RequestInit) => {
      const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string; params?: { address?: string } }[];
      const answers = calls.map((call) => {
        if (call.method === "spq_getTransactionStatus") {
          return { jsonrpc: "2.0", id: call.id, result: { head, inclusion: null } };
        }
        if (call.method === "spq_submitTransaction") {
          return submit.error === undefined
            ? { jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }
            : { jsonrpc: "2.0", id: call.id, error: submit.error };
        }
        const address = call.params?.address;
        const result =
          address === guarded.address
            ? { head, exists: true, balance: "1000000", nonce: "4", waiting_fees: waitingFees, watcher_delay_level: 0, watcher_alert_levels: [], policy_state: policyStateOf(current) }
            : address === guardianAddress
              ? { head, exists: true, balance: "5", nonce: "9", waiting_fees: "0", policy_state: policyStateOf(policy("0x" + "cc".repeat(32), 0, null)) }
              : { head, exists: true, balance: "5", nonce: "0", waiting_fees: "0", policy_state: SINGLE_KEY_POLICY_STATE };
        return { jsonrpc: "2.0", id: call.id, result };
      });
      return new Response(JSON.stringify(answers), { status: 200 });
    }) as typeof fetch;
  }

  const twoRules = {
    ...guardedPolicy,
    transfer_triplets: [...guardedPolicy.transfer_triplets, { guardian_required: false, owner_threshold: 1, delay_level: 0 }],
  };
  const twoRuleAccount = { ...polled, policyState: { ...polled.policyState, inForce: parsePolicy(twoRules) } };

  it("explains when the selected rule does not require the account’s guardian", () => {
    renderSheet({}, guardedNode({}, twoRules), vi.fn(), true, twoRuleAccount, guarded);
    expect(screen.getByLabelText(/Without the guardian/)).toHaveProperty("disabled", false);
    fireEvent.change(screen.getByLabelText("Transfer rule"), { target: { value: "1" } });
    expect(screen.getByLabelText(/Without the guardian/)).toHaveProperty("disabled", true);
    expect(screen.getByText("Select a transfer rule that requires a guardian signature.")).toBeTruthy();
  });

  it("signs under a rule of two owner keys with both and the guardian's, and offers no rule of more keys than held", async () => {
    const secondKey = { kind: "seed", scheme, seed: "0x" + "0c".repeat(48) } as const;
    const otherKey = (byte: string) => [{ scheme: "slh_blake2s_128s", public_key: "0x" + byte.repeat(32) }, null];
    const severalKeys = {
      ...guardedPolicy,
      keys: [...guardedPolicy.keys, otherKey("bb"), otherKey("cc")],
      transfer_triplets: [
        { guardian_required: true, owner_threshold: 3, delay_level: 1 },
        { guardian_required: true, owner_threshold: 2, delay_level: 1 },
      ],
    };
    const severalKeysAccount = { ...polled, policyState: { ...polled.policyState, inForce: parsePolicy(severalKeys) } };
    const twoKeys = { ...guarded, ownerKeys: [guarded.key, secondKey] };
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet(
      { previewAction, signAction }, guardedNode({}, severalKeys), vi.fn(), false, severalKeysAccount, twoKeys,
    );
    const rule = screen.getByLabelText("Transfer rule") as HTMLSelectElement;
    expect([...rule.options].map((option) => option.disabled)).toEqual([true, false]);
    expect(rule.value).toBe("1");
    fillAndReview();
    const confirm = await screen.findByRole("button", { name: "Sign with 3 keys" });
    expect(screen.getByText("Owner · 2 keys")).toBeTruthy();
    expect(previewAction.mock.calls[0]?.[2]).toMatchObject({ numOwnerSignatures: 2, numGuardianSignatures: 1 });
    fireEvent.click(confirm);
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[1].action).toMatchObject({ tripletIndex: 1 });
    expect(signAction.mock.calls[0]?.[2]).toEqual({ owners: [guarded.key, secondKey], guardians: [guardianKey] });
  });

  it("prices and signs a non-first transfer rule with its own signer requirements", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    renderSheet({ previewAction, signAction }, guardedNode({}, twoRules), vi.fn(), false, twoRuleAccount, guarded);
    expect(screen.getAllByRole("combobox")).toHaveLength(1);
    fireEvent.change(screen.getByLabelText("Transfer rule"), { target: { value: "1" } });
    fillAndReview();
    fireEvent.click(await screen.findByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(signAction).toHaveBeenCalledTimes(1));
    const request = previewAction.mock.calls[0]?.[1];
    expect(request).toMatchObject({ signingMode: "owner", action: { tripletIndex: 1 } });
    expect(signAction).toHaveBeenCalledWith(guarded.key, request, { owners: [guarded.key], guardians: [] });
  });

  it("co-signs with the guardian's key, priced with both signatures, and says the transfer waits", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, waits: true });
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const onSent = renderSheet({ previewAction, signAction }, guardedNode(), vi.fn(), false, guardedPoll, guarded);

    fillAndReview();
    await screen.findByText(/This transfer waits out its transfer delay, 10 min\. You pay the fee now/);
    expect(screen.getByText("Devnet key")).toBeDefined();
    expect(screen.getByText("Account 0")).toBeDefined();
    const [, request, context] = previewAction.mock.calls[0] ?? [];
    expect(request?.signingMode).toBe("both");
    expect(context).toMatchObject({ numOwnerSignatures: 1, numGuardianSignatures: 1 });
    expect(context?.policy?.transferTriplets[0]?.delayLevel).toBe(1);
    expect(request?.action).toMatchObject({ kind: "transfers", tripletIndex: 0 });

    fireEvent.click(screen.getByRole("button", { name: "Sign with both keys" }));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(signAction.mock.calls[0]?.[0]).toEqual(guarded.key);
    expect(signAction.mock.calls[0]?.[1].signingMode).toBe("both");
    expect(signAction.mock.calls[0]?.[2]).toEqual({ owners: [guarded.key], guardians: [guardianKey] });
    const entry = onSent.mock.calls[0]?.[0] as SentTransaction;
    expect(entry).toMatchObject({ waits: true, coSignedBy: "Account 0", nonce: 4 });
  });

  it.each([
    { room: "exactly the fee", left: 60_516n, shown: "0 STRK", fits: true },
    { room: "one base unit less than the fee", left: 60_515n, shown: "Not enough", fits: false },
  ])("with $room left under the delayed fee cap, confirming a transfer that waits is allowed: $fits", async ({ left, shown, fits }) => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, waits: true });
    const waitingFees = (BigInt(guardedPolicy.delayed_fee_cap) - left).toString();
    renderSheet({ previewAction }, guardedNode({}, guardedPolicy, waitingFees), vi.fn(), false, guardedPoll, guarded);
    fillAndReview();
    expect((await screen.findByText("Left under delayed fee cap")).nextElementSibling?.textContent).toBe(shown);
    expect(screen.getByRole("button", { name: "Sign with both keys" })).toHaveProperty("disabled", !fits);
    expect(screen.queryAllByText(/delayed fee cap leaves 0\.000000000000060515 STRK/)).toHaveLength(fits ? 0 : 1);
  });

  it.each([
    { left: 60_516n, advice: 1 },
    { left: 60_515n, advice: 0 },
  ])("advises funding the account before release only when the transfer can be sent: $left left", async ({ left, advice }) => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({
      ...preview, waits: true, balanceAfter: (BigInt(preview.totalAmount) - 1n).toString(),
    });
    const waitingFees = (BigInt(guardedPolicy.delayed_fee_cap) - left).toString();
    renderSheet({ previewAction }, guardedNode({}, guardedPolicy, waitingFees), vi.fn(), false, guardedPoll, guarded);
    fillAndReview();
    await screen.findByText("Left under delayed fee cap");
    expect(screen.queryAllByText(/You can send now\. Fund the account before release/)).toHaveLength(advice);
  });

  it("updates the unchecked prediction when guardian approval makes the fee affordable", async () => {
    const plan = vi.spyOn(guardian, "prepareSigning").mockImplementationOnce(async (_, _account, request) => ({
      owner: guarded,
      guardian: { address: guardianAddress, label: "External", threshold: 1, keys: [] },
      request,
      counts: { numOwnerSignatures: 1, numGuardianSignatures: 1 },
      preview: async () => ({ waits: true, signersPending: true, balanceAfter: null }),
      external: {
        download: async () => signed.hash,
        verify: async (_file, onPreview) => {
          onPreview?.({ ...preview, waits: true });
          return signed.raw;
        },
      },
      sign: async () => signed,
    }));
    try {
      renderSheet({}, guardedNode(), vi.fn(), true, guardedPoll, guarded);
      fillAndReview();
      await screen.findByText("Awaiting approval");
      fireEvent.click(await screen.findByRole("button", { name: "Request approval" }));
      const input = await screen.findByLabelText("Import approval file");
      fireEvent.change(input, { target: { files: [new File(["{}"], "approval.json")] } });
      await screen.findByText("Accepted.");
      fireEvent.click(await screen.findByRole("button", { name: "Send unchecked" }));
      await screen.findByText("As expected");
    } finally {
      plan.mockRestore();
    }
  });

  it("predicts a count mismatch when the transfer omits its required guardian", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, waits: true });
    const signAction = vi.fn<SignerClient["signAction"]>().mockResolvedValue(signed);
    const error = { code: 5, message: "SIGNATURE_COUNT_MISMATCH", data: { role: "guardian", expected: 1, actual: 0 } };
    const onSent = renderSheet({ previewAction, signAction }, guardedNode({ error }), vi.fn(), true, guardedPoll, guarded);

    fireEvent.click(screen.getByLabelText(/Without the guardian/));
    fillAndReview();
    await screen.findByText("Refused: the selected transfer rule requires a guardian signature.");
    expect(previewAction.mock.calls[0]?.[1].signingMode).toBe("owner");
    fireEvent.click(screen.getByRole("button", { name: "Send unchecked" }));
    await screen.findByText("As expected");
    expect(signAction.mock.calls[0]?.[1].signingMode).toBe("owner");
    expect(signAction.mock.calls[0]?.[2]).toEqual({ owners: [guarded.key], guardians: [] });
    expect((onSent.mock.calls[0]?.[0] as SentTransaction).coSignedBy).toBeUndefined();
  });
});

describe("SendSheet on an account that follows a watchtower", () => {
  const TOWER = "0x" + "0b".repeat(32);
  const head = { hash: "0x" + "22".repeat(32), height: "119" };
  function followerNode(watcherDelayLevel: number, delayLevel = 0) {
    const followerInForce = {
      keys: [[{ scheme: "slh_blake2s_128s", public_key: me.address }, null]],
      transfer_triplets: [{ guardian_required: false, owner_threshold: 1, delay_level: delayLevel }],
      change_policy_triplets: [{ guardian_required: false, owner_threshold: 1, delay_level: 0 }],
      threshold_as_guardian: 1, threshold_as_watcher: null, watchers: [TOWER], guardian: null,
      delayed_fee_cap: "100000000000000000000",
    };
    return (async (_url: string | URL | Request, init?: RequestInit) => {
      const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string; params?: { address?: string; include_watcher_delay_level?: boolean } }[];
      const answers = calls.map((call) => {
        const address = call.params?.address;
        if (address === TOWER) throw new Error("Unexpected watchtower lookup");
        const result =
          address === me.address
            ? {
                head,
                exists: true,
                balance: "1000000",
                nonce: "2", waiting_fees: "0",
                watcher_delay_level: call.params?.include_watcher_delay_level ? watcherDelayLevel : undefined,
                watcher_alert_levels: [watcherDelayLevel],
                policy_state: {
                  timestamp: 1_050,
                  stored: followerInForce,
                  history_watchers: [],
                  in_force: followerInForce,
                  pending_change: null,
                  transfers_blocked: false,
                },
              }
            : { head, exists: true, balance: "5", nonce: "0", waiting_fees: "0", policy_state: SINGLE_KEY_POLICY_STATE };
        return { jsonrpc: "2.0", id: call.id, result };
      });
      return new Response(JSON.stringify(answers), { status: 200 });
    }) as typeof fetch;
  }

  function renderFollower(previewAction: SignerClient["previewAction"], watcherDelayLevel: number, delayLevel = 0) {
    render(
      <SendSheet
        api={new NodeApi("https://node.test/v0", followerNode(watcherDelayLevel, delayLevel))}
        signer={{ previewAction } as SignerClient}
        chainId="SNL1_DEVNET"
        scheme={scheme}
        schemes={[scheme]}

        me={me}
        myAccount={polled}
        feeParams={{ minPrice: "1", maxPrice: "10" }}
        hasDemoAccounts
        checksOff={false}
        onClose={() => {}}
        onSent={() => {}}
      />,
    );
  }

  it("prices the transfer as waiting while the watchtower's alert is active, and says for how long at least", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, waits: true });
    renderFollower(previewAction, 3);
    fillAndReview();
    await screen.findByText(/This transfer waits out at least 2 h: a watchtower this account follows raised an alert/);
    expect(previewAction.mock.calls[0]?.[2]?.waits).toBe(true);
  });

  it("names the transfer delay, not the alert, when the delay is the longer wait", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue({ ...preview, waits: true });
    // The alert lasts two hours and the transfer delay is six hours.
    renderFollower(previewAction, 3, 4);
    fillAndReview();
    await screen.findByText(/This transfer waits out its transfer delay, 6 h\./);
    expect(screen.queryByText(/raised an alert/)).toBeNull();
  });

  it("leaves the signer to read the policy once the watcher clears the alert", async () => {
    const previewAction = vi.fn<SignerClient["previewAction"]>().mockResolvedValue(preview);
    renderFollower(previewAction, 0);
    fillAndReview();
    await screen.findByText(/This transfer is paid in the next block/);
    expect(previewAction.mock.calls[0]?.[2]).not.toHaveProperty("waits");
  });
});

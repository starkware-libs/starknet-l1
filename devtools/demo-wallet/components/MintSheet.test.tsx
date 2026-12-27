// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveAccount } from "@/lib/accounts";
import { type AccountState, NodeApi, initialPolicy } from "@/lib/nodeApi";
import type { SentTransaction } from "@/lib/sentLog";
import type { KeyInfo, SignedTransfer, TransferPreview } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { MintSheet } from "./MintSheet";

afterEach(cleanup);

const scheme = "SLH-BLAKE2s-128s";
const faucetAddress = "0x" + "fa".repeat(32);
const me: ActiveAccount = {
  label: "My account 1",
  keySlot: { schemeType: 2, publicKey: "0x" + "ab".repeat(32) },
  badge: "M1",
  address: "0x" + "aa".repeat(32),
  key: { kind: "seed", scheme, seed: "0x" + "09".repeat(48) },
  ownerKeys: [{ kind: "seed", scheme, seed: "0x" + "09".repeat(48) }],
};
const faucetKey: KeyInfo = { address: faucetAddress, publicKey: "0x00", keySlot: { schemeType: 2, publicKey: "0x" + "ab".repeat(32) }, scheme, guardian: null, setup: null, loadMs: 0 };
const faucetState: AccountState = {
  address: faucetAddress,
  exists: true,
  balance: "100000000000000000000",
  nonce: 4,
  waitingFees: "0",
  headHeight: 10,
  headHash: "0x" + "22".repeat(32),
  policyState: { historyWatchers: [], inForce: initialPolicy(), pendingChange: undefined },
};

const preview: TransferPreview = {
  signersPending: false, newAccountGas: 0,
  waits: false,
  bodyBytes: 113,
  gas: 60_580,
  maxGas: 1_193_580,
  totalAmount: "10000000000000000000",
  maxFee: "1193580",
  estimatedFee: "60580",
  balanceAfter: "89999999999999939420",
};
const signed: SignedTransfer = {
  hash: "0x" + "cd".repeat(32),
  raw: "0x00",
  bodyBytes: 113,
  transactionBytes: 8_004,
  signingMs: 260,
};

/** A node with the faucet funded, whose submit answers with `submitResponse`. */
function fakeNodeFetch(submitResponse: () => Response): typeof fetch {
  return (async (_url: string | URL | Request, init?: RequestInit) => {
    const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string }[];
    if (calls.some((call) => call.method === "spq_submitTransaction")) {
      return submitResponse();
    }
    const answers = calls.map((call) => ({
      jsonrpc: "2.0",
      id: call.id,
      result:
        call.method === "spq_getHead"
          ? { hash: "0x" + "22".repeat(32), height: "10", timestamp: "1764750000" }
          : {
              head: { hash: faucetState.headHash, height: String(faucetState.headHeight) },
              exists: true,
              balance: faucetState.balance,
              nonce: String(faucetState.nonce),
              waiting_fees: "0",
              policy_state: { history_watchers: [], in_force: null, pending_change: null },
            },
    }));
    return new Response(JSON.stringify(answers), { status: 200 });
  }) as typeof fetch;
}

function renderSheet(signer: Partial<SignerClient>, api: NodeApi, onMinted = vi.fn()) {
  render(
    <MintSheet
      api={api}
      signer={signer as SignerClient}
      chainId="SNL1_DEVNET"
      feeParams={{ minPrice: "1", maxPrice: "10" }}
      faucetIndex={511}
      blockIntervalSeconds={60}
      me={me}
      onClose={() => {}}
      onMinted={onMinted}
    />,
  );
  return onMinted;
}

describe("MintSheet", () => {
  it("accepts 1,000 STRK and rejects one base unit more before preview", async () => {
    const previewTransfer = vi.fn<SignerClient["previewTransfer"]>().mockResolvedValue({
      ...preview, totalAmount: "1000000000000000000000", balanceAfter: null,
    });
    renderSheet(
      { loadKey: vi.fn<SignerClient["loadKey"]>().mockResolvedValue(faucetKey), previewTransfer },
      new NodeApi("https://node.test/v0", fakeNodeFetch(() => new Response("[]"))),
    );
    await screen.findByText("100 STRK");
    expect(screen.getByText("At most 1,000 STRK at a time.")).toBeDefined();
    const input = screen.getByLabelText("Amount (STRK)");
    const mint = screen.getByRole("button", { name: "Mint" });
    fireEvent.change(input, { target: { value: "1000.000000000000000001" } });
    fireEvent.click(mint);
    expect(screen.getByText("Mint at most 1,000 STRK at a time.")).toBeDefined();
    expect(previewTransfer).not.toHaveBeenCalled();

    fireEvent.change(input, { target: { value: "1,000" } });
    fireEvent.click(mint);
    await screen.findByText(/The faucet holds 100 STRK/);
    expect(previewTransfer.mock.calls[0]?.[1].transfers).toEqual([
      { recipient: me.address, amount: "1000000000000000000000" },
    ]);
  });

  it("loads the faucet again from Try again when the first load failed", async () => {
    const loadKey = vi
      .fn<SignerClient["loadKey"]>()
      .mockRejectedValueOnce(new Error("the signer did not load: its script failed"))
      .mockResolvedValue(faucetKey);
    renderSheet({ loadKey }, new NodeApi("https://node.test/v0", fakeNodeFetch(() => new Response("[]"))));

    await screen.findByText("Cannot load the faucet: the signer did not load: its script failed");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));

    await screen.findByText("100 STRK");
    expect(screen.getByRole("button", { name: "Mint" })).toHaveProperty("disabled", false);
    expect(loadKey).toHaveBeenCalledTimes(2);
  });

  it("records nothing when the network refused the mint before any node saw it", async () => {
    const signer: Partial<SignerClient> = {
      loadKey: vi.fn<SignerClient["loadKey"]>().mockResolvedValue(faucetKey),
      previewTransfer: vi.fn<SignerClient["previewTransfer"]>().mockResolvedValue(preview),
      signTransfer: vi.fn<SignerClient["signTransfer"]>().mockResolvedValue(signed),
    };
    const api = new NodeApi("https://node.test/v0", fakeNodeFetch(() => new Response("Forbidden", { status: 403 })));
    const onMinted = renderSheet(signer, api);

    await screen.findByText("100 STRK");
    fireEvent.click(screen.getByRole("button", { name: "Mint" }));

    await screen.findByText("the node's endpoint refused this request (403): it may answer only some networks");
    expect(onMinted).not.toHaveBeenCalled();
    // The faucet is still loaded: Try again goes straight back to a form that can mint.
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "Mint" })).toHaveProperty("disabled", false));
    expect(signer.loadKey).toHaveBeenCalledTimes(1);
  });

  it("stamps a mint when it is submitted, not when the answer comes back", async () => {
    let submittedAt = 0;
    const slowSubmit = (async (_url: string | URL | Request, init?: RequestInit) => {
      const calls = [JSON.parse(String(init?.body))].flat() as { id: number; method: string }[];
      if (calls.some((call) => call.method === "spq_submitTransaction")) {
        submittedAt = Date.now();
        await new Promise((resolve) => setTimeout(resolve, 30));
        const answers = calls.map((call) => ({ jsonrpc: "2.0", id: call.id, result: { hash: signed.hash, status: "pool" } }));
        return new Response(JSON.stringify(answers), { status: 200 });
      }
      return fakeNodeFetch(() => new Response("[]"))(_url, init);
    }) as typeof fetch;
    const signer: Partial<SignerClient> = {
      loadKey: vi.fn<SignerClient["loadKey"]>().mockResolvedValue(faucetKey),
      previewTransfer: vi.fn<SignerClient["previewTransfer"]>().mockResolvedValue(preview),
      signTransfer: vi.fn<SignerClient["signTransfer"]>().mockResolvedValue(signed),
    };
    const onMinted = renderSheet(signer, new NodeApi("https://node.test/v0", slowSubmit));

    await screen.findByText("100 STRK");
    fireEvent.click(screen.getByRole("button", { name: "Mint" }));
    await waitFor(() => expect(onMinted).toHaveBeenCalledTimes(1));
    const minted = onMinted.mock.calls[0]?.[0] as SentTransaction;
    expect(minted.amount).toBe("10000000000000000000");
    expect(minted.sentAt).toBeLessThanOrEqual(submittedAt);
    expect(minted.answer).toEqual({ kind: "accepted", hash: signed.hash, where: "pool" });
  });
});

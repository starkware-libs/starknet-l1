// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import type { ActivityItem } from "@/lib/activity";
import type { BalanceChange } from "@/lib/balanceHistory";
import type { SentTransaction } from "@/lib/sentLog";

import type { IncomingLookup } from "@/lib/chain";

import { shortAddress } from "@/lib/recipient";
import { ActivityList } from "./ActivityList";

afterEach(cleanup);

const me = "0x" + "aa".repeat(32);
const sender = "0x" + "cd6c".repeat(16);
const txHash = "0x" + "b8e2".repeat(16);
const now = 1_000_000_000;

const change: BalanceChange = {
  height: 92,
  blockHash: "0x" + "92".repeat(32),
  heightBefore: 91,
  delta: "2500000",
  balance: "1002500000",
  nonceBefore: 1,
  nonceAfter: 1,
  seenAt: now - 5 * 60_000,
};

function sent({ to, ...overrides }: Partial<SentTransaction> & { to?: string }): SentTransaction {
  const amount = overrides.amount ?? "1";
  return {
    kind: "transfer",
    hash: "0x" + "3f0e".repeat(16),
    fromLabel: "My account 1",
    from: me,
    nonce: 1,
    transfers: [{ to: to ?? "0x" + "0f94".repeat(16), amount }],
    amount,
    gas: 53_128,
    maxFee: "106096",
    sentAt: now - 84_000,
    signingMs: 620,
    answer: { kind: "accepted", hash: "0x" + "3f0e".repeat(16), where: "pool" },
    status: undefined,
    ...overrides,
  };
}

function renderList(items: ActivityItem[], incoming: IncomingLookup) {
  render(
    <ActivityList held={new Map()} labelOf={shortAddress}
      items={items}
      sender={{ nonce: 2, headHash: "0xaa" }}
      headHeight={127}
      now={now}
      incoming={() => incoming}
    />,
  );
}

describe("ActivityList", () => {
  it("names who sent a received transfer, with its hash, from the block's bodies", () => {
    renderList(
      [{ kind: "received", at: change.seenAt, change, amount: "2500000", besideMyTransfer: false }],
      [{ txHash, sender, amount: "2500000", height: 92, position: 4 }],
    );
    const row = screen.getByRole("listitem");
    expect(within(row).getByText("Received from")).toBeDefined();
    expect(within(row).getByTitle(sender)).toBeDefined();
    expect(within(row).getByTitle(txHash)).toBeDefined();
    expect(within(row).getByText("block 92").getAttribute("href")).toBe("#block/92");
    expect(within(row).getByText("+0.0000000000025 STRK")).toBeDefined();
    expect(within(row).getByText("Included")).toBeDefined();

    fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
    expect(within(row).getByText(txHash)).toBeDefined();
    expect(within(row).getByRole("link", { name: "92 · position 4 · 36 deep" }).getAttribute("href")).toBe("#block/92");
  });

  it("lists a known transfer without attributing the entire change to its sender", () => {
    renderList(
      [{ kind: "received", at: change.seenAt, change, amount: "2500000", besideMyTransfer: false }],
      { partial: [{ txHash, sender, amount: "100", height: 92, position: 4 }] },
    );
    expect(within(screen.getByRole("listitem")).getByText("Received")).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Show details" }));
    expect(screen.getByText(/Only known transfers are shown/)).toBeDefined();
    expect(screen.getByText(txHash)).toBeDefined();
    expect(screen.getByText(sender)).toBeDefined();
  });

  it("names who sent a transfer that waited, and the block that released it", () => {
    // Included in block 80, released in block 92, the change's block.
    renderList(
      [{ kind: "received", at: change.seenAt, change, amount: "2500000", besideMyTransfer: false }],
      [{ txHash, sender, amount: "2500000", height: 80, position: 2, releasedAt: 92 }],
    );
    const row = screen.getByRole("listitem");
    expect(within(row).getByText("Received from")).toBeDefined();
    expect(within(row).getByTitle(sender)).toBeDefined();
    expect(within(row).getByText("block 92").getAttribute("href")).toBe("#block/92");

    fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
    expect(within(row).getByText("Included in block")).toBeDefined();
    expect(within(row).getByText("Released in block")).toBeDefined();
    expect(within(row).queryByText(/may have been replaced/)).toBeNull();
    expect(within(row).getByRole("link", { name: "80 · position 2 · 48 deep" }).getAttribute("href")).toBe("#block/80");
    expect(within(row).getByRole("link", { name: "92 · 36 deep" }).getAttribute("href")).toBe("#block/92");
  });

  it("names the transfer's own block in a change over a few blocks", () => {
    // Read across blocks 117 to 119; the transfer was in 118.
    const few = { ...change, height: 119, heightBefore: 116 };
    renderList(
      [{ kind: "received", at: few.seenAt, change: few, amount: "1", besideMyTransfer: false }],
      [{ txHash, sender, amount: "1", height: 118, position: 0 }],
    );
    expect(screen.getByText("block 118").getAttribute("href")).toBe("#block/118");
    expect(screen.getByText("Received from")).toBeDefined();
  });

  it("says why a received change names no sender", () => {
    const wide = { ...change, height: 124, heightBefore: 100 };
    const notes: [IncomingLookup, string][] = [
      [
        "too wide",
        "The wallet identifies senders only for changes spanning at most 5 blocks.",
      ],
      ["unavailable", "The chain no longer has its block, as after a devnet restart, so who sent it is not shown."],
      ["replaced", "A reorganization replaced its block since the wallet saw it, so who sent it is not shown."],
      ["no bodies", "Some transaction bodies are unavailable, so the wallet could not identify the sender."],
      ["too old", "Older than the changes the wallet looks up, so who sent it is not shown."],
    ];
    for (const [lookup, note] of notes) {
      renderList([{ kind: "received", at: wide.seenAt, change: wide, amount: "1", besideMyTransfer: false }], lookup);
      const row = screen.getByRole("listitem");
      expect(within(row).getByText("Received")).toBeDefined();
      expect(row.textContent).toContain("blocks 101–124 · 5 min ago");
      fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
      expect(within(row).getByText(note)).toBeDefined();
      cleanup();
    }
  });

  it("says it is still reading the block, and names no sender yet", () => {
    renderList([{ kind: "received", at: change.seenAt, change, amount: "2500000", besideMyTransfer: true }], "reading");
    const row = screen.getByRole("listitem");
    expect(within(row).getByText("Received")).toBeDefined();
    expect(within(row).queryByRole("button", { name: "Copy sender address" })).toBeNull();
    fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
    expect(
      within(row).getByText(
        "Reading the block for who sent it… This balance change also holds a transaction of yours, so this is the amount received net of its fee.",
      ),
    ).toBeDefined();
  });

  it("shows a send whose nonce went to another transaction as Replaced, struck through", () => {
    const replaced = sent({ status: { kind: "absent", headHash: "0xaa" } });
    renderList([{ kind: "sent", at: replaced.sentAt, entry: replaced }], []);
    const row = screen.getByRole("listitem");
    expect(within(row).getByText("Replaced")).toBeDefined();
    expect(within(row).getByText("−0.000000000000000001 STRK").className).toBe("amount void");
    expect(within(row).getByText("not included · 84 s ago")).toBeDefined();
    fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
    expect(
      within(row).getByText(
        "Nonce 1 went to another transaction, so this one can never be included. Nothing was charged for it.",
      ),
    ).toBeDefined();
  });

  it("filters by kind", () => {
    const includedTransfer = sent({ status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 119, position: 0, depth: 9 } });
    renderList(
      [
        { kind: "sent", at: includedTransfer.sentAt, entry: includedTransfer },
        { kind: "received", at: change.seenAt, change, amount: "2500000", besideMyTransfer: false },
      ],
      [],
    );
    expect(screen.getAllByRole("listitem")).toHaveLength(2);
    fireEvent.click(screen.getByRole("button", { name: "Received" }));
    expect(screen.getAllByRole("listitem")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Mints" }));
    expect(screen.getByText("No matching activity.")).toBeDefined();
  });

  it("shows a transaction to several recipients as one row, with each transfer in its details", () => {
    const second = "0x" + "744d".repeat(16);
    const third = "0x" + "cd6c".repeat(16);
    const first = "0x" + "0f94".repeat(16);
    const multi = sent({
      transfers: [
        { to: first, amount: "100" },
        { to: second, amount: "20" },
        { to: third, amount: "3" },
        { to: first, amount: "4" },
      ],
      amount: "127",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 119, position: 0, depth: 9 },
    });
    renderList([{ kind: "sent", at: multi.sentAt, entry: multi }], []);
    const row = screen.getByRole("listitem");
    expect(within(row).getByText("Sent to 3 accounts")).toBeDefined();
    expect(within(row).getByTitle(first)).toBeDefined();
    expect(within(row).getByText("+2 more")).toBeDefined();
    expect(within(row).getByText("−0.000000000000000127 STRK")).toBeDefined();
    fireEvent.click(within(row).getByRole("button", { name: "Show details" }));
    expect(within(row).getByText("Transfer 1 of 4 · 0.0000000000000001 STRK")).toBeDefined();
    expect(within(row).getByText("Transfer 4 of 4 · 0.000000000000000004 STRK")).toBeDefined();
    expect(within(row).getByRole("button", { name: "Copy recipient 3 address" })).toBeDefined();
  });

  it("shows no depth for a block above the head, as after a devnet restart to a shorter chain", () => {
    const includedTransfer = sent({ status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 119, position: 2, depth: 1 } });
    render(
      <ActivityList held={new Map()} labelOf={shortAddress}
        items={[{ kind: "sent", at: includedTransfer.sentAt, entry: includedTransfer }]}
        sender={{ nonce: 2, headHash: "0xaa" }}
        headHeight={40}
        now={now}
        incoming={() => []}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Show details" }));
    expect(screen.getByRole("link", { name: "119 · position 2" })).toBeDefined();
  });

  it("keeps an older pending transfer above completed activity and links its named recipient", () => {
    const pending = sent({ to: sender, nonce: 2, status: { kind: "absent", headHash: "0xaa" } });
    const done = sent({
      hash: txHash, sentAt: now,
      status: { kind: "included", headHash: "0xaa", blockHash: change.blockHash, height: 92, position: 0, depth: 1 },
    });
    render(
      <ActivityList
        items={[done, pending].map((entry) => ({ kind: "sent", at: entry.sentAt, entry }))}
        sender={{ nonce: 2, headHash: "0xaa" }}
        headHeight={92}
        now={now}
        incoming={() => []}
        held={new Map()}
        labelOf={(address) => address === sender ? "Account 504" : shortAddress(address)}
      />,
    );
    const rows = screen.getAllByRole("listitem");
    const first = within(rows[0]!);
    expect(first.getByText("Awaiting block")).toBeDefined();
    expect(first.getByRole("link", { name: "Account 504" }).getAttribute("href")).toBe("#account/" + sender);
    expect(first.getByRole("button", { name: "Copy recipient address" })).toBeDefined();
    expect(within(rows[1]!).getByText("Included")).toBeDefined();
    fireEvent.click(first.getByRole("button", { name: "Show details" }));
    expect(first.getByText("awaiting inclusion")).toBeDefined();
    expect(first.getByText(/the countdown starts/)).toBeDefined();
    expect(screen.queryByRole("progressbar")).toBeNull();
  });

  it("hides the fee and the signing time of a payout, which the faucet paid and signed", () => {
    const mint = sent({ kind: "mint", fromLabel: "Faucet (account 0)", from: sender, to: me });
    const payout = sent({
      kind: "mint", hash: "0x" + "02".repeat(32), fromLabel: "Faucet", from: sender, to: me,
      gas: undefined, maxFee: undefined, signingMs: 0, payout: "current",
    });
    renderList([{ kind: "minted", at: 2, entry: mint }, { kind: "minted", at: 1, entry: payout }], []);
    const [mintDetails, payoutDetails] = screen.getAllByRole("button", { name: "Show details" });
    fireEvent.click(mintDetails!);
    expect(screen.getByText("From the faucet (account 0)")).toBeDefined();
    expect(screen.getByText("Fee, at most")).toBeDefined();
    expect(screen.getByText("Signed in")).toBeDefined();
    fireEvent.click(payoutDetails!);
    expect(screen.getByText("From the faucet")).toBeDefined();
    expect(screen.queryByText("Fee, at most")).toBeNull();
    expect(screen.queryByText("Signed in")).toBeNull();
  });

  it("distinguishes a refused mint from one awaiting inclusion", () => {
    const refused = sent({
      kind: "mint",
      hash: "0x" + "01".repeat(32),
      answer: { kind: "refused", reason: "the pool is full (POOL_FULL)", code: "POOL_FULL" },
    });
    const pending = sent({ kind: "mint", hash: "0x" + "02".repeat(32), status: { kind: "absent", headHash: "0xaa" } });
    renderList(
      [
        { kind: "minted", at: refused.sentAt, entry: refused },
        { kind: "minted", at: pending.sentAt - 1, entry: pending },
      ],
      [],
    );
    expect(screen.getByText("Mint refused")).toBeDefined();
    expect(screen.getByText("Minting from the faucet")).toBeDefined();
    expect(screen.queryByText("Minted from the faucet")).toBeNull();
  });
});


it("offers no cancellation or countdown when a payment's cancellation is uncertain", () => {
  const entry = sent({
    status: {
      kind: "included", headHash: "0xaa", height: 92, position: 0, depth: 1, blockHash: change.blockHash,
      delayed: { state: "waiting", releaseAt: now / 1_000 + 3_665, reason: undefined },
    },
  });
  renderList([{ kind: "sent", at: entry.sentAt, entry, cancellation: "unknown" }], []);
  expect(screen.getByText("Uncertain")).toBeDefined();
  expect(screen.queryByRole("button", { name: "Cancel all" })).toBeNull();
  expect(screen.queryByText(/Est. release/)).toBeNull();
});

it("counts down to eligibility without claiming release before the node confirms it", () => {
  const entry = sent({
    status: {
      kind: "included", headHash: "0xaa", height: 92, position: 0, depth: 1, blockHash: change.blockHash,
      delayed: { state: "waiting", releaseAt: now / 1_000 + 3_665, reason: undefined },
    },
  });
  function list(elapsed: number, hash = change.blockHash) {
    return (
      <ActivityList
        held={new Map([[92, { timestamp: now / 1000 - 35, hash }]])}
        labelOf={shortAddress}
        items={[{ kind: "sent", at: entry.sentAt, entry }]}
        now={now + elapsed}
        headHeight={92}
        incoming={() => []}
        sender={undefined}
      />
    );
  }
  const { rerender } = render(list(0));
  expect(screen.getByRole("button", { name: "Cancel all" })).toHaveProperty("disabled", true);
  fireEvent.click(screen.getByRole("button", { name: "Received" }));
  expect(screen.queryByRole("button", { name: "Cancel all" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Sent" }));
  expect(screen.getByRole("heading", { name: "Delayed transfers" })).toBeDefined();
  const progress = screen.getByRole("progressbar", { name: "Elapsed transfer delay" }) as HTMLProgressElement;
  expect([progress.value, progress.max]).toEqual([35, 3700]);
  expect(screen.getByText("Est. release in 1:01:05")).toBeDefined();
  expect(screen.getByTitle(entry.hash).getAttribute("href")).toBe("#tx/" + entry.hash);
  rerender(list(0, "0x" + "ab".repeat(32)));
  expect(screen.queryByRole("progressbar")).toBeNull();
  expect(screen.getByText("Est. release in 1:01:05")).toBeDefined();
  rerender(list(3_664_001));
  expect(screen.getByText("Est. release in 00:01")).toBeDefined();
  rerender(list(3_665_000));
  expect(screen.getByText("Awaiting release block")).toBeDefined();
  expect(screen.getByText("Delayed")).toBeDefined();
  if (entry.status?.kind !== "included") throw Error("Missing inclusion");
  entry.status.delayed = { state: "released", releaseAt: now / 1_000 + 3_665, reason: undefined, blockHeight: 94 };
  rerender(list(3_675_000));
  expect(screen.queryByText("Awaiting release block")).toBeNull();
  expect(screen.getByText("Released")).toBeDefined();
  expect(screen.queryByRole("button", { name: "Cancel all" })).toBeNull();
  expect(screen.queryByRole("progressbar")).toBeNull();
});

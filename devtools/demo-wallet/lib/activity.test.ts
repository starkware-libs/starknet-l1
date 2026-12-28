import { describe, expect, it } from "vitest";

import { activityOf, ownRowHashes, waitingTransfer } from "./activity";
import { type BalanceChange, rewindBalance, withSnapshot } from "./balanceHistory";
import type { TxStatus } from "./nodeApi";
import { hashesToPoll, type SentTransaction, withStatuses } from "./sentLog";

const me = "0xaa";

function sent({ to, ...overrides }: Partial<SentTransaction> & { to?: string }): SentTransaction {
  const amount = overrides.amount ?? "1000";
  return {
    kind: "transfer",
    hash: "0x01",
    fromLabel: "My account 1",
    from: me,
    nonce: 3,
    transfers: [{ to: to ?? "0xbb", amount }],
    amount,
    gas: 53_048,
    maxFee: "106096",
    sentAt: 100,
    signingMs: 260,
    answer: { kind: "accepted", hash: "0x01", where: "pool" },
    status: undefined,
    ...overrides,
  };
}

function change(overrides: Partial<BalanceChange>): BalanceChange {
  return {
    height: 12,
    blockHash: "0x12",
    heightBefore: 11,
    delta: "-107096",
    balance: "0",
    nonceBefore: 3,
    nonceAfter: 4,
    seenAt: 200,
    ...overrides,
  };
}

describe("activityOf", () => {
  const inclusion = { kind: "included", headHash: "0x99", blockHash: "0x98", height: 98, position: 0, depth: 2 } as const;
  const waitingStatus = { ...inclusion, delayed: { state: "waiting", releaseAt: 1000, reason: undefined } } as const;
  const queuedTransfer = sent({ nonce: 3, status: waitingStatus });

  it("keeps only newer waits cancelable and restores the old wait when the change leaves the chain", () => {
    const policy = sent({ kind: "change", hash: "0x02", nonce: 4, status: { ...inclusion, position: 1 } });
    const newerTransfer = sent({ hash: "0x03", nonce: 5, status: { ...waitingStatus, position: 2 } });
    const log = [newerTransfer, queuedTransfer, policy];
    const account = { headHash: inclusion.headHash, waitingFees: "60000", nonce: 6 };
    const items = activityOf(me, log, [], account);
    expect(items.map(waitingTransfer)).toEqual([newerTransfer, undefined, undefined]);
    expect(items[1]).toMatchObject({ kind: "sent", cancellation: "canceled" });
    expect(hashesToPoll(log, new Set())).toEqual([newerTransfer.hash, queuedTransfer.hash, policy.hash]);

    const forkHead = "0xab";
    const absentStatus = { kind: "absent", headHash: forkHead } as const;
    const restoredTransfer = { ...queuedTransfer, status: { ...waitingStatus, headHash: forkHead } };
    const fork = withStatuses(log, new Map<string, TxStatus>([
      [policy.hash, absentStatus], [newerTransfer.hash, absentStatus], [queuedTransfer.hash, restoredTransfer.status],
    ]));
    expect(activityOf(me, fork, [], { ...account, headHash: forkHead, nonce: 4 }).map(waitingTransfer))
      .toEqual([undefined, restoredTransfer, undefined]);
  });

  it("recognizes cancellation from another wallet only with zero waiting fees at the receipt head", () => {
    const emptyQueue = { headHash: inclusion.headHash, waitingFees: "0", nonce: 5 };
    const items = activityOf(me, [queuedTransfer], [], emptyQueue);
    expect(items).toMatchObject([{ kind: "sent", cancellation: "canceled" }]);
    expect(items.map(waitingTransfer)).toEqual([undefined]);
    const staleItems = activityOf(me, [queuedTransfer], [], { ...emptyQueue, headHash: "0xab" });
    expect(staleItems).toMatchObject([{ cancellation: "unknown" }]);
    expect(staleItems.map(waitingTransfer)).toEqual([undefined]);
  });

  it("keeps an older wait out of Cancel all when a gap could hide cancellation and a new wait", () => {
    const account = { headHash: inclusion.headHash, waitingFees: "60000", nonce: 6 };
    const newerTransfer = sent({ hash: "0x03", nonce: 5, status: { ...waitingStatus, position: 2 } });
    const items = activityOf(me, [queuedTransfer, newerTransfer], [], account);
    expect(items[0]).toMatchObject({ cancellation: "unknown" });
    expect(items.map(waitingTransfer)).toEqual([undefined, newerTransfer]);
    const alert = sent({ kind: "alert", nonce: 4, hash: "0x02", status: { ...inclusion, position: 1 } });
    const log = [queuedTransfer, newerTransfer, alert];
    expect(hashesToPoll(log, new Set())).toEqual([queuedTransfer.hash, newerTransfer.hash, alert.hash]);
    expect(activityOf(me, log, [], account).map(waitingTransfer)).toEqual([queuedTransfer, newerTransfer, undefined]);
  });

  it("ignores a pending cancellation, an earlier change, an alert and receipts from other senders or heads", () => {
    const policy = sent({ kind: "change", hash: "0x02", nonce: 4, status: { ...inclusion, position: 1 } });
    for (const entry of [
      { ...policy, cancellation: true, status: undefined },
      { ...policy, nonce: 2 },
      { ...policy, kind: "alert" as const },
      { ...policy, from: "0xaa01" },
      { ...policy, status: { ...inclusion, headHash: "0xab" } },
    ]) {
      const account = { headHash: inclusion.headHash, waitingFees: "60000", nonce: entry.kind === "alert" ? 5 : 4 };
      expect(activityOf(me, [queuedTransfer, entry], [], account).map(waitingTransfer).filter(Boolean)).toEqual([queuedTransfer]);
    }
  });

  it.each([0, 20])("counts only the new chain's credit of %i after undoing a release", (credit) => {
    const shared = { height: 9, hash: "0x09", balance: "1000", nonce: 4 };
    const paid = { ...shared, height: 10, hash: "0x10", balance: "900" };
    const winner = { ...shared, height: 11, hash: "0x11", balance: String(1000 + credit) };
    const afterPayment = withSnapshot(withSnapshot(undefined, shared, 100), paid, 200);
    // The winning balance landed before the block read exposed the fork.
    const early = withSnapshot(afterPayment, winner, 300);
    const common = rewindBalance(early, new Map([[9, shared.hash]]), winner.height);
    const updated = withSnapshot(common, winner, 400);
    const waiting = sent({
      amount: "100",
      status: {
        kind: "included", headHash: "0xaa", blockHash: shared.hash, height: 9, position: 0, depth: 3,
        delayed: { state: "waiting", releaseAt: 1000, reason: undefined },
      },
    });
    const items = activityOf(me, [waiting], updated.changes);
    expect(items.map((item) => item.kind === "received" ? item.amount : item.kind)).toEqual(
      credit === 0 ? ["sent"] : ["20", "sent"],
    );
  });

  it("counts a guardian setup as our nonce change with only a fee", () => {
    const setup = sent({ kind: "setup", nonce: 0, transfers: [], amount: "0" });
    const block = change({ nonceBefore: 0, nonceAfter: 1, delta: "-500" });
    expect(activityOf(me, [setup], [block])).toEqual([{ kind: "sent", at: setup.sentAt, entry: setup }]);
    expect(ownRowHashes([setup], me).has(setup.hash)).toBe(true);
  });

  it("takes a nonce move as this browser's transfer when it sent one at that nonce", () => {
    const items = activityOf(me, [sent({})], [change({})]);
    expect(items.map((item) => item.kind)).toEqual(["sent"]);
  });

  it("points out a nonce move from somewhere else, even at the nonce of a refused send", () => {
    const refused = sent({ answer: { kind: "refused", reason: "nonce 3 is ahead", code: "NONCE_TOO_HIGH" } });
    const items = activityOf(me, [refused], [change({})]);
    expect(items.map((item) => item.kind)).toEqual(["elsewhere", "sent"]);
  });

  it("takes only the fee of a transfer that waits out of the block that includes it", () => {
    // The block took a fee of 500 and none of the 1,000, which leave at the release.
    const waiting = sent({ waits: true });
    expect(activityOf(me, [waiting], [change({ delta: "-500" })]).map((item) => item.kind)).toEqual(["sent"]);
    // Paid in its block, the same change would hold 1,000 out beside the fee, so 500 came in
    // from someone else.
    const items = activityOf(me, [sent({})], [change({ delta: "-500" })]);
    expect(items.map((item) => item.kind)).toEqual(["received", "sent"]);
    expect(items[0]?.kind === "received" && items[0].amount).toBe("500");
    // The release moves no nonce and only takes: nothing reads as received.
    expect(
      activityOf(me, [waiting], [change({ delta: "-1000", nonceBefore: 4, nonceAfter: 4, height: 30, heightBefore: 29 })]).map(
        (item) => item.kind,
      ),
    ).toEqual(["sent"]);
  });

  it("uses the actual inclusion and release even when the preview predicted the opposite", () => {
    const inclusion = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 20 } as const;
    const included = change({ delta: "-500" });
    const paid = sent({ waits: true, status: inclusion });
    expect(activityOf(me, [paid], [included])[0]).toMatchObject({ kind: "received", amount: "500" });

    const delayed = sent({
      waits: false,
      status: { ...inclusion, delayed: { state: "released", releaseAt: 1000, reason: undefined, blockHeight: 30 } },
    });
    const release = change({ delta: "-700", heightBefore: 29, height: 30, nonceBefore: 4, nonceAfter: 4 });
    expect(activityOf(me, [delayed], [included, release])).toMatchObject([
      { kind: "received", amount: "300", change: release },
      { kind: "sent" },
    ]);
  });

  it("adds a released transfer back in the change that holds its release block, so what came in beside it shows", () => {
    // Included at 12 (fee 500), released at 30 (1,000 out); 2,000 came in from someone else.
    const released = sent({
      waits: true,
      status: {
        kind: "included", headHash: "0xaa",
        blockHash: "0xff",
        height: 12,
        position: 0,
        depth: 20,
        delayed: { state: "released", reason: undefined, releaseAt: 1_000, blockHeight: 30 },
      },
    });
    // One read spans both blocks: -500 - 1,000 + 2,000. A change that moves the nonce shows what
    // came in net of the fees, which the API does not report one by one: 1,500.
    const spanning = activityOf(me, [released], [change({ delta: "500", heightBefore: 11, height: 31 })]);
    expect(spanning.map((item) => item.kind)).toEqual(["received", "sent"]);
    expect(spanning[0]?.kind === "received" && spanning[0].amount).toBe("1500");
    // The release block alone, which moves no nonce: -1,000 + 2,000.
    const releaseBlock = activityOf(me, [released], [
      change({ delta: "1000", nonceBefore: 4, nonceAfter: 4, heightBefore: 29, height: 30 }),
    ]);
    expect(releaseBlock[0]?.kind === "received" && releaseBlock[0].amount).toBe("2000");
    // The release alone shows nothing received.
    expect(
      activityOf(me, [released], [change({ delta: "-1000", nonceBefore: 4, nonceAfter: 4, heightBefore: 29, height: 30 })]).map(
        (item) => item.kind,
      ),
    ).toEqual(["sent"]);
    // Two kept changes that overlap at the release block, as after a restart: the oldest takes
    // it, and the later one shows what it says came in.
    const overlapping = activityOf(me, [released], [
      change({ delta: "1000", nonceBefore: 4, nonceAfter: 4, heightBefore: 29, height: 30, seenAt: 300 }),
      change({ delta: "1000", nonceBefore: 4, nonceAfter: 4, heightBefore: 28, height: 31, seenAt: 400 }),
    ]);
    expect(overlapping.filter((item) => item.kind === "received").map((item) => item.kind === "received" && item.amount)).toEqual([
      "1000",
      "2000",
    ]);
    // A change that does not hold the release block is not credited with it.
    expect(
      activityOf(me, [released], [change({ delta: "2000", nonceBefore: 4, nonceAfter: 4, heightBefore: 30, height: 31 })])[0],
    ).toMatchObject({ kind: "received", amount: "2000" });
    // Dropped amounts never left.
    const dropped = sent({
      waits: true,
      status: {
        kind: "included", headHash: "0xaa",
        blockHash: "0xff",
        height: 12,
        position: 0,
        depth: 20,
        delayed: { state: "dropped", reason: "canceled", releaseAt: 1_000, blockHeight: 30 },
      },
    });
    expect(
      activityOf(me, [dropped], [change({ delta: "2000", nonceBefore: 4, nonceAfter: 4, heightBefore: 29, height: 30 })])[0],
    ).toMatchObject({ kind: "received", amount: "2000" });
  });

  it("counts a send whose answer was lost as this browser's", () => {
    const lost = sent({ answer: { kind: "unconfirmed", hash: "0x01", reason: "Failed to fetch" } });
    expect(activityOf(me, [lost], [change({})]).map((item) => item.kind)).toEqual(["sent"]);
  });

  it("shows a mint once, as a mint, not again as an amount received in its block", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 },
    });
    const items = activityOf(me, [mint], [change({ delta: "1000000000", nonceBefore: 0, nonceAfter: 0 })]);
    expect(items.map((item) => item.kind)).toEqual(["minted"]);
  });

  it("shows an amount received from someone else, newest first", () => {
    const items = activityOf(
      me,
      [sent({ sentAt: 50 })],
      [
        change({ delta: "250000", nonceBefore: 4, nonceAfter: 4, height: 13, seenAt: 300 }),
        change({ seenAt: 200 }),
      ],
    );
    expect(items.map((item) => [item.kind, item.at])).toEqual([
      ["received", 300],
      ["sent", 50],
    ]);
  });

  it("lists only this account's transfers and mints", () => {
    const other = sent({ from: "0xcc", hash: "0x02" });
    const mintToOther = sent({ kind: "mint", from: "0xfaucet", to: "0xcc", hash: "0x03" });
    expect(activityOf(me, [other, mintToOther], [])).toEqual([]);
  });
  it("leaves out a change that moved the nonce back, as undoing a block does", () => {
    const undone = change({ delta: "107096", nonceBefore: 4, nonceAfter: 3, height: 13 });
    expect(activityOf(me, [], [undone])).toEqual([]);
  });
  it("shows what a block paid in beside this browser's transfer, net of the transfer's fee", () => {
    // 1,000 out, a fee of 57,096 out, and 150,000 in from someone else: +91,904 in all. Nonce 3
    // is this browser's transfer, so what shows is the 150,000 net of the fee.
    const items = activityOf(me, [sent({})], [change({ delta: "91904" })]);
    expect(items).toEqual([
      {
        kind: "received",
        at: 200,
        change: change({ delta: "91904" }),
        amount: "92904",
        besideMyTransfer: true,
      },
      { kind: "sent", at: 100, entry: sent({}) },
    ]);
  });

  it("takes a mint out of a block that also paid in something else", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 },
    });
    const both = change({ delta: "1000250000", nonceBefore: 0, nonceAfter: 0 });
    const items = activityOf(me, [mint], [both]);
    expect(items.map((item) => (item.kind === "received" ? [item.kind, item.amount] : [item.kind]))).toEqual([
      ["received", "250000"],
      ["minted"],
    ]);
  });
  it("points out a nonce move at the nonce of an absent send", () => {
    const dropped = sent({ status: { kind: "absent", headHash: "0xaa" } });
    expect(activityOf(me, [dropped], [change({})]).map((item) => item.kind)).toEqual(["elsewhere", "sent"]);
  });

  it("takes the newer of two sends at one nonce as the one that used it", () => {
    const older = sent({ hash: "0x01", amount: "1000", sentAt: 50 });
    const retry = sent({ hash: "0x02", amount: "5000", sentAt: 60 });
    // 5,000 out, a fee of 57,096 out and 150,000 in: what shows is 150,000 net of the fee.
    const expected = {
      kind: "received",
      at: 200,
      change: change({ delta: "87904" }),
      amount: "92904",
      besideMyTransfer: true,
    };
    expect(activityOf(me, [retry, older], [change({ delta: "87904" })])[0]).toEqual(expected);
    // Whichever order the log holds them in.
    expect(activityOf(me, [older, retry], [change({ delta: "87904" })])[0]).toEqual(expected);
  });
  it("nets every one of this browser's transfers in a change that moved several nonces", () => {
    // Reads skipped a block: transfers at nonces 3 and 4 (1,000 and 2,000, fees 57,096 each) and
    // 250,000 in, all in one change.
    const first = sent({ hash: "0x01", nonce: 3, amount: "1000", sentAt: 50 });
    const second = sent({ hash: "0x02", nonce: 4, amount: "2000", sentAt: 60 });
    const both = change({ delta: "132808", nonceBefore: 3, nonceAfter: 5 });
    expect(activityOf(me, [second, first], [both])[0]).toEqual({
      kind: "received",
      at: 200,
      change: both,
      amount: "135808",
      besideMyTransfer: true,
    });
  });

  it("shows a change that moved several nonces as from somewhere else when one is not this browser's", () => {
    const mineAtThree = sent({ nonce: 3 });
    const items = activityOf(me, [mineAtThree], [change({ delta: "-500000", nonceBefore: 3, nonceAfter: 5 })]);
    expect(items.map((item) => item.kind)).toEqual(["elsewhere", "sent"]);
  });

  it("takes a mint out of the first change seen after its block, when reads skipped that block", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 3 },
    });
    // The mint landed in block 12; the next read was at 14, and block 13 also paid in 250,000.
    const earlier = change({ delta: "40", nonceBefore: 0, nonceAfter: 0, height: 9, heightBefore: 8, seenAt: 150 });
    const later = change({ delta: "1000250000", nonceBefore: 0, nonceAfter: 0, height: 14, heightBefore: 9 });
    const items = activityOf(me, [mint], [later, earlier]);
    expect(items.map((item) => (item.kind === "received" ? [item.kind, item.amount] : [item.kind]))).toEqual([
      ["received", "250000"],
      ["received", "40"],
      ["minted"],
    ]);
  });

  it("takes a mint out of no change when the change that held it is no longer kept", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 30 },
    });
    // The change of blocks 12 and before was dropped; the oldest kept one starts after block 13.
    const kept = change({ delta: "250000", nonceBefore: 0, nonceAfter: 0, height: 14, heightBefore: 13 });
    const items = activityOf(me, [mint], [kept]);
    expect(items.map((item) => (item.kind === "received" ? [item.kind, item.amount] : [item.kind]))).toEqual([
      ["received", "250000"],
      ["minted"],
    ]);
  });

  it("shows a change from a replaced head block as such, and takes no mint out of it", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xfe", height: 12, position: 0, depth: 1 },
    });
    // The read at 12 saw the mint; then block 12 was replaced by one that also paid in 250,000.
    const first = change({ delta: "1000000000", nonceBefore: 0, nonceAfter: 0, height: 12, heightBefore: 10 });
    const replaced = change({
      delta: "250000",
      nonceBefore: 0,
      nonceAfter: 0,
      height: 12,
      heightBefore: 12,
      seenAt: 300,
    });
    expect(activityOf(me, [mint], [replaced, first])).toEqual([
      { kind: "replaced", at: 300, change: replaced },
      { kind: "minted", at: 100, entry: mint },
    ]);
  });

  it("takes a mint out of the change that first showed it, not a later one after a restart", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 },
    });
    // The mint came in at block 12. The devnet then started over: the next change runs from a
    // read at 3 to block 13, and holds only 250,000 from someone else.
    const first = change({ delta: "1000000000", nonceBefore: 0, nonceAfter: 0, height: 12, heightBefore: 10 });
    const afterRestart = change({
      delta: "250000",
      nonceBefore: 0,
      nonceAfter: 0,
      height: 13,
      heightBefore: 3,
      seenAt: 400,
    });
    expect(activityOf(me, [mint], [afterRestart, first]).map((item) => (item.kind === "received" ? [item.kind, item.amount] : [item.kind]))).toEqual([
      ["received", "250000"],
      ["minted"],
    ]);
  });

  it("takes a mint out of no change seen before it was sent", () => {
    const mint = sent({
      kind: "mint",
      from: "0xfaucet",
      to: me,
      amount: "1000000000",
      sentAt: 100,
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 },
    });
    // An old chain's change at 12 seen before the mint, then the new chain's change holding it.
    const oldChain = change({ delta: "40", nonceBefore: 0, nonceAfter: 0, height: 12, heightBefore: 10, seenAt: 50 });
    const newChain = change({ delta: "1000000000", nonceBefore: 0, nonceAfter: 0, height: 13, heightBefore: 3 });
    expect(activityOf(me, [mint], [newChain, oldChain]).map((item) => (item.kind === "received" ? [item.kind, item.amount] : [item.kind]))).toEqual([
      ["minted"],
      ["received", "40"],
    ]);
  });
});

describe("activityOf a faucet's payouts", () => {
  const absent = { kind: "absent", headHash: "0xff" } as const;
  const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0x12", height: 12, position: 0, depth: 1 } as const;
  const payout = (overrides: Parameters<typeof sent>[0]) =>
    sent({ kind: "mint", from: "0xfa", to: me, payout: "current", status: absent, ...overrides });
  const paidIn = change({ delta: "1000", nonceBefore: 0, nonceAfter: 0, seenAt: 200 });

  it("shows the current transaction of a payout and not the ones given up", () => {
    const current = payout({ hash: "0x02" });
    expect(activityOf(me, [current, payout({ hash: "0x01", payout: "given-up" })], [])).toEqual([
      { kind: "minted", at: 100, entry: current },
    ]);
  });

  it("shows a given-up transaction that the chain includes after all, since it paid", () => {
    const paid = payout({ payout: "given-up", status: includedStatus });
    expect(activityOf(me, [paid], [paidIn])).toEqual([{ kind: "minted", at: 100, entry: paid }]);
  });

  it("shows one row when the balance moved before the faucet named the transaction", () => {
    const unread = payout({ sentAt: 300, status: undefined });
    expect(activityOf(me, [unread], [paidIn]).map((item) => item.kind)).toEqual(["received"]);
    const read = { ...unread, status: includedStatus };
    expect(activityOf(me, [read], [paidIn])).toEqual([{ kind: "minted", at: 300, entry: read }]);
  });
});

describe("ownRowHashes", () => {
  it("names the account's sends and mints, not another account's transfer into it", () => {
    const mine = sent({ hash: "0x01", from: me, to: "0xbb" });
    const minted = sent({ kind: "mint", hash: "0x02", from: "0xfa", to: me });
    const fromMyOtherAccount = sent({ hash: "0x03", from: "0xcc", to: me });
    const mintForAnother = sent({ kind: "mint", hash: "0x04", from: "0xfa", to: "0xcc" });
    expect(ownRowHashes([mine, minted, fromMyOtherAccount, mintForAnother], me)).toEqual(new Set(["0x01", "0x02"]));
  });

  it("names a faucet service's payout once its status is read, as Activity shows it", () => {
    const unread = sent({ kind: "mint", hash: "0x05", from: "0xfa", to: me, payout: "current", status: undefined });
    expect(ownRowHashes([unread], me)).toEqual(new Set());
    expect(ownRowHashes([{ ...unread, status: { kind: "absent", headHash: "0xff" } }], me)).toEqual(new Set(["0x05"]));
  });
});

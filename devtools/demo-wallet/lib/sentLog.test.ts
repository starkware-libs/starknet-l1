import { describe, expect, it } from "vitest";

import {
  MAX_SENT_KEPT,
  type SentTransaction,
  describeSent,
  holdsNonce,
  isOpen,
  utcTime,
  mergeSentLogs,
  recipientsOf,
  sentState,
  withPayout,
  withSent,
  withStatuses,
} from "./sentLog";

function sent(hash: string, { to, ...overrides }: Partial<SentTransaction> & { to?: string } = {}): SentTransaction {
  const amount = overrides.amount ?? "1000";
  return {
    kind: "transfer",
    hash,
    fromLabel: "Account 500",
    from: "0xaa",
    nonce: 3,
    transfers: [{ to: to ?? "0xbb", amount }],
    amount,
    gas: 53_048,
    maxFee: "106096",
    sentAt: 0,
    signingMs: 260,
    answer: { kind: "accepted", hash, where: "pool" },
    status: undefined,
    ...overrides,
  };
}

describe("isOpen", () => {
  it("keeps tracking an absent transaction and stops once an immediate transfer is included", () => {
    expect(isOpen(sent("0x1"))).toBe(true);
    expect(isOpen(sent("0x1", { status: { kind: "absent", headHash: "0xaa" } }))).toBe(true);
    const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 } as const;
    expect(isOpen(sent("0x1", { status: includedStatus }))).toBe(false);
  });

  it("gives a time past the range of a date as its seconds, rather than throwing", () => {
    expect(utcTime(1_000)).toBe("00:16:40 UTC");
    expect(utcTime(9e12)).toBe("9000000000000 s");
    // Years past 9999 and before 0 still read as a time of day.
    expect(utcTime(1e12)).toBe("01:46:40 UTC");
    expect(utcTime(-1e12)).toBe("22:13:20 UTC");
  });

  it("asks about a transaction whose answer was lost, as about an accepted one", () => {
    const lost = { kind: "unconfirmed", hash: "0x1", reason: "Failed to fetch" } as const;
    expect(isOpen(sent("0x1", { answer: lost }))).toBe(true);
    expect(describeSent(sent("0x1", { answer: lost }))).toBe(
      "Submission is unconfirmed (Failed to fetch). Asking for its status",
    );
    expect(isOpen(sent("0x1", { answer: lost, status: { kind: "absent", headHash: "0xaa" } }))).toBe(true);
  });

  it("polls absent and waiting sends but holds the nonce only before the first status", () => {
    const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 } as const;
    const delayed = (state: "waiting" | "released" | "dropped") =>
      sent("0x1", {
        status: { ...includedStatus, delayed: { state, reason: undefined, releaseAt: 1_000 } },
      });
    expect(isOpen(delayed("waiting"))).toBe(true);
    expect(holdsNonce(delayed("waiting"))).toBe(false);
    expect(isOpen(delayed("released"))).toBe(false);
    expect(isOpen(delayed("dropped"))).toBe(false);
    // Keep polling after a miss, but allow a retry.
    expect(holdsNonce(sent("0x1"))).toBe(true);
    const absent = sent("0x1", { status: { kind: "absent", headHash: "0xaa" } });
    expect(isOpen(absent)).toBe(true);
    expect(holdsNonce(absent)).toBe(false);
  });

  it("never asks about a refused transaction", () => {
    expect(isOpen(sent("0x1", { answer: { kind: "refused", reason: "nonce", code: undefined } }))).toBe(
      false,
    );
  });
});

describe("withStatuses", () => {
  it("applies statuses by hash and leaves the rest", () => {
    const log = [sent("0x1"), sent("0x2")];
    const updated = withStatuses(log, new Map([["0x2", { kind: "absent", headHash: "0xaa" } as const]]));
    expect(updated[0]?.status).toBeUndefined();
    expect(updated[1]?.status).toEqual({ kind: "absent", headHash: "0xaa" });
  });
});

describe("withSent", () => {
  it("puts the newest first and keeps a bounded log", () => {
    let log: SentTransaction[] = [];
    for (let index = 0; index < MAX_SENT_KEPT + 3; index++) {
      log = withSent(log, sent(`0x${index}`));
    }
    expect(log).toHaveLength(MAX_SENT_KEPT);
    expect(log[0]?.hash).toBe(`0x${MAX_SENT_KEPT + 2}`);
  });

  it("keeps one entry for a transaction sent twice, which has one hash", () => {
    const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 119, position: 0, depth: 1 } as const;
    const first = sent("0x1", { sentAt: 10, status: includedStatus });
    const other = sent("0x2", { sentAt: 20 });
    // The same transfer at the same nonce, signed again: the node answers with where it is.
    const again = sent("0x1", { sentAt: 30, answer: { kind: "accepted", hash: "0x1", where: "included" } });
    // The newer answer wins. The resend has no status yet, so the block's stays: the entry keeps
    // its height and holds no nonce.
    const merged = withSent([other, first], again);
    expect(merged).toEqual([other, { ...first, answer: { kind: "accepted", hash: "0x1", where: "included" } }]);
    expect(holdsNonce(merged[1] as SentTransaction)).toBe(false);
    expect(isOpen(merged[1] as SentTransaction)).toBe(false);
    // A status the resend brings wins over the stored one.
    const absent = { kind: "absent", headHash: "0xaa" } as const;
    expect(withSent([first], { ...again, status: absent })[0]?.status).toEqual(absent);
  });

  it("keeps an accepted send's answer and status when its second send is lost", () => {
    const first = sent("0x1", { sentAt: 10, status: { kind: "absent", headHash: "0xaa" } });
    const lost = sent("0x1", { sentAt: 30, answer: { kind: "unconfirmed", hash: "0x1", reason: "Failed to fetch" } });
    expect(withSent([first], lost)).toEqual([first]);
  });

  it("keeps an accepted send's answer and status when its second send is refused", () => {
    const first = sent("0x1", { sentAt: 10, status: { kind: "absent", headHash: "0xaa" } });
    const refused = sent("0x1", {
      sentAt: 30,
      answer: { kind: "refused", reason: "the pool is full (POOL_FULL)", code: "POOL_FULL" },
    });
    expect(withSent([first], refused)).toEqual([first]);
  });

  it("clears the old status and uses the new answer after an accepted or unconfirmed retry", () => {
    // Still absent, then sent again and accepted.
    const absent = sent("0x1", { sentAt: 10, status: { kind: "absent", headHash: "0xaa" } });
    const accepted = sent("0x1", { sentAt: 30 });
    const [resent] = withSent([absent], accepted);
    expect(resent).toEqual({ ...absent, status: undefined });
    expect(isOpen(resent as SentTransaction)).toBe(true);

    // Refused, then sent again and its answer lost: the node may hold it.
    const refused = sent("0x1", {
      sentAt: 10,
      answer: { kind: "refused", reason: "the pool is full (POOL_FULL)", code: "POOL_FULL" },
    });
    const lost = sent("0x1", { sentAt: 30, answer: { kind: "unconfirmed", hash: "0x1", reason: "Failed to fetch" } });
    const [retried] = withSent([refused], lost);
    expect(retried).toEqual({ ...refused, answer: lost.answer, status: undefined });
    expect(isOpen(retried as SentTransaction)).toBe(true);
  });

  it("keeps the cancellation label with the winning attempt at the same policy change", () => {
    const manual = sent("0x1", { kind: "change", transfers: [], amount: "0" });
    const cancelAll = { ...manual, cancellation: true };
    expect(withSent([manual], cancelAll)[0]?.cancellation).toBe(true);
    expect(withSent([cancelAll], manual)[0]).toEqual(manual);
    const refused = { kind: "refused", reason: "Pool full", code: "POOL_FULL" } as const;
    expect(withSent([cancelAll], { ...manual, answer: refused })[0]?.cancellation).toBe(true);
  });

  it("keeps the fault with the answer it brought, since a broken copy shares the body's hash", () => {
    const broken = sent("0x1", {
      sentAt: 10,
      fault: "Broken signature",
      answer: { kind: "refused", reason: "the signature does not verify", code: "INVALID_SIGNATURE" },
    });
    const sound = sent("0x1", { sentAt: 30 });
    const [merged] = withSent([broken], sound);
    expect(merged?.answer).toEqual(sound.answer);
    expect(merged?.fault).toBeUndefined();
    // A broken copy refused after the sound one was taken leaves the sound one as it was.
    expect(withSent([sound], { ...broken, sentAt: 40 })).toEqual([{ ...sound, fault: undefined }]);
  });
});

describe("describeSent", () => {
  it("says where the transaction is, in words", () => {
    expect(describeSent(sent("0x1"))).toBe("In the pool, waiting for a block");
    expect(describeSent(sent("0x1", { status: { kind: "absent", headHash: "0xaa" } }))).toBe("Awaiting inclusion");
    expect(
      describeSent(
        sent("0x1", { status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 18442, position: 3, depth: 1 } }),
      ),
    ).toBe("In block 18,442");
    expect(
      describeSent(
        sent("0x1", { status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 18442, position: 3, depth: 4 } }),
      ),
    ).toBe("In block 18,442, 4 deep");
    expect(
      describeSent(sent("0x1", { answer: { kind: "refused", reason: "nonce 6 is expired", code: "NONCE_TOO_LOW" } })),
    ).toBe("Refused: nonce 6 is expired");
  });
});

describe("mergeSentLogs", () => {
  it("keeps what another tab sent after this one loaded, newest first", () => {
    const older = sent("0x1", { sentAt: 10 });
    const sentInOtherTab = sent("0x2", { sentAt: 20 });
    const sentHere = sent("0x3", { sentAt: 30 });
    expect(mergeSentLogs([sentInOtherTab, older], [sentHere, older])).toEqual([sentHere, sentInOtherTab, older]);
  });

  it("keeps this tab's entry where both hold one", () => {
    const stored = sent("0x1", { sentAt: 10 });
    const held = sent("0x1", {
      sentAt: 10,
      status: { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 },
    });
    expect(mergeSentLogs([stored], [held])).toEqual([held]);
  });

  it("holds a transaction once, at its first send time, though a log holds it twice", () => {
    const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 119, position: 0, depth: 1 } as const;
    const firstSend = sent("0x1", { sentAt: 10, status: includedStatus });
    const secondSend = sent("0x1", { sentAt: 30, status: includedStatus });
    const other = sent("0x2", { sentAt: 20 });
    expect(mergeSentLogs([secondSend, other, firstSend], [])).toEqual([other, { ...secondSend, sentAt: 10 }]);
  });

  it("keeps the accepted copy of a transaction a log holds refused, then accepted", () => {
    const refused = sent("0x1", {
      sentAt: 10,
      answer: { kind: "refused", reason: "the pool is full (POOL_FULL)", code: "POOL_FULL" },
    });
    const accepted = sent("0x1", { sentAt: 30, status: { kind: "absent", headHash: "0xaa" } });
    // Stored newest first, as `withSent` used to write it: the refused copy comes last.
    expect(mergeSentLogs([accepted, refused], [])).toEqual([{ ...accepted, sentAt: 10 }]);
  });

  it("keeps at most the log's bound", () => {
    const stored = Array.from({ length: MAX_SENT_KEPT }, (_, index) => sent(`0xa${index}`, { sentAt: index }));
    const held = [sent("0xnew", { sentAt: MAX_SENT_KEPT })];
    const merged = mergeSentLogs(stored, held);
    expect(merged).toHaveLength(MAX_SENT_KEPT);
    expect(merged[0]?.hash).toBe("0xnew");
    expect(merged.at(-1)?.hash).toBe("0xa1");
  });
});

describe("describeSent before the first status read", () => {
  it("says where the node put an accepted transaction", () => {
    expect(describeSent(sent("0x1"))).toBe("In the pool, waiting for a block");
    expect(describeSent(sent("0x1", { answer: { kind: "accepted", hash: "0x1", where: "included" } }))).toBe(
      "In a block",
    );
  });
});

describe("sentState", () => {
  const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 18442, position: 3, depth: 2 } as const;

  it("names the pill and the place for each status", () => {
    expect(sentState(sent("0x1", { status: includedStatus }), { nonce: 4, headHash: "0xaa" })).toEqual({
      pill: "Included",
      inFlight: false,
      where: "block 18,442",
      note: undefined,
    });
    expect(sentState(sent("0x1"), { nonce: 3, headHash: "0xaa" })).toEqual({ pill: "Pending", inFlight: true, where: "in the pool", note: undefined });
    expect(sentState(sent("0x1", { status: { kind: "absent", headHash: "0xaa" } }), { nonce: 3, headHash: "0xaa" })).toEqual({
      pill: "Pending", inFlight: true, where: "awaiting inclusion", note: undefined,
    });
    expect(sentState(sent("0x1", { answer: { kind: "accepted", hash: "0x1", where: "included" } }), { nonce: 3, headHash: "0xaa" })).toEqual({
      pill: "Included",
      inFlight: false,
      where: "in a block",
      note: undefined,
    });
  });

  it("names a delayed transfer's state: waiting for its release, released, or dropped and why", () => {
    // 1_796_972_178 is 2026-12-11 06:56:18 UTC.
    const delayed = (state: "waiting" | "released" | "dropped", reason?: "canceled" | "insufficient_funds") =>
      sent("0x1", {
        status: { ...includedStatus, delayed: { state, reason, releaseAt: 1_796_972_178 } },
      });
    expect(sentState(delayed("waiting"), { nonce: 4, headHash: "0xaa" })).toEqual({
      pill: "Delayed",
      inFlight: true,
      where: "block 18,442, releases at 06:56:18 UTC",
      note: "The fee is paid. This transfer is eligible for release at 06:56:18 UTC. A policy change before release cancels it.",
    });
    expect(sentState(delayed("released"), { nonce: 4, headHash: "0xaa" })).toMatchObject({ pill: "Released", inFlight: false, where: "block 18,442" });
    expect(sentState(delayed("dropped", "canceled"), { nonce: 4, headHash: "0xaa" })).toMatchObject({
      pill: "Dropped",
      inFlight: false,
      note: "A policy change canceled this transfer. Only the fee was charged.",
    });
    expect(sentState(delayed("dropped", "insufficient_funds"), { nonce: 4, headHash: "0xaa" }).note).toBe(
      "At its release the balance did not cover the amounts, so the transfers were dropped. The fee was paid; the amounts never left.",
    );
  });

  it("is Replaced once the sender's nonce passed it, and Pending before", () => {
    const absent = sent("0x1", { nonce: 3, status: { kind: "absent", headHash: "0xaa" } });
    expect(sentState(absent, { nonce: 4, headHash: "0xaa" })).toEqual({
      pill: "Replaced",
      inFlight: false,
      where: "not included",
      note: "Nonce 3 went to another transaction, so this one can never be included. Nothing was charged for it.",
    });
    expect(sentState(absent, { nonce: 3, headHash: "0xaa" }).pill).toBe("Pending");
    expect(sentState(absent, { nonce: 4, headHash: "0xbb" }).pill).toBe("Pending");
    expect(sentState(absent).pill).toBe("Pending");
  });

  it("says a refusal and a lost answer", () => {
    expect(
      sentState(sent("0x1", { answer: { kind: "refused", reason: "the pool is full (POOL_FULL)", code: "POOL_FULL" } }), { nonce: 3, headHash: "0xaa" }),
    ).toEqual({ pill: "Refused", inFlight: false, where: "refused", note: "The node refused it: the pool is full (POOL_FULL)." });
    const lost = sent("0x1", { answer: { kind: "unconfirmed", hash: "0x1", reason: "Failed to fetch" } });
    expect(sentState(lost, { nonce: 3, headHash: "0xaa" })).toEqual({
      pill: "Unconfirmed",
      inFlight: true,
      where: "unconfirmed",
      note: "Submission is unconfirmed (Failed to fetch). The wallet asks for its status at each block.",
    });
    // Once a status is read, the lost answer no longer matters.
    expect(sentState({ ...lost, status: includedStatus }, { nonce: 4, headHash: "0xaa" }).pill).toBe("Included");
  });
});

describe("recipientsOf", () => {
  it("names each recipient once, in the order the transfers first name it", () => {
    const entry = sent("0x1", {
      transfers: [
        { to: "0xcc", amount: "1" },
        { to: "0xbb", amount: "2" },
        { to: "0xcc", amount: "3" },
      ],
      amount: "6",
    });
    expect(recipientsOf(entry)).toEqual(["0xcc", "0xbb"]);
  });
});

describe("withPayout", () => {
  const account = "0xaa";
  const absent = { kind: "absent", headHash: "0xff" } as const;
  const includedStatus = { kind: "included", headHash: "0xaa", blockHash: "0xff", height: 12, position: 0, depth: 1 } as const;
  function payout(hash: string, overrides: Parameters<typeof sent>[1] = {}): SentTransaction {
    return sent(hash, { kind: "mint", to: account, gas: undefined, maxFee: undefined, payout: "current", ...overrides });
  }
  const standings = (log: SentTransaction[]) => log.map((entry) => [entry.hash, entry.payout]);

  it("adds a payout once, and keeps the status read since when the faucet answers it again", () => {
    const log = withPayout([], account, payout("0x1"));
    expect(standings(log)).toEqual([["0x1", "current"]]);
    const read = withStatuses(log, new Map([["0x1", absent]]));
    expect(withPayout(read, account, payout("0x1", { sentAt: 9 }))).toEqual(read);
  });

  it("gives up the hash that another transaction replaces, or that the faucet no longer names", () => {
    const first = withPayout([], account, payout("0x1"));
    expect(standings(withPayout(first, account, payout("0x2")))).toEqual([["0x2", "current"], ["0x1", "given-up"]]);
    const queuedAgain = withPayout(first, account, undefined);
    expect(standings(queuedAgain)).toEqual([["0x1", "given-up"]]);
    expect(standings(withPayout(queuedAgain, account, payout("0x1")))).toEqual([["0x1", "current"]]);
  });

  it("leaves other accounts' payouts and the transactions this browser signed alone", () => {
    const log = [payout("0x1", { to: "0xbb" }), sent("0x2", { kind: "mint", to: account }), sent("0x3")];
    expect(withPayout(log, account, undefined)).toEqual(log);
  });

  it("keeps a payout per account when one transaction pays two of them, across a reload too", () => {
    const log = withPayout(withPayout([], account, payout("0x1")), "0xbb", payout("0x1", { to: "0xbb" }));
    const recipients = (entries: SentTransaction[]) => entries.map((entry) => entry.transfers[0]?.to).sort();
    expect(recipients(log)).toEqual([account, "0xbb"]);
    expect(recipients(mergeSentLogs(log, log))).toEqual([account, "0xbb"]);
  });

  it("does not take a given-up hash back from storage", () => {
    const stored = withPayout([], account, payout("0x1", { status: includedStatus }));
    const held = withStatuses(withPayout(stored, account, payout("0x2", { sentAt: 5 })), new Map([["0x1", absent]]));
    expect(mergeSentLogs(stored, held)).toEqual(held);
  });
});

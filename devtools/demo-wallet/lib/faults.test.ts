import { describe, expect, it } from "vitest";

import { MAX_AMOUNT } from "./amounts";
import {
  type AnswerContext,
  FAULTS,
  type FaultId,
  answerMatches,
  applyFault,
  expectAnswer,
  expectIncluded,
  faultUnavailable,
  PENDING_WARNING,
  pendingStop,
  tamperRaw,
} from "./faults";
import type { TransferRequest } from "./signer/protocol";

const recipient = "0x" + "bb".repeat(32);
const other = "0x" + "cc".repeat(32);
const request: TransferRequest = {
  chainId: "SNL1_DEVNET",
  nonce: 4,
  price: "2",
  transfers: [
    { recipient, amount: "10" },
    { recipient: other, amount: "5" },
  ],
};
const context: AnswerContext = {
  nonce: 4,
  balance: "1000",
  minPrice: "1",
  maxPrice: "10",
  hasPending: false,
  guardianRequired: false,
  transfersBlocked: false,
  delayedFeeLeft: 0n,
  hasRecipient: true,
};

describe("applyFault", () => {
  it("changes only what the fault names", () => {
    expect(applyFault("none", request, context)).toEqual(request);
    expect(applyFault("amountAboveBalance", request, context).transfers).toEqual([
      { recipient, amount: "1001" },
      { recipient: other, amount: "5" },
    ]);
    expect(applyFault("zeroAmount", request, context)).toEqual({
      ...request,
      transfers: [
        { recipient, amount: "0" },
        { recipient: other, amount: "5" },
      ],
      allowZeroAmounts: true,
    });
    expect(applyFault("spentNonce", request, context).nonce).toBe(3);
    expect(applyFault("nonceAhead", request, context).nonce).toBe(5);
    expect(applyFault("priceBelowMinimum", request, { ...context, minPrice: "7" })).toEqual({
      ...request,
      price: "6",
    });
    expect(applyFault("priceAboveMaximum", request, context)).toEqual({ ...request, price: "11" });
    expect(applyFault("replaceNotOutbid", request, context)).toEqual({ ...request, price: "1" });
    // Without the guardian changes who signs, which the send sheet picks, and not the body.
    for (const id of ["withoutGuardian", "badSignature", "truncated", "trailingByte"] as const) {
      expect(applyFault(id, request, context)).toEqual(request);
    }
  });

  it("puts an amount above the balance only where one fits 128 bits", () => {
    const below = { ...context, balance: (MAX_AMOUNT - 1n).toString() };
    expect(faultUnavailable("amountAboveBalance", below)).toBeUndefined();
    expect(applyFault("amountAboveBalance", request, below).transfers[0]?.amount).toBe(MAX_AMOUNT.toString());
    expect(faultUnavailable("amountAboveBalance", { ...context, balance: MAX_AMOUNT.toString() })).toBe(
      "The balance is the largest amount there is: no amount is above it.",
    );
  });
});

describe("tamperRaw", () => {
  it("flips the last bit of the owner's signature, drops the last byte or adds one, and leaves the rest", () => {
    // The last byte, the end of the owner's signature.
    expect(tamperRaw("badSignature", "0x0a0b0c")).toBe("0x0a0a0c");
    expect(tamperRaw("badSignature", "0x0a0bff")).toBe("0x0a0aff");
    expect(tamperRaw("badSignature", "0x0a0b00")).toBe("0x0a0a00");
    expect(tamperRaw("truncated", "0x0a0b0c")).toBe("0x0a0b");
    expect(tamperRaw("trailingByte", "0x0a0b0c")).toBe("0x0a0b0c00");
    for (const id of ["none", "zeroAmount", "spentNonce", "nonceAhead"] as const) {
      expect(tamperRaw(id, "0x0a0b0c")).toBe("0x0a0b0c");
    }
  });
});

describe("faultUnavailable", () => {
  it("requires a recipient only for faults that change the first amount", () => {
    const withRecipient = { ...context, hasPending: true, guardianRequired: true };
    const withoutRecipient = { ...withRecipient, hasRecipient: false };
    for (const { id } of FAULTS) {
      expect(faultUnavailable(id, withRecipient), id).toBeUndefined();
      const expectedReason = ["zeroAmount", "amountAboveBalance"].includes(id)
        ? "Add a recipient to change the amount."
        : undefined;
      expect(faultUnavailable(id, withoutRecipient), id).toBe(expectedReason);
    }
  });

  it("names why a fault cannot apply, and nothing when it can", () => {
    expect(faultUnavailable("spentNonce", { ...context, nonce: 0 })).toBe(
      "The account has sent nothing yet, so it has no spent nonce.",
    );
    expect(faultUnavailable("spentNonce", context)).toBeUndefined();
    expect(faultUnavailable("priceBelowMinimum", context)).toBeUndefined();
    expect(faultUnavailable("priceAboveMaximum", { ...context, maxPrice: MAX_AMOUNT.toString() })).toBe("No higher price can be encoded.");
    expect(faultUnavailable("replaceNotOutbid", context)).toBe(
      "Send a transaction from this wallet first, then try again before it reaches a block.",
    );
    expect(faultUnavailable("replaceNotOutbid", { ...context, hasPending: true })).toBeUndefined();
    expect(faultUnavailable("withoutGuardian", context)).toBe(
      "Select a transfer rule that requires a guardian signature.",
    );
    expect(faultUnavailable("withoutGuardian", { ...context, guardianRequired: true })).toBeUndefined();
  });
});

function immediate(covered: boolean) {
  return { waits: false, balanceAfter: covered ? "0" : null, estimatedFee: "1000" };
}

function expected(id: FaultId, at: AnswerContext = context, covered = true): string {
  const expectation = expectAnswer(id, applyFault(id, request, at), at, immediate(covered));
  return expectation.accepts ? `accepted${expectation.refusals.map((name) => ` or ${name}`).join("")}` : expectation.refusals.join(" or ");
}

describe("expectAnswer", () => {
  it("requires just the fee when an overdrawn transfer waits", () => {
    const payment = applyFault("amountAboveBalance", request, context);
    const delaying = { ...context, delayedFeeLeft: 1000n };
    const exact = { waits: true, balanceAfter: "0", estimatedFee: "1000" };
    expect(expectAnswer("amountAboveBalance", payment, delaying, exact).accepts).toBe(true);
    const short = { ...exact, balanceAfter: null };
    expect(expectAnswer("amountAboveBalance", payment, delaying, short).refusals).toEqual(["INSUFFICIENT_FUNDS"]);
  });

  it("refuses a transfer that waits one unit over the delayed fee cap, after the balance and before a competing bid", () => {
    const pooled = { ...context, hasPending: true, delayedFeeLeft: 999n };
    const over = { waits: true, balanceAfter: "0", estimatedFee: "1000" };
    expect(expectAnswer("none", request, pooled, over).refusals).toEqual(["DELAYED_FEE_CAP_EXCEEDED"]);
    expect(expectAnswer("none", request, pooled, { ...over, balanceAfter: null }).refusals).toEqual(["INSUFFICIENT_FUNDS"]);
    expect(expectAnswer("none", request, { ...context, delayedFeeLeft: 0n }, { ...over, waits: false }).accepts).toBe(true);
  });

  it("gives each fault the refusal the node's first failing check names", () => {
    expect(expected("none")).toBe("accepted");
    expect(expected("none", context, false)).toBe("INSUFFICIENT_FUNDS");
    expect(expected("amountAboveBalance", context, false)).toBe("INSUFFICIENT_FUNDS");
    expect(expected("zeroAmount")).toBe("ZERO_TRANSFER_AMOUNT");
    expect(expected("priceAboveMaximum")).toBe("PRICE_ABOVE_MAXIMUM");
    expect(expected("spentNonce")).toBe("NONCE_TOO_LOW");
    expect(expected("nonceAhead")).toBe("NONCE_TOO_HIGH");
    expect(expected("badSignature")).toBe("INVALID_SIGNATURE");
    expect(expected("truncated")).toBe("MALFORMED_TRANSACTION");
    expect(expected("trailingByte")).toBe("MALFORMED_TRANSACTION");
    expect(expected("replaceNotOutbid", { ...context, hasPending: true })).toBe("accepted or REPLACEMENT_UNDERPRICED or REPLACEMENT_NOT_ALLOWED");
    expect(expected("withoutGuardian", { ...context, guardianRequired: true })).toBe("SIGNATURE_COUNT_MISMATCH");
    expect(expected("none", { ...context, transfersBlocked: true })).toBe("TRANSFER_BLOCKED");
  });

  it("puts the rules of execution after the nonce and before the balance, as the executor does", () => {
    const guarded = { ...context, guardianRequired: true, transfersBlocked: true };
    // The row's required signatures are checked before the pending change.
    expect(expected("withoutGuardian", guarded, false)).toBe("SIGNATURE_COUNT_MISMATCH");
    expect(expected("none", guarded, false)).toBe("TRANSFER_BLOCKED");
    expect(expectAnswer("withoutGuardian", { ...request, nonce: 5 }, guarded, immediate(false)).refusals).toEqual(["NONCE_TOO_HIGH"]);
  });

  it("refuses a price below the minimum before the signature or a competing bid", () => {
    const devnet = { ...context, minPrice: "7" };
    const underpriced = applyFault("priceBelowMinimum", request, devnet);
    expect(expectAnswer("badSignature", underpriced, devnet, immediate(true)).refusals).toEqual(["PRICE_BELOW_MINIMUM"]);
    for (const price of [devnet.minPrice, devnet.maxPrice]) {
      expect(expectAnswer("none", { ...request, price }, devnet, immediate(true)).accepts).toBe(true);
    }
    expect(expected("priceBelowMinimum", { ...context, hasPending: true })).toBe("PRICE_BELOW_MINIMUM");
  });

  it("follows the RPC check order when one transaction breaks several rules", () => {
    expect(expectAnswer("truncated", { ...request, nonce: 1 }, context, immediate(false)).refusals).toEqual(["MALFORMED_TRANSACTION"]);
    expect(expectAnswer("badSignature", { ...request, nonce: 5 }, context, immediate(false)).refusals).toEqual(["INVALID_SIGNATURE"]);
    expect(expectAnswer("badSignature", request, context, immediate(false)).refusals).toEqual(["INVALID_SIGNATURE"]);
    const overCap = { waits: true, balanceAfter: "0", estimatedFee: "1000" };
    expect(expectAnswer("badSignature", request, context, overCap).refusals).toEqual(["INVALID_SIGNATURE"]);
    const zeroAndSpent = { ...applyFault("zeroAmount", request, context), nonce: 1 };
    expect(expectAnswer("zeroAmount", zeroAndSpent, context, immediate(false)).refusals).toEqual(["ZERO_TRANSFER_AMOUNT"]);
    expect(expectAnswer("none", { ...request, nonce: 3 }, context, immediate(false)).refusals).toEqual(["NONCE_TOO_LOW"]);
    expect(expectAnswer("none", request, { ...context, hasPending: true }, immediate(false)).refusals).toEqual([
      "INSUFFICIENT_FUNDS",
    ]);
  });

  it("cannot tell whether a transfer outbids the pool transaction it does not know", () => {
    const pooled = { ...context, hasPending: true };
    expect(expected("none", pooled)).toBe("accepted or REPLACEMENT_UNDERPRICED or REPLACEMENT_NOT_ALLOWED");
    expect(expected("badSignature", pooled)).toBe("INVALID_SIGNATURE");
    expect(expectAnswer("none", { ...request }, pooled, immediate(true)).refusals).toEqual(["REPLACEMENT_UNDERPRICED", "REPLACEMENT_NOT_ALLOWED"]);
  });
});

describe("expectIncluded", () => {
  it("expects inclusion unless the bytes or signature fail first", () => {
    const spent = expectAnswer("spentNonce", applyFault("spentNonce", request, context), context, immediate(true));
    expect(expectIncluded("spentNonce", spent)).toEqual({
      accepts: true,
      refusals: [],
      text: "A block already includes a transaction with this hash.",
    });
    for (const id of ["badSignature", "truncated", "trailingByte"] as const) {
      const before = expectAnswer(id, request, context, immediate(true));
      expect(expectIncluded(id, before)).toBe(before);
    }
  });
});

describe("answerMatches", () => {
  const refusedAs = (code: string | undefined) => ({ kind: "refused" as const, reason: "", code });
  it("matches an accepted or refused answer against the expectation, and a lost one against nothing", () => {
    const balance = expectAnswer("none", request, context, immediate(false));
    expect(answerMatches(balance, refusedAs("INSUFFICIENT_FUNDS"))).toBe(true);
    expect(answerMatches(balance, refusedAs("NONCE_TOO_HIGH"))).toBe(false);
    expect(answerMatches(balance, refusedAs(undefined))).toBe(false);
    expect(answerMatches(balance, { kind: "accepted", hash: "0x01", where: "pool" })).toBe(false);
    const accepted = expectAnswer("none", request, context, immediate(true));
    expect(answerMatches(accepted, { kind: "accepted", hash: "0x01", where: "pool" })).toBe(true);
    expect(answerMatches(accepted, { kind: "unconfirmed", hash: "0x01", reason: "timed out" })).toBeUndefined();
  });
});

describe("pendingStop", () => {
  it("stops a review with the checks on, warns with them off, and says nothing of an unused nonce", () => {
    const warnings: string[] = [];
    expect(pendingStop(false, false, warnings)).toBeUndefined();
    expect(pendingStop(false, true, warnings)).toBeUndefined();
    expect(warnings).toEqual([]);
    expect(pendingStop(true, false, warnings)).toBe(PENDING_WARNING);
    expect(warnings).toEqual([]);
    expect(pendingStop(true, true, warnings)).toBeUndefined();
    expect(warnings).toEqual([PENDING_WARNING]);
  });
});

/**
 * Faults the wallet can put in a transfer on purpose, with its checks off, to see how the node
 * answers a transaction it must not take, and the answer the node's admission rules give for
 * each (`docs/API.md`, the API's errors).
 *
 * The RPC checks the encoding and body, then verifies the supplied signatures. The node then
 * checks the nonce, selected policy row, required roles, pending changes, balance, delayed fee
 * cap and any competing submission.
 */

import { MAX_AMOUNT } from "./amounts";
import type { AlertFaultId } from "./alerts";
import type { ChangeFaultId } from "./policyChange";
import type { SubmitOutcome } from "./nodeApi";
import type { ActionPreview, TransferRequest } from "./signer/protocol";

export type FaultId =
  | "none"
  | "amountAboveBalance"
  | "zeroAmount"
  | "spentNonce"
  | "nonceAhead"
  | "priceBelowMinimum"
  | "priceAboveMaximum"
  | "replaceNotOutbid"
  | "withoutGuardian"
  | "badSignature"
  | "truncated"
  | "trailingByte";

/** What the faults read of the sender and the chain, as the Send form reads them before signing. */
export interface FaultContext {
  /** The sender's nonce. */
  nonce: number;
  /** The sender's balance, a decimal string. */
  balance: string;
  minPrice: string;
  maxPrice: string;
  /** Whether this wallet has an outstanding submission at the same nonce. */
  hasPending: boolean;
  /** Whether the selected transfer rule requires a guardian signature. */
  guardianRequired: boolean;
  hasRecipient: boolean;
}

/** What the expected answer reads as well, of the account as the review reads it. */
export interface AnswerContext extends FaultContext {
  /** Whether a policy change of the sender that cancels transfers waits and is not due, which blocks its transfers. */
  transfersBlocked: boolean;
  /** The most a transfer that waits can pay in fees, in base units. */
  delayedFeeLeft: bigint;
}

export interface Fault {
  id: FaultId;
  /** What the fault is, as the picker names it. */
  label: string;
  /** What it changes in the transaction. */
  detail: string;
}

export const FAULTS: readonly Fault[] = [
  { id: "none", label: "No fault", detail: "The transaction as you built it, sent even when a check would stop it." },
  { id: "amountAboveBalance", label: "Amount above the balance", detail: "The first transfer sends the balance plus 1." },
  { id: "zeroAmount", label: "Zero amount", detail: "The first transfer sends 0." },
  { id: "spentNonce", label: "Spent nonce", detail: "The nonce before the account's." },
  { id: "nonceAhead", label: "Nonce ahead", detail: "The nonce after the account's." },
  {
    id: "priceBelowMinimum",
    label: "Price below the network minimum",
    detail: "One below the network minimum.",
  },
  { id: "priceAboveMaximum", label: "Price above maximum", detail: "One above the network maximum." },
  {
    id: "replaceNotOutbid",
    label: "Replace without outbidding",
    detail: "The last submitted nonce at the minimum price.",
  },
  {
    id: "withoutGuardian",
    label: "Without the guardian",
    detail: "Sign with the owner alone under a rule that requires a guardian signature.",
  },
  { id: "badSignature", label: "Broken signature", detail: "One bit of the last signature flipped." },
  { id: "truncated", label: "Truncated bytes", detail: "The encoding without its last byte." },
  { id: "trailingByte", label: "A byte too many", detail: "The encoding with a zero byte after it." },
];

/** Why `id` cannot apply to a transfer now; `undefined` when it can. */
export function faultUnavailable(id: FaultId, context: FaultContext): string | undefined {
  if (!context.hasRecipient && (id === "zeroAmount" || id === "amountAboveBalance")) {
    return "Add a recipient to change the amount.";
  }
  switch (id) {
    case "priceAboveMaximum":
      return BigInt(context.maxPrice) === MAX_AMOUNT ? "No higher price can be encoded." : undefined;
    case "amountAboveBalance":
      return BigInt(context.balance) >= MAX_AMOUNT
        ? "The balance is the largest amount there is: no amount is above it."
        : undefined;
    case "spentNonce":
      return context.nonce === 0 ? "The account has sent nothing yet, so it has no spent nonce." : undefined;
    case "replaceNotOutbid":
      return context.hasPending
        ? undefined
        : "Send a transaction from this wallet first, then try again before it reaches a block.";
    case "withoutGuardian":
      return context.guardianRequired ? undefined : "Select a transfer rule that requires a guardian signature.";
    default:
      return undefined;
  }
}

/** `request` with the fault `id` put in its body; faults in the bytes leave it as it is. */
export function applyFault(id: FaultId, request: TransferRequest, context: FaultContext): TransferRequest {
  const withFirstAmount = (amount: string): TransferRequest["transfers"] =>
    request.transfers.map((transfer, index) => (index === 0 ? { ...transfer, amount } : transfer));
  switch (id) {
    case "amountAboveBalance":
      // Unavailable at the largest balance (`faultUnavailable`), so it fits 128 bits.
      return { ...request, transfers: withFirstAmount((BigInt(context.balance) + 1n).toString()) };
    case "zeroAmount":
      return { ...request, transfers: withFirstAmount("0"), allowZeroAmounts: true };
    case "spentNonce":
      return { ...request, nonce: Math.max(context.nonce - 1, 0) };
    case "nonceAhead":
      return { ...request, nonce: context.nonce + 1 };
    case "priceBelowMinimum":
      return { ...request, price: (BigInt(context.minPrice) - 1n).toString() };
    case "priceAboveMaximum":
      return { ...request, price: (BigInt(context.maxPrice) + 1n).toString() };
    case "replaceNotOutbid":
      return { ...request, nonce: context.nonce, price: context.minPrice };
    default:
      return request;
  }
}

/** The signed encoding `raw` (`0x` hex) with the fault `id` put in its bytes. */
export function tamperRaw(id: FaultId | ChangeFaultId | AlertFaultId, raw: string): string {
  switch (id) {
    case "badSignature": {
      // The penultimate byte is in the last signature with or without a trailing empty role.
      const at = raw.length - 4;
      const byte = Number.parseInt(raw.slice(at, at + 2), 16);
      return raw.slice(0, at) + (byte ^ 1).toString(16).padStart(2, "0") + raw.slice(at + 2);
    }
    case "truncated":
      return raw.slice(0, -2);
    case "trailingByte":
      return raw + "00";
    default:
      return raw;
  }
}

/** The answer the node's rules give a transfer: accepted, or refused under one of `refusals`. */
export interface Expectation {
  /** Whether the node may accept it. */
  accepts: boolean;
  /** The refusals it may answer with, by name. */
  refusals: string[];
  /** The expectation, for a person. */
  text: string;
}

/** A refusal under `name`, explained by `text`. */
export const refused = (name: string, text: string): Expectation => ({ accepts: false, refusals: [name], text });

/** What the RPC checks when the wallet submits a transaction. */
export interface ActionChecks {
  /** A fault in the signed bytes. */
  bytes: "malformed" | "badSignature" | undefined;
  /** The refusal of a body check, which precedes signature verification. */
  bodyRefusal?: Expectation;
  /** The nonce the transaction uses. */
  sentNonce: number;
  /** The nonce its sender is at. */
  accountNonce: number;
  /** The refusal of the first of the action's own rules that fails; `undefined` when all pass. */
  rule: Expectation | undefined;
  /** Whether the sender's balance covers what the transaction can take. */
  covered: boolean;
  /** What the balance must cover, for the refusal's text: "the fee", "the amounts and the fee". */
  balanceCovers: string;
  /** Whether it is a transfer that waits, with a fee over the delayed fee cap. */
  overFeeCap?: boolean;
  /** Whether this wallet has an outstanding submission at the same nonce. */
  hasPending: boolean;
}

/** Predict the RPC result in check order. The first failing check names the refusal. */
export function expectActionAnswer(checks: ActionChecks): Expectation {
  if (checks.bytes === "malformed") return refused("MALFORMED_TRANSACTION", "Refused: the bytes do not decode.");
  if (checks.bodyRefusal !== undefined) return checks.bodyRefusal;
  if (checks.bytes === "badSignature") return refused("INVALID_SIGNATURE", "Refused: the signature does not verify.");
  if (checks.sentNonce < checks.accountNonce) return refused("NONCE_TOO_LOW", "Refused: the account already used this nonce.");
  if (checks.sentNonce > checks.accountNonce) return refused("NONCE_TOO_HIGH", "Refused: the nonce is ahead of the account's.");
  if (checks.rule !== undefined) return checks.rule;
  if (!checks.covered) return refused("INSUFFICIENT_FUNDS", `Refused: the balance does not cover ${checks.balanceCovers}.`);
  if (checks.overFeeCap) return refused("DELAYED_FEE_CAP_EXCEEDED", "Refused: the fee does not fit the delayed fee cap.");
  if (checks.hasPending) {
    return {
      accepts: true,
      refusals: ["REPLACEMENT_UNDERPRICED", "REPLACEMENT_NOT_ALLOWED"],
      text: "The node may accept this transaction or refuse it as a replacement for an earlier submission.",
    };
  }
  return { accepts: true, refusals: [], text: "Accepted." };
}

/** Whether the transfer would wait and its fee does not fit the `delayedFeeLeft` of its sender. */
export function isOverFeeCap(
  { waits, estimatedFee }: Pick<ActionPreview, "waits" | "estimatedFee">,
  delayedFeeLeft: bigint,
): boolean {
  return waits && BigInt(estimatedFee) > delayedFeeLeft;
}

/** Admission covers just the fee when the payment will wait for release. */
export function expectAnswer(
  id: FaultId,
  request: TransferRequest,
  context: AnswerContext,
  preview: Pick<ActionPreview, "balanceAfter" | "waits" | "estimatedFee">,
): Expectation {
  return expectActionAnswer({
    bytes: id === "truncated" || id === "trailingByte" ? "malformed" : id === "badSignature" ? "badSignature" : undefined,
    bodyRefusal:
      request.transfers.some((transfer) => BigInt(transfer.amount) === 0n)
          ? refused("ZERO_TRANSFER_AMOUNT", "Refused: no block can include a transfer of 0.")
          : request.allowSelfTransfer
            ? refused("SELF_TRANSFER", "Refused: a transfer cannot pay its sender.")
            : BigInt(request.price) < BigInt(context.minPrice)
              ? refused("PRICE_BELOW_MINIMUM", "The price is below the network minimum.")
              : BigInt(request.price) > BigInt(context.maxPrice)
                ? refused("PRICE_ABOVE_MAXIMUM", "The price is above the network maximum.")
                : undefined,
    sentNonce: request.nonce,
    accountNonce: context.nonce,
    // The rules of execution come in their order, before the balance's.
    rule:
      id === "withoutGuardian"
        ? refused(
            "SIGNATURE_COUNT_MISMATCH",
            "Refused: the selected transfer rule requires a guardian signature.",
          )
        : context.transfersBlocked
          ? refused("TRANSFER_BLOCKED", "Refused: a policy change of this account that cancels transfers waits, and blocks its transfers until it is due.")
          : undefined,
    covered: preview.balanceAfter !== null,
    balanceCovers: preview.waits ? "the fee" : "the amounts and the fee",
    overFeeCap: isOverFeeCap(preview, context.delayedFeeLeft),
    hasPending: context.hasPending,
  });
}

/** The expected result of resubmitting a transfer already included in a block. */
export function expectIncluded(id: FaultId, expected: Expectation): Expectation {
  if (id === "truncated" || id === "trailingByte" || id === "badSignature") {
    return expected;
  }
  return {
    accepts: true,
    refusals: [],
    text: "A block already includes a transaction with this hash.",
  };
}

/**
 * Whether the node's `answer` is what `expected` says: `undefined` when submission is unconfirmed, and
 * so says nothing.
 */
export function answerMatches(expected: Expectation, answer: SubmitOutcome): boolean | undefined {
  switch (answer.kind) {
    case "accepted":
      return expected.accepts;
    case "refused":
      return answer.code !== undefined && expected.refusals.includes(answer.code);
    case "unconfirmed":
      return undefined;
  }
}

export const PENDING_WARNING =
  "This wallet already used this nonce. Submitting again may replace the earlier transaction.";

/** Until the first status read, stop a duplicate submission unless checks are off. */
export function pendingStop(hasPending: boolean, canRetry: boolean, warnings: string[]): string | undefined {
  if (!hasPending) return undefined;
  if (!canRetry) return PENDING_WARNING;
  warnings.push(PENDING_WARNING);
  return undefined;
}

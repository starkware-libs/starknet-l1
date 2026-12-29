"use client";

import { type GuardianWallet, type SigningPlan, prepareSigning } from "@/lib/guardian";
import { FeeEstimate, SigningActions } from "./GuardianSigning";

import { errorText } from "@/lib/errorText";
import { useState } from "react";

import { type ActiveAccount, fundedKeyRef, withSender } from "@/lib/accounts";
import { MAX_AMOUNT, describeAmountInputError, formatAmount, formatCount, formatStrkValue, parseAmountInput } from "@/lib/amounts";
import { DELAY_SECONDS, formatDuration } from "@/lib/duration";
import {
  type Expectation,
  type AnswerContext,
  FAULTS,
  type FaultContext,
  type FaultId,
  applyFault,
  expectAnswer,
  expectIncluded,
  faultUnavailable,
  isOverFeeCap,
  PENDING_WARNING,
  pendingStop,
  tamperRaw,
} from "@/lib/faults";
import {
  type AccountState,
  type FeeParams,
  type NodeApi,
  accountIn,
  delayedFeeLeft,
  transfersBlocked,
  type TxStatus,
} from "@/lib/nodeApi";
import { describeRule, sameRule } from "@/lib/policyChange";
import { parseMetadataInput } from "@/lib/metadataInput";
import { parseRecipient, shortAddress } from "@/lib/recipient";
import { type SentTransaction, describeSent } from "@/lib/sentLog";
import {
  type SigningMode,
  type ReviewPreview,
  type TransferPreview,
  type TransferRequest,
  type Triplet,
  paymentAction,
} from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";
import { MAX_TRANSFERS, type TransferDraft, parseTransferLines, totalOf } from "@/lib/transfers";

import { CopyChip, CopyFull } from "./Copy";
import { FaultPicker } from "./FaultPicker";
import { Icon } from "./Icons";
import { NodeAnswer } from "./NodeAnswer";

interface SendSheetProps {
  guardians?: GuardianWallet | undefined;
  api: NodeApi;
  signer: SignerClient;
  chainId: string;
  scheme: string;

  /** The sending account. */
  me: ActiveAccount;
  /** The sending account as last read. */
  myAccount: AccountState;
  /** A submission from this wallet still awaiting inclusion for this account. */
  submission?: Pick<SentTransaction, "nonce" | "status"> | undefined;
  feeParams: FeeParams;
  /** Whether the network has demo accounts, which a number names in place of an address. */
  hasDemoAccounts: boolean;
  /**
   * Whether the wallet's checks are off: it then sends what it would stop, with a fault put in on
   * purpose if one is picked, and shows the node's answer against the one its rules give.
   */
  checksOff: boolean;
  onClose: () => void;
  onSent: (sent: SentTransaction) => void;
}

/** One transfer as reviewed: its recipient resolved to an address. */
interface ReviewedTransfer {
  recipient: string;
  /** How the person named it: "Account 500", or the short address. */
  label: string;
  amount: string;
}

interface Review {
  plan: SigningPlan;
  transfers: ReviewedTransfer[];
  total: string;
  /** How many of the distinct recipients have no account record yet: each costs gas to create. */
  createdRecords: number;
  combined: boolean;
  request: TransferRequest;
  rule: string | undefined;
  signingMode: SigningMode;
  /** The transfer delay in force, in seconds. */
  transferDelaySeconds: number | undefined;
  /**
   * The longest step among the active alerts of the watchtowers the account follows, in
   * seconds: the least its transfers wait from their request; `undefined` when none is active.
   */
  alertStepSeconds: number | undefined;
  /** The most the transfer can pay in fees if it waits. */
  delayedFeeLeft: bigint;
  preview: ReviewPreview;
  /** The fault put in it; "none" with the checks on. */
  fault: FaultId;
  /** Predict the node’s answer for the current preview when checks are off. */
  predict: ((preview: TransferPreview) => Expectation) | undefined;
  /** What the wallet's checks would have said of it, with them off. */
  warnings: string[];
}

type Step =
  | { kind: "form"; error: string | undefined; busy: boolean }
  | { kind: "review"; review: Review }
  | { kind: "signing"; review: Review }
  | { kind: "done"; sent: SentTransaction; guardianOnly: boolean; expectation: Expectation | undefined };

const EMPTY_ROW: TransferDraft = { to: "", amount: "" };

/** The send flow: who and how much, one row per transfer, then a review, then sign. */
export function SendSheet(props: SendSheetProps) {
  const [rows, setRows] = useState<TransferDraft[]>([EMPTY_ROW]);
  const [pasting, setPasting] = useState(false);
  const [pasted, setPasted] = useState("");
  const [metadataText, setMetadataText] = useState("");
  const [priceText, setPriceText] = useState<string>();
  const { minPrice, maxPrice } = props.feeParams;
  const minimum = formatStrkValue(minPrice);
  const price = parseGasPrice(priceText ?? minimum, props.feeParams);
  const [step, setStep] = useState<Step>({ kind: "form", error: undefined, busy: false });
  const [pickedFault, setFault] = useState<FaultId>("none");
  const fault = props.checksOff ? pickedFault : "none";
  const rules = props.myAccount.policyState.inForce.transferTriplets;
  const [choice, setChoice] = useState<number>();
  // A rule asks no more owner keys than the wallet holds for the account.
  const signable = (row: Triplet) => row.ownerThreshold <= props.me.ownerKeys.length;
  const index = choice !== undefined && rules[choice] ? choice : Math.max(0, rules.findIndex(signable));
  const polledContext: FaultContext = {
    nonce: props.myAccount.nonce,
    balance: props.myAccount.balance,
    ...props.feeParams,
    hasPending: props.submission?.nonce === props.myAccount.nonce,
    guardianRequired: rules[index]?.guardianRequired === true,
    hasRecipient: rows.length > 0,
  };

  const setRow = (index: number, row: Partial<TransferDraft>) =>
    setRows((previous) => previous.map((each, at) => (at === index ? { ...each, ...row } : each)));
  const typedTotal = rows.reduce((sum, row) => {
    const parsed = parseAmountInput(row.amount);
    return "amount" in parsed ? sum + BigInt(parsed.amount) : sum;
  }, 0n);

  function usePasted() {
    const parsed = parseTransferLines(pasted);
    if ("error" in parsed) {
      setStep({ kind: "form", error: parsed.error, busy: false });
      return;
    }
    setRows(parsed.rows);
    setPasting(false);
    setStep({ kind: "form", error: undefined, busy: false });
  }

  async function review() {
    const fail = (error: string) => setStep({ kind: "form", error, busy: false });
    if ("error" in price) return;
    // Each row on its own first, so the message names the row.
    const checked: { input: ReturnType<typeof parseRecipient>; amount: string }[] = [];
    for (const [index, row] of rows.entries()) {
      const prefix = rows.length > 1 ? `Transfer ${index + 1}: ` : "";
      const amount = parseAmountInput(row.amount, props.checksOff);
      if ("error" in amount) return fail(prefix + describeAmountInputError(amount.error));
      const input = parseRecipient(row.to, props.hasDemoAccounts);
      if (input.kind === "invalid") return fail(prefix + input.reason);
      checked.push({ input, amount: amount.amount });
    }
    const metadataInput = parseMetadataInput(metadataText);
    if (metadataInput.kind === "invalid") return fail(metadataInput.reason);
    setStep({ kind: "form", error: undefined, busy: true });
    const warnings: string[] = [];
    try {
      const byAddress = new Map<string, ReviewedTransfer>();
      for (const [index, { input, amount }] of checked.entries()) {
        let recipient: string;
        let label: string;
        if (input.kind === "index") {
          const key = await props.signer.loadKey(fundedKeyRef(props.chainId, input.index));
          recipient = key.address;
          label = `Account ${input.index}`;
        } else if (input.kind === "address") {
          recipient = input.address;
          label = shortAddress(recipient);
        } else {
          // Checked above, row by row.
          throw new Error(input.reason);
        }
        if (recipient === props.me.address) {
          const text = `${rows.length > 1 ? `Transfer ${index + 1}: ` : ""}That is this account.`;
          if (!props.checksOff) return fail(text);
          warnings.push(text);
        }
        const previous = byAddress.get(recipient);
        const combined = BigInt(previous?.amount ?? "0") + BigInt(amount);
        if (combined > MAX_AMOUNT) return fail("The combined amount for a recipient is too large.");
        byAddress.set(recipient, { recipient, label: previous?.label ?? label, amount: combined.toString() });
      }
      // Fixed-width lowercase hex sorts in address byte order.
      const recipients = [...byAddress.keys()].sort();
      const transfers = recipients.map((address) => byAddress.get(address)!);
      // The sender read now, not at the last poll: a transfer that landed since would leave the
      // polled nonce behind, and the same transfer signed at it again is the one already sent.
      const guardian = props.me.guardian;
      const accounts = await props.api.accounts([props.me.address, ...recipients], undefined, props.me.address);
      const read = (address: string): AccountState => accountIn(accounts, address);
      const mine = read(props.me.address);
      if (recipients.some((address) => read(address).headHash !== mine.headHash)) {
        return fail("The head changed. Review again.");
      }
      const hasPending = props.submission?.nonce === mine.nonce;
      const pendingError = pendingStop(hasPending, props.checksOff || props.submission?.status !== undefined, warnings);
      if (pendingError !== undefined) return fail(pendingError);
      if (transfersBlocked(mine.policyState)) {
        const text =
          "A policy change of this account that cancels transfers waits and is not due: the node refuses its transfers until it is.";
        if (!props.checksOff) return fail(text);
        warnings.push(text);
      }
      if (mine.policyState.inForce.guardian !== (guardian?.address ?? null)) {
        return fail("The guardian in force differs from this wallet’s signing keys. Refresh the account.");
      }
      const row = mine.policyState.inForce.transferTriplets[index];
      // A single rule has no choice to invalidate. Always price that one from the fresh read.
      if (!row || ((rules.length > 1 || mine.policyState.inForce.transferTriplets.length > 1)
        && (!rules[index] || !sameRule(row, rules[index])))) {
        return fail("The transfer rule changed. Check the current rules and try again.");
      }
      const signingMode: SigningMode = !row.guardianRequired || fault === "withoutGuardian"
        ? "owner" : row.ownerThreshold === 0 ? "guardian" : "both";
      const newRecipients = recipients.filter((address) => !read(address).exists);
      const createdRecords = newRecipients.length;
      const built: TransferRequest = {
        chainId: props.chainId,
        ...(props.checksOff && transfers.some((transfer) => transfer.amount === "0") ? { allowZeroAmounts: true } : {}),
        ...(byAddress.has(props.me.address) ? { allowSelfTransfer: true } : {}),
        nonce: mine.nonce,
        price: price.amount,
        transfers: transfers.map((transfer) => ({ recipient: transfer.recipient, amount: transfer.amount })),
        ...(metadataInput.kind === "metadata" ? { metadata: metadataInput.metadata } : {}),
      };
      const context: AnswerContext = {
        nonce: mine.nonce,
        balance: mine.balance,
        ...props.feeParams,
        hasPending,
        guardianRequired: row.guardianRequired,
        hasRecipient: transfers.length > 0,
        transfersBlocked: transfersBlocked(mine.policyState),
        delayedFeeLeft: delayedFeeLeft(mine),
      };
      const unavailable = faultUnavailable(fault, context);
      if (unavailable !== undefined) return fail(unavailable);
      const request = applyFault(fault, built, context);
      // An active alert of a watchtower the account follows makes its transfers wait, whatever
      // its transfer delay: the signer prices them so. Otherwise the signer reads whether they
      // wait from the policy in force.
      const alertStepSeconds = mine.watcherDelayLevel ? DELAY_SECONDS[mine.watcherDelayLevel] : undefined;
      const payment = paymentAction(request, signingMode, index);
      const action = signingMode === "guardian" ? { ...payment, sender: props.me.address } : withSender(props.me, payment);
      const plan = await prepareSigning(props, mine, action, {
        newRecipients,
        ...(alertStepSeconds === undefined ? {} : { waits: true }),
      });
      const preview = await plan.preview();

      // The review shows the transfers as signed, the fault's amount included.
      const reviewed = transfers.map((transfer, index) => ({
        ...transfer,
        amount: request.transfers[index]?.amount ?? transfer.amount,
      }));
      setStep({
        kind: "review",
        review: {
          transfers: reviewed,
          total: totalOf(reviewed.map((transfer) => transfer.amount)).toString(),
          createdRecords,
          combined: transfers.length < checked.length,
          request,
          signingMode,
          plan,
          rule: rules.length > 1 ? describeRule(row) : undefined,
          transferDelaySeconds: DELAY_SECONDS[row.delayLevel],
          alertStepSeconds,
          delayedFeeLeft: context.delayedFeeLeft,
          preview,
          fault,
          predict: props.checksOff
            ? (preview) => expectAnswer(fault, request, context, preview)
            : undefined,
          warnings,
        },
      });
    } catch (error) {
      fail(errorText(error));
    }
  }

  async function confirm(review: Review, approval?: string) {
    if (review.preview.signersPending) return;
    setStep({ kind: "signing", review });
    try {
      const signed = await review.plan.sign(approval);
      const expectation = await heldExpectation(props.api, review, signed.hash);
      // Internal errors and missing replies both leave the submission unconfirmed.
      // Stamped before the request: a block can land, and the poll see it, while it is under way.
      const sentAt = Date.now();
      const answer = await props.api.submitSigned(tamperRaw(review.fault, signed.raw), signed.hash);
      const sent: SentTransaction = {
        kind: "transfer",
        hash: signed.hash,
        fromLabel: props.me.label,
        from: props.me.address,
        nonce: review.request.nonce,
        transfers: review.transfers.map((transfer) => ({ to: transfer.recipient, amount: transfer.amount })),
        amount: review.total,
        gas: review.preview.gas,
        maxFee: review.preview.maxFee,
        sentAt,
        signingMs: Math.round(signed.signingMs),
        answer,
        status: undefined,
        fault: review.fault === "none" ? undefined : FAULTS.find((each) => each.id === review.fault)?.label,
        ...(review.preview.waits ? { waits: true } : {}),
        ...(review.signingMode === "both" ? { coSignedBy: review.plan.guardian?.label } : {}),
      };
      props.onSent(sent);
      setStep({ kind: "done", sent, guardianOnly: review.signingMode === "guardian", expectation });
    } catch (error) {
      setStep({ kind: "form", error: errorText(error), busy: false });
    }
  }

  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="send-title">
      <div className="sheet">
        {step.kind === "form" && (
          <>
            <h2 id="send-title">Send</h2>
            <div className="step">Step 1 of 2</div>
            {polledContext.hasPending && (
              <p className="note">
                {PENDING_WARNING}
                {props.checksOff && " The checks are off: you can send anyway."}
              </p>
            )}
            {rules.length > 1 && <div className="field">
              <label htmlFor="transfer-rule">Transfer rule</label>
              <select id="transfer-rule" disabled={step.busy} value={index} onChange={e => setChoice(Number(e.target.value))}>
                {rules.map((row, i) => <option key={i} value={i} disabled={!signable(row)}>
                  {i + 1} · {describeRule(row)}
                </option>)}
              </select>
            </div>}
            {pasting ? (
              <div className="field">
                <label htmlFor="send-paste">Transfers, one per line</label>
                <textarea
                  id="send-paste"
                  className="paste"
                  rows={6}
                  value={pasted}
                  onChange={(event) => setPasted(event.target.value)}
                  placeholder={"0xa123…4567, 0.0000000001\n0x0f94…92d3, 0.0000000002"}
                  spellCheck={false}
                />
                <span className="hint">
                  A full address, then an amount in STRK. Up to {MAX_TRANSFERS} lines.
                </span>
              </div>
            ) : rows.length === 0 ? (
              <p className="note">No recipients. Inclusion advances the nonce and charges the fee.</p>
            ) : (
              rows.map((row, index) => (
                <div key={index} className="transfer-row">
                  <div className="field">
                    {index === 0 && <label htmlFor="send-to-0">To</label>}
                    <input
                      id={`send-to-${index}`}
                      aria-label={index === 0 ? undefined : `To, transfer ${index + 1}`}
                      value={row.to}
                      onChange={(event) => setRow(index, { to: event.target.value })}
                      placeholder="0x and 64 hex digits"
                      autoComplete="off"
                      spellCheck={false}
                    />
                  </div>
                  <div className="field">
                    {index === 0 && <label htmlFor="send-amount-0">Amount (STRK)</label>}
                    <input
                      id={`send-amount-${index}`}
                      aria-label={index === 0 ? undefined : `Amount (STRK), transfer ${index + 1}`}
                      value={row.amount}
                      onChange={(event) => setRow(index, { amount: event.target.value })}
                      placeholder="0.0000000001"
                      inputMode="decimal"
                      autoComplete="off"
                    />
                  </div>
                  <button
                    type="button"
                    className="icon-btn"
                    aria-label={`Remove transfer ${index + 1}`}
                    onClick={() => {
                      setRows((previous) => previous.filter((_, at) => at !== index));
                      setStep({ kind: "form", error: undefined, busy: false });
                    }}
                    disabled={step.busy}
                  >
                    <Icon name="x" size={14} />
                  </button>
                </div>
              ))
            )}
            <div className="transfer-tools">
              {pasting ? (
                <>
                  <button type="button" className="btn" onClick={usePasted}>
                    Use these
                  </button>
                  <button type="button" className="btn link" onClick={() => setPasting(false)}>
                    Back to the rows
                  </button>
                </>
              ) : (
                <>
                  <button
                    type="button"
                    className="btn"
                    disabled={rows.length >= MAX_TRANSFERS}
                    onClick={() => setRows((previous) => [...previous, EMPTY_ROW])}
                  >
                    <Icon name="plus" size={14} />
                    Add recipient
                  </button>
                  <button
                    type="button"
                    className="btn link"
                    onClick={() => {
                      setPasted(rows.filter((row) => row.to !== "" || row.amount !== "").map((row) => `${row.to}, ${row.amount}`).join("\n"));
                      setPasting(true);
                    }}
                  >
                    Paste a list
                  </button>
                </>
              )}
            </div>
            <span className="hint small">
              {rows.length > 1 ? `${rows.length} transfers, ${formatAmount(typedTotal)} in all. ` : ""}
              Available: {formatAmount(props.myAccount.balance)}. One transaction holds up to{" "}
              {MAX_TRANSFERS} transfers.
            </span>
            {!pasting && (
              <div className="field">
                <div className="price-label">
                  <label htmlFor="send-price">Price per gas (STRK)</label>
                  {priceText !== undefined && priceText !== minimum && (
                    <button type="button" className="btn link small" disabled={step.busy} onClick={() => setPriceText(undefined)}>
                      Use minimum
                    </button>
                  )}
                </div>
                <input
                  id="send-price"
                  value={priceText ?? minimum}
                  onChange={(event) => setPriceText(event.target.value)}
                  inputMode="decimal"
                  autoComplete="off"
                  aria-invalid={"error" in price}
                  aria-describedby="send-price-range"
                  disabled={step.busy}
                />
                <span className="hint" id="send-price-range">
                  Network range {minimum} to {formatAmount(maxPrice)}.
                  {"error" in price && <span className="error" role="alert"> {price.error}</span>}
                </span>
              </div>
            )}
            {!pasting && (
              <div className="field">
                <label htmlFor="send-metadata">Metadata, optional</label>
                <input
                  id="send-metadata"
                  value={metadataText}
                  onChange={(event) => setMetadataText(event.target.value)}
                  placeholder="0x and 64 hex digits"
                  autoComplete="off"
                  spellCheck={false}
                />
                <span className="hint small">
                  32 bytes no rule of the node reads. Signed, and public in the chain.
                </span>
              </div>
            )}
            {props.checksOff && !pasting && (
              <FaultPicker
                faults={FAULTS}
                fault={pickedFault}
                unavailable={(id) => faultUnavailable(id, polledContext)}
                onChange={setFault}
              />
            )}
            {step.error !== undefined && <p className="error">{step.error}</p>}
            <div className="sheet-actions">
              <button className="btn" onClick={props.onClose}>
                Cancel
              </button>
              <button
                className="btn primary big"
                onClick={review}
                disabled={step.busy || pasting || "error" in price ||
                  (polledContext.hasPending && props.submission?.status === undefined && !props.checksOff)}
              >
                {step.busy ? "Checking…" : "Review"}
              </button>
            </div>
          </>
        )}

        {(step.kind === "review" || step.kind === "signing") && (
          <ReviewStep
            review={step.review}
            signing={step.kind === "signing"}
            scheme={step.review.signingMode === "guardian" ? "guardian key" : props.scheme}
            onBack={() => setStep({ kind: "form", error: undefined, busy: false })}
            onPreview={(preview) => setStep({ kind: "review", review: { ...step.review, preview } })}
            onConfirm={(approval) => confirm(step.review, approval)}
          />
        )}

        {step.kind === "done" && (
          <>
            <h2 id="send-title">{step.sent.answer.kind === "refused" ? "Not sent" : "Sent"}</h2>
            <div className="step">
              Signed in {(step.sent.signingMs / 1000).toFixed(2)} s with {step.guardianOnly ? "guardian key" : props.scheme}
            </div>
            {step.sent.answer.kind === "accepted" && (
              <p>
                {describeSent(step.sent)}.
                {step.sent.answer.where !== "included" && " Activity shows it until a block includes it."}
              </p>
            )}
            {step.sent.answer.kind === "unconfirmed" && (
              <p className="note">
                Submission is unconfirmed ({step.sent.answer.reason}). The wallet checks its status, and Activity
                shows whether it lands.
              </p>
            )}
            {step.sent.answer.kind === "refused" && (
              <p className="error">The node refused it: {step.sent.answer.reason}</p>
            )}
            {step.expectation !== undefined && (
              <NodeAnswer expectation={step.expectation} answer={step.sent.answer} fault={step.sent.fault} />
            )}
            <CopyFull explore="tx" value={step.sent.hash} what="transaction hash" />
            <div className="sheet-actions">
              <button className="btn primary big" onClick={props.onClose}>
                Done
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}

function parseGasPrice(text: string, { minPrice, maxPrice }: FeeParams): { amount: string } | { error: string } {
  const parsed = parseAmountInput(text, true);
  if ("error" in parsed) return { error: describeAmountInputError(parsed.error) };
  const price = BigInt(parsed.amount);
  if (price < BigInt(minPrice) || price > BigInt(maxPrice)) {
    return { error: "Choose a price within the network range." };
  }
  return parsed;
}

/**
 * The review's expectation once `hash` is known: an included body is the same transaction. Read
 * only with the checks off; a failed read leaves the expectation as it was.
 */
async function heldExpectation(api: NodeApi, review: Review, hash: string): Promise<Expectation | undefined> {
  if (review.preview.signersPending) return undefined;
  const expectation = review.predict?.(review.preview);
  if (expectation === undefined) return undefined;
  const status = (await api.statuses([hash]).catch(() => new Map<string, TxStatus>())).get(hash);
  return status?.kind === "included" ? expectIncluded(review.fault, expectation) : expectation;
}

function ReviewStep(props: {
  review: Review;
  signing: boolean;
  scheme: string;
  onBack: () => void;
  onPreview: (preview: TransferPreview) => void;
  onConfirm: (approval?: string) => void;
}) {
  const { review } = props;
  const preview = review.preview;
  const covered = preview.balanceAfter !== null;
  const overFeeCap = !preview.signersPending && isOverFeeCap(preview, review.delayedFeeLeft);
  const unchecked = review.predict !== undefined;
  const many = review.transfers.length > 1;
  const first = review.transfers[0];
  return (
    <>
      <h2 id="send-title">Review</h2>
      <div className="step">Step 2 of 2</div>
      <div className="big-amount">{formatAmount(review.total)}</div>
      {!first ? (
        <p>No recipients. Inclusion uses nonce {review.request.nonce} and charges the fee.</p>
      ) : many ? (
        <ul className="review-transfers">
          {review.transfers.map((transfer, index) => (
            <li key={`${transfer.recipient}-${index}`}>
              {transfer.label !== shortAddress(transfer.recipient) && <span>{transfer.label}</span>}
              <CopyChip explore="account" value={transfer.recipient} what={`recipient ${index + 1} address`} />
              <span className="spacer" />
              <span className="num">{formatAmount(transfer.amount)}</span>
            </li>
          ))}
        </ul>
      ) : (
        <p>
          To {first.label !== shortAddress(first.recipient) && first.label}{" "}
          <CopyChip explore="account" value={first.recipient} what="recipient address" />
        </p>
      )}
      {review.combined && <p className="note">Amounts for repeated recipients have been combined.</p>}
      {review.rule && <p>Transfer rule · {review.rule}</p>}
      <p className="note">{timingText(review, many)}</p>
      <dl className="facts">
        <dt>Price per gas</dt>
        <dd>{formatAmount(review.request.price)}</dd>
        <FeeEstimate preview={preview} />
        {!preview.signersPending && (
          <>
            <dt>Maximum fee</dt>
            <dd>{formatAmount(preview.maxFee)}</dd>
            <dt className="small">Gas</dt>
            <dd className="small">
              {formatCount(preview.gas)}
              {review.createdRecords > 0 &&
                `, ${formatCount(preview.newAccountGas)} of it for ${review.createdRecords === 1 ? "a new account" : review.createdRecords + " new accounts"}`}
            </dd>
            <dt>{preview.waits ? "Balance after fee" : "Balance after"}</dt>
            <dd>{covered ? formatAmount(preview.balanceAfter ?? "0") : "Not enough"}</dd>
            {preview.waits && (
              <>
                <dt>Left under delayed fee cap</dt>
                <dd>{overFeeCap ? "Not enough" : formatAmount(review.delayedFeeLeft - BigInt(preview.estimatedFee))}</dd>
              </>
            )}
          </>
        )}
        {review.request.metadata !== undefined && (
          <>
            <dt className="small">Metadata</dt>
            <dd className="small mono">{review.request.metadata}</dd>
          </>
        )}
      </dl>
      {!preview.signersPending && !covered && (
        <p className={unchecked ? "note warn" : "error"}>
          {preview.waits
            ? `The balance does not cover an estimated fee of ${formatAmount(preview.estimatedFee)}.`
            : `The balance does not cover ${formatAmount(preview.totalAmount)} plus an estimated fee of ${formatAmount(preview.estimatedFee)}.`}
        </p>
      )}
      {overFeeCap && (
        <p className={unchecked ? "note warn" : "error"}>
          The policy’s delayed fee cap leaves {formatAmount(review.delayedFeeLeft)} for the fees of transfers that wait.
          Each release frees the fee its transfer paid. A policy change can cancel waiting transfers and can raise the cap.
        </p>
      )}
      {!preview.signersPending && preview.waits && !overFeeCap && preview.balanceAfter !== null && BigInt(preview.balanceAfter) < BigInt(preview.totalAmount) && (
        <p className="note warn">You can send now. Fund the account before release or the payment will fail.</p>
      )}
      {review.warnings.map((warning) => (
        <p key={warning} className="note warn">
          {warning}
        </p>
      ))}
      {review.predict !== undefined && (
        <dl className="facts unchecked">
          <dt>Fault</dt>
          <dd>{FAULTS.find((fault) => fault.id === review.fault)?.label}</dd>
          <dt>Nonce</dt>
          <dd className="num">
            {review.request.nonce}
          </dd>
          <dt>Expected</dt>
          <dd>{preview.signersPending ? "Awaiting approval" : review.predict(preview).text}</dd>
        </dl>
      )}
      <SigningActions
        plan={review.plan} onPreview={props.onPreview} signing={props.signing} unchecked={unchecked}
        disabled={!preview.signersPending && (!covered || overFeeCap) && !unchecked}
        scheme={props.scheme} onBack={props.onBack} onConfirm={props.onConfirm}
      />
    </>
  );
}

/** When the transfers are paid: in the next block, or after the account's transfer delay. */
function timingText(review: Review, many: boolean): string {
  const subject = many ? "These transfers" : "This transfer";
  if (!review.preview.waits) {
    if (review.transfers.length === 0) return "There is no transfer delay.";
    return `${subject} ${many ? "are" : "is"} paid in the next block, in one transaction: this account has no transfer delay.`;
  }
  // The alert names the wait only when its step is longer than the transfer delay.
  const delay =
    review.alertStepSeconds !== undefined && review.alertStepSeconds > (review.transferDelaySeconds ?? 0)
      ? `at least ${formatDuration(review.alertStepSeconds)}: a watchtower this account follows raised an alert`
      : review.transferDelaySeconds === undefined
        ? "its transfer delay"
        : `its transfer delay, ${formatDuration(review.transferDelaySeconds)}`;
  if (review.transfers.length === 0) return `The transfer still waits out ${delay}. Release costs nothing extra.`;
  return `${subject} wait${many ? "" : "s"} out ${delay}. You pay the fee now. The account must cover the payment at release. A policy change before then cancels ${many ? "them" : "it"}.`;
}

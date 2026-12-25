"use client";

import { CopyFull } from "./Copy";
import { errorText } from "@/lib/errorText";
import { useState } from "react";

import { type ActiveAccount, withSender } from "@/lib/accounts";
import { type GuardianWallet, type SigningPlan, prepareSigning } from "@/lib/guardian";
import { formatAmount, formatCount } from "@/lib/amounts";
import {
  ALERT_FAULTS,
  type AlertContext,
  type AlertDraft,
  type AlertFaultId,
  ALERT_LEVELS,
  alertFaultUnavailable,
  applyAlertFault,
  brokenAlertRule,
  expectAlertAnswer,
  loweringAllowedAt,
  levelText,
} from "@/lib/alerts";
import { type Expectation, pendingStop, tamperRaw } from "@/lib/faults";
import { type AccountState, type FeeParams, type NodeApi } from "@/lib/nodeApi";
import { type SentTransaction, describeSent, utcTime } from "@/lib/sentLog";
import type { ActionPreview, ActionRequest } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { FaultPicker } from "./FaultPicker";
import { NodeAnswer } from "./NodeAnswer";

interface AlertSheetProps {
  guardians?: GuardianWallet | undefined;
  api: NodeApi;
  signer: SignerClient;
  chainId: string;
  scheme: string;
  feeParams: FeeParams;
  timestamp: number;
  /** The watchtower that raises the alert. */
  me: ActiveAccount;
  /** The account as last read. */
  myAccount: AccountState;
  /** A submission from this wallet still awaiting inclusion for this account. */
  submission?: Pick<SentTransaction, "nonce" | "status"> | undefined;
  /** Whether the wallet's checks are off: it then sends what it would stop, with a fault if one is picked. */
  checksOff: boolean;
  onClose: () => void;
  onSent: (sent: SentTransaction) => void;
}

interface Review {
  draft: AlertDraft;
  /** The request the review previewed, at the price it showed: Confirm signs this one. */
  request: ActionRequest;
  /**
   * The keys the request was built for, which Confirm signs with: the account's keys may change
   * before Confirm, as when a recovery comes into force, and the request names its sender for it.
   */
  plan: SigningPlan;
  /** The scheme of the account's key, which the review and the sent line name. */
  signingScheme: string;
  preview: ActionPreview;
  fault: AlertFaultId;
  expectation: Expectation | undefined;
  warnings: string[];
}

type Step =
  | { kind: "form"; error: string | undefined; busy: boolean }
  | { kind: "review"; review: Review }
  | { kind: "signing"; review: Review }
  | { kind: "done"; sent: SentTransaction; expectation: Expectation | undefined; signingScheme: string };

/** Sets a watcher's level; then a review, then sign. */
export function AlertSheet(props: AlertSheetProps) {
  const active = props.myAccount.alert;
  const choices = (each: number) => brokenAlertRule(each, {
    threshold: props.myAccount.policyState.inForce.thresholdAsWatcher, alert: active, now: props.timestamp,
  });
  const [level, setLevel] = useState<number | undefined>(() =>
    ALERT_LEVELS.find((each) => each > (active?.level ?? 0)) ?? (choices(0) ? undefined : 0),
  );
  const [step, setStep] = useState<Step>({ kind: "form", error: undefined, busy: false });
  const [pickedFault, setFault] = useState<AlertFaultId>("none");
  const fault = props.checksOff ? pickedFault : "none";

  async function review() {
    if (level === undefined) return;
    const fail = (error: string) => setStep({ kind: "form", error, busy: false });
    setStep({ kind: "form", error: undefined, busy: true });
    const warnings: string[] = [];
    try {
      // Read now, not at the last poll: the nonce and the alert may have moved.
      const { timestamp: now, hash } = await props.api.head();
      const read = await props.api.account(props.me.address, hash);
      const hasPending = props.submission?.nonce === read.nonce;
      const pendingError = pendingStop(hasPending, props.checksOff || props.submission?.status !== undefined, warnings);
      if (pendingError !== undefined) return fail(pendingError);
      const context: AlertContext = { threshold: read.policyState.inForce.thresholdAsWatcher, alert: read.alert, now };
      const built: AlertDraft = { nonce: read.nonce, level };
      const broken = brokenAlertRule(built.level, context);
      if (broken !== undefined) {
        if (!props.checksOff) return fail(broken.text);
        warnings.push(broken.text);
      }
      const nowActive = read.alert;
      const unavailable = alertFaultUnavailable(fault, read.nonce, nowActive);
      if (unavailable !== undefined) return fail(unavailable);
      const draft = applyAlertFault(fault, built, read.nonce, nowActive);
      const request = withSender(props.me, actionOf(draft, props.chainId, props.feeParams.minPrice));
      const plan = await prepareSigning(props, read, request);
      const preview = await plan.preview();
      if (preview.signersPending) return fail("The signing keys are unavailable.");
      setStep({
        kind: "review",
        review: {
          draft,
          request,
          plan,
          signingScheme: props.scheme,
          preview,
          fault,
          expectation: props.checksOff
            ? expectAlertAnswer(fault, draft, read.nonce, context, preview.balanceAfter !== null, hasPending)
            : undefined,
          warnings,
        },
      });
    } catch (error) {
      fail(errorText(error));
    }
  }

  async function confirm(review: Review) {
    setStep({ kind: "signing", review });
    try {
      const signed = await review.plan.sign();
      const sentAt = Date.now();
      const answer = await props.api.submitSigned(tamperRaw(review.fault, signed.raw), signed.hash);
      const sent: SentTransaction = {
        kind: "alert",
        hash: signed.hash,
        fromLabel: props.me.label,
        from: props.me.address,
        nonce: review.draft.nonce,
        transfers: [],
        amount: "0",
        gas: review.preview.gas,
        maxFee: review.preview.maxFee,
        sentAt,
        signingMs: Math.round(signed.signingMs),
        answer,
        status: undefined,
        alertLevel: review.draft.level,
        fault: review.fault === "none" ? undefined : ALERT_FAULTS.find((each) => each.id === review.fault)?.label,
      };
      props.onSent(sent);
      setStep({ kind: "done", sent, expectation: review.expectation, signingScheme: review.signingScheme });
    } catch (error) {
      setStep({ kind: "form", error: errorText(error), busy: false });
    }
  }

  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="alert-title">
      <div className="sheet">
        {step.kind === "form" && (
          <>
            <h2 id="alert-title">Alert</h2>
            <div className="step">Step 1 of 2</div>
            <p>
              Followers can use your alert to delay transfers and policy changes. The alert stays active
              until you lower or clear it.
            </p>
            <AlertNote alert={active} />
            <fieldset className="choice">
              <legend>Level</legend>
              {ALERT_LEVELS.map((each) => {
                const blocked = choices(each);
                return (
                  <label key={each}>
                    <input
                      type="radio"
                      name="alert-level"
                      checked={level === each}
                      disabled={blocked !== undefined && !props.checksOff}
                      onChange={() => setLevel(each)}
                    />
                    {levelText(each)}
                    {each === (active?.level ?? 0) ? " (current)" : ""}
                  </label>
                );
              })}
              <span className="hint small">You can raise an alert immediately. Lowering it requires waiting the current duration.</span>
            </fieldset>
            {props.checksOff && (
              <FaultPicker
                faults={ALERT_FAULTS}
                fault={pickedFault}
                unavailable={(id) => alertFaultUnavailable(id, props.myAccount.nonce, active)}
                onChange={setFault}
              />
            )}
            {step.error !== undefined && <p className="error">{step.error}</p>}
            <div className="sheet-actions">
              <button className="btn" onClick={props.onClose}>
                Cancel
              </button>
              <button className="btn primary big" onClick={review} disabled={step.busy || level === undefined}>
                {step.busy ? "Checking…" : "Review"}
              </button>
            </div>
          </>
        )}

        {(step.kind === "review" || step.kind === "signing") && (
          <ReviewStep
            review={step.review}
            signing={step.kind === "signing"}
            scheme={step.review.signingScheme}
            onBack={() => setStep({ kind: "form", error: undefined, busy: false })}
            onConfirm={() => confirm(step.review)}
          />
        )}

        {step.kind === "done" && (
          <>
            <h2 id="alert-title">{step.sent.answer.kind === "refused" ? "Not sent" : "Sent"}</h2>
            <div className="step">
              Signed in {(step.sent.signingMs / 1000).toFixed(2)} s with {step.signingScheme}
            </div>
            {step.sent.answer.kind === "accepted" && <p>{describeSent(step.sent)}. Activity shows it.</p>}
            {step.sent.answer.kind === "unconfirmed" && (
              <p className="note">
                Submission is unconfirmed ({step.sent.answer.reason}). The wallet asks for its status, and Activity
                shows whether it lands.
              </p>
            )}
            {step.sent.answer.kind === "refused" && <p className="error">The node refused it: {step.sent.answer.reason}</p>}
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

export function AlertNote({ alert }: { alert: AccountState["alert"] }) {
  if (!alert) return <p className="note">No active alert.</p>;
  return (
    <p className="note warn">
      {levelText(alert.level)} active since {utcTime(alert.levelSetAt)}. You can lower or clear it
      from {utcTime(loweringAllowedAt(alert))}.
    </p>
  );
}

function ReviewStep(props: {
  review: Review;
  signing: boolean;
  scheme: string;
  onBack: () => void;
  onConfirm: () => void;
}) {
  const { review } = props;
  const preview = review.preview;
  const covered = preview.balanceAfter !== null;
  const unchecked = review.expectation !== undefined;
  return (
    <>
      <h2 id="alert-title">Review</h2>
      <div className="step">Step 2 of 2</div>
      <ul className="review-transfers">
        <li>{review.draft.level === 0 ? "Clear alert" : "Set alert to " + levelText(review.draft.level)}</li>
      </ul>
      {review.draft.level !== 0 && <p className="note">The minimum duration starts in the inclusion block.</p>}
      <dl className="facts">
        <dt>Price per gas</dt>
        <dd>{formatAmount(review.request.price)}</dd>
        <dt>Estimated fee</dt>
        <dd>{formatAmount(preview.estimatedFee)}</dd>
        <dt>Maximum fee</dt>
        <dd>{formatAmount(preview.maxFee)}</dd>
        <dt className="small">Gas</dt>
        <dd className="small">{formatCount(preview.gas)}</dd>
        <dt>Balance after</dt>
        <dd>{covered ? formatAmount(preview.balanceAfter ?? "0") : "Not enough"}</dd>
      </dl>
      {!covered && (
        <p className={unchecked ? "note warn" : "error"}>The balance does not cover a fee of {formatAmount(preview.estimatedFee)}.</p>
      )}
      {review.warnings.map((warning) => (
        <p key={warning} className="note warn">
          {warning}
        </p>
      ))}
      {review.expectation !== undefined && (
        <dl className="facts unchecked">
          <dt>Fault</dt>
          <dd>{ALERT_FAULTS.find((fault) => fault.id === review.fault)?.label}</dd>
          <dt>Nonce, level</dt>
          <dd className="num">
            {review.draft.nonce} · {review.draft.level}
          </dd>
          <dt>Expected</dt>
          <dd>{review.expectation.text}</dd>
        </dl>
      )}
      <div className="sheet-actions">
        <button className="btn" onClick={props.onBack} disabled={props.signing}>
          Back
        </button>
        <button
          className={unchecked ? "btn warn big" : "btn primary big"}
          onClick={props.onConfirm}
          disabled={props.signing || (!covered && !unchecked)}
        >
          {props.signing ? `Signing with ${props.scheme}…` : unchecked ? "Send unchecked" : "Confirm"}
        </button>
      </div>
    </>
  );
}

function actionOf(draft: AlertDraft, chainId: string, price: string): ActionRequest {
  return {
    chainId,
    nonce: draft.nonce,
    price,
    signingMode: "owner",
    action: { kind: "alert", level: draft.level },
  };
}


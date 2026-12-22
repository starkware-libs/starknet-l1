"use client";

import { CopyFull } from "./Copy";
import { type GuardianWallet, type SigningPlan, prepareSigning } from "@/lib/guardian";
import { FeeEstimate, SigningActions } from "./GuardianSigning";

import { useState } from "react";

import { type ActiveAccount, type ReplacementKey, submitKeepingKeys } from "@/lib/accounts";
import { formatAmount, formatCount } from "@/lib/amounts";
import { describeRule, sameRule } from "@/lib/policyChange";
import { DELAY_SECONDS, formatDuration } from "@/lib/duration";
import { errorText } from "@/lib/errorText";
import { type Expectation, pendingStop } from "@/lib/faults";
import { type AccountState, type FeeParams, type NodeApi, withOwnerKey } from "@/lib/nodeApi";
import {
  makeNewKeys,
  type NewKey,
  newKeysLine,
  type RecoveryContext,
  brokenRecoveryRule,
  expectRecoveryAnswer,
  withNewKeys,
  recoveryRowIndex,
  isRecoveryRow,
  theNewKeys,
} from "@/lib/recovery";
import { type SentTransaction, describeSent, utcTime } from "@/lib/sentLog";
import type { ActionPreview, ReviewPreview, ActionRequest } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { NodeAnswer } from "./NodeAnswer";
import { KeySchemes } from "./SchemeSelect";

interface RecoverSheetProps {
  guardians?: GuardianWallet | undefined;
  api: NodeApi;
  signer: SignerClient;
  networkId: number;
  /** The recovered account's scheme, which the new keys are of unless another is picked. */
  scheme: string;
  /** The schemes the network accepts, which the new keys may be of. */
  schemes: string[];
  feeParams: FeeParams;
  /** The account recovered: its guardian signs. */
  me: ActiveAccount;
  /** The account as last read. */
  myAccount: AccountState;
  /** A submission from this wallet still awaiting inclusion for this account. */
  submission?: Pick<SentTransaction, "nonce" | "status"> | undefined;
  /** Whether the wallet's checks are off: it then sends a recovery the node must refuse. */
  checksOff: boolean;
  onClose: () => void;
  onSent: (sent: SentTransaction) => void;
  /**
   * Keep the key before sharing an external request or submitting a local recovery.
   * Either can install the key after the user closes this tab.
   */
  onKeepReplacementKey: (key: ReplacementKey) => void;
  /**
   * Mark the key refused only when this wallet is the sole submitter. A guardian can
   * independently submit a shared recovery, even after this wallet's attempt failed.
   */
  onDropReplacementKey: (key: ReplacementKey) => void;
}

interface Review {
  plan: SigningPlan;
  /** The request reviewed, which Confirm signs. */
  request: ActionRequest;
  /**
   * The primary and optional backup keys which the wallet keeps before it shares the
   * request or submits the recovery.
   */
  newKeys: NewKey[];
  numNewKeys: number;
  /** The line the review and the sent log show for the new keys. */
  keysLine: string;
  rule: string;
  /** How long it waits, in seconds, under the policy in force. */
  delaySeconds: number;
  /** The head's timestamp when it was reviewed: the earliest its block can be stamped. */
  now: number;
  preview: ReviewPreview;
  predict: ((preview: ActionPreview) => Expectation) | undefined;
  warnings: string[];
  /** Whether it replaces a change that waits. */
  replaces: boolean;
}

type Step =
  | { kind: "form"; error: string | undefined; busy: boolean }
  | { kind: "review"; review: Review }
  | { kind: "signing"; review: Review }
  | {
      kind: "done";
      sent: SentTransaction;
      external: boolean;
      expectation: Expectation | undefined;
      /** How many keys the recovery made in this browser. */
      numNewKeys: number;
    };

/** The guardian alone replaces the account's keys with as many keys made in this browser. */
export function RecoverSheet(props: RecoverSheetProps) {
  const [step, setStep] = useState<Step>({ kind: "form", error: undefined, busy: false });
  const [choice, setChoice] = useState({ primary: props.scheme, backup: "" });
  const guardian = props.me.guardian;
  const policy = withOwnerKey(props.myAccount.policyState.inForce, props.me.keySlot);
  const [chosen, setChosen] = useState<number>();
  const recoveryRules = policy.changePolicyTriplets.map((row, i) => ({ row, i })).filter(({ row }) => isRecoveryRow(row));
  const index = recoveryRules.find(({ i }) => i === chosen)?.i ?? recoveryRowIndex(policy);
  // The keys in force as last read: Review reads them again and makes a new key for each.
  const numKeys = policy.keys.length;

  async function review() {
    const fail = (error: string) => setStep({ kind: "form", error, busy: false });
    setStep({ kind: "form", error: undefined, busy: true });
    const warnings: string[] = [];
    try {
      if (!guardian) return fail("This wallet cannot sign as this account's guardian.");
      // Read now, not at the last poll: the nonce and the policy may have moved.
      const { timestamp: now, hash } = await props.api.head();
      const mine = await props.api.account(props.me.address, hash);
      const current = withOwnerKey(mine.policyState.inForce, props.me.keySlot);
      if (current.guardian !== guardian.address) {
        return fail("The guardian in force differs from this wallet's signing keys. Refresh the account.");
      }
      const hasPending = props.submission?.nonce === mine.nonce;
      const pendingError = pendingStop(hasPending, props.checksOff || props.submission?.status !== undefined, warnings);
      if (pendingError !== undefined) return fail(pendingError);
      // With no recovery rule, a recovery with the checks off signs for the first change rule,
      // which needs the owner: the node refuses the guardian alone there.
      const chosenRule = index === undefined ? undefined : current.changePolicyTriplets[index];
      if (index !== undefined && (!chosenRule || !sameRule(chosenRule, policy.changePolicyTriplets[index]!))) {
        return fail("The recovery rule changed. Check the current rules and try again.");
      }
      const tripletIndex = index ?? recoveryRowIndex(current) ?? 0;
      const context: RecoveryContext = {
        policy: current, nonce: mine.nonce, pending: mine.policyState.pendingChange, now, params: props.feeParams,
      };
      const broken = brokenRecoveryRule(tripletIndex, props.feeParams.minPrice, context);
      if (broken !== undefined) {
        if (!props.checksOff) return fail(broken.text);
        warnings.push(broken.text);
      }
      // A new key for each of the account's keys: every threshold of a policy is at most its number
      // of keys, so the recovered policy keeps the account's rules and thresholds as they are.
      const { newKeys, logicalKeys } = await makeNewKeys(props.signer, choice.primary, current.keys.length, choice.backup);
      const request: ActionRequest = {
        network: props.networkId,
        nonce: mine.nonce,
        price: props.feeParams.minPrice,
        signingMode: "guardian",
        sender: props.me.address,
        action: { kind: "changePolicy", tripletIndex, proposedPolicy: withNewKeys(current, logicalKeys, true) },
      };
      const plan = await prepareSigning(props, mine, request);
      // A guardian-only reply is itself executable. Keep its keys before sharing the request,
      // even if the requester later closes the review or another wallet submits the reply.
      if (plan.external) {
        const { download } = plan.external;
        plan.external.download = () => {
          const createdAt = Date.now();
          for (const newKey of newKeys) props.onKeepReplacementKey({ address: props.me.address, ...newKey, createdAt });
          return download();
        };
      }
      const preview = await plan.preview();
      const row = current.changePolicyTriplets[tripletIndex];
      setStep({
        kind: "review",
        review: {
          plan,
          request,
          newKeys,
          numNewKeys: logicalKeys.length,
          keysLine: newKeysLine(choice.primary, logicalKeys.length, true, choice.backup),
          rule: row === undefined ? "none" : describeRule(row),
          delaySeconds: DELAY_SECONDS[row?.delay ?? 0]!,
          now,
          preview,
          predict: props.checksOff
            ? (preview) => expectRecoveryAnswer(tripletIndex, props.feeParams.minPrice, context, preview.balanceAfter !== null, hasPending)
            : undefined,
          warnings,
          replaces: mine.policyState.pendingChange !== undefined,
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
      const sentAt = Date.now();
      const keys = review.newKeys.map((newKey) => ({ address: props.me.address, ...newKey, createdAt: sentAt }));
      const submit = () => props.api.submitSigned(signed.raw, signed.hash);
      const answer = review.plan.external
        ? await submit()
        : await submitKeepingKeys(submit, keys, props.onKeepReplacementKey, props.onDropReplacementKey);
      const sent: SentTransaction = {
        kind: "change",
        hash: signed.hash,
        fromLabel: props.me.label,
        from: props.me.address,
        nonce: review.request.nonce,
        transfers: [],
        amount: "0",
        gas: review.preview.gas,
        maxFee: review.preview.maxFee,
        sentAt,
        signingMs: Math.round(signed.signingMs),
        answer,
        status: undefined,
        change: [`Recovery · signed by the guardian alone, ${review.plan.guardian?.label}`, review.keysLine],
      };
      props.onSent(sent);
      setStep({
        kind: "done", sent, external: !!review.plan.external,
        expectation: review.predict?.(review.preview), numNewKeys: review.numNewKeys,
      });
    } catch (error) {
      setStep({ kind: "form", error: errorText(error), busy: false });
    }
  }

  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="recover-title">
      <div className="sheet">
        {step.kind === "form" && (
          <>
            <h2 id="recover-title">Recover</h2>
            <div className="step">Step 1 of 2</div>
            <p>
              {numKeys === 1 ? (
                <>
                  The guardian, {guardian?.label ?? "none"}, signs alone a change that makes a new key, made in this
                  browser, the account&apos;s one key. Use it when the owner&apos;s key is lost.
                </>
              ) : (
                <>
                  The guardian, {guardian?.label ?? "none"}, signs alone a change that replaces the account&apos;s{" "}
                  {numKeys} keys with {numKeys} new keys, made in this browser, so that its rules keep their
                  thresholds. Use it when the owner&apos;s keys are lost.
                </>
              )}
            </p>
            {recoveryRules.length > 1 && (
              <div className="field">
                <label htmlFor="recovery-rule">Recovery rule</label>
                <select id="recovery-rule" disabled={step.busy} value={index} onChange={event => setChosen(Number(event.target.value))}>
                  {recoveryRules.map(({ row, i }) => <option key={i} value={i}>{i + 1} · {describeRule(row)}</option>)}
                </select>
              </div>
            )}
            {index === undefined ? (
              <p className="note warn">
                No change rule of this account lets the guardian sign alone. Policy adds one: the owner turns recovery on.
              </p>
            ) : (
              <p className="note">
                Recovery rule · {describeRule(policy.changePolicyTriplets[index]!)}. Once it is in force, the wallet signs
                for this account with {theNewKeys(numKeys)}.
              </p>
            )}
            <KeySchemes schemes={props.schemes} value={choice} onChange={setChoice} />
            {step.error !== undefined && <p className="error">{step.error}</p>}
            <div className="sheet-actions">
              <button className="btn" onClick={props.onClose}>
                Cancel
              </button>
              <button className="btn primary big" onClick={review} disabled={step.busy}>
                {step.busy ? "Checking…" : "Review"}
              </button>
            </div>
          </>
        )}

        {(step.kind === "review" || step.kind === "signing") && (
          <RecoverReview
            review={step.review}
            signing={step.kind === "signing"}
            canSign={guardian !== undefined && guardian.address === step.review.plan.guardian?.address}
            onBack={() => setStep({ kind: "form", error: undefined, busy: false })}
            onPreview={(preview) => setStep({ kind: "review", review: { ...step.review, preview } })}
            onConfirm={(approval) => confirm(step.review, approval)}
          />
        )}

        {step.kind === "done" && (
          <>
            <h2 id="recover-title">{step.sent.answer.kind === "refused" ? "Not sent" : "Sent"}</h2>
            <div className="step">
              {/* The guardian signs, with a key whose scheme may differ from the account's. */}
              Signed by the guardian in {(step.sent.signingMs / 1000).toFixed(2)} s
            </div>
            {step.sent.answer.kind === "accepted" && <p>{describeSent(step.sent)}. Activity shows it.</p>}
            {step.sent.answer.kind === "unconfirmed" && (
              <p className="note">
                Submission is unconfirmed ({step.sent.answer.reason}). The wallet keeps {theNewKeys(step.numNewKeys)} and
                asks for the recovery&apos;s status; Activity shows whether it lands.
              </p>
            )}
            {step.sent.answer.kind === "refused" && (
              <p className="error">
                The node refused it: {step.sent.answer.reason}.{" "}
                {step.external
                  ? `The wallet keeps ${theNewKeys(step.numNewKeys)} in case another wallet submits the signed recovery.`
                  : `The wallet will not sign with ${theNewKeys(step.numNewKeys)}.`}
              </p>
            )}
            {step.expectation !== undefined && <NodeAnswer expectation={step.expectation} answer={step.sent.answer} fault={undefined} />}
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

function RecoverReview(props: {
  review: Review;
  signing: boolean;
  /** Whether the wallet still holds the guardian's key: the guardian in force may change after Review. */
  canSign: boolean;
  onBack: () => void;
  onPreview: (preview: ActionPreview) => void;
  onConfirm: (approval?: string) => void;
}) {
  const { review } = props;
  const preview = review.preview;
  const covered = preview.balanceAfter !== null;
  const unchecked = review.predict !== undefined;
  return (
    <>
      <h2 id="recover-title">Review</h2>
      <div className="step">Step 2 of 2</div>
      <ul className="review-transfers">
        <li>{review.keysLine}</li>
        <li>Rule · {review.rule}</li>
      </ul>
      <p className="note">
        {review.delaySeconds === 0
          ? "It can take effect in the block that includes it."
          : `It waits ${formatDuration(review.delaySeconds)} from the block that includes it: due at ${utcTime(review.now + review.delaySeconds)} at the earliest. Until then the node refuses this account's transfers. A change the owner signs replaces it, unless its delay is longer, or equal and sent within five minutes of this one.`}{" "}
        It cancels the transfers of this account that wait for their release.
        {review.replaces && " It replaces the change that waits."}
      </p>
      <dl className="facts">
        <dt>Price per gas</dt>
        <dd>{formatAmount(review.request.price)}</dd>
        <FeeEstimate preview={preview} />
        {!preview.signersPending && (
          <>
            <dt>Maximum fee</dt>
            <dd>{formatAmount(preview.maxFee)}</dd>
            <dt className="small">Gas</dt>
            <dd className="small">{formatCount(preview.gas)}</dd>
            <dt>Balance after</dt>
            <dd>{covered ? formatAmount(preview.balanceAfter ?? "0") : "Not enough"}</dd>
          </>
        )}
      </dl>
      {!preview.signersPending && !covered && (
        <p className={unchecked ? "note warn" : "error"}>The balance does not cover a fee of {formatAmount(preview.estimatedFee)}.</p>
      )}
      {review.warnings.map((warning) => (
        <p key={warning} className="note warn">
          {warning}
        </p>
      ))}
      {review.predict !== undefined && (
        <dl className="facts unchecked">
          <dt>Nonce, signers</dt>
          <dd className="num">
            {review.request.nonce} · guardian
          </dd>
          <dt>Expected</dt>
          <dd>{preview.signersPending ? "Awaiting approval" : review.predict(preview).text}</dd>
        </dl>
      )}
      {!props.canSign && (
        <p className="error">The guardian in force changed: this wallet cannot sign as it. Go back and review again.</p>
      )}
      <SigningActions plan={review.plan} onPreview={props.onPreview} signing={props.signing} unchecked={unchecked}
        disabled={!props.canSign || (!preview.signersPending && !covered && !unchecked)} onBack={props.onBack} onConfirm={props.onConfirm} />
    </>
  );
}

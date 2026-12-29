"use client";

import { CancellationReview, type WaitingTransaction } from "./CancellationReview";
import { Countdown } from "./Countdown";
import { ExplorerLink } from "./ExplorerLink";
import { CopyFull } from "./Copy";
import { type GuardianWallet, type SigningPlan, prepareSigning } from "@/lib/guardian";
import { GuardianSettings } from "./GuardianSettings";
import { FeeEstimate, SigningActions } from "./GuardianSigning";

import { errorText } from "@/lib/errorText";
import { useEffect, useRef, useState } from "react";

import {
  type ActiveAccount,
  type ReplacementKey,
  fundedKeyRef,
  submitKeepingKeys,
  withSender,
} from "@/lib/accounts";
import { isRecoveryRow, makeNewKeys, type NewKey, newKeysLine, theNewKeys, withNewKeys, withRecoveryRow } from "@/lib/recovery";
import { KeySchemes } from "./SchemeSelect";
import { describeAmountInputError, formatAmount, formatCount, formatStrkValue, parseAmountInput } from "@/lib/amounts";
import {
  CHANGE_FAULTS,
  MAX_TEST_THRESHOLD,
  type ChangeContext,
  type ChangeDraft,
  type ChangeFaultId,
  applyChangeFault,
  brokenChangeRule,
  changeFaultUnavailable,
  changeFrom,
  describeChange,
  describeRule,
  comparePolicies,
  delayText,
  expectChangeAnswer,
  feeCapNotes,
  feeCapText,
  formOf,
  isTransferDelayPossible,
} from "@/lib/policyChange";
import { DELAY_SECONDS, formatDuration } from "@/lib/duration";
import { type Expectation, pendingStop, refused, tamperRaw } from "@/lib/faults";
import {
  type AccountState,
  type ActivePolicy,
  type FeeParams,
  MAX_GUARDIAN_SIGNATURES,
  MAX_KEYS,
  MAX_TRIPLETS,
  type SubmitOutcome,
  type NodeApi,
  withOwnerKey,
} from "@/lib/nodeApi";
import { type SentTransaction, describeSent, utcTime } from "@/lib/sentLog";
import type { ActionPreview, ReviewPreview, ActionRequest, KeySlot, PolicyView, Triplet } from "@/lib/signer/protocol";
import type { SignerClient } from "@/lib/signer/signerClient";

import { Icon, MiniButton, type IconName } from "./Icons";
import { type PolicyBefore, PolicyComparison } from "./PolicyComparison";
import { RuleList, type RuleEdit, type RuleKind } from "./RuleList";
import { Watchtowers } from "./Watchtowers";
import { FaultPicker } from "./FaultPicker";
import { NodeAnswer } from "./NodeAnswer";

interface PolicySheetProps {
  /** Present when Activity opened the sheet, updated as transfers leave the queue. */
  waitingTransactions?: WaitingTransaction[] | undefined;
  guardians?: GuardianWallet | undefined;
  api: NodeApi;
  signer: SignerClient;
  chainId: string;
  /** The account's scheme, which a new key is of unless another is picked. */
  scheme: string;
  timestamp: number;
  guardianChoices?: string[];
  watcherChoices: string[];

  feeParams: FeeParams;
  /** The most gas a transaction can use; `undefined` until the signer gives it. */
  maxTxGas: number | undefined;
  /** The account whose policy changes. */
  me: ActiveAccount;
  /** The account as last read. */
  myAccount: AccountState;
  /** A submission from this wallet still awaiting inclusion for this account. */
  submission?: Pick<SentTransaction, "nonce" | "status"> | undefined;
  /** Whether the network has demo accounts, which a number names in place of an address. */
  hasDemoAccounts: boolean;
  /** Whether the wallet's checks are off: it then sends what it would stop, with a fault if one is picked. */
  checksOff: boolean;
  /** How the wallet names an address: "Account 504", or its short form. */
  labelOf: (address: string) => string;
  onClose: () => void;
  onSent: (sent: SentTransaction) => void;
  /** Keeps a key this change makes at once, before it is submitted: as `RecoverSheet`'s. */
  onKeepReplacementKey: (key: ReplacementKey) => void;
  /** Marks a key `onKeepReplacementKey` kept as refused, once its change was refused. */
  onDropReplacementKey: (key: ReplacementKey) => void;
}

type Section = "Rules" | "Watchtowers" | "Security" | "Cancel transfers";
const CANCELLATION_CHANGED = "The account or watchtower delay changed. Review the cancellation again.";
const sections: [Section, IconName][] = [
  ["Rules", "layers"],
  ["Watchtowers", "eye"],
  ["Security", "lock"],
  ["Cancel transfers", "undo"],
];

interface Review {
  plan: SigningPlan;
  draft: ChangeDraft;
  before: PolicyBefore;
  mode: "change" | "cancel" | "cancelAll";
  lines: string[];
  /** How long it waits, in seconds, under the policy in force. */
  delaySeconds: number;
  watcherDelayLevel: number | undefined;
  waitingFees: string;
  /** The head's timestamp when it was reviewed: the earliest its block can be stamped. */
  now: number;
  /** Whether it replaces a change that waits. */
  replaces: boolean;
  preview: ReviewPreview;
  fault: ChangeFaultId;
  predict: ((preview: ActionPreview) => Expectation) | undefined;
  warnings: string[];
  /** The scheme of `key`, which the review and the sent line name. */
  signingScheme: string;
  /** The keys the change makes in this browser: the account's new keys once it is in force. */
  newKeys: NewKey[];
  numNewKeys: number;
}

type Step =
  | { kind: "form"; error: string | undefined; busy: boolean }
  | {
      kind: "test";
      before: PolicyBefore;
      after: PolicyView;
      reason: string;
      raw: string;
      expected: string;
      busy: boolean;
      error?: string;
      answer?: SubmitOutcome;
    }
  | { kind: "review"; review: Review }
  | { kind: "signing"; review: Review }
  | {
      kind: "done";
      sent: SentTransaction;
      expectation: Expectation | undefined;
      /** How many keys the change made in this browser. */
      numNewKeys: number;
      signingScheme: string;
    };

export function PolicySheet(props: PolicySheetProps) {
  // A test draft (including a review already in progress) must not survive turning checks back on.
  return <PolicyEditor key={String(props.checksOff)} {...props} />;
}

/** What the form and the review count a draft's changes from: the initial policy has no fee cap. */
function policyBefore(inForce: ActivePolicy, owner: KeySlot): PolicyBefore {
  return { ...withOwnerKey(inForce, owner), delayedFeeCap: inForce.delayedFeeCap };
}

function PolicyEditor(props: PolicySheetProps) {
  const policyState = props.myAccount.policyState;
  const inForce = withOwnerKey(policyState.inForce, props.me.keySlot);
  const [section, setSection] = useState<Section>(props.waitingTransactions ? "Cancel transfers" : "Rules");
  const [kind, setKind] = useState<RuleKind>("transferTriplets");
  const [editing, setEditing] = useState<RuleEdit>();
  const [info, setInfo] = useState(false);
  const [guardianQuery, setGuardianQuery] = useState("");
  const [picking, setPicking] = useState(false);
  const [choosing, setChoosing] = useState(false);
  const [query, setQuery] = useState("");
  const [labels, setLabels] = useState<Record<string, string>>({});
  const labelOf = (address: string) => labels[address] ?? props.labelOf(address);
  async function resolveIndex(i: number) {
    const { address } = await props.signer.loadKey(fundedKeyRef(props.chainId, i));
    setLabels((previous) => ({ ...previous, [address]: "Account " + i }));
    return address;
  }
  const mode = section === "Cancel transfers" ? "cancel" : "change";
  // A change rule the wallet signs as the owner asks at least one owner key and no more than it holds.
  const signable = (row: Triplet, numKeys: number) => row.ownerThreshold >= 1 && row.ownerThreshold <= numKeys;
  const defaultIndex = Math.max(
    0,
    inForce.changePolicyTriplets.findIndex((row) => signable(row, props.me.ownerKeys.length)),
  );
  const [form, setForm] = useState(() => formOf(inForce));
  const [feeCapInput, setFeeCapInput] = useState(() => formatStrkValue(inForce.delayedFeeCap));
  const [rotate, setRotate] = useState(false);
  const [numAddedKeys, setNumAddedKeys] = useState(0);
  const [choice, setChoice] = useState({ primary: props.scheme, backup: "" });
  const [index, setIndex] = useState(defaultIndex);
  const directReview = props.waitingTransactions !== undefined && inForce.changePolicyTriplets.length === 1;
  const [step, setStep] = useState<Step>({ kind: "form", error: undefined, busy: directReview });
  const [pickedFault, setFault] = useState<ChangeFaultId>("none");
  const fault = props.checksOff ? pickedFault : "none";
  const faultLabel = CHANGE_FAULTS.find(item => item.id === fault)?.label;
  const skipsFault = fault === "badSignature" || fault === "truncated";
  const seededFrom = useRef(JSON.stringify(inForce));
  useEffect(() => {
    const seed = JSON.stringify(inForce);
    if (seed === seededFrom.current) return;
    seededFrom.current = seed;
    setForm(formOf(inForce));
    setFeeCapInput(formatStrkValue(inForce.delayedFeeCap));
    setIndex(defaultIndex);
    setEditing(undefined);
    setRotate(false);
    setNumAddedKeys(0);
    setQuery("");
    setGuardianQuery("");
    setPicking(false);
  }, [inForce, defaultIndex]);
  const policy = inForce;
  const parsedFeeCap = parseAmountInput(feeCapInput, true);
  const delayedFeeCap = "amount" in parsedFeeCap ? parsedFeeCap.amount : policy.delayedFeeCap;
  const edited = mode === "cancel" ? policy : { ...changeFrom(policy, form), delayedFeeCap };
  const faultContext: ChangeContext = {
    address: props.me.address,
    nonce: props.myAccount.nonce,
    policy,
    pending: policyState.pendingChange,
    now: props.timestamp,
    params: props.feeParams,
  };
  const recovery = form.changePolicyTriplets.some(isRecoveryRow);
  const firstChange = form.changePolicyTriplets[0];
  const locked =
    !firstChange ||
    (recovery
      ? !props.checksOff && form.changePolicyTriplets.every(isRecoveryRow)
      : (!props.checksOff && form.guardian === null) || form.changePolicyTriplets.length >= MAX_TRIPLETS + Number(props.checksOff));
  const guardian = form.guardian === null ? null : labelOf(form.guardian);
  function recoveryHint() {
    if (!firstChange) return "Add a policy rule first. Recovery uses its delay.";
    if (guardian === null) return "Needs a guardian, which this account does not have.";
    if (locked) {
      return recovery
        ? "Add an owner rule before removing guardian recovery."
        : "Free a policy rule slot to enable recovery.";
    }
    if (recovery) {
      const delays = form.changePolicyTriplets.filter(isRecoveryRow).map((row) => delayText(row.delayLevel));
      return `${guardian} can change the policy alone, including replacing keys. Recovery delay is ${delays.join(", ")}. Turning this off removes all guardian-only policy rules.`;
    }
    return policy.changePolicyTriplets.some(isRecoveryRow)
      ? "This change removes the recovery rule."
      : `Let ${guardian} change the policy alone, including replacing keys. Adds a policy rule with the first rule’s delay.`;
  }
  // The new keys are made only when the user reviews the draft: a rotation's one key, and those
  // added beside the account's keys or the rotation's.
  const numNewKeys = mode === "change" ? Number(rotate) + numAddedKeys : 0;
  const numProposedKeys = (rotate ? 0 : policy.keys.length) + numNewKeys;
  // The keys this wallet signs with once the change is in force.
  const numHeldKeys = (rotate ? 0 : props.me.ownerKeys.length) + numNewKeys;
  // How many keys the form can add beside the keys in force, or beside a rotation's one key.
  const maxAddedKeysWhen = (rotating: boolean) =>
    MAX_KEYS + Number(props.checksOff) - (rotating ? 1 : policy.keys.length);
  const maxAddedKeys = maxAddedKeysWhen(rotate);
  const before = policyBefore(policyState.inForce, props.me.keySlot);
  const changes = comparePolicies(before, edited).count + Number(numNewKeys > 0);
  // A threshold above the proposed keys, such as one a rotation to fewer keys leaves, is for the
  // user to lower before Review. With checks off, Review offers an unsigned policy test.
  const thresholdAboveKeys =
    !props.checksOff &&
    mode === "change" &&
    ([...form.transferTriplets, ...form.changePolicyTriplets].some((row) => row.ownerThreshold > numProposedKeys) ||
      (edited.thresholdAsGuardian ?? 0) > numProposedKeys ||
      (edited.thresholdAsWatcher ?? 0) > numProposedKeys);
  // The node refuses a zero cap that a transfer could wait under. With checks off, Review tests that.
  const zeroCapRefused = !props.checksOff && edited.delayedFeeCap === "0" && isTransferDelayPossible(edited);
  const feeCapError =
    mode !== "change" ? undefined
    : "error" in parsedFeeCap ? describeAmountInputError(parsedFeeCap.error)
    : zeroCapRefused ? "Enter more than 0, because a delayed rule or a watchtower can make a transfer wait."
    : undefined;
  const incomplete = mode === "change" && !!query.trim();
  const unfinishedGuardian = mode === "change" && (picking || !!guardianQuery.trim());
  function navigate(next: Section) {
    setSection(next);
    setInfo(false);
    setStep({ kind: "form", error: undefined, busy: false });
  }

  // Open the single-rule review once. Polls and Strict Mode must not start another quote.
  const startReview = useRef(directReview);
  useEffect(() => {
    if (!startReview.current) return;
    startReview.current = false;
    void review();
  }, []);

  async function review() {
    const fail = (error: string) => setStep({ kind: "form", error, busy: false });
    setStep({ kind: "form", error: undefined, busy: true });
    const warnings: string[] = [];
    try {
      const { timestamp: now, hash } = await props.api.head();
      const cancelAll = mode === "cancel" && props.waitingTransactions !== undefined && fault === "none";
      const mine = await props.api.account(props.me.address, hash, cancelAll && policy.watchers.length > 0);
      if (cancelAll && mine.waitingFees === "0") {
        return fail("No transfers are still waiting. There is nothing to cancel.");
      }
      if (cancelAll && (mine.nonce !== props.myAccount.nonce || mine.waitingFees !== props.myAccount.waitingFees)) {
        return fail(CANCELLATION_CHANGED);
      }
      const current = mine.policyState;
      if (JSON.stringify(policyBefore(current.inForce, props.me.keySlot)) !== JSON.stringify(before)) {
        return fail("The policy changed. Reopen Policy to review the current rules.");
      }
      const hasPending = props.submission?.nonce === mine.nonce;
      const pendingError = pendingStop(hasPending, props.checksOff || props.submission?.status !== undefined, warnings);
      if (pendingError !== undefined) return fail(pendingError);
      // New keys are made at Review, so the preview signs over the policy that names them.
      const { newKeys, logicalKeys } = await makeNewKeys(props.signer, choice.primary, numNewKeys, choice.backup);
      const proposedPolicy = newKeys.length === 0 ? edited : withNewKeys(edited, logicalKeys, rotate);
      if (mode === "change" && changes === 0) {
        const text = "Nothing differs from the policy in force. To cancel the waiting transfers, pick that instead.";
        if (!props.checksOff) return fail(text);
        warnings.push(text);
      }
      const pending = current.pendingChange;
      const context: ChangeContext = { ...faultContext, now, pending, nonce: mine.nonce };
      const unavailable = changeFaultUnavailable(fault, context);
      if (unavailable) return fail(unavailable);
      const row = policy.changePolicyTriplets[index]!;
      const draft = applyChangeFault(
        fault,
        {
          nonce: mine.nonce,
          price: props.feeParams.minPrice,
          signingMode: row.guardianRequired ? "both" : "owner",
          tripletIndex: index,
          proposedPolicy,
        },
        context,
      );
      const request = withSender(props.me, actionOf(draft, props.chainId));
      if (props.checksOff) {
        const reason = await props.signer.checkPolicy(draft.proposedPolicy);
        if (reason !== null) {
          const test = await props.signer.encodeInvalidPolicy({ ...request, sender: props.me.address });
          return setStep({ kind: "test", before, after: draft.proposedPolicy, reason, ...test, busy: false });
        }
      }
      const broken = brokenChangeRule(draft, context);
      if (broken) {
        if (!props.checksOff) return fail(broken.text);
        warnings.push(broken.text);
      }
      // Rules, thresholds and the cap are edited apart, and any of them can bring in a note.
      if (mode === "change") warnings.push(...feeCapNotes(proposedPolicy, props.feeParams.minPrice, props.maxTxGas));
      if (props.guardians && mode === "change" && !props.checksOff && proposedPolicy.guardian &&
          (proposedPolicy.guardian !== policy.guardian ||
           proposedPolicy.transferTriplets.some((row) => row.guardianRequired) ||
           proposedPolicy.changePolicyTriplets.some((row) => row.guardianRequired))) {
        await props.guardians.resolve(proposedPolicy.guardian, undefined, mine.headHash);
      }
      const plan = await prepareSigning(props, mine, request);
      const preview = await plan.preview();
      setStep({
        kind: "review",
        review: {
          draft,
          before,
          mode: cancelAll ? "cancelAll" : mode,
          lines: [
            ...describeChange(draft.proposedPolicy, labelOf),
            ...(newKeys.length === 0 ? [] : [newKeysLine(choice.primary, numNewKeys, rotate, choice.backup)]),
          ],
          delaySeconds: DELAY_SECONDS[policy.changePolicyTriplets[draft.tripletIndex]?.delayLevel ?? 0]!,
          watcherDelayLevel: mine.watcherDelayLevel,
          waitingFees: mine.waitingFees,
          now,
          replaces: pending !== undefined,
          preview,
          fault,
          predict: props.checksOff
            ? (preview) => expectChangeAnswer(fault, draft, context, preview.balanceAfter !== null, hasPending)
            : undefined,
          warnings,
          plan,
          signingScheme: props.scheme,
          newKeys,
          numNewKeys,
        },
      });
    } catch (error) {
      fail(errorText(error));
    }
  }

  async function submitTest() {
    if (!props.checksOff || step.kind !== "test" || step.busy || step.answer) return;
    setStep({ ...step, busy: true, error: undefined });
    try {
      // Decode failures have no transaction ID and must never hold a nonce in Activity.
      const answer = await props.api.submit(step.raw);
      setStep({ ...step, answer, error: undefined });
    } catch (error) {
      setStep({ ...step, error: errorText(error) });
    }
  }

  async function confirm(review: Review, approval?: string) {
    if (review.preview.signersPending) return;
    setStep({ kind: "signing", review });
    try {
      if (review.mode === "cancelAll") {
        const latest = await props.api.account(props.me.address, undefined, review.before.watchers.length > 0);
        // A release can empty or shrink the queue without changing the sender's nonce.
        if (latest.waitingFees !== review.waitingFees || latest.nonce !== review.draft.nonce ||
            latest.watcherDelayLevel !== review.watcherDelayLevel ||
            (latest.policyState.pendingChange !== undefined) !== review.replaces ||
            JSON.stringify(policyBefore(latest.policyState.inForce, props.me.keySlot)) !== JSON.stringify(review.before)) {
          throw new Error(CANCELLATION_CHANGED);
        }
      }
      const signed = await review.plan.sign(approval);
      const sentAt = Date.now();
      const submit = () => props.api.submitSigned(tamperRaw(review.fault, signed.raw), signed.hash);
      const answer =
        review.newKeys.length === 0
          ? await submit()
          : await submitKeepingKeys(
              submit,
              review.newKeys.map((newKey) => ({ address: props.me.address, ...newKey, createdAt: sentAt })),
              props.onKeepReplacementKey,
              props.onDropReplacementKey,
            );
      const sent: SentTransaction = {
        kind: "change",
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
        change: review.lines,
        ...(review.mode === "cancelAll" ? { cancellation: true } : {}),
        fault: review.fault === "none" ? undefined : CHANGE_FAULTS.find((each) => each.id === review.fault)?.label,
        ...(review.draft.signingMode === "both" ? { coSignedBy: review.plan.guardian?.label } : {}),
      };
      props.onSent(sent);
      setStep({
        kind: "done",
        sent,
        expectation: review.predict?.(review.preview),
        numNewKeys: review.numNewKeys,
        signingScheme: review.signingScheme,
      });
    } catch (error) {
      setStep({ kind: "form", error: errorText(error), busy: false });
    }
  }

  if (directReview && mode === "cancel" && step.kind === "form" && step.busy) {
    return <Frame editing={false}>
      <h2 id="policy-title">Checking cancellation…</h2>
      <div className="sheet-actions"><button className="btn" onClick={props.onClose}>Back</button></div>
    </Frame>;
  }

  return (
    <Frame editing={step.kind === "form"}>
      {step.kind === "form" && (
        <div className="policy-form" inert={step.busy} aria-busy={step.busy}>
          <header className="policy-heading">
            <div className="title-line">
              <div className="policy-mark">
                <Icon name="shield" size={22} />
              </div>
              <div>
                <h2 id="policy-title">Account policy</h2>
                <div className="byline">
                  <span>{props.me.label}</span>
                  <span className="separator" />
                  <button type="button" aria-expanded={info} onClick={() => setInfo(!info)}>
                    Current policy <Icon name="down" size={14} />
                  </button>
                </div>
              </div>
            </div>
            <MiniButton name="x" label="Close policy" onClick={props.onClose} />
          </header>
          {info && (
            <div className="policy-info">
              <dl className="detail-list">
                <div>
                  <dt>Transfers</dt>
                  <dd>{policy.transferTriplets.map(describeRule).join(", ")}</dd>
                </div>
                <div>
                  <dt>Policy changes</dt>
                  <dd>{policy.changePolicyTriplets.map(describeRule).join(", ")}</dd>
                </div>
                <div>
                  <dt>Guardian</dt>
                  <dd>{policy.guardian ? <ExplorerLink kind="account" value={policy.guardian}>{labelOf(policy.guardian)}</ExplorerLink> : "None"}</dd>
                </div>
                <div>
                  <dt>Watchtowers</dt>
                  <dd>
                    {policy.watchers.length === 0 ? "None" : policy.watchers.map((address, index) => (
                      <span key={address}>
                        {index > 0 && ", "}<ExplorerLink kind="account" value={address}>{props.labelOf(address)}</ExplorerLink>
                      </span>
                    ))}
                  </dd>
                </div>
                <div>
                  <dt>Send alerts</dt>
                  <dd>{policy.thresholdAsWatcher === null ? "Off" : "On"}</dd>
                </div>
                <div>
                  <dt>Delayed fee cap</dt>
                  <dd>{feeCapText(policyState.inForce.delayedFeeCap)}</dd>
                </div>
              </dl>
            </div>
          )}
          {policyState.pendingChange !== undefined && (
            <PendingNote pending={policyState.pendingChange} labelOf={props.labelOf} />
          )}
          <div className="policy-main">
            <nav aria-label="Policy settings" className="settings-nav">
              {sections.map(([label, icon]) => (
                <button
                  type="button"
                  key={label}
                  disabled={!!editing || choosing}
                  className={label === "Cancel transfers" ? "cancel-nav" : undefined}
                  title={label}
                  aria-label={label}
                  onClick={() => navigate(label)}
                  aria-pressed={section === label}
                >
                  <Icon name={icon} size={18} />
                  {label}
                </button>
              ))}
            </nav>
            <div className="policy-content">
              {section === "Rules" && (
                <RuleList
                  checksOff={props.checksOff}
                  groups={form}
                  kind={kind}
                  setKind={setKind}
                  guardian={guardian}
                  ownerCount={numProposedKeys}
                  editing={editing}
                  setEditing={setEditing}
                  onChange={setForm}
                />
              )}
              {section === "Rules" && kind === "transferTriplets" && !editing && (
                <div className="field">
                  <label htmlFor="delayed-fee-cap">Delayed fee cap (STRK)</label>
                  <input
                    id="delayed-fee-cap"
                    inputMode="decimal"
                    autoComplete="off"
                    value={feeCapInput}
                    onChange={(e) => setFeeCapInput(e.target.value)}
                  />
                  <span className="hint">The most that transfers waiting at once can pay in fees.</span>
                  {feeCapError === undefined && feeCapNotes(edited, props.feeParams.minPrice, props.maxTxGas).map((note) => (
                    <p key={note} className="note warn">{note}</p>
                  ))}
                </div>
              )}
              {section === "Watchtowers" && (
                <Watchtowers
                  key={JSON.stringify(policy)}
                  checksOff={props.checksOff}
                  watchers={form.watchers}
                  onChange={(watchers) => setForm({ ...form, watchers })}
                  query={query}
                  setQuery={setQuery}
                  suggestions={props.watcherChoices}
                  labelOf={labelOf}
                  hasDemoAccounts={props.hasDemoAccounts}
                  resolveIndex={resolveIndex}
                />
              )}
              {section === "Security" && (
                <>
                  <GuardianSettings
                    wallet={props.guardians} me={props.me} form={form} checksOff={props.checksOff}
                    choices={props.guardianChoices ?? props.watcherChoices}
                    hasDemoAccounts={props.hasDemoAccounts} resolveIndex={resolveIndex} labelOf={labelOf}
                    onChange={(patch) => setForm((previous) => ({ ...previous, ...patch }))}
                    onRules={(kind) => { setKind(kind); navigate("Rules"); }}
                    query={guardianQuery} setQuery={setGuardianQuery} picking={picking} setPicking={setPicking}
                    busy={choosing} setBusy={setChoosing}
                  />
                  <div className="security">
                    <label className="security-row">
                      <span>
                        <strong>Guardian recovery</strong>
                        <span className="hint">{recoveryHint()}</span>
                      </span>
                      <input
                        type="checkbox"
                        role="switch"
                        aria-label="Guardian recovery"
                        disabled={locked}
                        checked={recovery}
                        onChange={(e) => {
                          if (!firstChange) return;
                          setForm({
                            ...form,
                            changePolicyTriplets: withRecoveryRow(edited, e.target.checked, firstChange.delayLevel).changePolicyTriplets,
                          });
                        }}
                      />
                    </label>
                  </div>
                  <details className="more" open={props.checksOff || numNewKeys > 0 || !form.guardian}>
                    <summary>Alerts &amp; role thresholds <Icon name="down" size={14} /></summary>
                    <div className="security">
                      {props.checksOff || numProposedKeys > 1 || thresholdAboveKeys ? (
                        <>
                          {props.checksOff && <p className="hint">Off disables a role. Choose 0 to test a zero threshold.</p>}
                          <RoleThreshold
                            label="Watcher threshold"
                            hint="Signatures to send a watchtower alert."
                            value={form.thresholdAsWatcher}
                            values={props.checksOff ? testThresholds : thresholdsUpTo(numProposedKeys)}
                            onChange={(thresholdAsWatcher) => setForm({ ...form, thresholdAsWatcher })}
                          />
                          <RoleThreshold
                            label="Guardian threshold"
                            hint="Signatures when this account guards another account."
                            value={form.thresholdAsGuardian}
                            values={
                              props.checksOff
                                ? testThresholds
                                : thresholdsUpTo(Math.min(numProposedKeys, MAX_GUARDIAN_SIGNATURES))
                            }
                            onChange={(thresholdAsGuardian) => setForm({ ...form, thresholdAsGuardian })}
                          />
                        </>
                      ) : (
                        <label className="security-row">
                          <span>
                            <strong>Send alerts</strong>
                            <span className="hint">Let this account send watchtower alerts.</span>
                          </span>
                          <input
                            type="checkbox"
                            role="switch"
                            aria-label="Send alerts"
                            checked={form.thresholdAsWatcher !== null}
                            onChange={(e) =>
                              setForm({ ...form, thresholdAsWatcher: e.target.checked ? 1 : null })
                            }
                          />
                        </label>
                      )}
                    </div>
                  </details>
                  <div className="security more">
                    <h3>Signing keys</h3>
                    <label className="security-row">
                      <span>
                        <strong>Replace signing key</strong>
                        <span className="hint">
                          Replace all current keys when the policy activates. The account address stays the same.
                        </span>
                      </span>
                      <input
                        type="checkbox"
                        role="switch"
                        aria-label="Replace signing key"
                        checked={rotate}
                        onChange={(e) => {
                          setRotate(e.target.checked);
                          setNumAddedKeys((added) => Math.min(added, maxAddedKeysWhen(e.target.checked)));
                        }}
                      />
                    </label>
                    <div className="field">
                      <label htmlFor="policy-added-keys">
                        {rotate ? "More new keys, beside the new key" : "Add keys made in this browser"}
                      </label>
                      <select
                        id="policy-added-keys"
                        value={numAddedKeys}
                        onChange={(e) => setNumAddedKeys(Number(e.target.value))}
                      >
                        {Array.from({ length: maxAddedKeys + 1 }, (_, count) => (
                          <option key={count} value={count}>
                            {count}
                          </option>
                        ))}
                      </select>
                    </div>
                    {numProposedKeys > MAX_KEYS && <p className="hint">This exceeds the limit of {MAX_KEYS} owners.</p>}
                    {numNewKeys > 0 ? (
                      <KeySchemes value={choice} onChange={setChoice} />
                    ) : (
                      <p className="hint">Add or replace keys to choose their primary and backup schemes.</p>
                    )}
                  </div>
                </>
              )}
              {mode === "cancel" && (
                <div className="cancel-only">
                  <h3>Cancel waiting transfers</h3>
                  <p>
                    Submit the current policy again to cancel all transfers waiting for release. Your policy and
                    watchtowers stay the same.
                  </p>
                  <p className="hint">Your draft changes won’t be included.</p>
                </div>
              )}
              {!editing && (
                <>
                  {policy.changePolicyTriplets.length > 1 && (
                    <div className="field">
                      <label htmlFor="authorize-change">Authorize this change</label>
                      <select id="authorize-change" value={index} onChange={(e) => setIndex(Number(e.target.value))}>
                        {policy.changePolicyTriplets.map((row, i) => (
                          <option key={i} value={i} disabled={!signable(row, props.me.ownerKeys.length)}>
                            {i + 1} · {describeRule(row)}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}
                  {props.checksOff && (
                    <details className="dev-options">
                      <summary>Checks off · Test faults</summary>
                      <FaultPicker
                        faults={CHANGE_FAULTS}
                        fault={pickedFault}
                        unavailable={(id) => changeFaultUnavailable(id, faultContext)}
                        onChange={setFault}
                      />
                    </details>
                  )}
                  {unfinishedGuardian && section !== "Security" && (
                    <button className="btn link" onClick={() => navigate("Security")}>Finish choosing a guardian</button>
                  )}
                  {incomplete && (
                    <p className="hint pending-address">
                      {section === "Watchtowers" ? (
                        "Add or clear the address before review."
                      ) : (
                        <button className="btn link" onClick={() => navigate("Watchtowers")}>
                          Finish adding the watchtower
                        </button>
                      )}
                    </p>
                  )}
                  {thresholdAboveKeys && (
                    <p className="error">
                      A threshold asks more keys than the proposed policy holds. Lower it, or keep more keys.
                    </p>
                  )}
                  {feeCapError !== undefined && <p className="error">Delayed fee cap: {feeCapError}</p>}
                  {mode === "change" && !form.changePolicyTriplets.some((row) => signable(row, numHeldKeys)) && (
                    <p className="note warn">
                      With these rules this wallet cannot sign future policy changes as the owner.
                    </p>
                  )}
                  {step.error !== undefined && (
                    <p className="error" role="alert">
                      {step.error}
                    </p>
                  )}
                </>
              )}
            </div>
          </div>
          {!editing && (
            <footer className="sheet-actions">
              {mode === "change" && (
                <span className="hint draft-count">
                  {changes || "No"} {changes === 1 ? "change" : "changes"}
                </span>
              )}
              <button
                className="btn"
                onClick={() => mode === "cancel" && !props.waitingTransactions ? navigate("Rules") : props.onClose()}
              >
                {mode === "cancel" ? "Back" : "Cancel"}
              </button>
              <button
                className="btn primary"
                onClick={review}
                disabled={
                  step.busy ||
                  choosing ||
                  unfinishedGuardian ||
                  incomplete ||
                  thresholdAboveKeys ||
                  feeCapError !== undefined ||
                  (mode === "change" && !changes && !props.checksOff)
                }
              >
                {step.busy ? "Checking…" : mode === "cancel" ? "Review cancellation" : "Review changes"}
              </button>
            </footer>
          )}
        </div>
      )}

      {step.kind === "test" && (
        <>
          <PolicyComparison
            account={props.me.label}
            cancelOnly={false}
            before={step.before}
            after={step.after}
            labelOf={labelOf}
          />
          {step.answer ? (
            <NodeAnswer
              fault={skipsFault || fault === "none" ? "Invalid policy" : faultLabel}
              expectation={refused(step.expected, `${step.expected} · ${step.reason}`)}
              answer={step.answer}
            />
          ) : (
            <div className="note warn policy-warning" role="alert">
              <Icon name="alert" size={17} />
              <div>
                <strong>Expected rejection</strong>
                <p>{step.reason}</p>
                <p>Send this draft unsigned to test the node. It checks the policy before signatures.</p>
              </div>
            </div>
          )}
          {skipsFault && <p className="hint">This unsigned test skips the “{faultLabel}” fault.</p>}
          {step.error && <p className="error" role="alert">{step.error}</p>}
          <div className="sheet-actions">
            <button className="btn" disabled={step.busy} onClick={() => navigate(section)}>Edit policy</button>
            {step.answer ? (
              <button className="btn primary" onClick={props.onClose}>Done</button>
            ) : (
              <button className="btn primary" disabled={step.busy} onClick={submitTest}>
                {step.busy ? "Sending…" : "Send unchecked"}
              </button>
            )}
          </div>
        </>
      )}

      {(step.kind === "review" || step.kind === "signing") && (
        <ReviewStep
          review={step.review}
          waitingTransactions={step.review.mode === "cancelAll" ? props.waitingTransactions : undefined}
          account={props.me.label}
          labelOf={labelOf}
          signing={step.kind === "signing"}
          scheme={step.review.signingScheme}
          onBack={directReview && step.review.mode === "cancelAll" ? props.onClose
            : () => setStep({ kind: "form", error: undefined, busy: false })}
          onPreview={(preview) => setStep({ kind: "review", review: { ...step.review, preview } })}
          onConfirm={(approval) => confirm(step.review, approval)}
        />
      )}

      {step.kind === "done" && (
        <>
          <h2 id="policy-title">{step.sent.answer.kind === "refused" ? "Not sent" : "Sent"}</h2>
          <div className="step">
            Signed in {(step.sent.signingMs / 1000).toFixed(2)} s with {step.signingScheme}
          </div>
          {step.sent.answer.kind === "accepted" && <p>{describeSent(step.sent)}. Activity shows it.</p>}
          {step.sent.answer.kind === "unconfirmed" && (
            <p className="note">
              Submission is unconfirmed ({step.sent.answer.reason}). The wallet asks for its status, and Activity shows
              whether it lands.
            </p>
          )}
          {step.sent.answer.kind === "refused" && (
            <p className="error">
              The node refused it: {step.sent.answer.reason}
              {step.numNewKeys > 0 && `. The wallet will not sign with ${theNewKeys(step.numNewKeys)}.`}
            </p>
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
    </Frame>
  );
}

/** The thresholds a role offers beside Off with the checks off: 0 up to one past the key limit. */
const testThresholds = Array.from({ length: MAX_TEST_THRESHOLD + 1 }, (_, threshold) => threshold);

/** The thresholds from 1 to `max`, which a role offers with the checks on. */
function thresholdsUpTo(max: number): number[] {
  return Array.from({ length: max }, (_, index) => index + 1);
}

function RoleThreshold(props: {
  label: string;
  hint: string;
  value: number | null;
  /** The thresholds offered beside Off. */
  values: number[];
  onChange: (value: number | null) => void;
}) {
  // A value the role no longer offers, as when the keys drop below it, shows as it is, to lower.
  const shown = props.value === null || props.values.includes(props.value) ? props.values : [...props.values, props.value];
  return (
    <label className="security-row">
      <span>
        <strong>{props.label}</strong>
        <span className="hint">{props.hint}</span>
      </span>
      <span className="field">
        <span className="select-wrap">
          <select
            aria-label={props.label}
            value={props.value ?? ""}
            onChange={(event) => props.onChange(event.target.value === "" ? null : Number(event.target.value))}
          >
            <option value="">Off</option>
            {shown.map((threshold) => (
              <option key={threshold} value={threshold} disabled={!props.values.includes(threshold)}>
                {threshold}
              </option>
            ))}
          </select>
          <Icon name="down" size={15} />
        </span>
      </span>
    </label>
  );
}

function Frame(props: { editing: boolean; children: React.ReactNode }) {
  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="policy-title">
      <div key={String(props.editing)} className={props.editing ? "sheet policy-editor" : "sheet"}>
        {props.children}
      </div>
    </div>
  );
}

/** The change the account requested last, as the node shows it. */
export function PendingNote(props: {
  now?: number;
  pending: NonNullable<AccountState["policyState"]>["pendingChange"];
  labelOf: (address: string) => string;
}) {
  const pending = props.pending;
  if (pending === undefined) return null;
  // These are the typed policy addresses. Keep the rest of the summary as plain text.
  const policy = pending.proposedPolicy;
  const addresses = new Set([policy.guardian, ...policy.watchers]);
  const lines = describeChange(policy, (address) => address).join(". ").split(/(0x[0-9a-f]{64})/i);
  return (
    <p className="note warn">
      Pending change · <Countdown event="activation" at={pending.expectedActivationAt} now={props.now ?? Date.now()} />
      <br />{lines.map((part, index) => addresses.has(part)
        ? <ExplorerLink key={index} kind="account" value={part}>{props.labelOf(part)}</ExplorerLink>
        : part)}. {pending.stopActions ? "Transfers blocked until activation" : "Transfers stay open until activation"} ({utcTime(pending.expectedActivationAt)}).
    </p>
  );
}

function ReviewStep(props: {
  waitingTransactions?: WaitingTransaction[] | undefined;
  account: string;
  labelOf: (address: string) => string;
  review: Review;
  signing: boolean;
  scheme: string;
  onBack: () => void;
  onPreview: (preview: ActionPreview) => void;
  onConfirm: (approval?: string) => void;
}) {
  const { review } = props;
  const preview = review.preview;
  const covered = preview.balanceAfter !== null;
  const unchecked = review.predict !== undefined;
  const earliestDue = review.now + review.delaySeconds;
  const authorizer = review.before.changePolicyTriplets[review.draft.tripletIndex];
  return (
    <>
      {props.waitingTransactions && authorizer ? (
        <CancellationReview
          account={review.plan.owner}
          transactions={props.waitingTransactions}
          labelOf={props.labelOf}
          rule={authorizer}
          watcherDelayLevel={review.watcherDelayLevel}
          replaces={review.replaces}
        />
      ) : (
        <>
          <PolicyComparison
            account={props.account}
            cancelOnly={review.mode !== "change"}
            before={review.before}
            after={review.draft.proposedPolicy}
            labelOf={props.labelOf}
          />
          <div className="note warn policy-warning">
            <Icon name="alert" size={17} />
            <div>
              <strong>This cancels all waiting transfers.</strong>
              <p>
                {authorizer && <>Current rule · {describeRule(authorizer)}. </>}
                {review.delaySeconds === 0
                  ? "It can take effect in the inclusion block. A watchtower alert can delay activation."
                  : `It waits ${formatDuration(review.delaySeconds)} from the block that includes it: due at ${utcTime(earliestDue)} at the earliest. Until then the node refuses this account's transfers.`}
                {review.replaces && " It replaces the change that waits."}
              </p>
            </div>
          </div>
        </>
      )}
      <dl className="facts">
        <FeeEstimate preview={preview} />
      </dl>
      <details className="policy-cost" open={!covered}>
        <summary>
          Maximum fee
          <span className="num">
            <strong>{preview.signersPending ? "—" : formatAmount(preview.maxFee)}</strong>
            <Icon name="down" size={15} />
          </span>
        </summary>
        <dl className="facts">
          <dt>Price per gas</dt>
          <dd>{formatAmount(review.draft.price)}</dd>
          {!preview.signersPending && (
            <>
              <dt>Gas</dt>
              <dd>{formatCount(preview.gas)}</dd>
              <dt>Balance after</dt>
              <dd>{covered ? formatAmount(preview.balanceAfter ?? "0") : "Not enough"}</dd>
            </>
          )}
        </dl>
      </details>
      {!preview.signersPending && !covered && (
        <p className={unchecked ? "note warn" : "error"}>
          The balance does not cover a fee of {formatAmount(preview.estimatedFee)}.
        </p>
      )}
      {review.warnings.map((warning) => (
        <p key={warning} className="note warn">
          {warning}
        </p>
      ))}
      {review.predict !== undefined && (
        <dl className="facts unchecked">
          <dt>Fault</dt>
          <dd>{CHANGE_FAULTS.find((fault) => fault.id === review.fault)?.label}</dd>
          <dt>Nonce, signers</dt>
          <dd className="num">
            {review.draft.nonce} · {review.draft.signingMode}
          </dd>
          <dt>Expected</dt>
          <dd>{preview.signersPending ? "Awaiting approval" : review.predict(preview).text}</dd>
        </dl>
      )}
      <SigningActions
        plan={review.plan} onPreview={props.onPreview} signing={props.signing} unchecked={unchecked}
        cancelAll={review.mode === "cancelAll"}
        disabled={props.waitingTransactions?.length === 0 || (!preview.signersPending && !covered && !unchecked)}
        scheme={props.scheme} onBack={props.onBack} onConfirm={props.onConfirm}
      />
    </>
  );
}

function actionOf(draft: ChangeDraft, chainId: string): ActionRequest {
  return {
    chainId,
    nonce: draft.nonce,
    price: draft.price,
    signingMode: draft.signingMode,
    // Every change this wallet sends cancels the transfers that wait, as its reviews say.
    action: { kind: "changePolicy", stopActions: true, proposedPolicy: draft.proposedPolicy, tripletIndex: draft.tripletIndex },
  };
}

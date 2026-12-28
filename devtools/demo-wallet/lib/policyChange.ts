/** Build a complete replacement without changing unedited keys, roles, or rule order. */
import { formatAmount, MAX_AMOUNT } from "./amounts";
import { DELAY_SECONDS, formatDuration } from "./duration";
import { type Expectation, expectActionAnswer, refused } from "./faults";
import { MAX_KEYS, type ActivePolicy, type FeeParams, type PendingChange } from "./nodeApi";
import type { KeySlot, PolicyView, SigningMode, Triplet } from "./signer/protocol";

/** Include the first count beyond the protocol limit when testing a policy with checks off. */
export const MAX_TEST_THRESHOLD = MAX_KEYS + 1;

export type PolicyForm = Pick<
  PolicyView,
  "guardian" | "transferTriplets" | "changePolicyTriplets" | "watchers" | "thresholdAsGuardian" | "thresholdAsWatcher"
>;

export function formOf(policy: PolicyView): PolicyForm {
  return {
    guardian: policy.guardian,
    transferTriplets: policy.transferTriplets,
    changePolicyTriplets: policy.changePolicyTriplets,
    watchers: policy.watchers,
    thresholdAsGuardian: policy.thresholdAsGuardian,
    thresholdAsWatcher: policy.thresholdAsWatcher,
  };
}

/** Rule indices matter for signing. Only the watcher addresses have a canonical sort order. */
export function changeFrom(policy: PolicyView, form: PolicyForm): PolicyView {
  return {
    ...policy,
    ...form,
    watchers: form.watchers.map((id) => id.toLowerCase()).sort(),
  };
}

export function delayText(tag: number): string {
  return tag === 0 ? "none" : formatDuration(DELAY_SECONDS[tag]!);
}

export function sameRule(a: Triplet, b: Triplet): boolean {
  return a.delayLevel === b.delayLevel && a.ownerThreshold === b.ownerThreshold && a.guardianRequired === b.guardianRequired;
}

/** Match each item at most once, including duplicate entries in unchecked drafts. */
function matchItems<T>(before: T[], after: T[], equal: (a: T, b: T) => boolean) {
  const left = new Set(before.keys());
  const sources = after.map(item => {
    const index = before.findIndex((candidate, i) => left.has(i) && equal(candidate, item));
    left.delete(index);
    return index;
  });
  return { sources, unmatched: [...left] };
}

function rules(label: string, current: Triplet[], proposed: Triplet[]) {
  const { sources, unmatched } = matchItems(current, proposed, sameRule);
  // Pair edits only within a gap between unchanged rules. Removing the first
  // rule and appending a new one must not mark the rules between them as moved.
  const retained = sources.filter(i => i >= 0);
  const original = [...retained].sort((a, b) => a - b);
  let last = -1;
  const rows = proposed.map((next, i) => {
    const from = sources[i]!;
    if (from === -1) {
      const end = sources.slice(i + 1).find(index => index >= 0) ?? current.length;
      const edit = unmatched.findIndex(index => last < index && index < end);
      const previous = edit < 0 ? undefined : current[unmatched.splice(edit, 1)[0]!];
      return { label: label + " " + (i + 1), previous, next, movedFrom: undefined, changed: true };
    }
    last = from;
    const moved = from !== i && retained.indexOf(from) !== original.indexOf(from);
    return {
      label: label + " " + (i + 1), previous: current[from], next,
      movedFrom: moved ? from + 1 : undefined, changed: moved,
    };
  });
  return [
    ...rows,
    ...unmatched.map(i => ({
      label: label + " " + (i + 1) + (i < proposed.length ? " (removed)" : ""),
      previous: current[i], next: undefined, movedFrom: undefined, changed: true,
    })),
  ];
}

/** A policy to compare. The initial one's keys can be unknown, and it has no fee cap. */
export type ComparedPolicy = Pick<ActivePolicy, keyof PolicyView>;

export function comparePolicies(before: ComparedPolicy, after: ComparedPolicy) {
  const ruleRows = [
    ...rules("Transfer rule", before.transferTriplets, after.transferTriplets),
    ...rules("Policy rule", before.changePolicyTriplets, after.changePolicyTriplets),
  ];
  const watchers = matchItems(before.watchers, after.watchers, (a, b) => a.toLowerCase() === b.toLowerCase());
  const removed = watchers.unmatched.map(i => before.watchers[i]!);
  const added = after.watchers.filter((_, i) => watchers.sources[i] === -1);
  const guardianChanged = before.guardian?.toLowerCase() !== after.guardian?.toLowerCase();
  // An explorer read can omit the initial public key. That does not establish a rotation.
  const keysChanged = before.keys && after.keys ? differentKeys(before.keys, after.keys) : undefined;
  // Count the rows shown in Changes. A watchtower swap or key rotation is one row.
  const count = ruleRows.filter(row => row.changed).length + [
    keysChanged,
    removed.length > 0 || added.length > 0,
    guardianChanged,
    before.thresholdAsGuardian !== after.thresholdAsGuardian,
    before.thresholdAsWatcher !== after.thresholdAsWatcher,
    before.delayedFeeCap !== after.delayedFeeCap,
  ].filter(Boolean).length;
  return { ruleRows, removed, added, keysChanged, guardianChanged, count };
}

/** A null cap is the initial policy's, which delays no transfer. */
export const feeCapText = (cap: string | null) => (cap === null ? "None" : formatAmount(cap));

/** The rules whose transfers can wait: those with a delay, or all if a watchtower's alert can add one. */
const waitingTransferRules = (policy: Pick<PolicyView, "transferTriplets" | "watchers">) =>
  policy.transferTriplets.filter((row) => policy.watchers.length > 0 || row.delayLevel > 0);

export const isTransferDelayPossible = (policy: Pick<PolicyView, "transferTriplets" | "watchers">) =>
  waitingTransferRules(policy).length > 0;

/**
 * What the user should know about the delayed fee cap of a draft. `minPrice` is the network's
 * lowest price in base units per unit of gas. `maxTxGas` is the most gas a transaction can use,
 * `undefined` while the signer has not given it: no note then compares the cap to a fee.
 */
export function feeCapNotes(
  draft: Pick<PolicyView, "transferTriplets" | "changePolicyTriplets" | "watchers" | "thresholdAsWatcher" | "delayedFeeCap">,
  minPrice: string,
  maxTxGas: number | undefined,
): string[] {
  const notes: string[] = [];
  if (maxTxGas !== undefined && isTransferDelayPossible(draft)) {
    const largestFee = BigInt(maxTxGas) * BigInt(minPrice);
    if (BigInt(draft.delayedFeeCap) < largestFee) {
      notes.push(`A transfer can cost up to ${formatAmount(largestFee)} at the minimum price. One that costs more than this cap is refused if it has to wait.`);
    }
  }
  const maxDelayedOwnerThreshold = Math.max(0, ...waitingTransferRules(draft).map((row) => row.ownerThreshold));
  const uncappedActions = [
    ...(draft.changePolicyTriplets.some((row) => !row.guardianRequired && row.ownerThreshold <= maxDelayedOwnerThreshold)
      ? ["change this policy"] : []),
    ...(draft.thresholdAsWatcher !== null && draft.thresholdAsWatcher <= maxDelayedOwnerThreshold ? ["send alerts"] : []),
  ];
  if (maxDelayedOwnerThreshold > 0 && uncappedActions.length > 0) {
    notes.push(`Owner keys that can sign a waiting transfer can also ${uncappedActions.join(" and ")} alone. The cap does not limit those fees, so whoever steals the keys can still spend the balance on fees.`);
  }
  return notes;
}

/** Inserting a key can move all later keys in canonical order. Match by primary, then by slot. */
export function sameSlot(a: KeySlot | undefined, b: KeySlot | undefined): boolean {
  return !!a && !!b && a.schemeType === b.schemeType && a.publicKey.toLowerCase() === b.publicKey.toLowerCase();
}

export function matchingKey(keys: PolicyView["keys"], slots: KeySlot[]) {
  return keys.find(key => sameSlot(key.slots[0], slots[0]));
}

function differentKeys(before: PolicyView["keys"], after: PolicyView["keys"]): boolean {
  return before.length !== after.length || before.some(({ slots }) => {
    const proposed = matchingKey(after, slots);
    return !proposed || slots.length !== proposed.slots.length ||
      slots.some((slot, position) => !sameSlot(slot, proposed.slots[position]));
  });
}

export function ownersText(count: number | null): string {
  if (count === null) return "Off";
  return count === 1 ? "1 owner" : count + " owners";
}

export function ruleSigners(rule: Triplet): string {
  if (rule.ownerThreshold === 0 && rule.guardianRequired) return "Guardian";
  return ownersText(rule.ownerThreshold) + (rule.guardianRequired ? " and guardian" : "");
}

export function ruleDelay(rule: Triplet): string {
  return rule.delayLevel === 0 ? "immediate" : delayText(rule.delayLevel);
}

export function describeRule(rule: Triplet): string {
  return ruleSigners(rule) + " · " + ruleDelay(rule);
}

export function describeChange(change: PolicyView, labelOf: (address: string) => string): string[] {
  return [
    ...change.transferTriplets.map((row, i) => "Transfer " + (i + 1) + " · " + describeRule(row)),
    ...change.changePolicyTriplets.map((row, i) => "Policy " + (i + 1) + " · " + describeRule(row)),
    "Guardian · " + (change.guardian ? labelOf(change.guardian) : "none"),
    "Watchers · " + (change.watchers.map(labelOf).join(", ") || "none"),
    "Guardian signing · " + (change.thresholdAsGuardian ?? "disabled"),
    "Alert signing · " + (change.thresholdAsWatcher ?? "disabled"),
    "Delayed fee cap · " + feeCapText(change.delayedFeeCap),
  ];
}

export interface ChangeContext {
  address: string;
  policy: PolicyView;
  nonce: number;
  pending?: PendingChange;
  now: number;
  params: FeeParams;
}

export interface ChangeDraft {
  nonce: number;
  price: string;
  signingMode: SigningMode;
  tripletIndex: number;
  proposedPolicy: PolicyView;
}

export function brokenChangeRule(draft: ChangeDraft, context: ChangeContext) {
  if (draft.proposedPolicy.guardian === context.address) {
    return { refusal: "INVALID_ACCOUNT_POLICY", text: "An account cannot guard itself." };
  }
  if (BigInt(draft.price) > BigInt(context.params.maxPrice)) {
    return { refusal: "PRICE_ABOVE_MAXIMUM", text: "The price exceeds the network maximum." };
  }
  const row = context.policy.changePolicyTriplets[draft.tripletIndex];
  if (!row) return { refusal: "INVALID_TRIPLET_INDEX", text: "This account has no such change rule." };
  if (row.ownerThreshold === 0 || row.guardianRequired !== (draft.signingMode === "both")) {
    return { refusal: "SIGNATURE_COUNT_MISMATCH", text: "The selected rule requires different signatures." };
  }
  return brokenReplacementRule(row, context.pending, context.now);
}

/**
 * The rule of the node's that a change under `row` breaks by replacing `pending`, the change that
 * waits, at the head's timestamp `now`; `undefined` for none, or with no change waiting. A
 * recovery is a change too, and replaces one the same way.
 */
export function brokenReplacementRule(
  row: Triplet,
  pending: PendingChange | undefined,
  now: number,
): { refusal: string; text: string } | undefined {
  if (!pending) return undefined;
  const delaySeconds = DELAY_SECONDS[row.delayLevel]!;
  const previousDelaySeconds = pending.ownDueAt - pending.requestedAt;
  if (delaySeconds > previousDelaySeconds) {
    return { refusal: "CHANGE_DELAY_LONGER_THAN_PENDING", text: "A longer delay cannot replace the pending change." };
  }
  if (delaySeconds === previousDelaySeconds && now < pending.requestedAt + 300) {
    return { refusal: "CHANGE_REPLACEMENT_TOO_EARLY", text: "Wait five minutes to replace a change with the same delay." };
  }
  return undefined;
}

export type ChangeFaultId =
  | "none"
  | "spentNonce"
  | "nonceAhead"
  | "unknownRule"
  | "namesItself"
  | "withoutGuardian"
  | "longerDelay"
  | "insideSpacing"
  | "priceAboveMaximum"
  | "badSignature"
  | "truncated";

export interface ChangeFault {
  id: ChangeFaultId;
  label: string;
  detail: string;
}

export const CHANGE_FAULTS: readonly ChangeFault[] = [
  { id: "none", label: "No fault", detail: "The change as you built it, sent even when a check would stop it." },
  { id: "spentNonce", label: "Spent nonce", detail: "The nonce before the account's." },
  { id: "nonceAhead", label: "Nonce ahead", detail: "The nonce after the account's." },
  { id: "unknownRule", label: "Unknown rule", detail: "Sign for a change rule the account does not list." },
  { id: "namesItself", label: "Names itself", detail: "Name this account as its own guardian." },
  { id: "withoutGuardian", label: "Missing guardian", detail: "Omit a required guardian signature." },
  { id: "longerDelay", label: "Longer delay", detail: "Replace a pending change with a slower one." },
  { id: "insideSpacing", label: "Inside the spacing", detail: "Replace an equal delay before five minutes pass." },
  { id: "priceAboveMaximum", label: "Price above maximum", detail: "One base unit above the network maximum." },
  { id: "badSignature", label: "Broken signature", detail: "One bit of the last signature flipped." },
  { id: "truncated", label: "Truncated bytes", detail: "The encoding without its last byte." },
];

function faultIndex(id: ChangeFaultId, context: ChangeContext): number | undefined {
  const rows = context.policy.changePolicyTriplets;
  const pending = context.pending;
  switch (id) {
    case "unknownRule":
      return rows.length < 6 ? rows.length : undefined;
    case "withoutGuardian":
      return rows.findIndex((row) => row.guardianRequired && row.ownerThreshold === 1);
    case "longerDelay":
      return pending && rows.findIndex((row) =>
        row.ownerThreshold === 1 && DELAY_SECONDS[row.delayLevel]! > pending.ownDueAt - pending.requestedAt,
      );
    case "insideSpacing":
      return pending && context.now < pending.requestedAt + 300 ? pending.tripletIndex : undefined;
    default:
      return 0;
  }
}

export function changeFaultUnavailable(id: ChangeFaultId, context: ChangeContext): string | undefined {
  if (id === "spentNonce" && !context.nonce) return "The account has no spent nonce.";
  if (id === "priceAboveMaximum" && BigInt(context.params.maxPrice) === MAX_AMOUNT) return "No higher price can be encoded.";
  const index = faultIndex(id, context);
  if (index === undefined || index < 0) return "No matching rule or pending change.";
  return undefined;
}

export function applyChangeFault(id: ChangeFaultId, draft: ChangeDraft, context: ChangeContext): ChangeDraft {
  switch (id) {
    case "spentNonce":
      return { ...draft, nonce: Math.max(context.nonce - 1, 0) };
    case "nonceAhead":
      return { ...draft, nonce: context.nonce + 1 };
    case "namesItself":
      return { ...draft, proposedPolicy: { ...draft.proposedPolicy, guardian: context.address } };
    case "unknownRule":
    case "withoutGuardian":
    case "longerDelay":
    case "insideSpacing": {
      const tripletIndex = faultIndex(id, context) ?? draft.tripletIndex;
      const both = context.policy.changePolicyTriplets[tripletIndex]?.guardianRequired && id !== "withoutGuardian";
      return { ...draft, tripletIndex, signingMode: both ? "both" : "owner" };
    }
    case "priceAboveMaximum":
      return { ...draft, price: (BigInt(context.params.maxPrice) + 1n).toString() };
    default:
      return draft;
  }
}

export function expectChangeAnswer(
  id: ChangeFaultId,
  draft: ChangeDraft,
  context: ChangeContext,
  covered: boolean,
  hasPending: boolean,
): Expectation {
  const broken = brokenChangeRule(draft, context);
  const refusal = broken && refused(broken.refusal, broken.text);
  const bodyError = broken?.refusal === "INVALID_ACCOUNT_POLICY" || broken?.refusal === "PRICE_ABOVE_MAXIMUM";
  return expectActionAnswer({
    bytes: id === "truncated" ? "malformed" : id === "badSignature" ? "badSignature" : undefined,
    sentNonce: draft.nonce,
    accountNonce: context.nonce,
    bodyRefusal: bodyError ? refusal : undefined,
    rule: bodyError ? undefined : refusal,
    covered,
    balanceCovers: "the fee",
    hasPending,
  });
}

/** A watcher changes its level explicitly. Lowering waits for the current level's duration. */
import { DELAY_SECONDS, formatDuration } from "./duration";
import { type Expectation, expectActionAnswer, refused } from "./faults";
import { type AccountAlert, type NodeApi, type AccountState, accountIn } from "./nodeApi";

export const ALERT_LEVELS = [0, 3, 4, 5, 6, 7, 8, 9];

export function loweringAllowedAt(alert: AccountAlert): number {
  return alert.levelSetAt + DELAY_SECONDS[alert.level]!;
}

export function longestActiveStep(followed: readonly (AccountAlert | undefined)[]): number | undefined {
  const longest = Math.max(0, ...followed.map((alert) => DELAY_SECONDS[alert?.level ?? 0]!));
  return longest || undefined;
}

/** A broken rule of an alert: the refusal the node gives it, and why, for a person. */
export interface BrokenAlertRule {
  refusal: string;
  text: string;
}

/** What an alert's rules read of the sender and the network. */
export interface AlertContext {
  threshold: number | null;
  /** The sender's alert, as its record holds it. */
  alert: AccountAlert | undefined;
  /** The time the node judges a submission at: the head's timestamp, in seconds. */
  now: number;
}

/** The first rule an alert to `level` breaks, in the node's order; `undefined` when it keeps them. */
export function brokenAlertRule(level: number, context: AlertContext): BrokenAlertRule | undefined {
  if (!ALERT_LEVELS.includes(level)) {
    return { refusal: "INVALID_ALERT_LEVEL", text: "Select a permitted duration or clear the alert." };
  }
  if (context.threshold === null) {
    return { refusal: "ROLE_DISABLED", text: "Enable alerts in the account policy first." };
  }
  if (context.threshold !== 1) {
    return { refusal: "SIGNATURE_COUNT_MISMATCH", text: "This wallet signs with one watcher key." };
  }
  const active = context.alert;
  if (level === (active?.level ?? 0)) {
    return { refusal: "ALERT_LEVEL_UNCHANGED", text: "This account already has that alert level." };
  }
  if (active && level < active.level && context.now < loweringAllowedAt(active)) {
    return { refusal: "ALERT_LOWERING_TOO_EARLY", text: "Wait for the current alert duration before lowering or clearing it." };
  }
  return undefined;
}

export type AlertFaultId =
  | "none"
  | "spentNonce"
  | "nonceAhead"
  | "clear"
  | "repeatLevel"
  | "badSignature"
  | "truncated";

export interface AlertFault {
  id: AlertFaultId;
  label: string;
  detail: string;
}

export const ALERT_FAULTS: readonly AlertFault[] = [
  { id: "none", label: "No fault", detail: "The alert as you built it, sent even when a check would stop it." },
  { id: "spentNonce", label: "Spent nonce", detail: "The nonce before the account's." },
  { id: "nonceAhead", label: "Nonce ahead", detail: "The nonce after the account's." },
  { id: "clear", label: "Clear alert", detail: "Request a clear even during the minimum duration." },
  { id: "repeatLevel", label: "Repeat active level", detail: "The level of the alert that is active, again." },
  { id: "badSignature", label: "Broken signature", detail: "One bit of the last signature flipped." },
  { id: "truncated", label: "Truncated bytes", detail: "The encoding without its last byte." },
];

/** Why `id` cannot apply now to an account at `nonce` whose alert is `active`; `undefined` when it can. */
export function alertFaultUnavailable(id: AlertFaultId, nonce: number, active: AccountAlert | undefined): string | undefined {
  switch (id) {
    case "spentNonce":
      return nonce === 0 ? "The account has sent nothing yet, so it has no spent nonce." : undefined;
    case "repeatLevel":
      return active === undefined ? "Needs an active alert of this account: raise one first, then this." : undefined;
    default:
      return undefined;
  }
}

/** An alert as the wallet signs it. */
export interface AlertDraft {
  nonce: number;
  level: number;
}

/** `draft` with the fault `id` put in it; faults in the bytes leave it as it is. */
export function applyAlertFault(
  id: AlertFaultId,
  draft: AlertDraft,
  nonce: number,
  active: AccountAlert | undefined,
): AlertDraft {
  switch (id) {
    case "spentNonce":
      return { ...draft, nonce: Math.max(nonce - 1, 0) };
    case "nonceAhead":
      return { ...draft, nonce: nonce + 1 };
    case "clear":
      return { ...draft, level: 0 };
    case "repeatLevel":
      return { ...draft, level: active?.level ?? draft.level };
    default:
      return draft;
  }
}

/**
 * What the node should answer `draft` (as signed, with the fault `id`), sent by an account at
 * `nonce` in `context`, where `covered` says whether its balance covers the most the fee can be
 * and `hasPending` whether the wallet has a submission at this nonce.
 */
export function expectAlertAnswer(
  id: AlertFaultId,
  draft: AlertDraft,
  nonce: number,
  context: AlertContext,
  covered: boolean,
  hasPending: boolean,
): Expectation {
  const broken = brokenAlertRule(draft.level, context);
  return expectActionAnswer({
    bytes: id === "truncated" ? "malformed" : id === "badSignature" ? "badSignature" : undefined,
    sentNonce: draft.nonce,
    accountNonce: nonce,
    rule: broken === undefined ? undefined : refused(broken.refusal, `Refused: ${broken.text}`),
    covered,
    balanceCovers: "the fee",
    hasPending,
  });
}

export function levelText(level: number): string {
  return level === 0 ? "Clear alert" : `Level ${level} · ${formatDuration(DELAY_SECONDS[level]!)}`;
}

/**
 * The longest step among the alerts, active at the head `account` was read at, of the watchtowers
 * it follows; `undefined` when none is active.
 */
export async function followedAlertStep(
  api: NodeApi,
  account: AccountState,
): Promise<number | undefined> {
  const policyState = account.policyState;
  if (policyState.inForce.watchers.length === 0) return undefined;
  const towers = await api.accounts(policyState.inForce.watchers, account.headHash);
  const alerts = policyState.inForce.watchers.map((address) => accountIn(towers, address).alert);
  return longestActiveStep(alerts);
}

/**
 * The transactions this browser sent, kept across reloads. A refusal lives only here: the node
 * keeps no record of what it refused.
 */

import type { AccountState, SubmitOutcome, TxStatus } from "./nodeApi";

/** One transfer of a sent transaction. */
export interface SentTransfer {
  to: string;
  /** In base units, a decimal string. */
  amount: string;
}

/** One transaction this browser sent. */
export interface SentTransaction {
  /**
   * A transaction from the person's account, paying up to 16 recipients; a mint: one
   * transfer from the faucet to them; a guardian setup, the owner-signed change at nonce 0 that
   * installs the account's guardian and delays; another change of the account's policy; or a
   * watchtower's alert. The last three pay no one.
   */
  kind: "transfer" | "mint" | "setup" | "change" | "alert";
  /** The transaction's hash, 0x hex. */
  hash: string;
  /** The name of the account that sent it, as the wallet shows it. */
  fromLabel: string;
  from: string;
  /** The sender's nonce the transaction used. */
  nonce: number;
  /**
   * Its transfers in strictly increasing address order, one per recipient.
   * None for a guardian setup, a policy change or an alert.
   */
  transfers: SentTransfer[];
  /** The sum of the transfers' amounts, a decimal string. */
  amount: string;
  /** The gas the wallet computed for it; `undefined` for a payout, whose fee the wallet does not know. */
  gas: number | undefined;
  /** The most it could pay, a decimal string; `undefined` as `gas`. */
  maxFee: string | undefined;
  /** When it was submitted, in milliseconds since the Unix epoch. */
  sentAt: number;
  /** How long the signature took, in milliseconds; 0 for a payout, which this browser did not sign. */
  signingMs: number;
  /** The node's answer to the submission. */
  answer: SubmitOutcome;
  /**
   * The fault the wallet put in it on purpose, with its checks off (`lib/faults.ts`), as the
   * picker names it; absent for a transaction sent as built.
   */
  fault?: string | undefined;
  /** The signer's preview of a delay. Once included, the receipt determines when amounts move. */
  waits?: boolean;
  /**
   * Only for a mint that a faucet service pays: whether the faucet still names this transaction as
   * the one that carries the payout, or gave it up. A given-up one can reach a block after all.
   */
  payout?: "current" | "given-up" | undefined;
  /** What a policy change sets, one line per field, as the wallet described it when it was sent. */
  change?: string[];
  /** The user resubmitted the policy from Activity to cancel waiting transfers. */
  cancellation?: boolean;
  /** The level an alert raises the watchtower's alert to. */
  alertLevel?: number;
  /** The guardian that co-signed it, as the wallet names it; absent for one the owner signed alone. */
  coSignedBy?: string | undefined;
  /** The latest status read; `undefined` until the first read. */
  status: TxStatus | undefined;
}

/** How many sent transactions the wallet keeps. */
export const MAX_SENT_KEPT = 100;

/** Absence from the chain says nothing about eviction. Poll until inclusion and any release. */
export function isOpen(sent: SentTransaction): boolean {
  if (sent.answer.kind === "refused") return false;
  return sent.status?.kind !== "included" || sent.status.delayed?.state === "waiting";
}

/** Recheck the sender's later receipts alongside a wait to see whether a policy change canceled it. */
export function hashesToPoll(log: SentTransaction[], rechecks: ReadonlySet<string>): string[] {
  const firstWait = new Map<string, number>();
  for (const entry of log) {
    if (entry.status?.kind !== "included" || entry.status.delayed?.state !== "waiting") continue;
    const earliestNonce = firstWait.get(entry.from);
    if (earliestNonce === undefined || entry.nonce < earliestNonce) firstWait.set(entry.from, entry.nonce);
  }
  return log.filter(entry => {
    const nonce = firstWait.get(entry.from);
    return isOpen(entry) || rechecks.has(entry.hash) ||
      (nonce !== undefined && entry.nonce > nonce && entry.status?.kind === "included");
  }).map(entry => entry.hash);
}

/** Hold the nonce only until the first status read. An absent transaction might have been evicted. */
export function holdsNonce(sent: SentTransaction): boolean {
  return sent.answer.kind !== "refused" && sent.status === undefined;
}

/** How much an answer says the node may hold the transaction: a refusal least. */
const ANSWER_RANK: Record<SubmitOutcome["kind"], number> = { refused: 0, unconfirmed: 1, accepted: 2 };

/**
 * One transaction sent twice, `older` then `newer`, as one entry. A transaction's hash covers
 * its body and not its signature, so the same transfer at the same nonce, sent again, has the
 * same hash. The entry takes the answer that says most that the node may hold it (accepted over
 * unconfirmed over refused), the newer of equals. When that is `newer`'s, so is the status, and a
 * previously refused entry is asked about again; one `older`
 * read in a block keeps that status until `newer` has one. It keeps
 * `older`'s send time, when the transaction first went out.
 */
export function mergeSends(older: SentTransaction, newer: SentTransaction): SentTransaction {
  const newerWins = ANSWER_RANK[newer.answer.kind] >= ANSWER_RANK[older.answer.kind];
  const winner = newerWins ? newer : older;
  // The fault goes with the answer: a broken copy that was refused and a sound one the node took
  // share the body's hash.
  return {
    ...older,
    answer: winner.answer,
    // A copy sent again after the first was in a block has no status yet: the block's stays, so
    // the entry neither loses its height nor holds the account's nonce until the next poll.
    status: winner.status ?? (older.status?.kind === "included" ? older.status : undefined),
    fault: winner.fault,
    cancellation: winner.cancellation,
    payout: winner.payout,
    sentAt: Math.min(older.sentAt, newer.sentAt),
  };
}

/**
 * What makes a log entry one entry: its transaction, and for a payout its recipient too, since one
 * transaction of the faucet can pay several accounts of this browser.
 */
function entryKey(sent: SentTransaction): string {
  return sent.payout === undefined ? sent.hash : `${sent.hash} ${sent.transfers[0]?.to}`;
}

/**
 * `log` with `sent` first, keeping at most [`MAX_SENT_KEPT`]. An entry already in the log (the same
 * [`entryKey`], sent again) stays one entry, where it was, merged by [`mergeSends`].
 */
export function withSent(log: SentTransaction[], sent: SentTransaction): SentTransaction[] {
  const index = log.findIndex((entry) => entryKey(entry) === entryKey(sent));
  if (index === -1) {
    return [sent, ...log].slice(0, MAX_SENT_KEPT);
  }
  return log.map((entry, at) => (at === index ? mergeSends(entry, sent) : entry));
}

/**
 * The entries of `stored` and of `held`, one per [`entryKey`], newest first, keeping at most
 * [`MAX_SENT_KEPT`]. Where both hold the same entry, `held`'s wins: the tab's own poll keeps its
 * statuses. A tab writes its log through this, so one that loaded before another tab sent never
 * erases what that tab sent, and a log that holds one transaction twice, from before `withSent`
 * kept one entry per key, holds it once again, merged by [`mergeSends`] in send-time order.
 */
export function mergeSentLogs(stored: SentTransaction[], held: SentTransaction[]): SentTransaction[] {
  const byKey = new Map<string, SentTransaction>();
  for (const sent of [...stored, ...held]) {
    const other = byKey.get(entryKey(sent));
    byKey.set(
      entryKey(sent),
      other === undefined ? sent : other.sentAt > sent.sentAt ? mergeSends(sent, other) : mergeSends(other, sent),
    );
  }
  return [...byKey.values()]
    .sort((first, second) => second.sentAt - first.sentAt || first.hash.localeCompare(second.hash))
    .slice(0, MAX_SENT_KEPT);
}

/**
 * `log` once the faucet service names `current` as the transaction that carries the payout of
 * `recipient`, or none (`undefined`). The other transactions it named before are given up. They stay
 * in the log, since a removed entry would come back from storage or from another tab.
 */
export function withPayout(
  log: SentTransaction[],
  recipient: string,
  current: SentTransaction | undefined,
): SentTransaction[] {
  const marked = log.map((entry): SentTransaction =>
    entry.payout === undefined || entry.transfers[0]?.to !== recipient
      ? entry
      : { ...entry, payout: entry.hash === current?.hash ? "current" : "given-up" });
  const isLogged = current !== undefined && marked.some((entry) => entryKey(entry) === entryKey(current));
  return current === undefined || isLogged ? marked : withSent(marked, current);
}

/** `log` with the statuses in `statuses` applied by hash. */
export function withStatuses(
  log: SentTransaction[],
  statuses: Map<string, TxStatus>,
): SentTransaction[] {
  return log.map((sent) => {
    const status = statuses.get(sent.hash);
    return status === undefined ? sent : { ...sent, status };
  });
}

/** The words the wallet shows for where `sent` is. */
export function describeSent(sent: SentTransaction): string {
  if (sent.answer.kind === "refused") {
    return `Refused: ${sent.answer.reason}`;
  }
  const status = sent.status;
  if (status === undefined) {
    if (sent.answer.kind === "unconfirmed") {
      return `Submission is unconfirmed (${sent.answer.reason}). Asking for its status`;
    }
    return sent.answer.where === "included" ? "In a block" : "In the pool, waiting for a block";
  }
  if (status.kind === "absent") return "Awaiting inclusion";
  return status.depth <= 1
    ? `In block ${status.height.toLocaleString("en-US")}`
    : `In block ${status.height.toLocaleString("en-US")}, ${status.depth} deep`;
}

/** The status pill a sent transaction shows, by name. */
export type SentPill =
  | "Included"
  | "Pending"
  | "Unconfirmed"
  | "Replaced"
  | "Refused"
  | "Delayed"
  | "Canceled"
  | "Uncertain"
  | "Released"
  | "Dropped";

/**
 * `seconds` since the Unix epoch as a time of day in UTC: "14:03:20 UTC". Past the range of a
 * `Date`, the seconds themselves: "9000000000000 s".
 */
export function utcTime(seconds: number): string {
  const date = new Date(seconds * 1000);
  // Past the range of a date, as a malformed status could give: the seconds themselves.
  if (Number.isNaN(date.getTime())) return `${seconds} s`;
  // From the UTC fields: an ISO string has six-digit years past 9999, which no fixed slice reads.
  const twoDigits = (value: number) => String(value).padStart(2, "0");
  return `${twoDigits(date.getUTCHours())}:${twoDigits(date.getUTCMinutes())}:${twoDigits(date.getUTCSeconds())} UTC`;
}

/** Where a sent transaction stands, for its Activity row. */
export interface SentState {
  pill: SentPill;
  /** Whether it may still reach a block: the row reads "Sending", not "Sent". */
  inFlight: boolean;
  /** Where it is, in a few words: "block 119", "in the pool". */
  where: string;
  /** A sentence for its details, when there is more to say; `undefined` otherwise. */
  note: string | undefined;
}

/** An advanced sender nonce proves replacement only at the same head as the absent status. */
export function sentState(
  sent: SentTransaction,
  sender?: Pick<AccountState, "nonce" | "headHash">,
  cancellation?: "canceled" | "unknown",
): SentState {
  if (sent.answer.kind === "refused") {
    return { pill: "Refused", inFlight: false, where: "refused", note: `The node refused it: ${sent.answer.reason}.` };
  }
  const status = sent.status;
  if (status === undefined && sent.answer.kind === "unconfirmed") {
    return {
      pill: "Unconfirmed",
      inFlight: true,
      where: "unconfirmed",
      note: `Submission is unconfirmed (${sent.answer.reason}). The wallet asks for its status at each block.`,
    };
  }
  const kind = status?.kind ?? (sent.answer.kind === "accepted" ? sent.answer.where : "pool");
  switch (kind) {
    case "included": {
      const where = status?.kind === "included" ? `block ${status.height.toLocaleString("en-US")}` : "in a block";
      const delayed = status?.kind === "included" ? status.delayed : undefined;
      switch (delayed?.state) {
        case undefined:
          return { pill: "Included", inFlight: false, where, note: undefined };
        case "waiting":
          if (cancellation === "unknown") {
            return {
              pill: "Uncertain",
              inFlight: true,
              where,
              note: "The wallet cannot confirm whether a policy change canceled this transfer. It will keep checking for the final outcome.",
            };
          }
          if (cancellation === "canceled") {
            return {
              pill: "Canceled",
              inFlight: false,
              where,
              note: "A policy change canceled this transfer. Only the fee was charged. The status will change to Dropped when a block processes it.",
            };
          }
          return {
            pill: "Delayed",
            inFlight: true,
            where: `${where}, releases at ${utcTime(delayed.releaseAt)}`,
            note: `The fee is paid. This transfer is eligible for release at ${utcTime(
              delayed.releaseAt,
            )}. A policy change before release cancels it.`,
          };
        case "released":
          return {
            pill: "Released",
            inFlight: false,
            where,
            note: `A block released this transfer at ${utcTime(delayed.releaseAt)} or later.`,
          };
        case "dropped":
          return {
            pill: "Dropped",
            inFlight: false,
            where,
            note:
              delayed.reason === "insufficient_funds"
                ? "At its release the balance did not cover the amounts, so the transfers were dropped. The fee was paid; the amounts never left."
                : "A policy change canceled this transfer. Only the fee was charged.",
          };
      }
    }
    case "absent":
      if (status?.kind === "absent" && sender?.headHash !== undefined && sender.headHash === status.headHash && sender.nonce > sent.nonce) {
        return {
          pill: "Replaced",
          inFlight: false,
          where: "not included",
          note: `Nonce ${sent.nonce} went to another transaction, so this one can never be included. Nothing was charged for it.`,
        };
      }
      return { pill: "Pending", inFlight: true, where: "awaiting inclusion", note: undefined };
    case "pool":
      return { pill: "Pending", inFlight: true, where: "in the pool", note: undefined };
  }
}

/** The distinct recipients of `sent`, in the order its transfers first name them. */
export function recipientsOf(sent: SentTransaction): string[] {
  return [...new Set(sent.transfers.map((transfer) => transfer.to))];
}

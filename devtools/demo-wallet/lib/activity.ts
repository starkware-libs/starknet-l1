/**
 * An account's activity, as the wallet lists it: its transfers out, its mints, what it received,
 * and what left it from somewhere else, newest first. Built from the log of what this browser sent
 * and the balance changes it saw.
 */

import type { BalanceChange } from "./balanceHistory";
import type { AccountState } from "./nodeApi";
import type { SentTransaction } from "./sentLog";

/** One line of an account's activity. `at` orders them, in milliseconds since the Unix epoch. */
export type ActivityItem =
  | { kind: "sent"; at: number; entry: SentTransaction; cancellation?: "canceled" | "unknown" }
  | { kind: "minted"; at: number; entry: SentTransaction }
  | {
      kind: "received";
      at: number;
      change: BalanceChange;
      /** What the change paid in from others, in base units, a decimal string. */
      amount: string;
      /** Whether the change also holds this browser's transfer: `amount` is then net of its fee. */
      besideMyTransfer: boolean;
    }
  | { kind: "elsewhere"; at: number; change: BalanceChange }
  /** A change from a block that replaced the head block at the same height: shown as it is. */
  | { kind: "replaced"; at: number; change: BalanceChange };

/** Only outgoing transfers already queued for release can be canceled by a policy change. */
export function waitingTransfer(item: ActivityItem): SentTransaction | undefined {
  if (item.kind !== "sent" || item.cancellation || item.entry.kind !== "transfer" || item.entry.answer.kind === "refused") return;
  const { status } = item.entry;
  return status?.kind === "included" && status.delayed?.state === "waiting" ? item.entry : undefined;
}

/**
 * The activity of the account at `address`, newest first.
 *
 * - A mint shows once, as a mint, and not again as an amount received in its block.
 * - A faucet service's payout shows once its transaction's status is read, so that its row takes
 *   the place of the amount received. A transaction the faucet gave up shows only if a block has it.
 * - A change that moved the account's nonce is its own transaction when this browser sent one at
 *   that nonce that the chain includes or whose status has not been read. Otherwise it was sent from
 *   somewhere else: the wallet points it out, since two people on one account race each other's
 *   nonces.
 * - What else a change paid in shows as received. Beside this browser's transfers, the change is
 *   their amounts out, their fees out, and the rest in, so what shows is the rest net of the fees,
 *   when it is above zero: the API reports no fee per transaction to take it apart further. A
 *   transfer that waits pays only its fee in the block that includes it, and its amounts in the
 *   block that releases it, which moves no nonce: the change that holds that block, by the
 *   height the wallet read for it, took them, and what else it paid in shows beside them. Until
 *   that height is read, what the change paid in is netted against the release.
 * - A change that moved the nonce back, as undoing a block does, is none of these.
 * - A change from a block that replaced the head block at the same height shows as such, with no
 *   reading of what it holds: balances alone cannot tell what the old block and the new one each
 *   held, so the wallet does not guess.
 */
export function activityOf(
  address: string,
  sent: SentTransaction[],
  changes: BalanceChange[],
  account?: Pick<AccountState, "headHash" | "waitingFees" | "nonce">,
): ActivityItem[] {
  // A policy change, guardian setup included, moves the nonce as a transfer does, and pays no one.
  const mine = sent.filter((entry) => entry.kind !== "mint" && entry.from === address);
  const mints = sent.filter((entry) => entry.kind === "mint" && paysTo(entry, address) && countsAsMint(entry));
  // An absent transaction cannot explain a nonce change on the current chain.
  const myTransfers = new Map<number, SentTransaction>();
  const includedNonces = new Set<number>();
  let canceledBefore = 0;
  for (const entry of mine) {
    if (entry.answer.kind === "refused" || entry.status?.kind === "absent") continue;
    if (account && entry.status?.kind === "included" && entry.status.headHash === account.headHash) {
      includedNonces.add(entry.nonce);
      // Every policy change this wallet sends sets `stopActions`.
      if (entry.kind === "change" || entry.kind === "setup") canceledBefore = Math.max(canceledBefore, entry.nonce);
    }
    const held = myTransfers.get(entry.nonce);
    if (held === undefined || entry.sentAt > held.sentAt) myTransfers.set(entry.nonce, entry);
  }
  // An included mint is in the change that first showed its block, which need not end at it:
  // reads can skip blocks. That is the oldest change seen after the mint was sent whose blocks
  // hold the mint's block: after the chain went back (a devnet that started over), a later change
  // can hold the same height without holding the mint. When no kept change qualifies (dropped
  // from the bounded list, or before the wallet tracked the account), it is taken out of none.
  const oldestFirst = [...changes].sort((first, second) => first.seenAt - second.seenAt);
  const mintedIn = new Map<BalanceChange, bigint>();
  for (const entry of mints) {
    if (entry.status?.kind !== "included") continue;
    const height = entry.status.height;
    const holding = oldestFirst.filter((candidate) => holdsBlock(candidate, height));
    // The wallet can see the change before the faucet service names the payout's transaction.
    const change = holding.find((candidate) => candidate.seenAt >= entry.sentAt)
      ?? (entry.payout === undefined ? undefined : holding.at(-1));
    if (change !== undefined) {
      mintedIn.set(change, (mintedIn.get(change) ?? 0n) + BigInt(entry.amount));
    }
  }
  // A transfer that waited moved its amounts in the block that released it, which moves no
  // nonce: the change that holds that block took them, beside whatever else it paid in. One
  // change only, as for a mint: after a restart, kept changes may overlap at that height.
  const releasedIn = new Map<BalanceChange, bigint>();
  for (const entry of mine) {
    const delayed = entry.status?.kind === "included" ? entry.status.delayed : undefined;
    if (delayed?.state !== "released" || delayed.blockHeight === undefined) continue;
    const height = delayed.blockHeight;
    const change = oldestFirst.find((candidate) => candidate.seenAt >= entry.sentAt && holdsBlock(candidate, height));
    if (change !== undefined) {
      releasedIn.set(change, (releasedIn.get(change) ?? 0n) + BigInt(entry.amount));
    }
  }
  // A gap can hide a cancellation from another wallet followed by a new wait that refills
  // the cap. Only offer cancellation for waits whose subsequent transactions we can see.
  let knownFrom = account?.nonce ?? 0;
  while (knownFrom > 0 && includedNonces.has(knownFrom - 1)) knownFrom--;
  const items: ActivityItem[] = [
    ...mine.map((entry): ActivityItem => {
      const item = { kind: "sent", at: entry.sentAt, entry } as const;
      const { status } = entry;
      if (status?.kind !== "included" || status.delayed?.state !== "waiting") return item;
      if (!account || account.headHash !== status.headHash) return { ...item, cancellation: "unknown" };
      // Every live wait consumes a positive fee, even when another wallet queued it.
      if (account.waitingFees === "0" || entry.nonce < canceledBefore) return { ...item, cancellation: "canceled" };
      return entry.nonce < knownFrom ? { ...item, cancellation: "unknown" } : item;
    }),
    ...mints.map((entry): ActivityItem => ({ kind: "minted", at: entry.sentAt, entry })),
  ];
  for (const change of changes) {
    if (change.heightBefore === change.height) {
      items.push({ kind: "replaced", at: change.seenAt, change });
      continue;
    }
    const othersIn = BigInt(change.delta) - (mintedIn.get(change) ?? 0n) + (releasedIn.get(change) ?? 0n);
    if (change.nonceAfter > change.nonceBefore) {
      // A change moves the nonce once per transaction it holds, several when reads skipped
      // blocks. It is this browser's only when every one of them is: otherwise the whole change
      // shows as sent from somewhere else, since its parts cannot be told apart.
      const transfers = myTransfersFrom(myTransfers, change.nonceBefore, change.nonceAfter);
      if (transfers === undefined) {
        items.push({ kind: "elsewhere", at: change.seenAt, change });
        continue;
      }
      let netIn = othersIn;
      for (const transfer of transfers) {
        const { status } = transfer;
        const waits = status?.kind === "included" ? status.delayed !== undefined : transfer.waits;
        if (!waits) netIn += BigInt(transfer.amount);
      }
      if (netIn > 0n) {
        items.push({ kind: "received", at: change.seenAt, change, amount: netIn.toString(), besideMyTransfer: true });
      }
    } else if (change.nonceAfter === change.nonceBefore && othersIn > 0n) {
      items.push({ kind: "received", at: change.seenAt, change, amount: othersIn.toString(), besideMyTransfer: false });
    }
  }
  return items.sort((first, second) => second.at - first.at);
}

/**
 * This browser's transfers at every nonce from `nonceBefore` up to `nonceAfter` (exclusive), or
 * `undefined` when one of those nonces has none.
 */
function myTransfersFrom(
  myTransfers: Map<number, SentTransaction>,
  nonceBefore: number,
  nonceAfter: number,
): SentTransaction[] | undefined {
  // More nonces than the log holds entries cannot all be this browser's.
  if (nonceAfter - nonceBefore > myTransfers.size) {
    return undefined;
  }
  const transfers: SentTransaction[] = [];
  for (let nonce = nonceBefore; nonce < nonceAfter; nonce++) {
    const transfer = myTransfers.get(nonce);
    if (transfer === undefined) {
      return undefined;
    }
    transfers.push(transfer);
  }
  return transfers;
}

/**
 * Whether `change` holds block `height`: the blocks after the read before it, up to its own
 * height. A change from a replaced head block holds none, since what it holds is not known.
 */
function holdsBlock(change: BalanceChange, height: number): boolean {
  return change.heightBefore < height && height <= change.height;
}

/**
 * The hashes of the transactions Activity shows as rows of their own for the account at
 * `address`: the transfers it sent and its mints. A transfer into it from another account this
 * browser holds is not one of them: for this account it is received.
 */
export function ownRowHashes(sent: SentTransaction[], address: string): Set<string> {
  return new Set(
    sent
      .filter((entry) => (entry.kind === "mint" ? paysTo(entry, address) && countsAsMint(entry) : entry.from === address))
      .map((entry) => entry.hash),
  );
}

/** Whether `mint` is a row: always, unless a faucet service pays it (see `activityOf`). */
function countsAsMint(mint: SentTransaction): boolean {
  return mint.payout === undefined || mint.status?.kind === "included" ||
    (mint.payout === "current" && mint.status !== undefined);
}

/** Whether one of `sent`'s transfers pays `address`. */
function paysTo(sent: SentTransaction, address: string): boolean {
  return sent.transfers.some((transfer) => transfer.to === address);
}

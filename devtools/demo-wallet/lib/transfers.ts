/**
 * The transfers of one transaction as the Send form holds them: up to `MAX_TRANSFERS` rows of a
 * recipient and an amount, typed or pasted as a list.
 */

import { parseAmountInput } from "./amounts";

/** The most transfers one transaction holds (`starknet-pq-ledger-core`'s transfer body; the signer refuses more). */
export const MAX_TRANSFERS = 16;

/** One row of the Send form, as typed. */
export interface TransferDraft {
  /** A funded index or an address. */
  to: string;
  /**
   * An amount in STRK as typed: decimal digits, which may be grouped by commas, underscores or
   * spaces; `parseAmountInput` reads it.
   */
  amount: string;
}

/**
 * The rows of a pasted list, one transfer per line: a recipient, then an amount, separated by a
 * comma, a tab or spaces. Blank lines are skipped. A line without both parts, or more than
 * `MAX_TRANSFERS` lines, is an error that names it.
 */
export function parseTransferLines(text: string): { rows: TransferDraft[] } | { error: string } {
  const rows: TransferDraft[] = [];
  const lines = text.split(/\r?\n/);
  for (const [index, line] of lines.entries()) {
    const trimmed = line.trim();
    if (trimmed === "") continue;
    const [, to, amount] = /^([^\s,]+)(?:\s*,\s*|\s+)(.+)$/.exec(trimmed) ?? [];
    // Review decides whether zero is allowed based on the wallet's checks setting.
    if (!to || !amount || "error" in parseAmountInput(amount, true)) {
      return { error: `Line ${index + 1} is not a recipient and an amount: "${trimmed}".` };
    }
    rows.push({ to, amount });
  }
  if (rows.length === 0) {
    return { error: "Paste one address and STRK amount per line, separated by a comma." };
  }
  if (rows.length > MAX_TRANSFERS) {
    return { error: `${rows.length} transfers: a transaction holds at most ${MAX_TRANSFERS}.` };
  }
  return { rows };
}

/** The sum of `amounts`, decimal strings of base units. */
export function totalOf(amounts: readonly string[]): bigint {
  return amounts.reduce((sum, amount) => sum + BigInt(amount), 0n);
}

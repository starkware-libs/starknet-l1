/** The accounts a wallet acts for, and the keys behind them. */

import type { SubmitOutcome } from "./nodeApi";
import type { PolicyView, KeySlot } from "./signer/protocol";

/** Which key signs: a devnet's funded account, or a seed this browser drew. */
export type KeyRef =
  | {
      kind: "funded";
      network: number;
      schemes: readonly string[];
      index: number;
    }
  | { kind: "seed"; scheme: string; seed: string };

/**
 * A single-key account whose seed stays in this browser. For devnet use only.
 */
export interface OwnAccount {
  label: string;
  renamedAt?: number;
  scheme: string;
  /** The key's seed, 0x hex of the scheme's seed length. */
  seed: string;
  /** The address the seed gives. */
  address: string;
  /** When it was made, in milliseconds since the Unix epoch. */
  createdAt: number;
}

/**
 * A key this browser made for the account at `address`, by a recovery, a key rotation or a change
 * that adds keys beside the account's: once that change is in force, the account's policy names
 * this key, and it signs for the account. For devnet use only.
 */
export interface ReplacementKey {
  /** The account's address, which the key does not give. */
  address: string;
  scheme: string;
  /** The key's seed, 0x hex of the scheme's seed length. */
  seed: string;
  /** When the change that installs it was sent, in milliseconds since the Unix epoch. */
  createdAt: number;
  /**
   * Set once the change that installs it was refused, so the wallet never signs with the key. The entry stays
   * as a mark, not deleted: another open tab still holds the key and writes it back.
   */
  refused?: true;
}

/**
 * The keys in `stored` and in `held`, each seed once, oldest first: as `mergeOwnAccounts`, since
 * a replacement key may be the only key of its account. A key refused in either stays refused.
 */
export function mergeReplacementKeys(stored: ReplacementKey[], held: ReplacementKey[]): ReplacementKey[] {
  const bySeed = new Map<string, ReplacementKey>();
  for (const key of [...stored, ...held]) {
    const identity = `${key.scheme}/${key.seed}`;
    const refused = key.refused ?? bySeed.get(identity)?.refused;
    bySeed.set(identity, refused ? { ...key, refused } : key);
  }
  return [...bySeed.values()].sort((first, second) => first.createdAt - second.createdAt);
}

/** The keys of `keys` whose change was not refused, which the wallet may sign with. */
export const usableReplacementKeys = (keys: ReplacementKey[]): ReplacementKey[] => keys.filter((key) => !key.refused);

/**
 * The accounts in `stored` and in `held`, each once, oldest first. A tab writes its accounts
 * through this, so one that loaded before another tab made an account never erases it: an
 * account's seed may have no other copy. An account is its key, so two entries of one seed are
 * one account. Keep the held address and the most recent label.
 */
export function mergeOwnAccounts(stored: OwnAccount[], held: OwnAccount[]): OwnAccount[] {
  const bySeed = new Map<string, OwnAccount>();
  for (const account of [...stored, ...held]) {
    const key = `${account.scheme}/${account.seed}`;
    const prior = bySeed.get(key);
    bySeed.set(key, prior?.renamedAt !== undefined && prior.renamedAt > (account.renamedAt ?? 0)
      ? { ...account, label: prior.label, renamedAt: prior.renamedAt }
      : account);
  }
  return [...bySeed.values()].sort(
    (first, second) => first.createdAt - second.createdAt || first.address.localeCompare(second.address),
  );
}

/**
 * `entries` with `address` watched, added by `index` when that is set. An address already
 * watched stays one entry; an index given for it is kept on it, so that the entry is shown
 * under that index, but one it already carries is not replaced. When that changes nothing, it is
 * `entries` itself, so that React keeps the list it has.
 */
export function withWatched<Entry extends { address: string; index: number | undefined }>(
  entries: Entry[],
  entry: Entry,
): Entry[] {
  const held = entries.find((each) => each.address === entry.address);
  if (held === undefined) return [...entries, entry];
  if (held.index !== undefined || entry.index === undefined) return entries;
  return entries.map((each) => (each === held ? { ...held, index: entry.index } : each));
}

/** Which account the wallet acts as. */
export type AccountChoice = { kind: "own"; address: string } | { kind: "funded"; index: number };

/** The account the wallet acts as, with what signs for it. */
export interface ActiveAccount {
  label: string;
  /** One to three characters for the avatar. */
  badge: string;
  address: string;
  /**
   * The first of `ownerKeys`, which prices the account's actions. Its own account sends unless
   * `sender` names another.
   */
  key: KeyRef;
  /**
   * The keys this wallet holds that sign as the account's owner under its policy in force, as
   * last read, `key` first: as many of them sign as a rule asks.
   */
  ownerKeys: KeyRef[];
  /** Its guardian, which co-signs its transfers; `undefined` for an account with none. */
  guardian?: Guardian;
  setup?: PolicyView;
  keySlot: KeySlot;
  /**
   * The account the key signs for when it is not the key's own: `address`, for an account a
   * change made in this browser gave this key (a `ReplacementKey`). Every action of the account
   * names it as its sender.
   */
  sender?: string;
}

/** `request` with `me`'s sender, when its key signs for an account not its own. */
export function withSender<Request extends object>(me: Pick<ActiveAccount, "sender">, request: Request): Request & { sender?: string } {
  return me.sender === undefined ? request : { ...request, sender: me.sender };
}

/** An account's guardian: its address, and the keys the wallet co-signs with, when it has them. */
export interface Guardian {
  address: string;
  label: string;
  /**
   * The guardian's keys the wallet signs with, as many as it approves with. Empty when the wallet
   * does not hold that many: another wallet then approves.
   */
  keys: KeyRef[];
}

/** Whether the wallet signs for `guardian` with a funded devnet key, which anyone can derive. */
export function signsWithDevnetKey(guardian: Guardian): boolean {
  return guardian.keys.some((key) => key.kind === "funded");
}

/** A guardian as its policy in force reads. */
export interface ResolvedGuardian extends Guardian {
  historyWatchers?: string[];
  /** Public slots required by the policy when another wallet signs. */
  expectedKeys?: KeySlot[];
  /** How many signatures it approves with: its threshold as a guardian. */
  threshold: number;
}

/** The funded key depends only on the network, enabled schemes and account index. */
export function fundedKeyRef(network: number, schemes: readonly string[], index: number): KeyRef {
  return { kind: "funded", network, schemes, index };
}

/** The map key of a key in the signer worker. */
export function keyName(ref: KeyRef): string {
  return ref.kind === "funded"
    ? `funded/${ref.network}/${ref.schemes.join(",")}/${ref.index}`
    : `seed/${ref.scheme}/${ref.seed}`;
}

/**
 * `numBytes` random bytes as 0x hex, from the browser's cryptographic generator. `fill` is the
 * generator; tests pass their own.
 */
export function randomSeedHex(
  numBytes: number,
  fill: (bytes: Uint8Array) => Uint8Array = (bytes) => crypto.getRandomValues(bytes),
): string {
  const bytes = fill(new Uint8Array(numBytes));
  return `0x${Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("")}`;
}

export const MAX_ACCOUNT_NAME = 64;

export function accountNameError(accounts: OwnAccount[], label: string, exceptAddress?: string): string | undefined {
  if (label.length > MAX_ACCOUNT_NAME) return `Use up to ${MAX_ACCOUNT_NAME} characters.`;
  if (/^account\s+\d+$/i.test(label)) return "This name is reserved.";
  const name = label.toLowerCase();
  if (accounts.some((a) => a.address !== exceptAddress && a.label.trim().toLowerCase() === name)) {
    return "Another account already uses this name.";
  }
  return undefined;
}

/** The label of the next account made in this browser: My account 1, then 2, and so on. */
export function nextOwnLabel(accounts: OwnAccount[]): string {
  const taken = new Set(accounts.map((account) => account.label.trim().toLowerCase()));
  let number = accounts.length + 1;
  while (taken.has(`my account ${number}`)) {
    number++;
  }
  return `My account ${number}`;
}

/**
 * `held` with the accounts of `imported` it lacks, oldest first. An account already held keeps
 * its entry. Trim imported names and use the next free label for empty, reserved,
 * overlong or already taken names, ignoring case.
 */
export function withImportedAccounts(held: OwnAccount[], imported: OwnAccount[]): OwnAccount[] {
  let accounts = held;
  for (const account of imported) {
    if (accounts.some((each) => each.scheme === account.scheme && each.seed === account.seed)) continue;
    const name = account.label.trim();
    const label = !name || accountNameError(accounts, name) ? nextOwnLabel(accounts) : name;
    accounts = [...accounts, { ...account, label }];
  }
  return mergeOwnAccounts(accounts, []);
}

/**
 * `held` with the keys of `imported` whose seed it lacks. A key already held keeps its entry,
 * its address and whether it was refused, whatever the imported entry of its seed says.
 */
export function withImportedKeys(held: ReplacementKey[], imported: ReplacementKey[]): ReplacementKey[] {
  const fresh = imported.filter((key) => !held.some((each) => each.scheme === key.scheme && each.seed === key.seed));
  return mergeReplacementKeys(held, fresh);
}

/**
 * Submits by `submit` a change that installs `keys`, keeping each key by `keep` before the node
 * answers, and through an unconfirmed answer: the change may be in the pool, and once in force
 * these keys may be the only ones the wallet holds for the account. Only a refusal, by the node
 * or by the network before any node saw it (`submit` throws), marks them refused by `drop`.
 */
export async function submitKeepingKeys(
  submit: () => Promise<SubmitOutcome>,
  keys: ReplacementKey[],
  keep: (key: ReplacementKey) => void,
  drop: (key: ReplacementKey) => void,
): Promise<SubmitOutcome> {
  for (const key of keys) keep(key);
  let answer;
  try {
    answer = await submit();
  } catch (error) {
    for (const key of keys) drop(key);
    throw error;
  }
  if (answer.kind === "refused") for (const key of keys) drop(key);
  return answer;
}

import { describe, expect, it } from "vitest";

import {
  type OwnAccount,
  type ReplacementKey,
  fundedKeyRef,
  keyName,
  mergeOwnAccounts,
  mergeReplacementKeys,
  nextOwnLabel,
  usableReplacementKeys,
  withImportedAccounts,
  withImportedKeys,
  randomSeedHex,
  withSender,
  withWatched,
} from "./accounts";

describe("randomSeedHex", () => {
  it("writes the generator's bytes as 0x hex of the asked length", () => {
    const counting = (bytes: Uint8Array) => bytes.map((_, index) => index * 17);
    expect(randomSeedHex(4, counting)).toBe("0x00112233");
    expect(randomSeedHex(48)).toMatch(/^0x[0-9a-f]{96}$/);
  });

  it("draws different seeds each time", () => {
    expect(randomSeedHex(48)).not.toBe(randomSeedHex(48));
  });
});

describe("nextOwnLabel", () => {
  const account = (label: string): OwnAccount => ({ label, scheme: "SLH-DSA-SHA2-128s", seed: "0x00", address: "0x00", createdAt: 0 });

  it("numbers accounts from 1 and skips labels in use", () => {
    expect(nextOwnLabel([])).toBe("My account 1");
    expect(nextOwnLabel([account("My account 1")])).toBe("My account 2");
    expect(nextOwnLabel([account("My account 2")])).toBe("My account 3");
  });
});

describe("fundedKeyRef", () => {
  it("keeps the complete scheme order and index", () => {
    const schemes = ["SLH-BLAKE2s-128s", "SLH-BLAKE2s-128f"];
    expect(fundedKeyRef(1, schemes, 511)).toEqual({ kind: "funded", network: 1, schemes, index: 511 });
  });

  it("keeps cache entries separate by network and funded index", () => {
    const name = (network: number, index: number) => keyName(fundedKeyRef(network, ["SLH-BLAKE2s-128s"], index));
    expect(name(1, 509)).not.toBe(name(1, 511));
    expect(name(2, 509)).not.toBe(name(1, 509));
  });

  it("keys the worker cache by scheme and key source", () => {
    expect(keyName(fundedKeyRef(1, ["SLH-BLAKE2s-128s"], 511))).toBe("funded/1/SLH-BLAKE2s-128s/511");
    expect(keyName({ kind: "seed", scheme: "SLH-DSA-SHA2-128s", seed: "0xab" })).toBe("seed/SLH-DSA-SHA2-128s/0xab");
  });
});

describe("mergeOwnAccounts", () => {
  const account = (address: string, createdAt: number): OwnAccount => ({
    label: `My account ${createdAt}`,
    scheme: "SLH-BLAKE2s-128s",
    seed: `0x${address.slice(2).repeat(48).slice(0, 96)}`,
    address,
    createdAt,
  });

  it("preserves the most recent rename when a stale tab saves or exports", () => {
    const stale = account("0x01", 1);
    const renamed = { ...stale, label: "Travel", renamedAt: 2 };
    const newer = { ...renamed, label: "Daily", renamedAt: 3 };
    expect(mergeOwnAccounts([renamed], [stale])).toEqual([renamed]);
    expect(mergeOwnAccounts([renamed], [newer])).toEqual([newer]);
    expect(mergeOwnAccounts([newer], [renamed])).toEqual([newer]);
  });

  it("keeps an account another tab made after this one loaded", () => {
    const first = account("0x01", 1);
    const madeInOtherTab = account("0x02", 2);
    const madeHere = account("0x03", 3);
    expect(mergeOwnAccounts([first, madeInOtherTab], [first, madeHere])).toEqual([first, madeInOtherTab, madeHere]);
  });

  it("gives the same list whichever side holds what, so two tabs agree", () => {
    const first = account("0x01", 5);
    const second = account("0x02", 5);
    expect(mergeOwnAccounts([second], [first])).toEqual([first, second]);
    expect(mergeOwnAccounts([first], [second])).toEqual([first, second]);
    expect(mergeOwnAccounts([], [])).toEqual([]);
  });

  it("takes two entries of one seed as one account, at the address this tab holds", () => {
    // This tab has re-derived the key hash from the stored seed.
    const stored = account("0x01", 1);
    const held = { ...stored, address: "0x0a" };
    const other = account("0x02", 2);
    expect(mergeOwnAccounts([stored, other], [held])).toEqual([held, other]);
    // The same seed under another scheme is another key, so another account.
    const otherScheme = { ...stored, scheme: "SLH-DSA-SHA2-128s", address: "0x0b" };
    expect(mergeOwnAccounts([stored], [otherScheme])).toEqual([stored, otherScheme]);
  });
});

describe("withWatched", () => {
  type Watch = { address: string; index: number | undefined };
  const byAddress: Watch = { address: "0x504", index: undefined };
  const byIndex: Watch = { address: "0x504", index: 504 };

  it("adds an address not watched yet", () => {
    expect(withWatched([], byAddress)).toEqual([byAddress]);
    expect(withWatched<Watch>([{ address: "0xabc", index: undefined }], byIndex)).toEqual([
      { address: "0xabc", index: undefined },
      byIndex,
    ]);
  });

  it("keeps one entry per address, and gives an entry by address the index added for it", () => {
    // Address first, then its index: the entry takes the index and follows it from then on.
    expect(withWatched([byAddress], byIndex)).toEqual([byIndex]);
    // Index first, then the address: the index stays.
    expect(withWatched([byIndex], byAddress)).toEqual([byIndex]);
    // Another index for one address does not replace the one it carries. An add that changes
    // nothing gives back the same list.
    const indexed = [byIndex];
    expect(withWatched(indexed, { address: "0x504", index: 600 })).toBe(indexed);
    expect(withWatched(indexed, byAddress)).toBe(indexed);
    const addressed = [byAddress];
    expect(withWatched(addressed, byAddress)).toBe(addressed);
  });
});

describe("mergeReplacementKeys", () => {
  const key = (seed: string, createdAt: number): ReplacementKey => ({
    address: "0x" + "05".repeat(32),
    scheme: "SLH-BLAKE2s-128s",
    seed,
    createdAt,
  });

  it("keeps every seed once, oldest first, whichever tab holds it", () => {
    const first = key("0x0a", 1);
    const second = key("0x0b", 2);
    expect(mergeReplacementKeys([second], [first])).toEqual([first, second]);
    expect(mergeReplacementKeys([first, second], [second])).toEqual([first, second]);
    expect(mergeReplacementKeys([], [])).toEqual([]);
  });

  it("keeps a refused key refused, though another tab still holds it unmarked, and never offers it", () => {
    const first = key("0x0a", 1);
    const refused = { ...first, refused: true as const };
    expect(mergeReplacementKeys([refused], [first])).toEqual([refused]);
    expect(mergeReplacementKeys([first], [refused])).toEqual([refused]);
    const second = key("0x0b", 2);
    expect(usableReplacementKeys(mergeReplacementKeys([refused], [first, second]))).toEqual([second]);
  });
});

describe("withSender", () => {
  it("names the account a recovery key signs for, and leaves a key's own account's request as it is", () => {
    const request = { nonce: 1 };
    expect(withSender({ sender: "0x05" }, request)).toEqual({ nonce: 1, sender: "0x05" });
    expect(withSender({}, request)).toBe(request);
  });
});

describe("withImportedAccounts", () => {
  const account = (label: string, seed: string, createdAt: number) => ({
    label, scheme: "SLH-BLAKE2s-128s", seed, address: "0x" + seed.slice(2, 4).repeat(32), createdAt,
  });

  it("accepts 64 characters and replaces longer or blank names without losing the accounts", () => {
    const name = "a".repeat(64);
    const imported = [account(name, "0x0a", 1), account(name + "b", "0x0b", 2), account("  ", "0x0c", 3)];
    expect(withImportedAccounts([], imported).map((a) => a.label)).toEqual([name, "My account 2", "My account 3"]);
  });

  it("uses the rename rules for imported and generated names", () => {
    const mine = account("MY ACCOUNT 2", "0x0a", 1);
    const imported = [account(" my account 2 ", "0x0b", 2), account("Account 500", "0x0c", 3)];
    expect(withImportedAccounts([mine], imported).map((a) => a.label))
      .toEqual(["MY ACCOUNT 2", "My account 3", "My account 4"]);
  });

  it("adds the accounts it lacks, keeps those it holds, and relabels one whose label is taken", () => {
    const mine = account("My account 1", "0x0a", 1);
    const sameSeed = { ...mine, label: "Alice" };
    const clash = account("My account 1", "0x0b", 2);
    const named = account("Bob", "0x0c", 3);
    expect(withImportedAccounts([mine], [sameSeed, clash, { ...named, label: "  Bob  " }])).toEqual([mine, { ...clash, label: "My account 2" }, named]);
    expect(withImportedAccounts([mine], [])).toEqual([mine]);
    // An imported account older than the held ones comes first.
    const older = account("Carol", "0x0d", 0);
    expect(withImportedAccounts([mine], [older])).toEqual([older, mine]);
  });
});

describe("withImportedKeys", () => {
  const key = (seed: string, createdAt: number): ReplacementKey => ({
    address: "0x" + "05".repeat(32), scheme: "SLH-BLAKE2s-128s", seed, createdAt,
  });

  it("adds the keys of seeds it lacks, and keeps a held key as it is whatever the file says of its seed", () => {
    const held = key("0x0a", 1);
    const marked = { ...held, address: "0x" + "06".repeat(32), refused: true as const };
    const fresh = { ...key("0x0b", 2), refused: true as const };
    expect(withImportedKeys([held], [marked, fresh])).toEqual([held, fresh]);
  });
});

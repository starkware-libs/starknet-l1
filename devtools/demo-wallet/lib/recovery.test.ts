import { describe, expect, it, vi } from "vitest";

import type { KeyRef } from "./accounts";
import {
  brokenRecoveryRule,
  expectRecoveryAnswer,
  makeNewKeys,
  newKeysLine,
  withNewKeys,
  recoveryRowIndex,
  withRecoveryRow,
} from "./recovery";
import type { KeyInfo, PolicyView } from "./signer/protocol";
import type { SignerClient } from "./signer/signerClient";

const OLD = { schemeType: 2, publicKey: "0x" + "aa".repeat(32) };
const NEW = { schemeType: 2, publicKey: "0x" + "bb".repeat(32) };
const owner = { guardianRequired: false, ownerThreshold: 1, delayLevel: 1 };
const both = { guardianRequired: true, ownerThreshold: 1, delayLevel: 1 };
const recovery = { guardianRequired: true, ownerThreshold: 0, delayLevel: 2 };
const policy: PolicyView = {
  keys: [{ slots: [OLD] }],
  transferTriplets: [both],
  changePolicyTriplets: [owner],
  guardian: "0x" + "00".repeat(32),
  watchers: [],
  thresholdAsGuardian: 1,
  thresholdAsWatcher: null,
  delayedFeeCap: "100000000000000000000",
};
const params = { minPrice: "1", maxPrice: "10" };

describe("recovery rules", () => {
  it("finds the first change rule the guardian signs alone", () => {
    expect(recoveryRowIndex(policy)).toBeUndefined();
    expect(recoveryRowIndex({ ...policy, changePolicyTriplets: [owner, both, recovery] })).toBe(2);
  });

  it("adds a recovery rule after the change rules, keeps one already there, and removes it", () => {
    const on = withRecoveryRow(policy, true, 1);
    expect(on.changePolicyTriplets).toEqual([owner, { guardianRequired: true, ownerThreshold: 0, delayLevel: 1 }]);
    const held = { ...policy, changePolicyTriplets: [recovery, owner] };
    expect(withRecoveryRow(held, true, 1)).toBe(held);
    expect(withRecoveryRow(held, false, 1).changePolicyTriplets).toEqual([owner]);
    expect(withRecoveryRow(policy, false, 1)).toBe(policy);
  });

  it("proposes the policy with the new keys in place of its keys, or beside them, in the ledger's order", () => {
    expect(withNewKeys({ ...policy, keys: [{ slots: [OLD] }, { slots: [NEW] }] }, [{ slots: [NEW] }], true)).toEqual({
      ...policy,
      keys: [{ slots: [NEW] }],
    });
    // By scheme tag first, then by public key: a key of a lower tag sorts first whatever its bytes.
    const lowTag = { schemeType: 1, publicKey: "0x" + "ff".repeat(32) };
    const between = { schemeType: 2, publicKey: "0x" + "ab".repeat(32) };
    const twoSlots = { slots: [OLD, { schemeType: 3, publicKey: "0x" + "00".repeat(32) }] };
    expect(withNewKeys({ ...policy, keys: [twoSlots] }, [NEW, lowTag, between].map(slot => ({ slots: [slot] })), false).keys).toEqual([
      { slots: [lowTag] },
      twoSlots,
      { slots: [between] },
      { slots: [NEW] },
    ]);
    expect(withNewKeys(policy, [], false)).toEqual(policy);
  });

  it("makes each new key from a fresh seed of the scheme's length, and asks the signer nothing for none", async () => {
    const scheme = "SLH-BLAKE2s-128s";
    const seedLength = vi.fn(async () => 48);
    const loadKey = vi.fn(async (ref: KeyRef) => {
      const publicKey = "0x" + (ref.kind === "seed" ? ref.seed : "").slice(2, 66);
      return { keySlot: { schemeType: 2, publicKey } } as KeyInfo;
    });
    const signer = { seedLength, loadKey } as unknown as SignerClient;
    expect(await makeNewKeys(signer, scheme, 0)).toEqual({ newKeys: [], logicalKeys: [] });
    expect(seedLength).not.toHaveBeenCalled();
    expect(loadKey).not.toHaveBeenCalled();
    const { newKeys, logicalKeys } = await makeNewKeys(signer, scheme, 2);
    expect(seedLength.mock.calls).toEqual([[scheme]]);
    expect(newKeys).toEqual([
      { scheme, seed: expect.stringMatching(/^0x[0-9a-f]{96}$/) },
      { scheme, seed: expect.stringMatching(/^0x[0-9a-f]{96}$/) },
    ]);
    expect(new Set(newKeys.map(({ seed }) => seed)).size).toBe(2);
    expect(loadKey.mock.calls).toEqual(newKeys.map((newKey) => [{ kind: "seed", ...newKey }]));
    expect(logicalKeys.map(key => key.slots[0])).toEqual(newKeys.map(({ seed }) => ({ schemeType: 2, publicKey: "0x" + seed.slice(2, 66) })));
  });

  it("describes the new keys a change makes, in place of the keys or beside them", () => {
    expect(newKeysLine("SLH-BLAKE2s-128s", 1, true)).toBe("Keys · one new SLH-BLAKE2s-128s key, made in this browser");
    expect(newKeysLine("SLH-BLAKE2s-128f", 3, false)).toBe(
      "Keys · 3 new SLH-BLAKE2s-128f keys, made in this browser, beside the keys in force",
    );
  });

  it("names the rule a recovery breaks, in the node's order", () => {
    const withRecovery = { ...policy, changePolicyTriplets: [owner, recovery] };
    const context = { policy: withRecovery, nonce: 4, pending: undefined, now: 2_000, params };
    expect(brokenRecoveryRule(1, params.maxPrice, context)).toBeUndefined();
    expect(brokenRecoveryRule(2, "1", context)?.refusal).toBe("INVALID_TRIPLET_INDEX");
    expect(brokenRecoveryRule(0, "1", context)?.refusal).toBe("SIGNATURE_COUNT_MISMATCH");
    expect(brokenRecoveryRule(1, "11", context)?.refusal).toBe("PRICE_ABOVE_MAXIMUM");
    expect(expectRecoveryAnswer(1, "1", context, false, false).refusals).toEqual(["INSUFFICIENT_FUNDS"]);
    // A change waits: the recovery, a change too, replaces it under the same rules as an owner's.
    const waiting = { proposedPolicy: policy, tripletIndex: 0, stopActions: true, requestedAt: 1_900, expectedActivationAt: 2_500 };
    expect(brokenRecoveryRule(1, "1", { ...context, pending: { ...waiting, ownDueAt: 2_500 } })?.refusal)
      .toBe("CHANGE_DELAY_LONGER_THAN_PENDING");
    expect(brokenRecoveryRule(1, "1", { ...context, pending: { ...waiting, ownDueAt: 3_700 } })?.refusal)
      .toBe("CHANGE_REPLACEMENT_TOO_EARLY");
    expect(brokenRecoveryRule(1, "1", { ...context, now: 2_200, pending: { ...waiting, ownDueAt: 3_700 } })).toBeUndefined();
    expect(expectRecoveryAnswer(1, "1", context, true, false)).toMatchObject({ accepts: true, refusals: [] });
  });
});

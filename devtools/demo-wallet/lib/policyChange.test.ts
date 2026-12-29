import { describe, expect, it } from "vitest";

import { MAX_AMOUNT } from "./amounts";
import {
  CHANGE_FAULTS, type ChangeContext, type ChangeDraft, type ChangeFaultId,
  applyChangeFault, brokenChangeRule, changeFaultUnavailable, changeFrom, comparePolicies, delayText,
  describeChange, describeRule, expectChangeAnswer, feeCapNotes, formOf, isTransferDelayPossible,
} from "./policyChange";
import { withRecoveryRow } from "./recovery";
import type { PolicyView } from "./signer/protocol";

const address = (n: number) => "0x" + n.toString(16).padStart(64, "0");
const row = { guardianRequired: false, ownerThreshold: 1, delayLevel: 1 };
const policy: PolicyView = {
  keys: [{ slots: [{ schemeType: 2, publicKey: address(1) }, { schemeType: 1, publicKey: address(2) }] }],
  transferTriplets: [row],
  changePolicyTriplets: [row, { ...row, delayLevel: 2 }, { ...row, guardianRequired: true, delayLevel: 0 }],
  guardian: address(3), watchers: [], thresholdAsGuardian: 1, thresholdAsWatcher: null,
  delayedFeeCap: "100000000000000000000",
};
const context: ChangeContext = {
  address: address(4), nonce: 4, policy, now: 1299,
  params: { maxPrice: "10", minPrice: "1" },
  pending: { proposedPolicy: policy, tripletIndex: 0, stopActions: true, requestedAt: 1000, ownDueAt: 1600, expectedActivationAt: 8200 },
};
const draft: ChangeDraft = {
  proposedPolicy: policy, signingMode: "owner", tripletIndex: 0, nonce: 4, price: "1",
};

describe("complete policy changes", () => {
  it("reproduces the active policy when cancelling", () => {
    expect(changeFrom(policy, formOf(policy))).toEqual(policy);
  });

  it("compares every public key slot and scheme even when their bytes or the first slot match", () => {
    const [first, second] = policy.keys[0]!.slots;
    if (!first || !second) throw new Error("Expected two slots");
    const changed = (slot: typeof second) =>
      comparePolicies(policy, { ...policy, keys: [{ slots: [first, slot] }] });
    expect(changed(second)).toMatchObject({ count: 0, keysChanged: false });
    expect(changed({ ...second, schemeType: 4 })).toMatchObject({ count: 1, keysChanged: true });
    expect(changed({ ...second, publicKey: address(9) })).toMatchObject({ count: 1, keysChanged: true });
  });

  it("matches retained rules across additions and removals and still reports reordering", () => {
    const one = row, two = { ...row, delayLevel: 2 }, three = { ...row, delayLevel: 3 };
    const before = { ...policy, transferTriplets: [one, two, three] };
    const diff = (...transferTriplets: typeof row[]) =>
      comparePolicies(before, { ...policy, transferTriplets }).ruleRows.filter(rule => rule.changed);
    expect(diff(two, three)).toMatchObject([{ previous: one, next: undefined }]);
    expect(diff(one, one, two, three)).toMatchObject([{ previous: undefined, next: one }]);
    expect(diff(two, three, one).map(rule => rule.movedFrom)).toEqual([2, 3, 1]);
    const four = { ...row, delayLevel: 4 };
    expect(diff(two, three, four)).toMatchObject([
      { previous: undefined, next: four }, { previous: one, next: undefined },
    ]);
    expect(diff(one, four, three)).toMatchObject([{ previous: two, next: four }]);
  });

  it("counts duplicate watchtowers once per added occurrence and ignores casing and ordering", () => {
    const a = address(10), b = address(11);
    const before = { ...policy, guardian: a, watchers: [a, b] };
    const after = { ...before, guardian: a.toUpperCase(), watchers: [b, a.toUpperCase()] };
    expect(comparePolicies(before, after).count).toBe(0);
    expect(comparePolicies(before, { ...after, watchers: [b, a, b] })).toMatchObject({ added: [b], removed: [], count: 1 });
  });

  it("keeps the delayed fee cap of the policy it edits, and counts and describes a changed one", () => {
    const capped = { ...policy, delayedFeeCap: "7000000000000000000" };
    expect(changeFrom(capped, formOf(capped))).toEqual(capped);
    expect(comparePolicies(policy, capped).count).toBe(1);
    expect(describeChange(capped, (value) => value)).toContain("Delayed fee cap · 7 STRK");
  });

  it("orders watchers and preserves slot and triplet order", () => {
    const proposed = changeFrom(policy, { ...formOf(policy), transferTriplets: [{ ...row, delayLevel: 3 }], watchers: [address(7), address(2)] });
    expect(proposed.watchers).toEqual([address(2), address(7)]);
    expect(proposed.keys).toEqual(policy.keys);
    expect(proposed.changePolicyTriplets).toEqual(policy.changePolicyTriplets);
    expect(proposed.transferTriplets).toEqual([{ ...row, delayLevel: 3 }]);
  });

  it("changes only the first policy delay", () => {
    const proposed = changeFrom(policy, { ...formOf(policy), changePolicyTriplets: [{ ...row, delayLevel: 11 }, ...policy.changePolicyTriplets.slice(1)] });
    expect(proposed.changePolicyTriplets.slice(1)).toEqual(policy.changePolicyTriplets.slice(1));
    expect(proposed.changePolicyTriplets[0]?.delayLevel).toBe(11);
  });

  it("opts in to alerts with one key and disables them with null", () => {
    const enabled = changeFrom(policy, { ...formOf(policy), thresholdAsWatcher: 1 });
    expect(enabled.thresholdAsWatcher).toBe(1);
    expect(changeFrom(enabled, formOf(policy))).toEqual(policy);
  });

  it("keeps zero distinct from a disabled role and an unsigned rule distinct from guardian alone", () => {
    const proposal = changeFrom(policy, { ...formOf(policy), thresholdAsGuardian: 0, thresholdAsWatcher: 0 });
    expect(proposal).toEqual({ ...policy, thresholdAsGuardian: 0, thresholdAsWatcher: 0 });
    expect(comparePolicies(policy, proposal).count).toBe(2);
    expect(describeRule({ ...row, ownerThreshold: 0 })).toBe("0 owners · 10 min");
    expect(describeRule({ ...row, ownerThreshold: 0, guardianRequired: true })).toBe("Guardian · 10 min");
    expect(describeChange(proposal, String)).toContain("Guardian signing · 0");
    expect(describeChange(proposal, String)).toContain("Alert signing · 0");
  });

  it("adds a recovery rule that waits as the first change rule does, and removes it", () => {
    const on = withRecoveryRow({ ...policy, changePolicyTriplets: [{ ...row, delayLevel: 3 }, ...policy.changePolicyTriplets.slice(1)] }, true, 3);
    expect(on.changePolicyTriplets).toEqual([
      { ...row, delayLevel: 3 }, { ...row, delayLevel: 2 }, { ...row, guardianRequired: true, delayLevel: 0 },
      { guardianRequired: true, ownerThreshold: 0, delayLevel: 3 },
    ]);
    expect(withRecoveryRow(on, false, 3).changePolicyTriplets).toEqual(on.changePolicyTriplets.slice(0, 3));
    // Unchanged, a recovery rule already there stays as it is.
    expect(changeFrom(on, formOf(on))).toEqual(on);
  });

  it("warns of a cap below the largest fee at the minimum price, when a transfer can wait", () => {
    const immediate = {
      ...policy, transferTriplets: [{ ...row, delayLevel: 0 }], changePolicyTriplets: [{ ...row, guardianRequired: true }],
    };
    const watched = { ...immediate, watchers: [address(7)] };
    expect(feeCapNotes({ ...watched, delayedFeeCap: "2000" }, "2", 1000)).toEqual([]);
    expect(feeCapNotes({ ...watched, delayedFeeCap: "1999" }, "2", 1000)).toEqual([
      expect.stringContaining("up to 0.000000000000002 STRK at the minimum price"),
    ]);
    expect(feeCapNotes({ ...watched, delayedFeeCap: "1999" }, "2", undefined)).toEqual([]);
    expect(feeCapNotes({ ...immediate, delayedFeeCap: "0" }, "2", 1000)).toEqual([]);
  });

  it("knows a transfer can wait by any rule's delay or a watchtower's alert", () => {
    const immediate = { ...row, delayLevel: 0 };
    expect(isTransferDelayPossible({ transferTriplets: [immediate, immediate], watchers: [] })).toBe(false);
    expect(isTransferDelayPossible({ transferTriplets: [immediate, { ...row, delayLevel: 1 }], watchers: [] })).toBe(true);
    expect(isTransferDelayPossible({ transferTriplets: [immediate], watchers: [address(7)] })).toBe(true);
  });

  it("warns when the owner keys of a delayed transfer can change the policy or send alerts without anyone else", () => {
    const notes = (transfer: Partial<typeof row>, change: Partial<typeof row>, thresholdAsWatcher: number | null = null) =>
      feeCapNotes({
        ...policy, transferTriplets: [{ ...row, ...transfer }], changePolicyTriplets: [{ ...row, ...change }], thresholdAsWatcher,
      }, "1", 1000);
    const warning = [expect.stringContaining("can also change this policy alone")];
    expect(notes({}, {}, 1)).toEqual([expect.stringContaining("can also change this policy and send alerts alone")]);
    expect(notes({}, { guardianRequired: true }, 1)).toEqual([expect.stringContaining("can also send alerts alone")]);
    expect(notes({}, { guardianRequired: true }, 2)).toEqual([]);
    expect(notes({ delayLevel: 0 }, {}, 1)).toEqual([]);
    expect(notes({}, {})).toEqual(warning);
    expect(notes({ guardianRequired: true }, { delayLevel: 9 })).toEqual(warning);
    expect(notes({ ownerThreshold: 2 }, { ownerThreshold: 1 })).toEqual(warning);
    expect(notes({}, { ownerThreshold: 2 })).toEqual([]);
    expect(notes({}, { guardianRequired: true })).toEqual([]);
    expect(notes({ delayLevel: 0 }, {})).toEqual([]);
    // A watchtower's alert makes even an immediate rule's transfer wait.
    const watched = { ...policy, transferTriplets: [{ ...row, delayLevel: 0 }], changePolicyTriplets: [row], watchers: [address(7)] };
    expect(feeCapNotes(watched, "1", 1000)).toEqual(warning);
  });

  it("describes the selected rules and the guardian", () => {
    expect(describeRule({ ...row, guardianRequired: true, ownerThreshold: 0 })).toContain("Guardian");
    expect(describeChange(policy, () => "Account 0")).toContain("Guardian · Account 0");
    expect(delayText(1)).toBe("10 min");
  });
});

describe("replacing a pending proposal", () => {
  it("allows an equal base delay at exactly five minutes, regardless of watcher extension", () => {
    expect(brokenChangeRule(draft, context)?.refusal).toBe("CHANGE_REPLACEMENT_TOO_EARLY");
    expect(brokenChangeRule(draft, { ...context, now: 1300 })).toBeUndefined();
  });

  it("rejects a longer base delay even after five minutes", () => {
    expect(brokenChangeRule({ ...draft, tripletIndex: 1 }, { ...context, now: 1500 })?.refusal)
      .toBe("CHANGE_DELAY_LONGER_THAN_PENDING");
  });

  it("permits a shorter delay immediately", () => {
    expect(brokenChangeRule({ ...draft, tripletIndex: 2, signingMode: "both" }, context)).toBeUndefined();
  });

  it("checks signatures and index against the active policy", () => {
    expect(brokenChangeRule({ ...draft, tripletIndex: 2 }, context)?.refusal).toBe("SIGNATURE_COUNT_MISMATCH");
    expect(brokenChangeRule({ ...draft, tripletIndex: 5 }, context)?.refusal).toBe("INVALID_TRIPLET_INDEX");
  });

  it("allows an account to follow itself but disallows self guardianship", () => {
    const noPending = { ...context, pending: undefined };
    expect(brokenChangeRule({ ...draft, proposedPolicy: { ...policy, watchers: [context.address] } }, noPending)).toBeUndefined();
    expect(brokenChangeRule({ ...draft, proposedPolicy: { ...policy, guardian: context.address } }, noPending)?.refusal)
      .toBe("INVALID_ACCOUNT_POLICY");
  });

  it("checks self-guardianship before price and price before a pending change", () => {
    const high = { ...draft, price: "11" };
    expect(brokenChangeRule(high, context)?.refusal).toBe("PRICE_ABOVE_MAXIMUM");
    const selfGuarded = { ...high, proposedPolicy: { ...policy, guardian: context.address } };
    expect(expectChangeAnswer("priceAboveMaximum", selfGuarded, context, true, false).refusals)
      .toEqual(["INVALID_ACCOUNT_POLICY"]);
  });

  it("accepts the exact maximum price", () => {
    const noPending = { ...context, pending: undefined };
    expect(brokenChangeRule({ ...draft, price: "10" }, noPending)).toBeUndefined();
    expect(brokenChangeRule({ ...draft, price: "11" }, noPending)?.refusal).toBe("PRICE_ABOVE_MAXIMUM");
  });
});

describe("policy faults", () => {
  it("keeps each option distinct", () => {
    expect(new Set(CHANGE_FAULTS.map((fault) => fault.id)).size).toBe(CHANGE_FAULTS.length);
  });

  it("requires a pending request for replacement faults", () => {
    for (const id of ["longerDelay", "insideSpacing"] as const) {
      expect(changeFaultUnavailable(id, { ...context, pending: undefined })).toBeDefined();
      expect(changeFaultUnavailable(id, context)).toBeUndefined();
    }
  });

  it("disables the above-maximum fault when no higher price fits", () => {
    const params = { ...context.params, maxPrice: MAX_AMOUNT.toString() };
    expect(changeFaultUnavailable("priceAboveMaximum", { ...context, params })).toBe("No higher price can be encoded.");
  });

  it("predicts the refusal for each injected fault", () => {
    const expected: Record<Exclude<ChangeFaultId, "none">, string> = {
      longerDelay: "CHANGE_DELAY_LONGER_THAN_PENDING", insideSpacing: "CHANGE_REPLACEMENT_TOO_EARLY",
      spentNonce: "NONCE_TOO_LOW", nonceAhead: "NONCE_TOO_HIGH", namesItself: "INVALID_ACCOUNT_POLICY",
      unknownRule: "INVALID_TRIPLET_INDEX", withoutGuardian: "SIGNATURE_COUNT_MISMATCH",
      truncated: "MALFORMED_TRANSACTION", badSignature: "INVALID_SIGNATURE", priceAboveMaximum: "PRICE_ABOVE_MAXIMUM",
    };
    for (const { id } of CHANGE_FAULTS) {
      if (id === "none") continue;
      const sent = applyChangeFault(id, draft, context);
      expect(expectChangeAnswer(id, sent, context, true, false).refusals).toEqual([expected[id]]);
    }
  });

  it("leaves the active policy intact when injecting a fault", () => {
    const sent = applyChangeFault("namesItself", draft, context);
    expect(sent.proposedPolicy.guardian).toBe(context.address);
    expect(policy.guardian).toBe(address(3));
  });

  it("distinguishes insufficient balance from a valid request", () => {
    const free = { ...context, pending: undefined };
    expect(expectChangeAnswer("none", draft, free, true, false).accepts).toBe(true);
    expect(expectChangeAnswer("none", draft, free, false, false).refusals).toEqual(["INSUFFICIENT_FUNDS"]);
  });
});

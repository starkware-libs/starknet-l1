import { describe, expect, it } from "vitest";

import {
  ALERT_FAULTS, type AlertContext, alertFaultUnavailable, applyAlertFault, brokenAlertRule, expectAlertAnswer,
  levelText, loweringAllowedAt,
} from "./alerts";
import type { AccountAlert } from "./nodeApi";

const RAISED: AccountAlert = { level: 3, levelSetAt: 1_000 };

function context(overrides: Partial<AlertContext> = {}): AlertContext {
  return { threshold: 1, alert: undefined, now: 1_050, ...overrides };
}

describe("alert rules", () => {
  it("requires explicit authority, at any threshold", () => {
    expect(brokenAlertRule(3, context({ threshold: null }))?.refusal).toBe("ROLE_DISABLED");
    expect(brokenAlertRule(3, context({ threshold: 2 }))).toBeUndefined();
  });

  it("can clear at the exact lower bound", () => {
    expect(loweringAllowedAt(RAISED)).toBe(8200);
    expect(brokenAlertRule(0, context({ alert: RAISED, now: 8199 }))?.refusal).toBe("ALERT_LOWERING_TOO_EARLY");
    expect(brokenAlertRule(0, context({ alert: RAISED, now: 8200 }))).toBeUndefined();
  });

  it("can raise before the bound and cannot repeat after it", () => {
    expect(brokenAlertRule(4, context({ alert: RAISED }))).toBeUndefined();
    expect(brokenAlertRule(3, context({ alert: RAISED, now: 12345 }))?.refusal).toBe("ALERT_LEVEL_UNCHANGED");
  });

  it("checks supported levels before the signature", () => {
    expect(brokenAlertRule(2, context())?.refusal).toBe("INVALID_ALERT_LEVEL");
    const invalidAlert = { nonce: 4, level: 2 };
    expect(expectAlertAnswer("badSignature", invalidAlert, 4, context(), true, false).refusals).toEqual(["INVALID_ALERT_LEVEL"]);
  });

  it("distinguishes clearing from setting a duration", () => {
    expect(levelText(0)).toBe("Clear alert");
    expect(levelText(3)).toContain("2 h");
  });
});

describe("alert faults", () => {
  const draft = { nonce: 4, level: 3 };

  it("lists each fault once", () => {
    expect(new Set(ALERT_FAULTS.map((fault) => fault.id)).size).toBe(ALERT_FAULTS.length);
  });

  it("puts each fault in the draft", () => {
    expect(applyAlertFault("spentNonce", draft, 4, undefined)).toEqual({ ...draft, nonce: 3 });
    expect(applyAlertFault("nonceAhead", draft, 4, undefined)).toEqual({ ...draft, nonce: 5 });
    expect(applyAlertFault("clear", draft, 4, undefined)).toEqual({ ...draft, level: 0 });
    expect(applyAlertFault("repeatLevel", draft, 4, RAISED)).toEqual({ ...draft, level: 3 });
    expect(applyAlertFault("badSignature", draft, 4, undefined)).toBe(draft);
  });

  it("says when a fault cannot apply", () => {
    expect(alertFaultUnavailable("spentNonce", 0, undefined)).toMatch(/sent nothing yet/);
    expect(alertFaultUnavailable("spentNonce", 1, undefined)).toBeUndefined();
    expect(alertFaultUnavailable("repeatLevel", 4, undefined)).toMatch(/Needs an active alert/);
    expect(alertFaultUnavailable("repeatLevel", 4, RAISED)).toBeUndefined();
  });

  it("expects the node's refusal for each fault, in the node's order", () => {
    const expect_ = (id: Parameters<typeof applyAlertFault>[0], alert?: AccountAlert, covered = true, pending = false) =>
      expectAlertAnswer(id, applyAlertFault(id, draft, 4, alert), 4, context({ alert }), covered, pending);
    expect(expect_("truncated").refusals).toEqual(["MALFORMED_TRANSACTION"]);
    expect(expect_("badSignature").refusals).toEqual(["INVALID_SIGNATURE"]);
    expect(expect_("spentNonce").refusals).toEqual(["NONCE_TOO_LOW"]);
    expect(expect_("nonceAhead").refusals).toEqual(["NONCE_TOO_HIGH"]);
    expect(expect_("clear").refusals).toEqual(["ALERT_LEVEL_UNCHANGED"]);
    expect(expect_("repeatLevel", RAISED).refusals).toEqual(["ALERT_LEVEL_UNCHANGED"]);
    expect(expect_("none", undefined, false).refusals).toEqual(["INSUFFICIENT_FUNDS"]);
    expect(expect_("none")).toEqual({ accepts: true, refusals: [], text: "Accepted." });
    expect(expect_("none", undefined, true, true)).toMatchObject({ accepts: true, refusals: ["REPLACEMENT_UNDERPRICED", "REPLACEMENT_NOT_ALLOWED"] });
  });
});

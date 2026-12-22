import { describe, expect, it } from "vitest";

import { MAX_TRANSFERS, parseTransferLines, totalOf } from "./transfers";

const address = "0x" + "ab".repeat(32);

describe("parseTransferLines", () => {
  it("reads a recipient and an amount per line, with a comma, a tab or spaces", () => {
    expect(parseTransferLines(`500, 1,000\n\n${address}\t250000\n  #501   7  \r\n`)).toEqual({
      rows: [
        { to: "500", amount: "1,000" },
        { to: address, amount: "250000" },
        { to: "#501", amount: "7" },
      ],
    });
  });

  it("takes an amount grouped as the amount field allows, so the form's own rows paste back", () => {
    const rows = [
      { to: "500", amount: "1 000_000.25" },
      { to: "502", amount: "0" },
      { to: address, amount: "1,000" },
      { to: "#501", amount: "7" },
    ];
    expect(parseTransferLines(rows.map((row) => `${row.to}, ${row.amount}`).join("\n"))).toEqual({ rows });
  });

  it("refuses a line whose amount holds a second separator, rather than guessing", () => {
    expect(parseTransferLines("1,000, 250")).toEqual({
      error: 'Line 1 is not a recipient and an amount: "1,000, 250".',
    });
    expect(parseTransferLines(`${address}, 1,000, 500`)).toEqual({
      error: `Line 1 is not a recipient and an amount: "${address}, 1,000, 500".`,
    });
  });

  it("rejects malformed grouping and excess precision at paste time", () => {
    for (const amount of [",500", "_500", "1,2345", "0.0000000000000000001"]) {
      expect(parseTransferLines(`501, .5\n500, ${amount}`)).toEqual({
        error: `Line 2 is not a recipient and an amount: "500, ${amount}".`,
      });
    }
  });

  it("names a line without both parts", () => {
    expect(parseTransferLines("500, 10\n501")).toEqual({ error: 'Line 2 is not a recipient and an amount: "501".' });
    expect(parseTransferLines("500, ten")).toEqual({ error: 'Line 1 is not a recipient and an amount: "500, ten".' });
  });

  it("refuses an empty list and more transfers than a transaction holds", () => {
    expect(parseTransferLines(" \n ")).toEqual({ error: "Paste one address and STRK amount per line, separated by a comma." });
    const lines = Array.from({ length: MAX_TRANSFERS + 1 }, (_, index) => `${500 + (index % 11)}, 1`).join("\n");
    expect(parseTransferLines(lines)).toEqual({ error: "17 transfers: a transaction holds at most 16." });
    expect("rows" in parseTransferLines(lines.split("\n").slice(0, MAX_TRANSFERS).join("\n"))).toBe(true);
  });
});

describe("totalOf", () => {
  it("adds amounts past the range of a number", () => {
    expect(totalOf(["340282366920938463463374607431768211455", "1"])).toBe(2n ** 128n);
    expect(totalOf([])).toBe(0n);
  });
});

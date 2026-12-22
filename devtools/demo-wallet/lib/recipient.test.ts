import { describe, expect, it } from "vitest";

import { parseRecipient, shortAddress } from "./recipient";

const address = "0x" + "Ab".repeat(32);

describe("parseRecipient", () => {
  it("reads a demo index, with or without #", () => {
    expect(parseRecipient("451")).toEqual({ kind: "index", index: 451 });
    expect(parseRecipient(" #0 ")).toEqual({ kind: "index", index: 0 });
  });

  it("refuses an index outside the demo range", () => {
    expect(parseRecipient("512")).toEqual({ kind: "invalid", reason: "Enter a full account address." });
  });

  it("reads an address in either case and lowers it", () => {
    expect(parseRecipient(address)).toEqual({ kind: "address", address: address.toLowerCase() });
  });

  it("refuses what is neither", () => {
    expect(parseRecipient("").kind).toBe("invalid");
    expect(parseRecipient("0x1234")).toEqual({ kind: "invalid", reason: "An address is 0x and 64 hex digits." });
    expect(parseRecipient("bob").kind).toBe("invalid");
    expect(parseRecipient("-3").kind).toBe("invalid");
  });
});

describe("shortAddress", () => {
  it("keeps the prefix, four digits and the last four", () => {
    expect(shortAddress("0x9e9e145e840ca3d8bbade52673dad2a9d3c94d7fa82aa5f914acdc8fe35f29dc")).toBe("0x9e9e…29dc");
  });
});

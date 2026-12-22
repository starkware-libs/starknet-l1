import { DEMO_ACCOUNTS } from "./faucet";

export type RecipientInput =
  | { kind: "index"; index: number }
  | { kind: "address"; address: string }
  | { kind: "invalid"; reason: string };

/** Parses a full address or a legacy numeric index with an optional # prefix. */
export function parseRecipient(text: string): RecipientInput {
  const trimmed = text.trim();
  if (trimmed === "") {
    return { kind: "invalid", reason: "Enter a full account address." };
  }
  const indexMatch = /^#?(\d{1,7})$/.exec(trimmed);
  if (indexMatch !== null) {
    const index = Number(indexMatch[1]);
    if (index > DEMO_ACCOUNTS.last) {
      return { kind: "invalid", reason: "Enter a full account address." };
    }
    return { kind: "index", index };
  }
  if (/^0x[0-9a-fA-F]{64}$/.test(trimmed)) {
    return { kind: "address", address: trimmed.toLowerCase() };
  }
  if (trimmed.startsWith("0x")) {
    return { kind: "invalid", reason: "An address is 0x and 64 hex digits." };
  }
  return { kind: "invalid", reason: "Enter a full account address." };
}

/** `address` shortened for display: 0x and the first and last four digits. */
export function shortAddress(address: string): string {
  return address.length <= 14 ? address : `${address.slice(0, 6)}…${address.slice(-4)}`;
}

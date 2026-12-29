/**
 * The built signer (signer-pkg/, from `npm run build:signer`) loaded as the browser loads it,
 * in Node: the JavaScript surface the worker calls, end to end. The Rust tests cover the rules;
 * this covers the bindings.
 */
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { beforeAll, describe, expect, it } from "vitest";

import { signerTag } from "../networkSchemes.mjs";
import { DEFAULT_DELAYED_FEE_CAP } from "../nodeApi";
import { type TransactionView, type TransferRequest, paymentAction } from "./protocol";

const pkgDir = fileURLToPath(new URL("../../signer-pkg/", import.meta.url));
const wasmPath = `${pkgDir}demo_wallet_signer_bg.wasm`;

type Signer = typeof import("../../signer-pkg/demo_wallet_signer.js");
let signer: Signer;

beforeAll(async () => {
  if (!existsSync(wasmPath)) {
    throw new Error("signer-pkg/ is missing: run `npm run build:signer` first");
  }
  signer = await import("../../signer-pkg/demo_wallet_signer.js");
  await signer.default({ module_or_path: readFileSync(wasmPath) });
});

type Key = import("../../signer-pkg/demo_wallet_signer.js").WalletKey;

/** `request`, an action of the network `request.chainId`, signed by `key` alone in `role`. */
function signAs(key: Key, request: { chainId?: string | undefined }, role = "owner"): string {
  const unsigned = JSON.parse(key.unsignedAction(JSON.stringify(request)));
  // The request names its network: unsignedAction refuses one that does not.
  return key.addSignature(unsigned.raw, request.chainId!, role);
}

/** `request`, a payment the owner signs, signed by `key`. */
function signPayment(key: Key, request: Partial<TransferRequest>): string {
  return signAs(key, paymentAction(request as TransferRequest));
}

/** What `request`, a payment the owner signs, costs `key`'s account. */
function previewPayment(key: Key, request: TransferRequest, newRecipients: string[], balance: string): string {
  return key.previewAction(JSON.stringify(paymentAction(request)), JSON.stringify({
    ownerKeys: [{ schemeType: signerTag(key.scheme), publicKey: key.publicKey }], newRecipients, balance,
  }));
}

/** Funded account 450 of SNL1_DEVNET, of SLH-BLAKE2s-128f, as the Rust tests pin it too. */
const FUNDED_450 = "0xbd938ee924d8838f312377cb7b7e9bac4baf52f8f9ca169a0f2a1bf500e250e3";

describe("the signer in WebAssembly", () => {
  it("checks draft rules and role counts without loading a key or signing", () => {
    const row = { ownerThreshold: 1, guardianRequired: false, delayLevel: 0 };
    const policy = {
      keys: [{ slots: [{ schemeType: 2, publicKey: FUNDED_450 }] }],
      transferTriplets: [row], changePolicyTriplets: [row], guardian: null,
      watchers: [], thresholdAsWatcher: null, thresholdAsGuardian: null,
      delayedFeeCap: DEFAULT_DELAYED_FEE_CAP,
    };
    const check = (fields: object) => signer.checkPolicy(JSON.stringify({ ...policy, ...fields }));
    expect(check({})).toBeUndefined();
    expect(check({ thresholdAsWatcher: 0 })).toBe("role threshold 0 is outside 1..=1");
    expect(check({ thresholdAsGuardian: 7 })).toBe("a guardian may require at most six signatures");
    expect(check({ transferTriplets: [{ ...row, ownerThreshold: 0 }] })).toBe("a triplet must require at least one signer");
    expect(check({ changePolicyTriplets: [row, row] })).toBe("a triplet occurs twice for the same action");
    expect(check({ transferTriplets: [] })).toBe("each action needs a triplet");
    expect(() => signer.checkPolicy("{")).toThrow();
    const encode = (fields: object) => JSON.parse(signer.encodeInvalidPolicy(JSON.stringify({
      chainId: "SNL1_DEVNET", sender: FUNDED_450, nonce: 1, price: "2", signingMode: "owner",
      action: { kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy: { ...policy, ...fields } },
    })));
    expect(() => encode({})).toThrow();
    const test = encode({ transferTriplets: [] });
    expect(test.expected).toBe("INVALID_ACCOUNT_POLICY");
    expect(() => signer.decodeTransaction(test.raw, "SNL1_DEVNET")).toThrow();
    expect(encode({ watchers: Array(7).fill(FUNDED_450) }).expected).toBe("MALFORMED_TRANSACTION");
    expect(encode({ keys: Array(13).fill(policy.keys[0]) }).expected).toBe("MALFORMED_TRANSACTION");
    expect(() => encode({ keys: Array(14).fill(policy.keys[0]) })).toThrow();
  });

  it("derives funded account 450 at its key hash", () => {
    // The Rust test funded_account_test checks the derivation against addresses the devnet's
    // tests also pin; this pins the address the browser build derives, which the Rust test
    // wallet_account_test pins too.
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    expect(key.address).toBe(FUNDED_450);
    expect(key.scheme).toBe("SLH-BLAKE2s-128f");
    expect(key.publicKey).toMatch(/^0x[0-9a-f]{64}$/);
    key.free();
  });

  it("signs a payment that decodes back as an action of transfers with a valid signature", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const recipient = "0x" + "5a".repeat(32);
    const request = {
      chainId: "SNL1_DEVNET",
      nonce: 3,
      price: "2",
      transfers: [{ recipient, amount: "250000" }],
    };
    const signed = JSON.parse(signPayment(key, request));
    // 58 fixed bytes, action tag, row, token ID, count, one 48-byte payment and a two-byte metadata length.
    expect(signed.bodyBytes).toBe(113);
    expect(signed.transactionBytes).toBe(signed.raw.length / 2 - 1);
    const view = JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    // Typed as the page reads it: a field the signer's JSON lacks, or names otherwise, fails
    // the type check here and the comparison at run time.
    const expected: TransactionView = {
      hash: signed.hash,
      version: 1,
      sender: FUNDED_450,
      nonce: 3,
      price: "2",
      tripletIndex: 0,
      tokenId: 0,
      action: "transfer",
      transfers: [{ recipient, amount: "250000" }],
      stopActions: null,
      proposedPolicy: null,
      alertLevel: null,
      metadata: null,
      senderSigners: [{
        scheme: "SLH-BLAKE2s-128f",
        publicKey: key.publicKey,
        keyHash: expect.stringMatching(/^0x[0-9a-f]{64}$/),
        signatureBytes: 17088,
      }],
      guardianSigners: [],
      signaturesVerify: true,
      bodyBytes: 113,
      transactionBytes: signed.transactionBytes,
    };
    expect(view).toEqual(expected);
    key.free();
  });

  it("signs a payment with the metadata its request names, which decodes back with it", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const metadata = "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";
    const request = {
      chainId: "SNL1_DEVNET",
      nonce: 3,
      price: "2",
      transfers: [{ recipient: "0x" + "5a".repeat(32), amount: "250000" }],
    };
    const without = JSON.parse(signPayment(key, request));
    const signed = JSON.parse(signPayment(key, { ...request, metadata }));
    // 32 more bytes of body, and another transaction.
    expect(signed.bodyBytes).toBe(145);
    expect(signed.hash).not.toBe(without.hash);
    const view = JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    expect(view).toMatchObject({ hash: signed.hash, metadata, signaturesVerify: true, bodyBytes: 145 });
    // It costs the gas of its 32 bytes, 16 each, and nothing else.
    const preview = JSON.parse(previewPayment(key, { ...request, metadata }, [], "1000000"));
    expect(preview).toMatchObject({ bodyBytes: 145, gas: 149_044 + 32 * 16 });
    // What is not 32 bytes of hex is refused before anything is signed.
    expect(() => signPayment(key, { ...request, metadata: metadata.slice(0, -2) })).toThrow(/metadata/);
    key.free();
  });

  it("signs an account's first payment with the original key", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const request = {
      chainId: "SNL1_DEVNET",
      nonce: 0,
      price: "2",
      transfers: [{ recipient: "0x" + "5a".repeat(32), amount: "250000" }],
    };
    const signed = JSON.parse(signPayment(key, request));
    expect(signed.bodyBytes).toBe(113);
    const view = JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    expect(view).toMatchObject({ sender: FUNDED_450, nonce: 0, signaturesVerify: true, bodyBytes: 113 });
    expect(view.senderSigners[0].keyHash).toBe(FUNDED_450);
    key.free();
  });

  it("signs for the network the request names", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const request = { chainId: "SNL1_DEVNET", nonce: 3, price: "2", transfers: [{ recipient: "0x" + "5a".repeat(32), amount: "1" }] };
    const onNetwork1 = JSON.parse(signPayment(key, request));
    const onNetwork7 = JSON.parse(signPayment(key, { ...request, chainId: "DEV_7" }));
    expect(JSON.parse(signer.decodeTransaction(onNetwork7.raw, "DEV_7")).signaturesVerify).toBe(true);
    expect(JSON.parse(signer.decodeTransaction(onNetwork7.raw, "SNL1_DEVNET")).signaturesVerify).toBe(false);
    // The network is part of what is signed, so it changes the hash.
    expect(onNetwork7.hash).not.toBe(onNetwork1.hash);
    expect(() => signPayment(key, { ...request, chainId: undefined })).toThrow("missing field `chainId`");
    key.free();
  });

  it("signs a transaction to several recipients that decodes back in order", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const first = "0x" + "5a".repeat(32);
    const second = "0x" + "6b".repeat(32);
    const transfers = [
      { recipient: first, amount: "1000" },
      { recipient: second, amount: "20" },
      { recipient: "0x" + "7c".repeat(32), amount: "3" },
    ];
    const request = { chainId: "SNL1_DEVNET", nonce: 4, price: "2", transfers };
    const signed = JSON.parse(signPayment(key, request));
    // 113 bytes for one transfer, and 48 for each more: a 32-byte recipient and a 16-byte amount.
    expect(signed.bodyBytes).toBe(209);
    const view = JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    expect(view).toMatchObject({ hash: signed.hash, sender: key.address, nonce: 4, transfers, signaturesVerify: true });
    // Two more credits and one new recipient account.
    const preview = JSON.parse(previewPayment(key, request, [first], "1000000"));
    expect(preview.gas).toBe(149_044 + 2 * 1_000 + 96 * 16 + 1_000_000);
    expect(preview.totalAmount).toBe("1023");
    key.free();
  });

  it("prices first and later payments at the same gas", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const recipient = "0x" + "22".repeat(32);
    const request = { chainId: "SNL1_DEVNET", nonce: 5, price: "2", transfers: [{ recipient, amount: "1000" }] };
    expect(JSON.parse(previewPayment(key, request, [], "1000000"))).toEqual({
      // Account 450 starts with no transfer delay.
      waits: false,
      bodyBytes: 113,
      gas: 149_044,
      newAccountGas: 0,
      maxGas: 149_044 + 1_000_000 + 85_000 + 48_000,
      totalAmount: "1000",
      maxFee: "2564088",
      estimatedFee: "298088",
      balanceAfter: "700912",
    });
    const creating = JSON.parse(previewPayment(key, request, [recipient], "1000000"));
    expect(creating.gas).toBe(1_149_044);
    expect(creating.estimatedFee).toBe("2298088");
    expect(creating.balanceAfter).toBeNull();
    const first = JSON.parse(previewPayment(key, { ...request, nonce: 0 }, [], "1000000"));
    expect(first).toMatchObject({ bodyBytes: 113, gas: 149_044, maxGas: 1_282_044 });
    key.free();
  });

  it("adds the signatures of a funded account of odd index and of its guardian, account 0, in either order", () => {
    const even = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const odd = signer.WalletKey.funded("SNL1_DEVNET", 451);
    const account0 = signer.WalletKey.funded("SNL1_DEVNET", 0);
    expect(even.guardian).toBeUndefined();
    expect(odd.guardian).toBe(account0.address);
    const request = {
      chainId: "SNL1_DEVNET",
      nonce: 0,
      price: "2",
      signingMode: "both",
      action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: "0x" + "22".repeat(32), amount: "5" }] },
    };
    const unsigned = JSON.parse(odd.unsignedAction(JSON.stringify(request)));
    expect(JSON.parse(signer.decodeTransaction(unsigned.raw, "SNL1_DEVNET"))).toMatchObject({ senderSigners: [], guardianSigners: [] });
    const ownerSigned = JSON.parse(odd.addSignature(unsigned.raw, "SNL1_DEVNET", "owner"));
    const signed = JSON.parse(account0.addSignature(ownerSigned.raw, "SNL1_DEVNET", "guardian"));
    const view: TransactionView = JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    expect(view).toMatchObject({ sender: odd.address, tripletIndex: 0, signaturesVerify: true });
    expect(view.senderSigners.map((each) => each.publicKey)).toEqual([odd.publicKey]);
    expect(view.guardianSigners.map((each) => each.publicKey)).toEqual([account0.publicKey]);
    expect([ownerSigned.hash, signed.hash]).toEqual([unsigned.hash, unsigned.hash]);
    // The guardian's approval first, as another wallet returns it: the same transaction.
    const reply = JSON.parse(account0.addSignature(unsigned.raw, "SNL1_DEVNET", "guardian"));
    expect(JSON.parse(odd.addSignature(reply.raw, "SNL1_DEVNET", "owner")).raw).toBe(signed.raw);
    for (const tx of [unsigned, reply]) {
      expect(() => signer.decodeTransaction(tx.raw.slice(0, -2), "SNL1_DEVNET")).toThrow();
      expect(() => signer.decodeTransaction(tx.raw + "00", "SNL1_DEVNET")).toThrow();
      expect(() => odd.addSignature(tx.raw.slice(0, -2), "SNL1_DEVNET", "owner")).toThrow("input ended");
    }
    expect(() => odd.addSignature(signed.raw, "SNL1_DEVNET", "owner")).toThrow("the owner list already holds this key");
    expect(() => odd.addSignature(unsigned.raw, "SNL1_DEVNET", "watcher")).toThrow("no signer role is named watcher");
    // A signature over another network's hash does not verify on this one.
    const elsewhere = JSON.parse(odd.addSignature(unsigned.raw, "SNL1_TESTNET", "owner"));
    expect(JSON.parse(signer.decodeTransaction(elsewhere.raw, "SNL1_DEVNET")).signaturesVerify).toBe(false);
    for (const key of [even, odd, account0]) key.free();
  });

  it("signs a policy change, a recovery and an alert that decode back as such", () => {
    const owner = signer.WalletKey.funded("SNL1_DEVNET", 5);
    const account0 = signer.WalletKey.funded("SNL1_DEVNET", 0);
    const base = { chainId: "SNL1_DEVNET", nonce: 2, price: "2", signingMode: "owner" };
    const read = (key: Key, fields: { signingMode?: string; [field: string]: unknown }) => {
      const role = fields.signingMode === "guardian" ? "guardian" : "owner";
      const signed = JSON.parse(signAs(key, { ...base, ...fields }, role));
      return JSON.parse(signer.decodeTransaction(signed.raw, "SNL1_DEVNET"));
    };
    const proposedPolicy = JSON.parse(owner.setupChange());
    expect(proposedPolicy.delayedFeeCap).toBe(DEFAULT_DELAYED_FEE_CAP);
    const action = { kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy };
    expect(read(owner, { action })).toMatchObject({
      action: "change_policy", tripletIndex: 0, tokenId: null, stopActions: true, proposedPolicy, signaturesVerify: true,
    });
    expect(read(owner, { action: { ...action, stopActions: false } })).toMatchObject({
      action: "change_policy", stopActions: false, proposedPolicy, signaturesVerify: true,
    });
    expect(read(account0, { signingMode: "guardian", sender: owner.address, action: { ...action, tripletIndex: 1 } })).toMatchObject({
      action: "change_policy", tripletIndex: 1, sender: owner.address, senderSigners: [],
      guardianSigners: [{ publicKey: account0.publicKey }], signaturesVerify: true,
    });
    expect(read(account0, { action: { kind: "alert", level: 3 } })).toMatchObject({
      sender: account0.address, action: "alert", alertLevel: 3, tripletIndex: null, tokenId: null, stopActions: null,
      signaturesVerify: true,
    });
    expect(() => read(account0, { action: { kind: "alert", level: 2 } })).toThrow("invalid alert level 2");
    for (const key of [owner, account0]) key.free();
  });

  it("prices a co-signed transfer with the guardian's signature, and one that waits with its row", () => {
    const odd = signer.WalletKey.funded("SNL1_DEVNET", 451);
    const request = {
      chainId: "SNL1_DEVNET",
      nonce: 5,
      price: "2",
      signingMode: "both",
      action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: "0x" + "22".repeat(32), amount: "1000" }] },
    };
    const keys = (length = 1) => Array.from({ length }, (_, index) => ({
      schemeType: signerTag(odd.scheme), publicKey: "0x" + (index + 1).toString(16).padStart(64, "0"),
    }));
    const gas = (context: Record<string, unknown> & { numOwnerSignatures?: number; numGuardianSignatures?: number }) =>
      JSON.parse(odd.previewAction(JSON.stringify(request), JSON.stringify({
        ...context, ownerKeys: keys(context.numOwnerSignatures), guardianKeys: keys(context.numGuardianSignatures),
      }))).gas;
    const paysNow = gas({ waits: false, balance: "1000000" });
    // One owner and one guardian signature, including a guardian policy read.
    expect(paysNow).toBe(344_248);
    const waits = gas({ waits: true, balance: "1000000" });
    // Its queue entry and one existing recipient.
    expect(waits).toBe(paysNow + 85_000);
    expect(gas({ balance: "1000000" })).toBe(paysNow);
    // Three owner keys and two guardian keys: three signatures more than one of each.
    const counted = { waits: false, balance: "1000000", numOwnerSignatures: 3, numGuardianSignatures: 2 };
    expect(gas(counted)).toBe(paysNow + 3 * 169_704);
    expect(gas({ ...counted, numOwnerSignatures: 12, numGuardianSignatures: 6 })).toBe(paysNow + 16 * 169_704);
    expect(() => gas({ ...counted, numOwnerSignatures: 13 })).toThrow("13 owner signatures: a list that signs holds 1 to 12");
    expect(() => gas({ ...counted, numGuardianSignatures: 7 })).toThrow("7 guardian signatures: a list that signs holds 1 to 6");
    const policy = JSON.parse(odd.setupChange());
    expect(policy).toMatchObject({ guardian: odd.guardian, transferTriplets: [{ delayLevel: 2, guardianRequired: true }] });
    expect(gas({ policy, balance: "1000000" })).toBe(waits);
    odd.free();
  });

  it("uses the devnet delay tags for short and long guarded accounts", () => {
    const short = signer.WalletKey.funded("SNL1_DEVNET", 1);
    const long = signer.WalletKey.funded("SNL1_DEVNET", 3);
    expect(short.address).toBe("0x2a10601f03a0bc715ce1a050d1d9d19f8f06ede5de71bab42b03a9e81ce86288");
    expect(JSON.parse(short.setupChange()).transferTriplets[0].delayLevel).toBe(1);
    expect(JSON.parse(long.setupChange()).transferTriplets[0].delayLevel).toBe(2);
    for (const key of [short, long]) key.free();
  });

  it("refuses a malformed request with the reason", () => {
    const key = signer.WalletKey.funded("SNL1_DEVNET", 450);
    const request = { chainId: "SNL1_DEVNET", nonce: 0, price: "2", transfers: [{ recipient: "0x12", amount: "5" }] };
    expect(() => signPayment(key, request)).toThrow(
      "recipient of transfer 0: the hex is 1 bytes long, not 32",
    );
    expect(() => previewPayment(key, request, [], "10")).toThrow(
      "recipient of transfer 0: the hex is 1 bytes long, not 32",
    );
    const valid = { ...request, transfers: [{ recipient: "0x" + "22".repeat(32), amount: "5" }] };
    expect(() => previewPayment(key, valid, ["0x12"], "10")).toThrow(
      "the hex is 1 bytes long, not 32",
    );
    const seventeen = Array.from({ length: 17 }, () => "0x" + "22".repeat(32));
    expect(() => previewPayment(key, valid, seventeen, "10")).toThrow(
      "17 new recipients, above the 16 a transaction pays",
    );
    expect(() => signer.WalletKey.fromSeed("RSA-2048", "0x" + "09".repeat(48))).toThrow("no signature scheme is named RSA-2048");
    key.free();
  });

  it("gives the gas limits of starknet-pq-ledger-core", () => {
    expect(signer.blockGasLimit()).toBe(450_000_000n);
    expect(signer.maxTxGas()).toBe(19_768_544n);
  });

  it("makes the account of a seed the browser drew, as the native build does", () => {
    // The same seed and address as the signer's Rust test wallet_account_test, so both builds agree.
    const key = signer.WalletKey.fromSeed("SLH-BLAKE2s-128s", "0x" + "09".repeat(48));
    expect(key.address).toBe("0x507c0a92ac9351f68aaa481d154fd15e62c8a7df7e32ef066e66d850f2ed9eda");
    key.free();
    expect(signer.seedLength("SLH-BLAKE2s-128s")).toBe(48);
    expect(signer.seedLength("SLH-DSA-SHA2-128s")).toBe(48);
    expect(() => signer.WalletKey.fromSeed("SLH-BLAKE2s-128s", "0x" + "09".repeat(47))).toThrow(
      "a SLH-BLAKE2s-128s seed is 48 bytes, and this one is 47",
    );
  });

  it("rejects one byte beyond the largest signed transaction before decoding", () => {
    const limit = 309_364;
    expect(() => signer.decodeTransaction("0x" + "00".repeat(limit + 1), "SNL1_DEVNET")).toThrow(
      `the hex is longer than ${limit} bytes`,
    );
    expect(() => signer.decodeTransaction("0x00", "SNL1_DEVNET")).toThrow();
  });
});

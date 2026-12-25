/// <reference lib="webworker" />
/**
 * The signer worker: loads the signer's WebAssembly, holds the keys it loaded, and answers the
 * page's requests one at a time, so a signature never blocks the page.
 *
 * The worker does not keep a key from the page. The page holds the seed of every account made
 * in the browser (in memory, and unencrypted in `localStorage`) and sends it with each request;
 * the worker derives the signing key from it once and keeps that. These are devnet keys.
 */

import init, {
  WalletKey,
  blockGasLimit,
  checkPolicy,
  decodeTransaction,
  encodeInvalidPolicy,
  maxTxGas,
  seedLength,
} from "../../signer-pkg/demo_wallet_signer.js";
import { type KeyRef, keyName } from "../accounts";
import { signerTag } from "../networkSchemes.mjs";
import type { KeyInfo, KeySlot, PolicyView, SignedAction, SignerRequest, SignerResponse, TransactionView } from "./protocol";

const scope = self as unknown as DedicatedWorkerGlobalScope;
const ready = init({ module_or_path: "/signer/demo_wallet_signer_bg.wasm" });
const keys = new Map<string, WalletKey>();

function loadKey(ref: KeyRef): { key: WalletKey; loadMs: number } {
  const name = keyName(ref);
  const held = keys.get(name);
  if (held !== undefined) {
    return { key: held, loadMs: 0 };
  }
  const started = performance.now();
  const key =
    ref.kind === "funded"
      ? WalletKey.funded(ref.chainId, ref.index)
      : WalletKey.fromSeed(ref.scheme, ref.seed);
  const loadMs = performance.now() - started;
  keys.set(name, key);
  return { key, loadMs };
}

function handle(request: SignerRequest): unknown {
  switch (request.op) {
    case "loadKey": {
      const { key, loadMs } = loadKey(request.key);
      const policy: PolicyView = JSON.parse(key.setupChange());
      const info: KeyInfo = {
        address: key.address,
        publicKey: key.publicKey,
        scheme: key.scheme,
        guardian: key.guardian ?? null,
        setup: key.guardian === undefined ? null : policy,
        keySlot: policy.keys[0]!.slots[0]!,
        loadMs,
      };
      return info;
    }
    case "unsignedAction":
      return JSON.parse(loadKey(request.key).key.unsignedAction(JSON.stringify(request.request)));
    case "signAction": {
      const { owners, guardians } = request.signers;
      // Every key is derived before the clock starts: signingMs is the signatures alone.
      const signers = [
        ...owners.map((ref) => ({ key: loadKey(ref).key, role: "owner" })),
        ...guardians.map((ref) => ({ key: loadKey(ref).key, role: "guardian" })),
      ];
      const chainId = request.request.chainId;
      let signed: Omit<SignedAction, "signingMs">;
      if (request.approval === undefined) {
        if (signers.length === 0) throw new Error("no key signs this action");
        signed = JSON.parse(loadKey(request.key).key.unsignedAction(JSON.stringify(request.request)));
      } else {
        // A guardian's approval of an action it signs alone is the action, signed.
        const { hash, bodyBytes, transactionBytes }: TransactionView = JSON.parse(decodeTransaction(request.approval, chainId));
        signed = { hash, raw: request.approval, bodyBytes, transactionBytes };
      }
      const started = performance.now();
      for (const { key, role } of signers) {
        signed = JSON.parse(key.addSignature(signed.raw, chainId, role));
      }
      return { ...signed, signingMs: performance.now() - started };
    }
    case "encodeInvalidPolicy":
      return JSON.parse(encodeInvalidPolicy(JSON.stringify(request.request)));
    case "checkPolicy":
      return checkPolicy(JSON.stringify(request.policy)) ?? null;
    case "previewAction": {
      const { key } = loadKey(request.key);
      const { signers, ...context } = request.context;
      const slot = ({ scheme, publicKey }: Pick<KeyInfo, "scheme" | "publicKey">) => ({
        schemeType: signerTag(scheme), publicKey,
      });
      const signingSlot = (ref: KeyRef | KeySlot) => "schemeType" in ref ? ref : slot(loadKey(ref).key);
      const ownerKeys = signers ? signers.owners.map(signingSlot) : [slot(key)];
      const guardianKeys = signers?.guardians.map(signingSlot) ?? [];
      return JSON.parse(key.previewAction(JSON.stringify(request.request), JSON.stringify({
        ...context, ownerKeys, guardianKeys,
      })));
    }
    case "decodeTransaction":
      return JSON.parse(decodeTransaction(request.raw, request.chainId));
    case "seedLength":
      return seedLength(request.scheme);
    case "blockGasLimit":
      // The block gas limit fits exactly in a JavaScript number.
      return Number(blockGasLimit());
    case "maxTxGas":
      // It is at most the block gas limit.
      return Number(maxTxGas());
  }
}

scope.onmessage = async (event: MessageEvent<SignerRequest>) => {
  const request = event.data;
  let response: SignerResponse;
  try {
    await ready;
    response = { id: request.id, ok: true, value: handle(request) };
  } catch (error) {
    response = {
      id: request.id,
      ok: false,
      error: error instanceof Error ? error.message : String(error),
    };
  }
  scope.postMessage(response);
};

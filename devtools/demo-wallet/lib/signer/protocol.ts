/**
 * The messages between the page and the signer worker, which runs `starknet-pq-ledger-core`
 * compiled to WebAssembly off the main thread: an SLH-BLAKE2s-128s signature takes about a quarter
 * of a second, too long to block the page.
 */

import type { KeyRef } from "../accounts";

/** What the wallet asks to send: a payment the owner signs from the key's own account. */
export interface TransferRequest {
  /** The id of the network the transaction is for, from spq_getNetwork: it is part of what is signed. */
  chainId: string;
  /** The nonce the sender is at. */
  nonce: number;
  price: string;
  transfers: { recipient: string; amount: string }[];
  /** Exercise the node's rejection of a zero amount with checks off. */
  allowZeroAmounts?: boolean;
  /** Exercise node rejection with checks off. */
  allowSelfTransfer?: boolean;
  /** The transaction's metadata, `0x` and 64 hex digits; absent for none. */
  metadata?: string;
}

/** Which roles sign: the owner's keys, the owner's and the guardian's, or the guardian's alone. */
export type SigningMode = "owner" | "both" | "guardian";

/** What an action does (the signer crate's `ActionKindRequest`). */
export type ActionKindRequest =
  | {
      kind: "transfers";
      tripletIndex: number;
      transfers: { recipient: string; amount: string }[];
      /** Exercise the node's rejection of a zero amount with checks off. */
      allowZeroAmounts?: boolean;
      allowSelfTransfer?: boolean;
    }
  /** `stopActions`: whether the change cancels the sender's waiting transfers and blocks new ones until it is in force. */
  | { kind: "changePolicy"; tripletIndex: number; stopActions: boolean; proposedPolicy: PolicyView }
  /** Sets the sender's alert level, 0 or 3 to 9: what a watchtower sends. */
  | { kind: "alert"; level: number };

/** What the wallet asks an account to do (the signer crate's `ActionRequest`). */
export interface ActionRequest {
  chainId: string;
  /** The sender's nonce. */
  nonce: number;
  price: string;
  signingMode: SigningMode;
  /**
   * The account that sends; absent for the key's own account. A recovery, which the guardian
   * signs alone, names the account it recovers.
   */
  sender?: string;
  action: ActionKindRequest;
  /** The transaction's metadata, `0x` and 64 hex digits; absent for none. */
  metadata?: string;
}

/** What an action's gas depends on beyond its body (the signer crate's `PreviewContext`). */
export interface PreviewContext {
  /** The sender's policy in force; defaults to the initial policy for the signing account. */
  policy?: PolicyView;
  /** The recipients with no account record yet: each costs gas to create. */
  newRecipients?: string[];
  /**
   * Whether the transfers wait, and pay for their row of the queue: the account's transfer delay
   * or an active alert of one of its watchtowers. Absent: whether its policy has a transfer
   * delay.
   */
  waits?: boolean;
  balance: string;
  /** How many owner keys sign, 1 to 12; absent for one. Counted only when the owner signs. */
  numOwnerSignatures?: number;
  /** How many guardian keys sign, 1 to 6; absent for one. Counted only when the guardian signs. */
  numGuardianSignatures?: number;
  /** Local signing keys or the public slots fixed by the other account's policy. */
  signers?: { owners: KeyRef[] | KeySlot[]; guardians: KeyRef[] | KeySlot[] };
  numWatchers?: number;
}

/**
 * Build a payment under the selected transfer rule. Guardian-only payments also need a sender.
 */
export function paymentAction(request: TransferRequest, signingMode: SigningMode = "owner", tripletIndex = 0): ActionRequest {
  const { transfers, allowZeroAmounts, allowSelfTransfer, ...rest } = request;
  return {
    ...rest,
    signingMode,
    action: {
      kind: "transfers",
      tripletIndex,
      transfers,
      ...(allowZeroAmounts === undefined ? {} : { allowZeroAmounts }),
      ...(allowSelfTransfer === undefined ? {} : { allowSelfTransfer }),
    },
  };
}

/** A key the worker now holds, with the account it signs for. */
export interface KeyInfo {
  /** Hash of the original public key. */
  address: string;
  publicKey: string;
  scheme: string;
  /** The requested guardian for a funded account. */
  guardian: string | null;
  setup: PolicyView | null;
  keySlot: KeySlot;
  /** How long deriving the key took, in milliseconds; 0 when the worker already held it. */
  loadMs: number;
}

/** A signed action, ready to submit (the signer crate's `SignedAction`). */
export interface SignedAction {
  hash: string;
  raw: string;
  bodyBytes: number;
  transactionBytes: number;
  /** How long the signatures took together, in milliseconds. */
  signingMs: number;
}

/** The keys that sign an action, by role. A role the signing mode leaves out has none. */
export interface SigningKeys {
  owners: KeyRef[];
  guardians: KeyRef[];
}

/** What an action costs (the signer crate's `ActionPreview`). */
export interface ActionPreview {
  /** Whether it was priced as transfers that wait for their release; `false` for a change or an alert. */
  waits: boolean;
  bodyBytes: number;
  signersPending?: false;
  /** Portion of the estimate for creating new recipient records. */
  newAccountGas: number;
  /** The gas in the state the context describes. */
  gas: number;
  /** Upper bound across possible states for these keys. */
  maxGas: number;
  /** The sum of the amounts; "0" for an action that is not one of transfers. */
  totalAmount: string;
  maxFee: string;
  estimatedFee: string;
  balanceAfter: string | null;
}

/** A request can be reviewed before the other account's public keys are known. */
export type ReviewPreview = ActionPreview | { signersPending: true; waits: boolean; balanceAfter: null };

/** A signed payment. */
export type SignedTransfer = SignedAction;

/** What a payment costs. */
export type TransferPreview = ActionPreview;

/** One signature of a decoded transaction (the signer crate's `SignerView`). */
export interface SignerView {
  scheme: string;
  publicKey: string;
  /** The account address derived from this key. */
  keyHash: string;
  signatureBytes: number;
}

export interface KeySlot {
  schemeType: number;
  publicKey: string;
}

export interface Triplet {
  guardianRequired: boolean;
  ownerThreshold: number;
  /** Protocol delay level, with zero for immediate execution. */
  delayLevel: number;
}

export interface PolicyView {
  keys: { slots: KeySlot[] }[];
  transferTriplets: Triplet[];
  changePolicyTriplets: Triplet[];
  guardian: string | null;
  watchers: string[];
  thresholdAsGuardian: number | null;
  thresholdAsWatcher: number | null;
  /** The most the account's waiting transfers may have paid in fees together, in base units. */
  delayedFeeCap: string;
}

/** A decoded action (the signer crate's `TransactionView`); `null` is what its action does not carry. */
export interface TransactionView {
  hash: string;
  version: number;
  sender: string;
  nonce: number;
  price: string;
  /** Who signs: `owner`, `both` (the owner and the guardian) or `guardian`. */
  tripletIndex: number | null;
  /** The token shared by the batch, 0 for STRK. Null for other actions. */
  tokenId: number | null;
  action: "transfer" | "change_policy" | "alert";
  transfers: { recipient: string; amount: string }[];
  /** Whether a policy change cancels the sender's transfers. Null for other actions. */
  stopActions: boolean | null;
  proposedPolicy: PolicyView | null;
  /** Delay tag for an alert. Zero clears it and tags 3 through 9 set a positive level. */
  alertLevel: number | null;
  /** The body's metadata, 32 bytes as `0x` hex; null for none. */
  metadata: string | null;
  /** The owner keys' signatures; none for a recovery, which the guardian signs alone. */
  senderSigners: SignerView[];
  /** The guardian keys' signatures; none when the rule asks no guardian. */
  guardianSigners: SignerView[];
  /** Whether the signatures are good as far as the transaction alone says. */
  signaturesVerify: boolean;
  bodyBytes: number;
  transactionBytes: number;
}

export type SignerRequest =
  | { id: number; op: "loadKey"; key: KeyRef }
  | {
      id: number;
      op: "signAction";
      /** The key whose account sends when the request names no sender. */
      key: KeyRef;
      request: ActionRequest;
      signers: SigningKeys;
      /**
       * A transaction a guardian in another wallet signed, which the page checked against
       * `request`: the owner keys add their signatures to it.
       */
      approval?: string;
    }
  | { id: number; op: "unsignedAction"; key: KeyRef; request: ActionRequest }
  | { id: number; op: "encodeInvalidPolicy"; request: ActionRequest }
  | { id: number; op: "checkPolicy"; policy: PolicyView }
  | { id: number; op: "previewAction"; key: KeyRef; request: ActionRequest; context: PreviewContext }
  | { id: number; op: "decodeTransaction"; raw: string; chainId: string }
  | { id: number; op: "seedLength"; scheme: string }
  | { id: number; op: "blockGasLimit" }
  | { id: number; op: "maxTxGas" };

export type SignerResponse =
  | { id: number; ok: true; value: unknown }
  | { id: number; ok: false; error: string };

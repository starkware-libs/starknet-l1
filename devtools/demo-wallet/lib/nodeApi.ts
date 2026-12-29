/**
 * The node API as the wallet calls it: JSON-RPC 2.0 at `POST /v0`, and a submission alone at
 * `POST /v0/submit`, straight from the browser, with params by name. See `docs/API.md` for
 * request and response formats and error codes. The devnet script shares the scheme
 * names in `networkSchemes.mjs`. Fields use snake_case. The node sends scheme names, logical
 * key pairs and numeric delay levels. The wallet uses tags for each key's scheme, triplet
 * delay and alert level, display names for unsafe schemes and slots for logical keys.
 */

import { STRK_DECIMALS } from "./amounts";
import { CHAIN_WINDOW } from "./chain";
import { DELAY_SECONDS } from "./duration";
import { ALL_SCHEMES, schemeName, schemeTag } from "./networkSchemes.mjs";
import type { PolicyView, KeySlot, Triplet } from "./signer/protocol";

/** The node API's URL: dev-01's endpoint in a deployment, a local devnet's by default. */
export const NODE_API_URL = process.env.NEXT_PUBLIC_SPQ_RPC_URL ?? "http://127.0.0.1:9545/v0";

/** The version the signer puts in each transaction (`TransactionVersion::V1`). */
export const WALLET_TX_VERSION = 1;

/**
 * Where the node takes a submission, beside `endpoint`, the path of its other methods
 * (`…/v0` → `…/v0/submit`): one call per request, never in a batch.
 */
export function submitEndpoint(endpoint: string): string {
  return `${endpoint.replace(/\/+$/, "")}/submit`;
}

/** The most calls the node takes in one batch (the part's "Limits"); longer lists go in several. */
export const MAX_BATCH_CALLS = 50;

/** What the network is, from spq_getNetwork. */
export interface NetworkInfo {
  apiVersion: string;
  /** The chain ID used to sign transactions. */
  chainId: string;
  /** The genesis block's hash: a devnet that starts over has a new one. */
  genesisHash: string;
  /** The schemes that are unsafe in the block after the head: a key signs with another of its slots, if it has one. */
  unsafeSchemes: string[];
  /** The transaction versions the node accepts, in strictly increasing order. */
  txVersions: number[];
  /** The block interval the network targets, in seconds. */
  blockIntervalSeconds: number;
  /** How far ahead of a node's clock a block's timestamp may run, in seconds. */
  maxFutureTimestampSeconds: number;
  /** How many accounts the devnet funds at genesis; `undefined` off a devnet. */
  fundedAccounts: number | undefined;
  feeParams: FeeParams;
  /** The commit the node was built from, when the build recorded one. */
  nodeCommit: string | undefined;
}

export interface FeeParams {
  minPrice: string;
  maxPrice: string;
}

/** The chain's head, from spq_getHead. */
export interface Head {
  hash: string;
  height: number;
  /** The head's block timestamp, in seconds since the Unix epoch. */
  timestamp: number;
}

export type ForkBlock = Pick<BlockInfo, "hash" | "height" | "parentHash">;

export interface ForkRange {
  fromHeight: number;
  toHeight: number;
}

export interface Forks {
  current: ForkBlock[];
  olderHeight: number | null;
  newerHeight: number | null;
  head: Pick<Head, "hash" | "height">;
  blocks: ForkBlock[];
  truncated: boolean;
}

/** An account at the head, from spq_getAccount. */
export interface AccountState {
  address: string;
  /** Whether the account has a record. One without a record has balance 0 and nonce 0. */
  exists: boolean;
  /** The balance in base units, a decimal string. */
  balance: string;
  /** The nonce its next transaction must carry. */
  nonce: number;
  /**
   * The fees its waiting transfers paid, in base units, a decimal string. The policy's
   * `delayedFeeCap` limits them when a transfer is taken. They can be above it after a policy
   * change that kept the waiting transfers and lowered the cap.
   */
  waitingFees: string;
  /** The height of the head the node read. */
  headHeight: number;
  /** The hash of the head the node read. */
  headHash: string;
  /** Its policy at the head. */
  policyState: AccountPolicyState;
  /** The current alert, absent while idle or after a clear. */
  alert?: AccountAlert | undefined;
  /** Highest current level among followed watchers. Zero when idle, absent unless requested. */
  watcherDelayLevel?: number;
  /** Current levels in policy order, including idle watchers, when requested. */
  watcherAlertLevels?: number[];
}

/** An account's policy at the head, from spq_getAccount's `policy_state`. */
export interface AccountPolicyState {
  /** The policy in force: what signs for the account and how long its transfers wait. */
  inForce: ActivePolicy;
  /** Watchtowers needed to resolve pending policy history at this head. */
  historyWatchers: string[];
  /** The policy change the account requested and still waiting; `undefined` for none. */
  pendingChange: PendingChange | undefined;
}

/** Whether the node refuses the account's transfers: a pending change that cancels transfers does, until it is in force. */
export function transfersBlocked(policyState: AccountPolicyState): boolean {
  return policyState.pendingChange?.stopActions === true;
}

// Until the first change, only the address is stored. The wallet supplies the actual key. The
// initial policy delays no transfer, so it has no fee cap.
type InitialPolicy = Omit<PolicyView, "keys" | "delayedFeeCap"> & { keys: null; delayedFeeCap: null };
export type ActivePolicy = PolicyView | InitialPolicy;

/** The cap of an account's first proposal, 10,000 STRK: starknet_pq_ledger_core::DEFAULT_DELAYED_FEE_CAP. */
export const DEFAULT_DELAYED_FEE_CAP = (10_000n * 10n ** BigInt(STRK_DECIMALS)).toString();

/**
 * The network's initial policy, which `spq_getAccount` gives as a null `in_force`: the key whose
 * hash is the address signs transfers and policy changes alone with no delay, and acts for the
 * account as a guardian; the account has no guardian or watchers and cannot publish an alert.
 */
export function initialPolicy(): InitialPolicy {
  const row: Triplet = { guardianRequired: false, ownerThreshold: 1, delayLevel: 0 };
  return {
    keys: null, transferTriplets: [row], changePolicyTriplets: [{ ...row }],
    guardian: null, watchers: [], thresholdAsGuardian: 1, thresholdAsWatcher: null,
    delayedFeeCap: null,
  };
}

/**
 * The most the account's next transfer that waits can pay in fees, in base units. Zero while the
 * waiting fees are at or above the cap, as they can be after a policy change that kept the
 * waiting transfers and lowered the cap.
 */
export function delayedFeeLeft({ waitingFees, policyState }: AccountState): bigint {
  const left = BigInt(policyState.inForce.delayedFeeCap ?? 0) - BigInt(waitingFees);
  return left > 0n ? left : 0n;
}

/** The complete policy a change starts from. The initial one takes `owner` and the default fee cap. */
export function withOwnerKey(policy: ActivePolicy, owner: KeySlot): PolicyView {
  if (policy.keys) return policy;
  return { ...policy, keys: [{ slots: [owner] }], delayedFeeCap: DEFAULT_DELAYED_FEE_CAP };
}

export interface AccountAlert {
  level: number;
  levelSetAt: number;
}

export interface PendingChange {
  tripletIndex: number;
  /** Whether the change canceled the account's waiting transfers and blocks new ones until it is in force. */
  stopActions: boolean;
  proposedPolicy: PolicyView;
  requestedAt: number;
  ownDueAt: number;
  expectedActivationAt: number;
}

/** Where a delayed transfer stands, from spq_getTransactionStatus's `delayed`. */
export interface DelayedStatus {
  state: "waiting" | "released" | "dropped";
  /** Why it was dropped: a policy change canceled it, or the balance did not cover it at its release. */
  reason: "canceled" | "insufficient_funds" | undefined;
  /** The first block timestamp at which it may be (or for a dropped one could have been) released, in seconds. */
  releaseAt: number;
  /** Height of the release block. Absent while waiting. */
  blockHeight?: number;
}

/** One transfer of a transaction in a block. */
export interface BlockTransfer {
  recipient: string;
  /** In base units, a decimal string. */
  amount: string;
}

/** What an action does, as spq_getBlock names it. */
export const ACTION_NAMES = ["transfer", "change_policy", "alert"] as const;
export type ActionName = (typeof ACTION_NAMES)[number];

/** A transaction's body as spq_getBlock decodes it: an action, with no authorization. */
export interface BlockTx {
  hash: string;
  /** The account that pays. */
  sender: string;
  nonce: number;
  /** The bid per unit of gas, a decimal string. */
  price: string;
  /** What the action does. */
  action: ActionName;
  /** Present only for a transfer with a canonical inclusion result. */
  effect?: "paid" | "delayed";
  /** The transfers of an action of transfers, in order; empty for anything else. */
  transfers: BlockTransfer[];
  /** Its metadata, 32 bytes as `0x` hex; absent for none. */
  metadata?: string;
}

/** What a block's release phase did with a delayed transfer, as spq_getBlock names it. */
export const RELEASE_OUTCOMES = ["released", "dropped"] as const;

/** A final release in commitment order. The inclusion block identifies the sender. */
export interface BlockRelease {
  hash: string;
  outcome: (typeof RELEASE_OUTCOMES)[number];
}

/** A 450M release budget can examine at most 45,000 rows at 10,000 gas each. */
export const MAX_BLOCK_RELEASES = 45_000;

/** What a read of several blocks found. */
export interface BlockReads {
  /** The blocks read, by height. */
  blocks: Map<number, BlockInfo>;
  /** The heights the node has no block at: its answer was `null`. */
  missing: number[];
  /** The heights whose read failed, or whose answer is malformed or names another height. */
  failed: number[];
  /** The first failure, for a message; `undefined` when none failed. */
  problem: string | undefined;
}

/** A block, from spq_getBlock. */
export interface BlockInfo {
  hash: string;
  height: number;
  parentHash: string;
  /** In seconds since the Unix epoch. */
  timestamp: number;
  /** The gas its transactions used. */
  gas: number;
  /** Where the block's reward went: its producer's address. */
  rewardAddress: string;
  /** Its transactions' hashes, in block order. */
  txHashes: string[];
  /** In block order. A null slot means missing data. An unrequested list is undefined. */
  transactions: (BlockTx | null)[] | undefined;
  /**
   * The final releases in commitment order, `undefined` when they were not
   * asked for, or for a block off the current chain.
   */
  releases: BlockRelease[] | undefined;
}

/** The names of the node's refusals, by JSON-RPC error code (the part's "Errors" table). */
export const REFUSAL_NAMES: Readonly<Record<number, string>> = {
  1: "MALFORMED_TRANSACTION",
  2: "INVALID_SIGNATURE",
  3: "DUPLICATE_SIGNER",
  4: "INVALID_SIGNATURE_ORDER",
  5: "SIGNATURE_COUNT_MISMATCH",
  6: "UNAUTHORIZED_KEY",
  7: "WRONG_SIGNATURE_SCHEME",
  8: "ROLE_DISABLED",
  9: "INVALID_TRIPLET_INDEX",
  10: "NONCE_TOO_LOW",
  11: "NONCE_TOO_HIGH",
  12: "INSUFFICIENT_FUNDS",
  13: "PRICE_ABOVE_MAXIMUM",
  14: "ARITHMETIC_OVERFLOW",
  16: "ZERO_TRANSFER_AMOUNT",
  17: "TRANSFER_BLOCKED",
  18: "INVALID_ACCOUNT_POLICY",
  19: "CHANGE_DELAY_LONGER_THAN_PENDING",
  20: "CHANGE_REPLACEMENT_TOO_EARLY",
  21: "INVALID_ALERT_LEVEL",
  22: "ALERT_LEVEL_UNCHANGED",
  23: "ALERT_LOWERING_TOO_EARLY",
  24: "POOL_FULL",
  26: "REPLACEMENT_UNDERPRICED",
  27: "REPLACEMENT_NOT_ALLOWED",
  28: "HEAD_MOVED",
  29: "SELF_TRANSFER",
  30: "DUPLICATE_RECIPIENT",
  31: "INVALID_RECIPIENT_ORDER",
  33: "PRICE_BELOW_MINIMUM",
  36: "DELAYED_FEE_CAP_EXCEEDED",
  38: "STOP_ACTIONS_REQUIRED",
};

/**
 * A submission is unconfirmed when the node reports an internal error or the wallet
 * cannot read a matching response. The node may hold the transaction in either case,
 * so the wallet polls its status by hash.
 */
export type SubmitOutcome =
  | { kind: "accepted"; hash: string; where: "pool" | "included" }
  | { kind: "unconfirmed"; hash: string; reason: string }
  | {
      kind: "refused";
      reason: string;
      /** The refusal's name, such as NONCE_TOO_HIGH; `undefined` for a code the wallet does not know. */
      code: string | undefined;
      /** The nonce the account is at, for NONCE_TOO_LOW and NONCE_TOO_HIGH. */
      expectedNonce?: number;
      /** The competing transaction hash for a refused replacement. */
      poolTxHash?: string;
    };

/** Canonical inclusion of a delayed transfer, or null if it left the chain. */
export type PaymentOrigin = { height: number; hash: string } | null;

/** A transaction's status, from spq_getTransactionStatus. */
export type TxStatus =
  | { kind: "absent"; headHash: string }
  | {
      kind: "included";
      /** The head at which this receipt was read, distinct from the inclusion block. */
      headHash: string;
      blockHash: string;
      height: number;
      position: number;
      depth: number;
      /** The delayed transfer it requested; `undefined` for one paid in its block. */
      delayed?: DelayedStatus;
    };

/** The code of the error for a request the network refused before any node saw it (HTTP 403). */
export const EDGE_REFUSED = 403;
/** The code of the error for a request the node did not answer in time. */
export const TIMED_OUT = 408;
/** How long the wallet waits for the node to answer one request, in milliseconds. */
export const REQUEST_TIMEOUT_MS = 15_000;

/** A JSON-RPC error the node answered with, or a request that got no answer. */
export class NodeApiError extends Error {
  constructor(
    readonly code: number,
    message: string,
    readonly data: unknown,
  ) {
    // The message may carry the node's text, and the sent log stores it.
    super(capped(message));
    this.name = "NodeApiError";
  }
}

interface Call {
  method: string;
  /** Params by name; `undefined` for a method that takes none. */
  params: Record<string, unknown> | undefined;
}

/**
 * One request's outcome. An error is `answered` when the node answered this request's id with
 * it; otherwise nothing answered the request itself (no item with its id, or an error with no
 * id), and the node may still have acted on it.
 */
type Outcome = { result: unknown } | { error: NodeApiError; answered: boolean };

/**
 * The state of `address` in `states`, an answer of `NodeApi.accounts`; throws the node's error
 * for it, or one saying the node answered nothing for it.
 */
export function accountIn(states: ReadonlyMap<string, AccountState | NodeApiError>, address: string): AccountState {
  const state = states.get(address);
  if (state === undefined) throw new NodeApiError(-32603, "the node answered no result", undefined);
  if (state instanceof NodeApiError) throw state;
  return state;
}

/** The node API at `endpoint`. */
export class NodeApi {
  private nextId = 1;

  constructor(
    private readonly endpoint: string = NODE_API_URL,
    private readonly fetchImpl: typeof fetch = (input, init) => fetch(input, init),
    /** How long to wait for one answer, in milliseconds. */
    private readonly timeoutMs: number = REQUEST_TIMEOUT_MS,
  ) {}

  async network(): Promise<NetworkInfo> {
    return parseNetwork(await this.call("spq_getNetwork", undefined));
  }

  async head(): Promise<Head> {
    return parseHead(await this.call("spq_getHead", undefined));
  }

  /** The account at `address`. Throws a `NodeApiError` when the read fails. */
  async account(address: string, at?: string, includeWatcherDelayLevel = false): Promise<AccountState> {
    return accountIn(await this.accounts([address], at, includeWatcherDelayLevel ? address : undefined), address);
  }

  /**
   * Every address's account, read in batches of at most `MAX_BATCH_CALLS`. A failed read maps to
   * its error. Only `watcherDelayFor` needs its watchers read, even in a batch with recipients.
   */
  async accounts(
    addresses: string[], at?: string, watcherDelayFor?: string,
  ): Promise<Map<string, AccountState | NodeApiError>> {
    const outcomes = await this.batch(
      addresses.map((address) => ({
        method: "spq_getAccount",
        params: { address, at, include_watcher_delay_level: address === watcherDelayFor || undefined },
      })),
    );
    const accounts = new Map<string, AccountState | NodeApiError>();
    addresses.forEach((address, index) => {
      const outcome = outcomes[index];
      if (outcome === undefined) {
        accounts.set(address, new NodeApiError(-32603, "the node answered no result", undefined));
      } else if ("error" in outcome) {
        accounts.set(address, outcome.error);
      } else {
        // A malformed result is that address's error, not the whole read's.
        try {
          const account = parseAccount(address, outcome.result, address === watcherDelayFor);
          if (at !== undefined && account.headHash !== at) {
            throw new NodeApiError(-32603, "The head changed. Review again.", account.headHash);
          }
          accounts.set(address, account);
        } catch (error) {
          accounts.set(address, asNodeApiError(error));
        }
      }
    });
    return accounts;
  }

  /**
   * Submits the signed transaction `raw` (0x hex), whose hash is `hash`, and says what became of
   * it. A refusal is an answer. So is a failure after the request may have reached the node:
   * `unconfirmed`, since the node may hold the transaction and the wallet asks for its status.
   * A request the network refused before any node saw it (`EDGE_REFUSED`) throws: nothing was
   * sent.
   */
  async submitSigned(raw: string, hash: string): Promise<SubmitOutcome> {
    try {
      return await this.submit(raw);
    } catch (error) {
      if (error instanceof NodeApiError && error.code === EDGE_REFUSED) {
        throw error;
      }
      return { kind: "unconfirmed", hash, reason: capped(error instanceof Error ? error.message : String(error)) };
    }
  }

  /** Returns an admission decision. Throws on internal errors and unreliable responses. */
  async submit(raw: string): Promise<SubmitOutcome> {
    // One call, not a batch, on the path of submissions, which refuses batches.
    const [outcome] = await this.exchange(
      [{ method: "spq_submitTransaction", params: { transaction: raw } }],
      submitEndpoint(this.endpoint),
    );
    if (outcome === undefined) {
      throw new NodeApiError(-32603, "the node answered no result", undefined);
    }
    if ("error" in outcome) {
      // A server failure can happen after submission. Keep the hash and check for
      // inclusion, just as for a response that cannot be matched to this request.
      if (!outcome.answered || outcome.error.code === -32603) {
        throw outcome.error;
      }
      return refusal(outcome.error);
    }
    return parseSubmit(outcome.result);
  }

  async forks(range?: ForkRange): Promise<Forks> {
    const params = range && { from_height: String(range.fromHeight), to_height: String(range.toHeight) };
    return parseForks(await this.call("spq_getForks", params), range);
  }

  /** Exact lookup, kept separate from the current chain since a hash can name another branch. */
  async blockByHash(hash: string): Promise<BlockInfo | undefined> {
    const result = await this.call("spq_getBlock", { block_id: hash, bodies: true, releases: true });
    if (result === null) return undefined;
    const block = parseBlock(result);
    if (block.hash !== hash) throw new NodeApiError(-32603, "The node returned a different block hash.", result);
    return block;
  }

  /**
   * The blocks at `heights` on the node's current chain, with their transactions' bodies and
   * their releases when `bodies` is set, read in batches of at most `MAX_BATCH_CALLS`: the blocks read, the heights
   * the node answered it has no block at (`null`), and the heights whose read failed or whose
   * answer is malformed or names another height, with the first such problem.
   */
  async blocks(heights: number[], bodies: boolean): Promise<BlockReads> {
    const outcomes = await this.batch(
      heights.map((height) => ({ method: "spq_getBlock", params: { block_id: String(height), bodies, releases: bodies } })),
    );
    const reads: BlockReads = { blocks: new Map(), missing: [], failed: [], problem: undefined };
    const fail = (height: number, problem: string) => {
      reads.failed.push(height);
      reads.problem ??= `block ${height}: ${problem}`;
    };
    heights.forEach((height, index) => {
      const outcome = outcomes[index];
      if (outcome === undefined) return fail(height, "no answer");
      if ("error" in outcome) return fail(height, outcome.error.message);
      if (outcome.result === null) {
        reads.missing.push(height);
        return;
      }
      try {
        const block = parseBlock(outcome.result);
        if (block.height !== height) return fail(height, `the node answered block ${block.height}`);
        reads.blocks.set(height, block);
      } catch (error) {
        fail(height, error instanceof Error ? error.message : String(error));
      }
    });
    return reads;
  }

  async paymentOrigins(hashes: string[]): Promise<Map<string, PaymentOrigin>> {
    const origins = new Map<string, PaymentOrigin>();
    for (const [hash, status] of await this.statuses(hashes)) {
      origins.set(hash, status.kind === "included" && status.delayed !== undefined
        ? { height: status.height, hash: status.blockHash }
        : null);
    }
    return origins;
  }

  /** A single explorer lookup. Keep the head used by the node and surface any read failure. */
  async transactionStatus(hash: string): Promise<{ headHeight: number; status: TxStatus }> {
    const result = asRecord(await this.call("spq_getTransactionStatus", { hash }), "status");
    const head = asRecord(result.head, "status head");
    const headHeight = asDecimalNumber(head.height, "head height");
    const status = parseStatus(result);
    if (status.kind === "included") {
      if (status.height > headHeight || status.depth - 1 !== headHeight - status.height) {
        throw new NodeApiError(-32603, "The transaction depth does not match the head.", result);
      }
      // The node uses a u32 index. The explorer displays a one-based position.
      if (status.position > 0xffff_ffff) {
        throw new NodeApiError(-32603, "Invalid transaction position.", result);
      }
    }
    return { headHeight, status };
  }

  /** Leave failed or malformed reads out so the wallet can keep its last observation. */
  async statuses(hashes: string[]): Promise<Map<string, TxStatus>> {
    const outcomes = await this.batch(
      hashes.map((hash) => ({ method: "spq_getTransactionStatus", params: { hash } })),
    );
    const statuses = new Map<string, TxStatus>();
    hashes.forEach((hash, index) => {
      const outcome = outcomes[index];
      if (outcome === undefined || "error" in outcome) {
        return;
      }
      try {
        statuses.set(hash, parseStatus(outcome.result));
      } catch {
        // Left out, as a failed read is.
      }
    });
    return statuses;
  }

  /** The result of `method`. `FaucetApi` calls the faucet service through it. */
  async call(method: string, params: Record<string, unknown> | undefined): Promise<unknown> {
    const [outcome] = await this.batch([{ method, params }]);
    if (outcome === undefined) {
      throw new NodeApiError(-32603, "the node answered no result", undefined);
    }
    if ("error" in outcome) {
      throw outcome.error;
    }
    return outcome.result;
  }

  /** Sends `calls` in batches of at most `MAX_BATCH_CALLS`, and returns their outcomes in order. */
  private async batch(calls: Call[]): Promise<Outcome[]> {
    const outcomes: Outcome[] = [];
    for (let start = 0; start < calls.length; start += MAX_BATCH_CALLS) {
      outcomes.push(...(await this.oneBatch(calls.slice(start, start + MAX_BATCH_CALLS))));
    }
    return outcomes;
  }

  /** Keep the other half's answers if one smaller block read fails in transit. */
  private async blockHalf(calls: Call[]): Promise<Outcome[]> {
    try {
      return await this.oneBatch(calls);
    } catch (error) {
      return calls.map(() => ({ error: asNodeApiError(error), answered: false }));
    }
  }

  /** Sends one batch, splitting only oversized block reads, and returns outcomes in request order. */
  private async oneBatch(calls: Call[]): Promise<Outcome[]> {
    return this.exchange(calls);
  }

  /**
   * Posts `calls` to `url`: as a batch to the endpoint, or, with a `url` of its own, as one call
   * alone, which `calls` must then be. Returns outcomes in request order.
   */
  private async exchange(calls: Call[], url?: string): Promise<Outcome[]> {
    if (calls.length === 0) {
      return [];
    }
    const requests = calls.map((call) => ({
      jsonrpc: "2.0",
      id: this.nextId++,
      method: call.method,
      ...(call.params === undefined ? {} : { params: call.params }),
    }));
    // A request with no deadline could hang the poll, which runs one at a time, for good.
    const signal = AbortSignal.timeout(this.timeoutMs);
    let answer: unknown;
    try {
      const response = await this.fetchImpl(url ?? this.endpoint, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(url === undefined ? requests : requests[0]),
        signal,
      });
      if (response.status === 403) {
        throw new NodeApiError(
          EDGE_REFUSED,
          "the node's endpoint refused this request (403): it may answer only some networks",
          undefined,
        );
      }
      answer = await response.json();
    } catch (error) {
      if (signal.aborted) {
        throw new NodeApiError(TIMED_OUT, `the node did not answer within ${this.timeoutMs / 1_000} s`, undefined);
      }
      throw error;
    }
    const answers = Array.isArray(answer) ? answer : [answer];
    const byId = new Map<unknown, Record<string, unknown>>();
    let unmatched: NodeApiError | undefined;
    for (const item of answers) {
      if (typeof item !== "object" || item === null) {
        continue;
      }
      const record = item as Record<string, unknown>;
      if (record.id === null || record.id === undefined) {
        unmatched = toError(record.error);
      } else {
        byId.set(record.id, record);
      }
    }
    // JSON-RPC -32011 rejects the whole batch before any individual answer. A single
    // oversized block is a failed read. Never replay a submission or a partial answer.
    if (answers.length === 1 && unmatched?.code === -32011 && calls.length > 1 &&
        calls.every((call) => call.method === "spq_getBlock")) {
      const middle = Math.ceil(calls.length / 2);
      const first = await this.blockHalf(calls.slice(0, middle));
      return first.concat(await this.blockHalf(calls.slice(middle)));
    }
    return requests.map((request): Outcome => {
      const record = byId.get(request.id);
      if (record === undefined) {
        return {
          error: unmatched ?? new NodeApiError(-32603, `no answer to ${request.method}`, undefined),
          answered: false,
        };
      }
      if ("error" in record && record.error !== undefined && record.error !== null) {
        return { error: toError(record.error), answered: true };
      }
      return { result: record.result };
    });
  }
}

function asNodeApiError(error: unknown): NodeApiError {
  return error instanceof NodeApiError
    ? error
    : new NodeApiError(-32603, error instanceof Error ? error.message : String(error), undefined);
}

/**
 * The most characters of the node's text the wallet keeps in an error or a refusal, which the
 * sent log stores: a longer answer would fill the browser's storage.
 */
export const MAX_NODE_TEXT = 500;

/** `text`, cut to [`MAX_NODE_TEXT`] characters with an ellipsis when longer. */
function capped(text: string): string {
  return text.length > MAX_NODE_TEXT ? `${text.slice(0, MAX_NODE_TEXT)}…` : text;
}

function toError(value: unknown): NodeApiError {
  const error = (typeof value === "object" && value !== null ? value : {}) as Record<string, unknown>;
  const code = typeof error.code === "number" ? error.code : -32603;
  const name = typeof error.message === "string" ? error.message : "the node answered an error";
  // JSON-RPC's own errors carry their detail as a string in `data` ("Invalid params" names the
  // parameter and why), so it goes in the message a person reads.
  const message = typeof error.data === "string" && error.data !== "" ? `${name}: ${error.data}` : name;
  return new NodeApiError(code, message, error.data);
}

/** A submission's error as a refusal, with the fields the part's "Errors" table names. */
function refusal(error: NodeApiError): SubmitOutcome {
  const data = (typeof error.data === "object" && error.data !== null ? error.data : {}) as Record<string, unknown>;
  const code = REFUSAL_NAMES[error.code];
  const outcome: SubmitOutcome = { kind: "refused", reason: capped(refusalText(code, error.message, data)), code };
  const expectedNonce = optionalDecimalNumber(field(data, "expectedNonce"));
  if (expectedNonce !== undefined) {
    outcome.expectedNonce = expectedNonce;
  }
  const poolTxHash = field(data, "poolTxHash");
  if (typeof poolTxHash === "string") {
    outcome.poolTxHash = capped(poolTxHash);
  }
  return outcome;
}

/**
 * What the refusal named `code` means, for a person: the node's message is only the name, and
 * its detail is in `data`. A code the wallet does not know keeps the node's `message`.
 */
function refusalText(code: string | undefined, message: string, data: Record<string, unknown>): string {
  const expectedNonce = optionalDecimalNumber(field(data, "expectedNonce"));
  const nonceText = expectedNonce !== undefined ? ` ${expectedNonce}` : "";
  switch (code) {
    case "MALFORMED_TRANSACTION":
      return `the transaction does not decode (${code})`;
    case "INVALID_SIGNATURE":
      return `the signature does not verify for this account (${code})`;
    case "ARITHMETIC_OVERFLOW":
      return `a transaction calculation exceeds the protocol limit (${code})`;
    case "SELF_TRANSFER":
      return `a transfer cannot pay its sender (${code})`;
    case "DUPLICATE_RECIPIENT":
      return `combine amounts for the same recipient (${code})`;
    case "INVALID_RECIPIENT_ORDER":
      return `sort recipients by increasing address (${code})`;
    case "PRICE_BELOW_MINIMUM":
      return `the price is below the network minimum (${code})`;
    case "ZERO_TRANSFER_AMOUNT":
      return `each transfer must have a positive amount (${code})`;
    case "NONCE_TOO_LOW":
      return `the account already used this nonce: its next is${nonceText} (${code})`;
    case "NONCE_TOO_HIGH":
      return `the nonce is ahead of the account's${nonceText}: an account has one transaction in flight at a time (${code})`;
    case "INSUFFICIENT_FUNDS":
      return `the balance does not cover the fee and immediate payments (${code})`;
    case "DELAYED_FEE_CAP_EXCEEDED":
      return `the fees of the account's waiting transfers would exceed its delayed fee cap (${code})`;
    case "POOL_FULL":
      return `the node's pool is full and this transaction pays too little to enter it (${code})`;
    case "REPLACEMENT_NOT_ALLOWED":
      return `this transaction cannot replace the one in the pool (${code})`;
    case "REPLACEMENT_UNDERPRICED":
      return `the account already has a transaction in the pool, and this one does not outbid it (${code})`;
    case "TRANSFER_BLOCKED":
      return "A pending policy change blocks transfers until it activates.";
    case "CHANGE_DELAY_LONGER_THAN_PENDING":
      return "The new change would take longer than the pending one.";
    case "CHANGE_REPLACEMENT_TOO_EARLY":
      return "A change with the same delay must wait five minutes.";
    case "STOP_ACTIONS_REQUIRED":
      return "The pending change stops transfers, and the change that replaces it must stop them too.";
    case "SIGNATURE_COUNT_MISMATCH":
      return "The number of signatures does not match the selected rule.";
    case "ROLE_DISABLED":
      return "The account has disabled this signing role.";
    case "PRICE_ABOVE_MAXIMUM":
      return `the price is above the network maximum (${code})`;
    case "ALERT_LEVEL_UNCHANGED":
      return "The alert already has this level.";
    case "ALERT_LOWERING_TOO_EARLY":
      return "The current alert has not reached its minimum duration.";
    default:
      return message;
  }
}

/** The field named `camelName`, or its snake_case spelling. */
function field(record: Record<string, unknown>, camelName: string): unknown {
  if (camelName in record) {
    return record[camelName];
  }
  const snakeName = camelName.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`);
  return record[snakeName];
}

export function asRecord(value: unknown, what: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new NodeApiError(-32603, `the node's ${what} is not an object`, value);
  }
  return value as Record<string, unknown>;
}

function asNumber(value: unknown, what: string): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new NodeApiError(-32603, `the node's ${what} is not a whole number`, value);
  }
  return value;
}

/**
 * Whether `value` is the canonical decimal string of a whole number, with at most `maxDigits`
 * digits: the one form the node writes an integer wider than 32 bits in. The length is checked
 * first, so a long answer is refused without the work of reading it.
 */
function isCanonicalDecimal(value: unknown, maxDigits: number): value is string {
  return typeof value === "string" && value.length <= maxDigits && /^(0|[1-9][0-9]*)$/.test(value);
}

/** A `u64` has at most 20 decimal digits. */
const MAX_U64_DIGITS = 20;

/**
 * `value` as a number: the node writes every 64-bit integer (a height, a time, a nonce, an
 * amount of gas) as its canonical decimal string, since a JSON number is exact only up to 2^53.
 * The wallet holds them as numbers, so one past that is refused, not rounded.
 */
export function asDecimalNumber(value: unknown, what: string): number {
  if (!isCanonicalDecimal(value, MAX_U64_DIGITS)) {
    throw new NodeApiError(-32603, `the node's ${what} is not a whole number in decimal`, value);
  }
  const read = Number(value);
  if (!Number.isSafeInteger(read)) {
    throw new NodeApiError(-32603, `the node's ${what} is larger than this wallet can hold`, value);
  }
  return read;
}

/** The largest u128, the type of every amount and price the node sends, and its 39 digits. */
const MAX_U128 = 2n ** 128n - 1n;
const MAX_DECIMAL_DIGITS = 39;

/** `value`, a canonical decimal of at most `MAX_U128`. */
export function asDecimal(value: unknown, what: string): string {
  if (!isCanonicalDecimal(value, MAX_DECIMAL_DIGITS) || BigInt(value) > MAX_U128) {
    throw new NodeApiError(-32603, `the node's ${what} is not a decimal amount`, value);
  }
  return value;
}

/** The bytes of a hash, key hash or address: the longest hex value the node sends. */
const DIGEST_BYTES = 32;

export const MAX_KEYS = 12;
/** The most guardian signatures a transaction carries, so the highest threshold as a guardian. */
export const MAX_GUARDIAN_SIGNATURES = 6;
export const MAX_WATCHERS = 6;
export const MAX_TRIPLETS = 6;

/**
 * `value` as lowercase 0x hex of at most `maxBytes` bytes. The cap keeps a node's oversized value
 * out of the wallet's state, which it saves in the browser's storage.
 */
function asHex(value: unknown, what: string, maxBytes = DIGEST_BYTES): string {
  if (typeof value !== "string" || !/^0x[0-9a-fA-F]*$/.test(value)) {
    throw new NodeApiError(-32603, `the node's ${what} is not 0x hex`, value);
  }
  if (value.length > 2 + 2 * maxBytes) {
    throw new NodeApiError(-32603, `the node's ${what} is longer than ${maxBytes} bytes`, value.slice(0, 80));
  }
  if (value.length % 2 !== 0) {
    throw new NodeApiError(-32603, `the node's ${what} is not a whole number of bytes`, value.slice(0, 80));
  }
  return value.toLowerCase();
}

/** `list` as a list of at most `maxLength` values, each read by `read`. */
function cappedList<T>(list: unknown, what: string, maxLength: number, read: (each: unknown) => T): T[] {
  if (!Array.isArray(list)) throw new NodeApiError(-32603, `the node's ${what} is not a list`, list);
  if (list.length > maxLength) {
    throw new NodeApiError(-32603, `the node lists ${list.length} ${what}, above the ${maxLength} it may`, list.length);
  }
  return list.map(read);
}

/** A policy's list of hashes or addresses, at most `maxLength` of them. */
function hexList(list: unknown, what: string, maxLength: number): string[] {
  return cappedList(list, what, maxLength, (each) => asHex(each, what));
}

/** An optional 64-bit field, a decimal string, or `undefined` if it is absent or malformed. */
function optionalDecimalNumber(value: unknown): number | undefined {
  try {
    return asDecimalNumber(value, "optional number");
  } catch {
    return undefined;
  }
}

function optionalString(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

/** A transaction version occupies one byte, so at most 256 distinct versions can be listed. */
const MAX_TX_VERSIONS = 256;

function parseTxVersions(value: unknown): number[] {
  let previous = -1;
  return cappedList(value, "transaction versions", MAX_TX_VERSIONS, (each) => {
    const version = asNumber(each, "transaction version");
    if (version >= MAX_TX_VERSIONS || version <= previous) {
      throw new NodeApiError(-32603, "the node's transaction versions must be strictly increasing bytes", value);
    }
    previous = version;
    return version;
  });
}

function parseUnsafeSchemes(value: unknown): string[] {
  return cappedList(value, "unsafe schemes", ALL_SCHEMES.length, (each) => {
    const name = schemeName(schemeTag(each) ?? 0);
    if (name === undefined) throw new NodeApiError(-32603, "the node names an unknown unsafe scheme", each);
    return name;
  });
}

export function parseNetwork(value: unknown): NetworkInfo {
  const record = asRecord(value, "network");
  const txVersions = parseTxVersions(field(record, "txVersions"));
  const chainId = field(record, "chainId");
  if (typeof chainId !== "string" || chainId.length === 0 || chainId.length > 32 || /[^A-Z0-9_]/.test(chainId)) {
    throw new NodeApiError(-32603, "Invalid chain ID.", value);
  }
  const fundedAccounts = field(record, "fundedAccounts");
  const apiVersion = field(record, "apiVersion");
  if (typeof apiVersion !== "string") {
    throw new NodeApiError(-32603, "the node's API version is not a string", apiVersion);
  }
  return {
    apiVersion,
    chainId,
    genesisHash: asHex(field(record, "genesisHash"), "genesis hash"),
    unsafeSchemes: parseUnsafeSchemes(field(record, "unsafeSchemes")),
    txVersions,
    blockIntervalSeconds: asDecimalNumber(field(record, "blockIntervalSeconds"), "block interval"),
    maxFutureTimestampSeconds: asDecimalNumber(field(record, "maxFutureTimestampSeconds"), "future timestamp bound"),
    fundedAccounts: fundedAccounts === null ? undefined : asDecimalNumber(fundedAccounts, "number of funded accounts"),
    nodeCommit: optionalString(field(record, "nodeCommit")),
    feeParams: parseFeeParams(field(record, "feeParams")),
  };
}

function parseFeeParams(value: unknown): FeeParams {
  const record = asRecord(value, "fee parameters");
  const minPrice = asDecimal(field(record, "minPrice"), "minimum gas price");
  const maxPrice = asDecimal(field(record, "maxPrice"), "maximum gas price");
  if (BigInt(minPrice) === 0n || BigInt(minPrice) > BigInt(maxPrice)) {
    throw new NodeApiError(-32603, "Invalid network price bounds.", value);
  }
  return { minPrice, maxPrice };
}

const MAX_FORK_BLOCKS = 64;
const MAX_FORK_HEIGHTS = 256;

export function parseForks(value: unknown, range?: ForkRange): Forks {
  const record = asRecord(value, "forks");
  const head = asRecord(record.head, "forks head");
  function hash(value: unknown): string {
    const text = asHex(value, "block hash");
    if (text.length !== 2 + 2 * DIGEST_BYTES) throw new NodeApiError(-32603, "Incomplete block hash.", value);
    return text;
  }
  if (typeof record.truncated !== "boolean") throw new NodeApiError(-32603, "Missing truncation flag.", value);
  function readBlock(entry: unknown): ForkBlock {
    const block = asRecord(entry, "block");
    return {
      height: asDecimalNumber(block.height, "block height"),
      hash: hash(block.hash),
      parentHash: hash(field(block, "parentHash")),
    };
  }
  const height = asDecimalNumber(head.height, "head height");
  const headHash = hash(head.hash);
  const first = range?.fromHeight ?? Math.max(0, height - CHAIN_WINDOW + 1);
  const last = range?.toHeight ?? Number.MAX_SAFE_INTEGER;
  const current = cappedList(record.current, "current blocks", MAX_FORK_HEIGHTS, readBlock);
  const blocks = cappedList(record.blocks, "competing blocks", MAX_FORK_BLOCKS, readBlock);
  const neighbor = (value: unknown) => value === null ? null : asDecimalNumber(value, "neighboring fork height");
  const olderHeight = neighbor(field(record, "olderHeight"));
  const newerHeight = neighbor(field(record, "newerHeight"));
  if (current.length !== Math.max(0, Math.min(last, height) - first + 1) ||
      current.some((block, i) => block.height !== first + i ||
        (i > 0 && block.parentHash !== current[i - 1]!.hash) ||
        (block.height === height && block.hash !== headHash)) ||
      new Set(current.map(block => block.hash)).size !== current.length ||
      blocks.some(block => block.height < first || block.height > last) ||
      (olderHeight !== null && olderHeight >= first) || (newerHeight !== null && newerHeight <= last)) {
    throw new NodeApiError(-32603, "Inconsistent fork range.", value);
  }
  return { head: { height, hash: headHash }, current, blocks, olderHeight, newerHeight, truncated: record.truncated };
}

export function parseHead(value: unknown): Head {
  const record = asRecord(value, "head");
  return {
    hash: asHex(field(record, "hash"), "head hash"),
    height: asDecimalNumber(field(record, "height"), "head height"),
    timestamp: asDecimalNumber(field(record, "timestamp"), "head timestamp"),
  };
}

export function parseAccount(address: string, value: unknown, includeWatcherDelayLevel = false): AccountState {
  const record = asRecord(value, "account");
  const head = asRecord(field(record, "head"), "account head");
  if (record.address !== undefined && asHex(record.address, "account address") !== address.toLowerCase()) {
    throw new NodeApiError(-32603, "The node returned a different account address.", value);
  }
  if (typeof record.exists !== "boolean") throw new NodeApiError(-32603, "Missing account existence flag.", value);
  const account: AccountState = {
    address,
    exists: record.exists,
    balance: asDecimal(field(record, "balance"), "balance"),
    nonce: asDecimalNumber(field(record, "nonce"), "nonce"),
    waitingFees: asDecimal(field(record, "waiting_fees"), "waiting fees"),
    headHeight: asDecimalNumber(head.height, "head height"),
    headHash: asHex(head.hash, "head hash"),
    policyState: parsePolicyState(field(record, "policy_state")),
    alert: parseAlert(field(record, "alert")),
  };
  // No transfer waits under the initial policy, which has no delay, watcher or cap.
  if (account.policyState.inForce.delayedFeeCap === null && account.waitingFees !== "0") {
    throw new NodeApiError(-32603, "waiting fees under the initial policy", value);
  }
  if (includeWatcherDelayLevel) {
    const levels = cappedList(record.watcher_alert_levels, "watcher levels", MAX_WATCHERS, parseAlertLevel);
    const maximum = parseAlertLevel(record.watcher_delay_level);
    if (levels.length !== account.policyState.inForce.watchers.length || maximum !== Math.max(0, ...levels)) {
      throw new NodeApiError(-32603, "inconsistent watcher levels", levels);
    }
    account.watcherAlertLevels = levels;
    account.watcherDelayLevel = maximum;
  }
  return account;
}

function parseAlertLevel(value: unknown): number {
  const level = asNumber(value, "alert level");
  if (level !== 0 && (level < 3 || level > 9)) throw new NodeApiError(-32603, "invalid alert level", value);
  return level;
}

function parseAlert(value: unknown): AccountAlert | undefined {
  if (value == null) return undefined;
  const record = asRecord(value, "alert");
  const level = parseAlertLevel(record.level);
  if (level === 0) throw new NodeApiError(-32603, "invalid alert level", record.level);
  return { level, levelSetAt: asDecimalNumber(field(record, "levelSetAt"), "alert start") };
}

function parsePolicyState(value: unknown): AccountPolicyState {
  const record = asRecord(value, "account policy");
  const inForce = field(record, "inForce");
  const pending = field(record, "pendingChange");
  return {
    historyWatchers: hexList(field(record, "historyWatchers"), "history watchers", MAX_WATCHERS),
    inForce: inForce === null ? initialPolicy() : parsePolicy(inForce),
    pendingChange: pending == null ? undefined : parsePendingChange(pending),
  };
}

function parsePendingChange(value: unknown): PendingChange {
  const record = asRecord(value, "pending change");
  const stopActions = field(record, "stopActions");
  if (typeof stopActions !== "boolean") {
    throw new NodeApiError(-32603, "the node's pending change does not say whether it cancels transfers", value);
  }
  return {
    tripletIndex: asNumber(field(record, "tripletIndex"), "triplet index"),
    stopActions,
    proposedPolicy: parsePolicy(field(record, "proposedPolicy")),
    requestedAt: asDecimalNumber(field(record, "requestedAt"), "request time"),
    ownDueAt: asDecimalNumber(field(record, "ownDueAt"), "base due time"),
    expectedActivationAt: asDecimalNumber(field(record, "expectedActivationAt"), "expected activation"),
  };
}

/** A public key: the node names its scheme, and the wallet holds the scheme's wire tag. */
function parseKey(value: unknown): KeySlot {
  const slot = asRecord(value, "key slot");
  const scheme = field(slot, "scheme");
  const schemeType = schemeTag(scheme);
  if (schemeType === undefined) {
    throw new NodeApiError(-32603, `the node's signature scheme is not one the wallet knows: ${String(scheme)}`, scheme);
  }
  return { schemeType, publicKey: asHex(field(slot, "publicKey"), "public key") };
}

/** A logical key: the pair of its first public key and its second or `null`, as one or two slots. */
function parseLogicalKey(value: unknown): PolicyView["keys"][number] {
  if (!Array.isArray(value) || value.length !== 2) {
    throw new NodeApiError(-32603, "the node's logical key is not a pair", value);
  }
  const [first, second] = value;
  const firstSlot = parseKey(first);
  return { slots: second === null ? [firstSlot] : [firstSlot, parseKey(second)] };
}

function parseTriplet(value: unknown): Triplet {
  const row = asRecord(value, "signing rule");
  const guardianRequired = field(row, "guardianRequired");
  const delayLevel = asNumber(row.delay_level, "delay level");
  if (delayLevel >= DELAY_SECONDS.length || typeof guardianRequired !== "boolean") {
    throw new NodeApiError(-32603, "invalid signing rule", value);
  }
  return { guardianRequired, delayLevel, ownerThreshold: asNumber(field(row, "ownerThreshold"), "owner threshold") };
}

/**
 * A stored policy, which always lists its keys. Its thresholds are refused outside the bounds of
 * the ledger's `AccountPolicy::new`, since the wallet signs with as many keys as they count.
 */
export function parsePolicy(value: unknown): PolicyView {
  const record = asRecord(value, "account policy");
  const keys = cappedList(record.keys, "keys", MAX_KEYS, parseLogicalKey);
  const transferTriplets = cappedList(field(record, "transferTriplets"), "transfer rules", MAX_TRIPLETS, parseTriplet);
  const changePolicyTriplets = cappedList(field(record, "changePolicyTriplets"), "change rules", MAX_TRIPLETS, parseTriplet);
  if (!keys.length || !transferTriplets.length ||
      transferTriplets.some((row) => row.delayLevel > 8) || !changePolicyTriplets.length ||
      [...transferTriplets, ...changePolicyTriplets].some((row) => row.ownerThreshold > keys.length)) {
    throw new NodeApiError(-32603, "invalid policy keys or signing rules", value);
  }
  /** The threshold `name`, `null` when the role is off, refused outside 1 to `max`. */
  const threshold = (name: string, max: number) => {
    const value = field(record, name);
    if (value === null) return null;
    const n = asNumber(value, name);
    if (n < 1 || n > max) throw new NodeApiError(-32603, "invalid role threshold", n);
    return n;
  };
  return {
    keys, transferTriplets, changePolicyTriplets,
    guardian: record.guardian === null ? null : asHex(record.guardian, "guardian"),
    watchers: hexList(record.watchers, "watchers", MAX_WATCHERS),
    thresholdAsGuardian: threshold("thresholdAsGuardian", Math.min(keys.length, MAX_GUARDIAN_SIGNATURES)),
    thresholdAsWatcher: threshold("thresholdAsWatcher", keys.length),
    delayedFeeCap: asDecimal(field(record, "delayedFeeCap"), "delayed fee cap"),
  };
}

function parseDelayed(value: unknown): DelayedStatus | undefined {
  if (value === null) return undefined;
  const record = asRecord(value, "delayed transfer");
  const releaseAt = asDecimalNumber(field(record, "releaseAt"), "release time");
  const releaseBlock = field(record, "releaseBlock");
  if (record.outcome === null && record.reason === null && releaseBlock === null) {
    return { state: "waiting", releaseAt, reason: undefined };
  }
  const outcome = asName(record.outcome, RELEASE_OUTCOMES, "release outcome");
  const block = asRecord(releaseBlock, "release block");
  if (outcome === "released" && record.reason !== null) {
    throw new NodeApiError(-32603, "the released transfer has a drop reason", value);
  }
  return {
    state: outcome,
    reason: outcome === "dropped"
      ? asName(record.reason, ["canceled", "insufficient_funds"] as const, "drop reason")
      : undefined,
    releaseAt,
    blockHeight: asDecimalNumber(block.height, "release height"),
  };
}

export function parseSubmit(value: unknown): SubmitOutcome {
  const record = asRecord(value, "submit answer");
  const where = String(field(record, "status") ?? "");
  if (where !== "pool" && where !== "included") {
    throw new NodeApiError(-32603, `the node put the transaction in an unknown place: ${where}`, value);
  }
  return { kind: "accepted", hash: asHex(field(record, "hash"), "transaction hash"), where };
}

export function parseStatus(value: unknown): TxStatus {
  const record = asRecord(value, "status");
  const headHash = asDigest(asRecord(record.head, "status head").hash, "head hash");
  if (record.inclusion === null) {
    return { kind: "absent", headHash };
  }
  const inclusion = asRecord(record.inclusion, "inclusion");
  const delayed = parseDelayed(record.delayed);
  return {
    kind: "included",
    headHash,
    blockHash: asHex(inclusion.hash, "block hash"),
    height: asDecimalNumber(inclusion.height, "block height"),
    position: asNumber(inclusion.position, "position"),
    depth: asDecimalNumber(inclusion.depth, "depth"),
    ...(delayed === undefined ? {} : { delayed }),
  };
}

function parseTransfer(value: unknown): BlockTransfer {
  const record = asRecord(value, "transfer");
  return {
    recipient: asHex(field(record, "recipient"), "recipient"),
    amount: asDecimal(field(record, "amount"), "amount"),
  };
}

/** `value` as one of `names`, which are what the node may call `what`. */
export function asName<Name extends string>(value: unknown, names: readonly Name[], what: string): Name {
  const name = names.find((each) => each === value);
  if (name === undefined) {
    throw new NodeApiError(-32603, `the node's ${what} is not one the wallet knows: ${String(value)}`, value);
  }
  return name;
}

/** Each body belongs to the hash in the same transaction entry. */
export function parseBlockTx(value: unknown): BlockTx {
  const entry = asRecord(value, "transaction entry");
  const record = asRecord(entry.body, "transaction body");
  const action = asName(record.action, ACTION_NAMES, "action");
  if (action === "transfer" && asNumber(record.token_id, "token ID") !== 0) {
    throw new NodeApiError(-32603, "the wallet only supports STRK transfers", value);
  }
  const transfers = action === "transfer" ? cappedList(record.transfers, "transfers", 16, parseTransfer) : [];
  if (action !== "transfer" && record.transfers !== undefined) {
    throw new NodeApiError(-32603, "unexpected transfers on this action", value);
  }
  const metadata = field(record, "metadata");
  if (action !== "transfer" && entry.effect !== undefined) {
    throw new NodeApiError(-32603, "unexpected effect on this action", value);
  }
  return {
    hash: asHex(field(entry, "txHash"), "transaction hash"),
    ...(entry.effect === undefined ? {} : { effect: asName(entry.effect, ["paid", "delayed"] as const, "transfer effect") }),
    sender: asHex(field(record, "sender"), "sender"),
    nonce: asDecimalNumber(field(record, "nonce"), "nonce"),
    price: asDecimal(field(record, "price"), "price"),
    action,
    transfers,
    ...(metadata === null || metadata === undefined ? {} : { metadata: asDigest(metadata, "metadata") }),
  };
}

/** `value` as lowercase 0x hex of exactly `DIGEST_BYTES` bytes. */
export function asDigest(value: unknown, what: string): string {
  const digest = asHex(value, what);
  if (digest.length !== 2 + 2 * DIGEST_BYTES) {
    throw new NodeApiError(-32603, `the node's ${what} is not ${DIGEST_BYTES} bytes`, digest);
  }
  return digest;
}

/** One entry of a block's `releases`. */
function parseRelease(value: unknown): BlockRelease {
  const record = asRecord(value, "release");
  return {
    hash: asHex(field(record, "tx_hash"), "released transaction hash"),
    outcome: asName(field(record, "outcome"), RELEASE_OUTCOMES, "release outcome"),
  };
}

export function parseBlock(value: unknown): BlockInfo {
  const record = asRecord(value, "block");
  const entries = field(record, "txEntries");
  if (!Array.isArray(entries)) throw new NodeApiError(-32603, "expected a transaction list", value);
  const txHashes = entries.map((entry) => asHex(field(asRecord(entry, "entry"), "txHash"), "transaction hash"));
  const transactions = entries.length > 0 && entries.every((entry) => entry.body === undefined)
    ? undefined
    : entries.map((entry) => entry.body == null ? null : parseBlockTx(entry));
  const releases = field(record, "releases");
  if (Array.isArray(releases) && releases.length > MAX_BLOCK_RELEASES) {
    throw new NodeApiError(-32603, `the node lists ${releases.length} releases, above the ${MAX_BLOCK_RELEASES} the wallet reads`, undefined);
  }
  return {
    hash: asHex(field(record, "hash"), "block hash"),
    height: asDecimalNumber(field(record, "height"), "block height"),
    parentHash: asHex(field(record, "parentHash"), "parent hash"),
    timestamp: asDecimalNumber(field(record, "timestamp"), "block timestamp"),
    gas: asDecimalNumber(field(record, "gasUsed"), "block gas"),
    rewardAddress: asHex(field(record, "rewardAddress"), "reward address"),
    txHashes,
    transactions,
    releases: Array.isArray(releases) ? releases.map(parseRelease) : undefined,
  };
}

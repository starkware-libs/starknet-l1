import { DEMO_ACCOUNTS, hasDemoAccounts } from "./faucet";
import {
  type ActiveAccount,
  type KeyRef,
  type ResolvedGuardian,
  type OwnAccount,
  type ReplacementKey,
  fundedKeyRef,
  keyName,
  usableReplacementKeys,
} from "./accounts";
import { schemeName, signerTag } from "./networkSchemes.mjs";
import {
  type AccountState,
  type ActivePolicy,
  type NetworkInfo,
  type NodeApi,
  accountIn,
  WALLET_TX_VERSION,
} from "./nodeApi";
import { shortAddress } from "./recipient";
import { loadJson, networkKey, saveJson } from "./storage";
import type {
  ActionPreview,
  ActionRequest,
  KeySlot,
  PolicyView,
  PreviewContext,
  ReviewPreview,
  SignedAction,
  SignerView,
  TransactionView,
} from "./signer/protocol";
import type { SignerClient } from "./signer/signerClient";

export interface GuardianWallet {
  network: NetworkInfo;
  api: NodeApi;
  signer: SignerClient;
  resolve: (address: string, index?: number, at?: string) => Promise<ResolvedGuardian>;
}

/** The number of signatures `policy`'s account approves with as a guardian. */
function guardianThreshold(policy: ActivePolicy): number {
  if (policy.thresholdAsGuardian === null) throw new Error("This account has disabled guardian signing.");
  return policy.thresholdAsGuardian;
}

/** Which slot of a key signs depends on these: the schemes the network enables, and the unsafe ones. */
type SchemeRules = Pick<NetworkInfo, "schemes" | "unsafeSchemes">;

/** The slot of a key that signs in the next block, by the rule of `LogicalKey::select`. */
function selectedSlot({ schemes, unsafeSchemes }: SchemeRules, slots: KeySlot[]): KeySlot | undefined {
  const isOneOf = (names: readonly string[], slot: KeySlot) => names.includes(schemeName(slot.schemeType) ?? "");
  const enabledSlots = slots.filter((slot) => isOneOf(schemes, slot));
  return enabledSlots.find((slot) => !isOneOf(unsafeSchemes, slot)) ?? enabledSlots[0];
}

// A threshold smaller than the eligible set leaves the signing subset unknown.
function requiredSlots(rules: SchemeRules, policy: ActivePolicy, threshold: number): KeySlot[] {
  // The initial policy identifies its key only by the account address.
  if (policy.keys === null) return [];
  const eligible = policy.keys
    .map(({ slots }) => selectedSlot(rules, slots))
    .filter((slot) => slot !== undefined);
  if (eligible.length < threshold) throw new Error("Too few keys are enabled on this network to meet the signing threshold.");
  return eligible.length === threshold ? eligible : [];
}

/**
 * Whether `key` signs for the account at `address` under `policy` in the next block: under the
 * initial policy, the key the address comes from; under another, the selected slot of one of
 * the policy's keys.
 */
export function signsFor(
  rules: SchemeRules,
  address: string,
  policy: ActivePolicy,
  key: Pick<SignerView, "scheme" | "publicKey" | "keyHash">,
): boolean {
  if (!rules.schemes.includes(key.scheme)) return false;
  if (policy.keys === null) return key.keyHash === address;
  return policy.keys.some(({ slots }) => {
    const selected = selectedSlot(rules, slots);
    return selected !== undefined && schemeName(selected.schemeType) === key.scheme && selected.publicKey === key.publicKey;
  });
}

/** A demo account number is a hint. Verify the derived address, including after a reload or key rotation. */
export function guardianWallet(
  api: NodeApi,
  signer: SignerClient,
  network: NetworkInfo,
  funded: ReadonlyMap<string, number>,
  own: OwnAccount[],
  replacements: ReplacementKey[],
): GuardianWallet {
  async function resolve(address: string, index?: number, at?: string): Promise<ResolvedGuardian> {
    const { inForce: policy, historyWatchers } = (await api.account(address, at)).policyState;
    const threshold = guardianThreshold(policy);
    const storage = networkKey(network.chainId, network.genesisHash, "guardian-" + address);
    const guess = index ?? funded.get(address) ?? loadJson<number>(storage, -1);
    const account = own.find((a) => a.address === address);
    let label = account?.label ?? shortAddress(address);
    const keys: KeyRef[] = usableReplacementKeys(replacements)
      .filter((k) => k.address === address)
      .reverse()
      .map(({ scheme, seed }) => ({ kind: "seed", scheme, seed }));
    if (account) keys.push({ kind: "seed", scheme: account.scheme, seed: account.seed });
    if (hasDemoAccounts(network) && Number.isSafeInteger(guess) && guess >= 0 && guess <= DEMO_ACCOUNTS.last) {
      const key = fundedKeyRef(network.chainId, network.schemes, guess);
      if ((await signer.loadKey(key)).address === address) {
        label = "Account " + guess;
        keys.push(key);
        if (index !== undefined) saveJson(storage, index);
      }
    }
    const signingKeys: KeyRef[] = [];
    for (const key of keys) {
      if (signingKeys.length === threshold) break;
      const info = await signer.loadKey(key);
      if (signsFor(network, address, policy, { ...info, keyHash: info.address })) signingKeys.push(key);
    }
    const guardian = { address, label, threshold, historyWatchers };
    if (signingKeys.length === threshold) return { ...guardian, keys: signingKeys };
    return { ...guardian, keys: [], expectedKeys: requiredSlots(network, policy, threshold) };
  }
  return { network, api, signer, resolve };
}

// Share only the wire transaction and chain identifiers. No key references or wallet storage.
function downloadTransaction(
  network: NetworkInfo,
  tx: Pick<SignedAction, "hash" | "raw">,
  kind: "request" | "approval",
) {
  const json = JSON.stringify({ chainId: network.chainId, genesis: network.genesisHash, raw: tx.raw });
  const link = document.createElement("a");
  link.href = URL.createObjectURL(new Blob([json], { type: "application/json" }));
  link.download = "guardian-" + kind + "-" + tx.hash.slice(2, 12) + ".json";
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
}

/** The largest guardian file read: any transaction the ledger takes fits in it as hex. */
const MAX_GUARDIAN_FILE_BYTES = 1024 * 1024;

async function readTransaction({ signer, network }: GuardianWallet, file: File) {
  // The signer applies the ledger's exact cap to what this lets through.
  if (file.size > MAX_GUARDIAN_FILE_BYTES) throw new Error("Guardian file is too large.");
  let data;
  try {
    data = JSON.parse(await file.text());
  } catch {
    throw new Error("Could not read the guardian file as JSON.");
  }
  if (typeof data?.raw !== "string" || data.raw.length % 2 !== 0 || !/^0x[0-9a-f]+$/.test(data.raw)) {
    throw new Error("Invalid guardian file.");
  }
  if (data.chainId !== network.chainId || data.genesis !== network.genesisHash) {
    throw new Error("This file belongs to a different network or devnet.");
  }
  const tx = await signer.decodeTransaction(data.raw, network.chainId);
  if (tx.version !== WALLET_TX_VERSION) throw new Error("Unsupported transaction version.");
  return { tx, raw: data.raw as string };
}

export interface SigningPlan {
  owner: ActiveAccount;
  guardian: ResolvedGuardian | undefined;
  request: ActionRequest;
  /** How many keys sign in each role, which the action's gas depends on; 0 for a role that does not sign. */
  counts: Required<Pick<PreviewContext, "numOwnerSignatures" | "numGuardianSignatures">>;
  preview: () => Promise<ReviewPreview>;
  external?: {
    download: () => Promise<string>;
    verify: (file: File, onPreview?: (preview: ActionPreview) => void) => Promise<string>;
  };
  sign: (approval?: string) => Promise<SignedAction>;
}

/** Capture the values being reviewed, even if the sender state later refreshes in place. */
function senderCheck({ api, network }: GuardianWallet, account: AccountState) {
  const { address, nonce } = account;
  const policy = JSON.stringify(account.policyState.inForce);
  return async () => {
    // They decide which slot of each key signs in the next block.
    if ((await api.network()).unsafeSchemes.join() !== network.unsafeSchemes.join()) {
      throw new Error("The network’s unsafe signature schemes changed. Start a new review.");
    }
    const latest = await api.account(address);
    if (latest.nonce !== nonce || JSON.stringify(latest.policyState.inForce) !== policy) {
      throw new Error("The sender’s nonce or policy changed. Start a new review.");
    }
  };
}

/**
 * How many owner keys sign `request` under `policy`: its rule's owner threshold, or for an alert
 * the account's threshold as a watcher. A rule the policy lacks, or one that asks no owner key,
 * which a test with the checks off sends for the node to refuse, gets one.
 */
function numOwnerSignatures(policy: ActivePolicy, request: ActionRequest): number {
  const { action } = request;
  const threshold =
    action.kind === "alert"
      ? policy.thresholdAsWatcher
      : (action.kind === "transfers" ? policy.transferTriplets : policy.changePolicyTriplets)[action.tripletIndex]
          ?.ownerThreshold;
  return Math.max(1, threshold ?? 1);
}

/**
 * The keys of `me` that sign `request` as its owner under `policy`: as many as its rule asks, or
 * for an alert as the account's threshold as a watcher.
 */
function signingOwnerKeys(me: ActiveAccount, policy: ActivePolicy, request: ActionRequest): KeyRef[] {
  if (request.signingMode === "guardian") return [];
  const numSignatures = numOwnerSignatures(policy, request);
  if (me.ownerKeys.length < numSignatures) {
    const needs = request.action.kind === "alert" ? "An alert from this account needs" : "This rule needs";
    throw new Error(
      `${needs} ${numSignatures} owner keys. This wallet holds ${me.ownerKeys.length} of the account’s keys.`,
    );
  }
  return me.ownerKeys.slice(0, numSignatures);
}

const sameKeys = (first: KeyRef[], second: KeyRef[]) =>
  first.map(keyName).join("\n") === second.map(keyName).join("\n");

// The ledger charges once per distinct tower read, even across the two accounts.
function watcherCount(account: AccountState, request: ActionRequest, guardian?: ResolvedGuardian): number {
  const { historyWatchers, inForce } = account.policyState;
  return new Set([
    ...historyWatchers,
    ...(request.action.kind === "alert" ? [] : inForce.watchers),
    ...(guardian?.historyWatchers ?? []),
  ]).size;
}

function pendingPreview({ action }: ActionRequest, policy: ActivePolicy, waits?: boolean): ReviewPreview {
  return {
    signersPending: true,
    waits: action.kind === "transfers" && (waits ?? (policy.transferTriplets[action.tripletIndex]?.delayLevel ?? 0) > 0),
    balanceAfter: null,
  };
}

/** Keep the current authorizing rule and signers separate from a proposed guardian. */
export async function prepareSigning(
  { me, signer, guardians }: { me: ActiveAccount; signer: SignerClient; guardians?: GuardianWallet | undefined },
  mine: AccountState,
  request: ActionRequest,
  transfer: Pick<PreviewContext, "newRecipients" | "waits"> = {},
): Promise<SigningPlan> {
  const owner = me;
  const mode = request.signingMode;
  const policy = mine.policyState.inForce;
  const owners = signingOwnerKeys(me, policy, request);
  function preview(guardian?: ResolvedGuardian, guardianKeys = guardian?.expectedKeys ?? guardian?.keys ?? []) {
    return signer.previewAction(me.key, request, {
      ...(policy.keys && { policy }),
      balance: mine.balance,
      numOwnerSignatures: owners.length,
      numGuardianSignatures: guardian?.threshold ?? 0,
      signers: { owners, guardians: guardianKeys },
      numWatchers: watcherCount(mine, request, guardian),
      ...transfer,
    });
  }
  const fresh = guardians && senderCheck(guardians, mine);
  if (mode === "owner") {
    return {
      owner,
      guardian: undefined,
      preview,
      request,
      counts: { numOwnerSignatures: owners.length, numGuardianSignatures: 0 },
      async sign() {
        await fresh?.();
        return signer.signAction(me.key, request, { owners, guardians: [] });
      },
    };
  }
  const address = policy.guardian;
  if (!address || address !== me.guardian?.address) throw new Error("The guardian changed. Review the current policy.");
  // Without a guardian wallet to read the guardian's policy, the keys the account carries for
  // its guardian are as many as it approves with.
  const guardian: ResolvedGuardian = guardians
    ? await guardians.resolve(address, undefined, mine.headHash)
    : { ...me.guardian, threshold: me.guardian.keys.length };
  const counts = { numOwnerSignatures: owners.length, numGuardianSignatures: guardian.threshold };
  if (guardian.keys.length) {
    return {
      owner,
      guardian,
      request,
      counts,
      preview: () => preview(guardian),
      async sign() {
        await fresh?.();
        if (guardians && !sameKeys((await guardians.resolve(address)).keys, guardian.keys))
          throw new Error("The guardian key changed. Review again.");
        return signer.signAction(me.key, request, { owners, guardians: guardian.keys });
      },
    };
  }
  if (!guardians) throw new Error("This wallet cannot sign with the required guardian.");
  const unsigned = await signer.unsignedAction(me.key, request);
  const verify = async (tx: TransactionView) => {
    if (tx.hash !== unsigned.hash || tx.senderSigners.length || !tx.signaturesVerify)
      throw new Error("The approval does not sign this exact transaction.");
    if (tx.guardianSigners.length !== guardian.threshold) {
      throw new Error(
        `The approval carries ${tx.guardianSigners.length} guardian signatures, not the ${guardian.threshold} the guardian signs with.`,
      );
    }
    await fresh?.();
    const current = (await guardians.api.account(address)).policyState.inForce;
    if (guardianThreshold(current) !== guardian.threshold) {
      throw new Error("The guardian’s policy changed. Start a new review.");
    }
    if (!tx.guardianSigners.every((signature) => signsFor(guardians.network, address, current, signature)))
      throw new Error("The signing key does not belong to the current guardian.");
  };
  return {
    owner,
    guardian,
    request,
    counts,
    async preview() {
      if (guardian.expectedKeys?.length === guardian.threshold) return preview(guardian);
      return pendingPreview(request, policy, transfer.waits);
    },
    external: {
      async download() {
        await fresh?.();
        downloadTransaction(guardians.network, unsigned, "request");
        return unsigned.hash;
      },
      async verify(file, onPreview) {
        const { tx, raw } = await readTransaction(guardians, file);
        await verify(tx);
        if (onPreview) {
          const keys = tx.guardianSigners.map(({ scheme, publicKey }) => ({ schemeType: signerTag(scheme), publicKey }));
          onPreview(await preview(guardian, keys));
        }
        return raw;
      },
    },
    async sign(approval) {
      if (!approval) throw new Error("Import the guardian’s approval first.");
      await verify(await signer.decodeTransaction(approval, guardians.network.chainId));
      return signer.signAction(me.key, request, { owners, guardians: [] }, approval);
    },
  };
}

/** Decode the actual transaction before displaying it. Never trust descriptions from a file. */
export async function reviewRequest(wallet: GuardianWallet, file: File, me: ActiveAccount) {
  const { api, network, signer } = wallet;
  const { tx } = await readTransaction(wallet, file);
  if (tx.senderSigners.length || tx.guardianSigners.length || tx.tripletIndex === null || tx.action === "alert") {
    throw new Error("Choose an unsigned transfer or policy request.");
  }
  const { minPrice, maxPrice } = network.feeParams;
  if (BigInt(tx.price) < BigInt(minPrice) || BigInt(tx.price) > BigInt(maxPrice)) {
    throw new Error("The requested gas price is outside the network limits.");
  }
  const account = await api.account(tx.sender, undefined, tx.action === "transfer");
  const fresh = senderCheck(wallet, account);
  const current = account.policyState.inForce;
  if (tx.action === "transfer" && account.policyState.pendingChange)
    throw new Error("A pending policy change blocks transfers.");
  if (account.nonce !== tx.nonce) throw new Error("This request has a stale or future nonce.");
  if (current.guardian !== me.address || !current.keys)
    throw new Error("Select the sender’s active guardian account first.");
  const before: PolicyView = current;
  const tripletIndex = tx.tripletIndex;
  const row = (tx.action === "transfer" ? current.transferTriplets : current.changePolicyTriplets)[tripletIndex];
  if (!row?.guardianRequired) throw new Error("This rule does not support guardian approval.");
  const request: ActionRequest = {
    chainId: network.chainId,
    nonce: tx.nonce,
    price: tx.price,
    signingMode: row.ownerThreshold ? "both" : "guardian",
    sender: tx.sender,
    ...(tx.metadata === null ? {} : { metadata: tx.metadata }),
    action: tx.proposedPolicy
      ? { kind: "changePolicy", tripletIndex, proposedPolicy: tx.proposedPolicy }
      : { kind: "transfers", tripletIndex, transfers: tx.transfers },
  };
  const guardian = await wallet.resolve(me.address, undefined, account.headHash);
  const keys = guardian.keys;
  const [key] = keys;
  if (!key) {
    throw new Error(
      guardian.threshold === 1
        ? "This wallet has no active key for the selected guardian."
        : `This wallet does not hold the ${guardian.threshold} active keys the selected guardian signs with.`,
    );
  }
  const recipients = tx.transfers.map((t) => t.recipient);
  const states = recipients.length ? await api.accounts(recipients, account.headHash) : new Map();
  const newRecipients = recipients.filter((address) => !accountIn(states, address).exists);
  const waits = account.watcherDelayLevel ? true : undefined;
  const owners = requiredSlots(network, current, row.ownerThreshold);
  const preview: ReviewPreview = owners.length === row.ownerThreshold
    ? await signer.previewAction(key, request, {
        policy: before,
        numWatchers: watcherCount(account, request, guardian),
        signers: { owners, guardians: keys },
        balance: account.balance,
        newRecipients,
        ...(waits ? { waits } : {}),
        numOwnerSignatures: row.ownerThreshold,
        numGuardianSignatures: keys.length,
      })
    : pendingPreview(request, current, waits);
  const approval = { ...request, signingMode: "guardian" as const };
  if ((await signer.unsignedAction(key, approval)).hash !== tx.hash) throw new Error("Cannot reproduce this request.");
  return {
    tx,
    row,
    before,
    numGuardianSignatures: keys.length,
    preview,
    async approve() {
      await fresh();
      const active = await wallet.resolve(me.address);
      if (!sameKeys(active.keys, keys)) throw new Error("Guardian key changed. Review again.");
      const signed = await signer.signAction(key, approval, { owners: [], guardians: keys });
      if (signed.hash !== tx.hash) throw new Error("The signature does not match the request.");
      downloadTransaction(network, signed, "approval");
    },
  };
}

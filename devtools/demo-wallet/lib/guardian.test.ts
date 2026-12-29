import { afterEach, describe, expect, it, vi } from "vitest";
import type { ActiveAccount, KeyRef, ReplacementKey } from "./accounts";
import { guardianWallet, prepareSigning, reviewRequest, signsFor } from "./guardian";
import { type AccountState, type NetworkInfo, type NodeApi, initialPolicy, withOwnerKey } from "./nodeApi";
import { type ActionRequest, paymentAction, type TransactionView } from "./signer/protocol";
import type { SignerClient } from "./signer/signerClient";
import { networkKey } from "./storage";

const hex = (byte: string) => "0x" + byte.repeat(32);
const scheme = "SLH-BLAKE2s-128s";
const network: NetworkInfo = {
  chainId: "SNL1_DEVNET",
  genesisHash: hex("44"),
  unsafeSchemes: [],
  apiVersion: "1",
  txVersions: [1],
  blockIntervalSeconds: 10,
  maxFutureTimestampSeconds: 60,
  fundedAccounts: 512,
  feeParams: { minPrice: "1", maxPrice: "10" },
  nodeCommit: undefined,
};
const address = hex("ab");
const key: KeyRef = { kind: "seed", scheme, seed: hex("aa") };
const guardian = { label: "Guardian", address, keys: [] };
const me: ActiveAccount = {
  address: hex("11"),
  key,
  ownerKeys: [key],
  keySlot: { schemeType: 2, publicKey: hex("22") },
  label: "Sender",
  badge: "S",
  guardian,
};
const request = paymentAction(
  {
    chainId: "SNL1_DEVNET",
    nonce: 1,
    price: "2",
    transfers: [{ recipient: hex("33"), amount: "5" }],
  },
  "both",
);
const hash = hex("77");
const sig = { keyHash: address, publicKey: hex("55"), scheme, signatureBytes: 7856 };

function account(address: string): AccountState {
  return {
    address,
    nonce: 1,
    waitingFees: "0",
    balance: "1000000",
    exists: true,
    headHash: hex("cc"),
    headHeight: 10,
    policyState: { historyWatchers: [], inForce: initialPolicy(), pendingChange: undefined },
  };
}

function fixture() {
  const sender = account(me.address);
  const role = account(address);
  sender.policyState.inForce = {
    ...storedPolicy(),
    guardian: address,
    transferTriplets: [{ guardianRequired: true, ownerThreshold: 1, delayLevel: 0 }],
  };
  const api = {
    account: async (a: string) => (a === me.address ? sender : role),
    accounts: async (addresses: string[]) => new Map(addresses.map((a) => [a, account(a)])),
    network: async () => network,
  } as NodeApi;
  const tx = {
    ...request,
    version: 1,
    hash,
    sender: me.address,
    action: "transfer",
    tokenId: 0,
    tripletIndex: 0,
    metadata: null,
    transfers: [{ recipient: hex("33"), amount: "5" }],
    senderSigners: [],
    guardianSigners: [sig],
    signaturesVerify: true,
  } as unknown as TransactionView;
  const signAction = vi.fn(async () => ({ hash, raw: "0x03" }));
  const decodeTransaction = vi.fn(async () => tx);
  const previewAction = vi.fn(async () => ({ estimatedFee: "205488", maxFee: "285488" }));
  const signer = {
    unsignedAction: async () => ({ hash, raw: "0x01" }),
    decodeTransaction,
    signAction,
    // A key made in this browser loads with its seed as its public key; any other as the guardian's.
    loadKey: async (ref: KeyRef) =>
      ref.kind === "seed" && ref.seed !== hex("aa")
        ? { address: hex("ee"), scheme, publicKey: ref.seed }
        : { address, scheme, publicKey: sig.publicKey },
    previewAction,
  } as unknown as SignerClient;
  const guardians = guardianWallet(api, signer, network, new Map(), [], []);
  const plan = () => prepareSigning({ me, signer, guardians }, sender, request);
  return { api, sender, role, signer, guardians, plan, tx, signAction, decodeTransaction, previewAction };
}

/** Keys made in this browser for the guardian, oldest first, whose seeds are `seeds`. */
const guardianKeys = (seeds: string[]): ReplacementKey[] =>
  seeds.map((seed, index) => ({ address, scheme, seed, createdAt: index }));

const seedKey = (seed: string): KeyRef => ({ kind: "seed", scheme, seed });

/** The initial policy's rules as a stored policy of the key of `me`. */
const storedPolicy = () => withOwnerKey(initialPolicy(), me.keySlot);

/** A policy's keys, one slot each, of the public keys `publicKeys`. */
const keysOf = (publicKeys: string[]) => publicKeys.map((publicKey) => ({ slots: [{ schemeType: 2, publicKey }] }));

function file(genesis = network.genesisHash) {
  return new File([JSON.stringify({ chainId: "SNL1_DEVNET", genesis, raw: "0x02" })], "reply.json");
}

describe("guardian approval", () => {
  it("counts each watchtower once and reprices using the verified guardian keys", async () => {
    const { plan, previewAction, sender, role } = fixture();
    sender.policyState.historyWatchers = [hex("31"), hex("32")];
    sender.policyState.inForce.watchers = [hex("31"), hex("33")];
    role.policyState.historyWatchers = [hex("32"), hex("34")];
    role.policyState.inForce = { ...storedPolicy(), keys: keysOf([sig.publicKey]) };
    const review = await plan();
    await review.preview();
    expect(previewAction).toHaveBeenCalledWith(me.key, request, expect.objectContaining({
      numWatchers: 4, signers: { owners: [me.key], guardians: [{ schemeType: 2, publicKey: sig.publicKey }] },
    }));
    const reprice = vi.fn();
    await review.external!.verify(file(), reprice);
    expect(previewAction).toHaveBeenLastCalledWith(me.key, request, expect.objectContaining({
      numWatchers: 4, signers: { owners: [me.key], guardians: [{ schemeType: 2, publicKey: sig.publicKey }] },
    }));
    expect(reprice).toHaveBeenCalledOnce();
  });

  it("checks the exact reply, then checks again before signing", async () => {
    const { plan, signAction, sender } = fixture();
    const review = await plan();
    const approval = await review.external!.verify(file());
    expect(signAction).not.toHaveBeenCalled();
    sender.nonce++;
    await expect(review.sign(approval)).rejects.toThrow("nonce or policy changed");
    expect(signAction).not.toHaveBeenCalled();
  });

  it("checks bounds and genesis before decoding", async () => {
    const { plan, decodeTransaction } = fixture();
    const review = await plan();
    await expect(review.external!.verify(file(hex("ee")))).rejects.toThrow("different network");
    const limit = 1024 * 1024;
    const text = await file().text();
    await expect(review.external!.verify(new File([text.padEnd(limit + 1)], "big"))).rejects.toThrow("too large");
    expect(decodeTransaction).not.toHaveBeenCalled();
    await expect(review.external!.verify(new File([text.padEnd(limit)], "limit"))).resolves.toBe("0x02");
  });

  it("rejects truncated JSON and non-canonical transaction hex before decoding either file", async () => {
    const { plan, guardians, decodeTransaction } = fixture();
    const review = await plan();
    const malformed = [
      '{"network":1,"raw":"0x02"',
      ...["0x", "0x001", "0x0A", "0x0x00", "00", "0xgg", "0x00 ", null, 1].map((raw) =>
        JSON.stringify({ chainId: network.chainId, genesis: network.genesisHash, raw }),
      ),
    ];
    for (const text of malformed) {
      const broken = new File([text], "malformed.json");
      await expect(review.external!.verify(broken)).rejects.toThrow(/guardian file/);
      await expect(reviewRequest(guardians, broken, me)).rejects.toThrow(/guardian file/);
    }
    expect(decodeTransaction).not.toHaveBeenCalled();
  });

  it("rejects edits, a signature count other than the guardian's threshold, wrong keys and a changed guardian role", async () => {
    const { plan, tx, role, signAction } = fixture();
    const review = await plan();
    for (const fields of [
      { hash: hex("99") },
      { signaturesVerify: false },
      { senderSigners: [sig] },
      { guardianSigners: [] },
      { guardianSigners: [sig, sig] },
      { guardianSigners: [{ ...sig, keyHash: hex("33") }] },
    ]) {
      const before = { ...tx };
      Object.assign(tx, fields);
      await expect(review.external!.verify(file())).rejects.toThrow();
      Object.assign(tx, before);
    }
    role.policyState.inForce.thresholdAsGuardian = null;
    await expect(review.external!.verify(file())).rejects.toThrow("disabled");
    role.policyState.inForce.thresholdAsGuardian = 2;
    await expect(review.external!.verify(file())).rejects.toThrow("The guardian’s policy changed");
    expect(signAction).not.toHaveBeenCalled();
  });

  it("uses the active replacement slot instead of the original key hash", async () => {
    const { plan, role, signAction, tx, previewAction } = fixture();
    const review = await plan();
    const replacement = hex("88");
    role.policyState.inForce = withOwnerKey(initialPolicy(), { schemeType: 2, publicKey: replacement });
    await expect(review.external!.verify(file())).rejects.toThrow("current guardian");
    tx.guardianSigners = [{ ...sig, publicKey: replacement, keyHash: hex("66") }];
    const approval = await review.external!.verify(file(), vi.fn());
    expect(previewAction).toHaveBeenLastCalledWith(me.key, request, expect.objectContaining({
      signers: { owners: [me.key], guardians: [{ schemeType: 2, publicKey: replacement }] },
    }));
    await review.sign(approval);
    expect(signAction).toHaveBeenCalledWith(key, request, { owners: [key], guardians: [] }, "0x02");
  });

  it("signs with the first safe slot of a key, and with its first while both are unsafe", () => {
    const firstKey = { scheme: "SLH-DSA-SHA2-128f", publicKey: hex("66"), keyHash: hex("01") };
    const secondKey = { scheme, publicKey: hex("55"), keyHash: hex("02") };
    const slots = [{ schemeType: 4, publicKey: firstKey.publicKey }, { schemeType: 2, publicKey: secondKey.publicKey }];
    const signs = (key: typeof firstKey, unsafeSchemes: string[]) =>
      signsFor(unsafeSchemes, address, { ...storedPolicy(), keys: [{ slots }] }, key);
    expect([signs(firstKey, []), signs(secondKey, [])]).toEqual([true, false]);
    expect(signs(secondKey, [firstKey.scheme])).toBe(true);
    expect(signs(firstKey, [firstKey.scheme, scheme])).toBe(true);
  });

  it("uses one local confirmation and stops if the guardian key changes", async () => {
    const { guardians, signer, sender, role, signAction } = fixture();
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    const review = await prepareSigning({ me, signer, guardians: wallet }, sender, request);
    expect(review.external).toBeUndefined();
    await review.sign();
    expect(signAction).toHaveBeenCalledWith(key, request, {
      owners: [key],
      guardians: [expect.objectContaining({ index: 506 })],
    });
    role.policyState.inForce = withOwnerKey(initialPolicy(), { schemeType: 2, publicKey: hex("88") });
    await expect(review.sign()).rejects.toThrow("guardian key changed");
    expect(signAction).toHaveBeenCalledTimes(1);
  });

  it("asks for a new review once the unsafe schemes changed", async () => {
    const { api, guardians, signer, sender, signAction, plan, tx } = fixture();
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    const localPlan = await prepareSigning({ me, signer, guardians: wallet }, sender, request);
    const ownerPlan = await prepareSigning({ me, signer, guardians }, sender, { ...request, signingMode: "owner" });
    const externalPlan = await plan();
    api.network = async () => ({ ...network, unsafeSchemes: [scheme] });
    // The guardian approved with a key that the reviewed list does not select.
    tx.guardianSigners = [{ ...sig, keyHash: hex("33") }];
    for (const review of [localPlan, ownerPlan, externalPlan]) {
      await expect(review.sign("0x02")).rejects.toThrow("unsafe signature schemes changed. Start a new review.");
    }
    expect(signAction).not.toHaveBeenCalled();
  });

  it.each(["1", "10"])("previews an unsigned request at the inclusive price limit (%s)", async (price) => {
    const { guardians, tx, previewAction } = fixture();
    tx.guardianSigners = [];
    tx.price = price;
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    await reviewRequest(wallet, file(), { ...me, address });
    expect(previewAction).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ price }), expect.anything());
  });

  it.each([true, false])("previews a policy change with the request's own stopActions (%s)", async (stopActions) => {
    const { guardians, tx, sender, previewAction } = fixture();
    const proposedPolicy = sender.policyState.inForce;
    sender.policyState.inForce = {
      ...proposedPolicy,
      changePolicyTriplets: [{ guardianRequired: true, ownerThreshold: 1, delayLevel: 0 }],
    };
    Object.assign(tx, { guardianSigners: [], action: "change_policy", transfers: [], stopActions, proposedPolicy });
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    await reviewRequest(wallet, file(), { ...me, address });
    expect(previewAction).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({ action: { kind: "changePolicy", tripletIndex: 0, stopActions, proposedPolicy } }),
      expect.anything(),
    );
  });

  it("refuses a transfer under a pending change only if the change cancels transfers", async () => {
    const { guardians, tx, sender, previewAction } = fixture();
    tx.guardianSigners = [];
    const pendingChange = {
      tripletIndex: 0, stopActions: true, proposedPolicy: storedPolicy(), requestedAt: 1, ownDueAt: 2,
      expectedActivationAt: 2,
    };
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    sender.policyState.pendingChange = pendingChange;
    await expect(reviewRequest(wallet, file(), { ...me, address })).rejects.toThrow("A pending policy change blocks transfers.");
    expect(previewAction).not.toHaveBeenCalled();
    sender.policyState.pendingChange = { ...pendingChange, stopActions: false };
    await reviewRequest(wallet, file(), { ...me, address });
    expect(previewAction).toHaveBeenCalledTimes(1);
  });

  it("uses the sender's watcher delay when pricing a guardian approval", async () => {
    const { api, guardians, tx, sender, previewAction } = fixture();
    tx.guardianSigners = [];
    sender.policyState.inForce.watchers = [hex("31")];
    sender.watcherDelayLevel = 3;
    const reads = vi.spyOn(api, "accounts");
    const accountRead = vi.spyOn(api, "account");
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    await reviewRequest(wallet, file(), { ...me, address });
    expect(accountRead).toHaveBeenCalledWith(tx.sender, undefined, true);
    expect(reads.mock.calls).toEqual([[[hex("33")], sender.headHash]]);
    expect(previewAction).toHaveBeenCalledWith(expect.anything(), expect.anything(), expect.objectContaining({ waits: true }));
  });

  it.each(["0", "11"])("refuses an unsigned request outside the price range (%s)", async (price) => {
    const { guardians, tx, previewAction } = fixture();
    tx.guardianSigners = [];
    tx.price = price;
    await expect(reviewRequest(guardians, file(), { ...me, address })).rejects.toThrow("gas price");
    expect(previewAction).not.toHaveBeenCalled();
  });

  it("prices the required owner slot as guardian and leaves an ambiguous subset pending", async () => {
    const { guardians, tx, sender, previewAction } = fixture();
    tx.guardianSigners = [];
    const wallet = {
      ...guardians,
      network: { ...network, unsafeSchemes: ["SLH-DSA-SHA2-128s"] },
      resolve: () => guardians.resolve(address, 506),
    };
    const policy = sender.policyState.inForce;
    policy.keys = [{ slots: [{ schemeType: 1, publicKey: hex("99") }, me.keySlot] }];
    await reviewRequest(wallet, file(), { ...me, address });
    const expected = (owners: typeof me.keySlot[]) => expect.objectContaining({
      numOwnerSignatures: 1, signers: { owners, guardians: [expect.objectContaining({ index: 506 })] },
    });
    expect(previewAction).toHaveBeenLastCalledWith(expect.anything(), expect.anything(), expected([me.keySlot]));

    policy.keys.push(...keysOf([hex("88")]));
    const ambiguous = await reviewRequest(wallet, file(), { ...me, address });
    expect(ambiguous.preview).toEqual({ signersPending: true, waits: false, balanceAfter: null });
    expect(previewAction).toHaveBeenCalledOnce();
  });

  it("only lets the current guardian approve an unsigned request under a matching rule", async () => {
    const { guardians, tx, sender, signAction } = fixture();
    const accounts = vi.spyOn(guardians.api, "accounts");
    const selected = { ...me, address };
    const wallet = { ...guardians, resolve: () => guardians.resolve(address, 506) };
    await expect(reviewRequest(wallet, file(), selected)).rejects.toThrow("unsigned");
    tx.guardianSigners = [];
    await expect(reviewRequest(wallet, file(), me)).rejects.toThrow("active guardian");
    const review = await reviewRequest(wallet, file(), selected);
    expect(accounts).toHaveBeenCalledWith([hex("33")], sender.headHash);
    expect(review.preview).toMatchObject({ estimatedFee: "205488", maxFee: "285488" });
    sender.policyState.inForce = { ...sender.policyState.inForce, transferTriplets: initialPolicy().transferTriplets };
    await expect(review.approve()).rejects.toThrow("policy changed");
    await expect(reviewRequest(wallet, file(), selected)).rejects.toThrow("does not support");
    expect(signAction).not.toHaveBeenCalled();
  });
});

describe("several keys per role", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const ownerKeys = ["a1", "a2", "a3"].map((byte) => seedKey(hex(byte)));
  const ownerRequest: ActionRequest = { ...request, signingMode: "owner" };
  const ownerRule = (ownerThreshold: number) => ({ guardianRequired: false, ownerThreshold, delayLevel: 0 });

  it("signs with as many owner keys as the rule asks, and refuses with fewer held", async () => {
    const { sender, signer, signAction } = fixture();
    sender.policyState.inForce = { ...sender.policyState.inForce, transferTriplets: [ownerRule(2)] };
    const plan = await prepareSigning({ me: { ...me, ownerKeys }, signer }, sender, ownerRequest);
    expect(plan.counts).toEqual({ numOwnerSignatures: 2, numGuardianSignatures: 0 });
    await plan.sign();
    expect(signAction).toHaveBeenCalledWith(key, ownerRequest, { owners: ownerKeys.slice(0, 2), guardians: [] });
    const oneKeyAccount = { ...me, ownerKeys: ownerKeys.slice(0, 1) };
    await expect(prepareSigning({ me: oneKeyAccount, signer }, sender, ownerRequest)).rejects.toThrow(
      "This rule needs 2 owner keys. This wallet holds 1 of the account’s keys.",
    );
  });

  it("signs an alert with the watcher threshold's owner keys, refuses it with fewer held, and signs with one key a rule the policy lacks", async () => {
    const { sender, signer } = fixture();
    const alert: ActionRequest = { ...ownerRequest, action: { kind: "alert", level: 3 } };
    sender.policyState.inForce = { ...sender.policyState.inForce, thresholdAsWatcher: 3 };
    const plan = (action: ActionRequest) => prepareSigning({ me: { ...me, ownerKeys }, signer }, sender, action);
    expect((await plan(alert)).counts.numOwnerSignatures).toBe(3);
    await expect(prepareSigning({ me: { ...me, ownerKeys: ownerKeys.slice(0, 2) }, signer }, sender, alert)).rejects.toThrow(
      "An alert from this account needs 3 owner keys. This wallet holds 2 of the account’s keys.",
    );
    sender.policyState.inForce = { ...sender.policyState.inForce, thresholdAsWatcher: null };
    expect((await plan(alert)).counts.numOwnerSignatures).toBe(1);
    const unknownRule = paymentAction({ ...ownerRequest, transfers: [] }, "owner", 5);
    expect((await plan(unknownRule)).counts.numOwnerSignatures).toBe(1);
  });

  it("co-signs with the guardian's keys its threshold asks, newest first, and otherwise asks another wallet for them all", async () => {
    const { api, sender, role, signer, signAction, tx } = fixture();
    const seeds = [hex("c1"), hex("c2"), hex("c3")];
    role.policyState.inForce = { ...storedPolicy(), keys: keysOf(seeds), thresholdAsGuardian: 2 };
    const wallet = (held: string[]) => guardianWallet(api, signer, network, new Map(), [], guardianKeys(held));
    const localPlan = await prepareSigning({ me, signer, guardians: wallet(seeds) }, sender, request);
    expect(localPlan.external).toBeUndefined();
    expect(localPlan.counts).toEqual({ numOwnerSignatures: 1, numGuardianSignatures: 2 });
    await localPlan.sign();
    expect(signAction).toHaveBeenCalledWith(key, request, { owners: [key], guardians: [seedKey(seeds[2]!), seedKey(seeds[1]!)] });

    const remotePlan = await prepareSigning({ me, signer, guardians: wallet(seeds.slice(0, 1)) }, sender, request);
    expect(remotePlan.counts).toEqual({ numOwnerSignatures: 1, numGuardianSignatures: 2 });
    const signature = (publicKey: string) => ({ ...sig, publicKey, keyHash: hex("ee") });
    tx.guardianSigners = [signature(seeds[0]!)];
    await expect(remotePlan.external!.verify(file())).rejects.toThrow("carries 1 guardian signatures, not the 2");
    tx.guardianSigners = [signature(seeds[0]!), signature(hex("c9"))];
    await expect(remotePlan.external!.verify(file())).rejects.toThrow("current guardian");
    tx.guardianSigners = [signature(seeds[0]!), signature(seeds[1]!)];
    await expect(remotePlan.sign(await remotePlan.external!.verify(file()))).resolves.toEqual({ hash, raw: "0x03" });
    expect(signAction).toHaveBeenLastCalledWith(key, request, { owners: [key], guardians: [] }, "0x02");
  });

  it("approves as a guardian of several keys a request under a rule of several owner keys", async () => {
    vi.stubGlobal("document", { createElement: () => ({ click: () => {} }) });
    const { api, sender, role, signer, signAction, previewAction, tx } = fixture();
    const seeds = [hex("c1"), hex("c2")];
    role.policyState.inForce = { ...storedPolicy(), keys: keysOf(seeds), thresholdAsGuardian: 2 };
    sender.policyState.inForce = {
      ...storedPolicy(),
      guardian: address,
      keys: keysOf([hex("a1"), hex("a2"), hex("a3")]),
      transferTriplets: [{ guardianRequired: true, ownerThreshold: 3, delayLevel: 0 }],
    };
    tx.guardianSigners = [];
    const wallet = guardianWallet(api, signer, network, new Map(), [], guardianKeys(seeds));
    const review = await reviewRequest(wallet, file(), { ...me, address });
    expect(review.numGuardianSignatures).toBe(2);
    expect(previewAction.mock.calls[0]).toContainEqual(expect.objectContaining({ numOwnerSignatures: 3, numGuardianSignatures: 2 }));
    await review.approve();
    const keys = [seedKey(seeds[1]!), seedKey(seeds[0]!)];
    const approval = { ...request, signingMode: "guardian", sender: me.address };
    expect(signAction).toHaveBeenCalledWith(keys[0], approval, { owners: [], guardians: keys });
    const oneKeyGuardianWallet = guardianWallet(api, signer, network, new Map(), [], guardianKeys(seeds.slice(1)));
    await expect(reviewRequest(oneKeyGuardianWallet, file(), { ...me, address })).rejects.toThrow(
      "This wallet does not hold the 2 active keys the selected guardian signs with.",
    );
  });
});

describe("guardianWallet", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it.each([
    ["loads the key on a devnet", 2, [{ kind: "funded", chainId: "SNL1_DEVNET", index: 0 }]],
    ["loads no key on a network without demo accounts", undefined, []],
  ])("%s for a labelled, given or remembered account number", async (_where, fundedAccounts, tried) => {
    const stored = new Map<string, string>();
    vi.stubGlobal("window", {
      localStorage: { getItem: (name: string) => stored.get(name) ?? null, setItem: (name: string, text: string) => stored.set(name, text) },
    });
    const { api, signer } = fixture();
    const here = { ...network, fundedAccounts };
    const loadKey = vi.spyOn(signer, "loadKey");
    const labelled = guardianWallet(api, signer, here, new Map([[address, 0]]), [], []);
    const unlabelled = guardianWallet(api, signer, here, new Map(), [], []);
    const loaded = () => [...new Set(loadKey.mock.calls.splice(0).map(([ref]) => JSON.stringify(ref)))].map((ref) => JSON.parse(ref));

    stored.set(networkKey(network.chainId, network.genesisHash, "guardian-" + address), "0");
    await unlabelled.resolve(address);
    expect(loaded()).toEqual(tried);
    stored.clear();
    await labelled.resolve(address);
    expect(loaded()).toEqual(tried);
    await unlabelled.resolve(address, 0);
    expect(loaded()).toEqual(tried);
  });
});

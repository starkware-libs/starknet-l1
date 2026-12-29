#!/usr/bin/env node
// Exercise the built Wasm signer on a fresh local devnet with the demo faucet.
//   node scripts/verify-devnet.mjs [node API URL, default http://127.0.0.1:9545/v0]
import { webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";

import { ALL_SCHEMES, signerTag } from "../lib/networkSchemes.mjs";
import init, { WalletKey, seedLength } from "../signer-pkg/demo_wallet_signer.js";

const url = process.argv[2] ?? "http://127.0.0.1:9545/v0";
const WALLET_TX_VERSION = 1;
const WAIT_MS = 180_000;

const slot = (key) => ({ schemeType: signerTag(key.scheme), publicKey: key.publicKey });
let nextId = 1;

/**
 * The fields the node writes as decimal strings because they are 64 bits wide. The checks below
 * compare and add them, and the signer takes a numeric nonce.
 */
const WIDE_FIELDS = new Set([
  "block_interval_seconds", "max_future_timestamp_seconds", "funded_accounts", "height", "timestamp",
  "nonce", "depth", "gas_used", "release_at", "level_set_at", "requested_at", "own_due_at",
  "expected_activation_at", "block_release_gas_limit",
]);

/** `value` with every wide field, at any depth, read from its decimal string as a number. */
function withNumbers(value) {
  if (Array.isArray(value)) return value.map(withNumbers);
  if (typeof value !== "object" || value === null) return value;
  return Object.fromEntries(
    Object.entries(value).map(([name, field]) => {
      if (!WIDE_FIELDS.has(name) || field === null) return [name, withNumbers(field)];
      const read = Number(field);
      check(
        typeof field === "string" && /^(0|[1-9][0-9]*)$/.test(field) && Number.isSafeInteger(read),
        `the node's ${name} is ${JSON.stringify(field)}, not a decimal string this script can hold`,
      );
      return [name, read];
    }),
  );
}

/**
 * `request` signed by each key of `owners` as the owner, then by each of `guardians` as the
 * guardian, one signature at a time as the wallet's worker adds them: a `SignedAction`. The
 * sender is the request's, or else the account of the first key.
 */
function signWith(request, owners, guardians = []) {
  const [first] = [...owners, ...guardians];
  let signed = JSON.parse(first.unsignedAction(JSON.stringify(request)));
  for (const [keys, role] of [[owners, "owner"], [guardians, "guardian"]]) {
    for (const key of keys) signed = JSON.parse(key.addSignature(signed.raw, request.chainId, role));
  }
  return signed;
}

/** One JSON-RPC call, a submission on its own path; a refusal throws with its name and data. */
async function call(method, params) {
  const path = method === "spq_submitTransaction" ? `${url.replace(/\/+$/, "")}/submit` : url;
  const response = await fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: nextId++, method, ...(params === undefined ? {} : { params }) }),
  });
  const answer = await response.json();
  if (answer.error !== undefined) {
    throw new Error(`${method}: ${answer.error.message} ${JSON.stringify(answer.error.data ?? "")}`);
  }
  return withNumbers(answer.result);
}

function check(condition, message) {
  if (!condition) throw new Error(`FAILED: ${message}`);
}

/** Polls the status of `hash` until a block includes it. */
async function included(hash) {
  const deadline = Date.now() + WAIT_MS;
  for (;;) {
    const status = await call("spq_getTransactionStatus", { hash });
    if (status.inclusion !== null) return status;
    check(Date.now() < deadline, `${hash} has no inclusion after ${WAIT_MS / 1_000} s`);
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
}

/**
 * Pays `amount` from the account of `key` to `recipient`, and checks the block took what the
 * signer previewed: the amount and the fee of the previewed gas. Returns the preview.
 */
async function pay(what, network, key, recipient, amount) {
  const [sender, receiver] = await Promise.all([
    call("spq_getAccount", { address: key.address }),
    call("spq_getAccount", { address: recipient }),
  ]);
  const request = {
    chainId: network.chain_id,
    nonce: sender.nonce,
    price: network.fee_params.min_price,
    transfers: [{ recipient, amount: amount.toString() }],
  };
  // The owner signs a payment from the key's own account.
  const { transfers, ...fields } = request;
  const payment = { ...fields, signingMode: "owner", action: { kind: "transfers", tripletIndex: 0, transfers } };
  const newRecipients = receiver.exists ? [] : [recipient];
  const preview = JSON.parse(
    key.previewAction(
      JSON.stringify(payment),
      JSON.stringify({ ownerKeys: [slot(key)], newRecipients, balance: sender.balance }),
    ),
  );
  check(preview.balanceAfter !== null, `${what}: the balance ${sender.balance} does not cover the payment`);
  const signed = signWith(payment, [key]);
  const { status, body } = await submitAndCheck(what, key, sender, request, signed, preview.gas, amount);
  check(body.action === "transfer" && Array.isArray(body.transfers), `${what}: the block shows an action of ${JSON.stringify(body.action)}`);
  check(body.token_id === 0, `${what}: expected STRK in the block`);
  console.log(`ok  ${what}: nonce ${request.nonce}, body ${preview.bodyBytes} bytes, gas ${preview.gas}, block ${status.inclusion.height}`);
  return preview;
}

/**
 * Submits `signed`, the transaction of `request` from the account of `key`, which `sender` read
 * before it, and waits for its block. Checks that the block shows its sender and nonce, that the
 * nonce moved, and that the account paid `amount` and the fee of `gas`, the previewed gas, at
 * the signed price: equal exactly when the node's gas is the
 * previewed gas. Returns its status, its block and its body there.
 */
async function submitAndCheck(what, key, sender, request, signed, gas, amount) {
  const { status, block } = await settleAction(what, key.address, sender, request, gas, signed, amount);
  const body = block.tx_entries[status.inclusion.position].body;
  check(body.sender === key.address && body.nonce === request.nonce, `${what}: the block shows another sender or nonce`);
  return { status, block, body };
}

/**
 * Pays `amount` from the account of `key` to `recipient`, which has a record, signed by its owner
 * and co-signed by `guardian`, and checks that the block queued the transfer and took the fee of
 * the previewed gas alone. Returns the preview.
 */
async function coSignedPay(what, network, key, guardian, recipient, amount) {
  const initial = await call("spq_getAccount", { address: key.address });
  if (initial.nonce === 0) {
    const request = {
      chainId: network.chain_id,
      nonce: 0,
      price: network.fee_params.min_price,
      signingMode: "owner",
      action: { kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy: JSON.parse(key.setupChange()) },
    };
    const context = { balance: initial.balance };
    const preview = JSON.parse(key.previewAction(JSON.stringify(request), JSON.stringify({ ownerKeys: [slot(key)], ...context })));
    const signed = signWith(request, [key]);
    await submitAndCheck("install guardian", key, initial, request, signed, preview.gas, 0n);
  }
  const sender = await call("spq_getAccount", { address: key.address });
  const request = {
    chainId: network.chain_id,
    nonce: sender.nonce,
    price: network.fee_params.min_price,
    signingMode: "both",
    action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient, amount: amount.toString() }] },
  };
  const context = {
    policy: JSON.parse(key.setupChange()),
    guardianKeys: [slot(guardian)],
    balance: sender.balance,
  };
  const preview = JSON.parse(key.previewAction(JSON.stringify(request), JSON.stringify({ ownerKeys: [slot(key)], ...context })));
  check(preview.waits, `${what}: the signer prices a transfer that does not wait`);
  check(preview.balanceAfter !== null, `${what}: the balance does not cover the fee`);
  check(BigInt(preview.balanceAfter) === BigInt(sender.balance) - BigInt(preview.estimatedFee), "wrong delayed debit");
  const signed = signWith(request, [key], [guardian]);
  // The block takes the fee alone: the amount moves at the release.
  const { status, block } = await submitAndCheck(what, key, sender, request, signed, preview.gas, 0n);
  check(status.delayed?.outcome === null, `${what}: its delayed transfer is ${JSON.stringify(status.delayed)}`);
  const { waiting_fees: waitingFees } = await call("spq_getAccount", { address: key.address });
  const waitingFeesDue = BigInt(sender.waiting_fees) + BigInt(preview.estimatedFee);
  check(BigInt(waitingFees) === waitingFeesDue, `${what}: the account's waiting fees are ${waitingFees}, not ${waitingFeesDue}`);
  check(
    status.delayed.release_at > block.timestamp,
    `${what}: it is released at ${status.delayed.release_at}, not after its block's ${block.timestamp}`,
  );
  console.log(
    `ok  ${what}: nonce ${request.nonce}, gas ${preview.gas}, block ${status.inclusion.height}, ` +
      `released at ${status.delayed.release_at}, ${status.delayed.release_at - block.timestamp} s after its block`,
  );
  return { preview, hash: signed.hash };
}

/**
 * Submits `signed`, the transaction of `request` from the account at `address` (read as `sender`
 * before), and waits for its block. Checks that the block carries the signatures `numSignatures`
 * counts in each role (one for each role the signing mode names when left out), that the nonce
 * moved by one and that the account paid `amount` (0 when left out) and the fee of `gas`, the
 * previewed gas, at the signed price: equal exactly when the node's gas
 * is the previewed gas. Returns its status, its block and the account after it.
 */
async function settleAction(what, address, sender, request, gas, signed, amount = 0n, numSignatures) {
  const submitted = await call("spq_submitTransaction", { transaction: signed.raw });
  check(submitted.hash === signed.hash, `${what}: the node names the transaction ${submitted.hash}, the signer ${signed.hash}`);
  const status = await included(signed.hash);
  const block = await call("spq_getBlock", { block_id: status.inclusion.hash, bodies: true });
  const body = block.tx_entries[status.inclusion.position].body;
  check(body.version === WALLET_TX_VERSION, `${what}: expected transaction version ${WALLET_TX_VERSION}, got ${body.version}`);
  const entry = block.tx_entries[status.inclusion.position];
  check(entry.tx_hash === signed.hash, "block entry names a different transaction");
  // A recovery carries the guardian's signature alone.
  const guardianSigns = request.signingMode === "both" || request.signingMode === "guardian";
  const { numOwnerSignatures, numGuardianSignatures } = numSignatures ?? {
    numOwnerSignatures: request.signingMode === "guardian" ? 0 : 1,
    numGuardianSignatures: guardianSigns ? 1 : 0,
  };
  check(
    entry.sender_signers.length === numOwnerSignatures && entry.guardian_signers.length === numGuardianSignatures,
    `${what}: the block shows ${entry.sender_signers.length} owner and ${entry.guardian_signers.length} guardian ` +
      `signatures, not ${numOwnerSignatures} and ${numGuardianSignatures}`,
  );
  const fee = BigInt(gas) * BigInt(request.price);
  const after = await call("spq_getAccount", { address });
  const taken = BigInt(sender.balance) - BigInt(after.balance);
  check(after.nonce === request.nonce + 1, `${what}: the sender's nonce is ${after.nonce}`);
  check(
    taken === amount + fee,
    `${what}: the block took ${taken}, and ${amount} with the fee ${fee} of the previewed gas ${gas} is ${amount + fee}`,
  );
  return { status, block, after };
}

/** Check the signing wallet's preview against the fee and nonce in the next state. */
async function sendAction(what, key, request, context, owners = [key]) {
  const sender = await call("spq_getAccount", { address: key.address });
  const counts = { numOwnerSignatures: owners.length, numGuardianSignatures: 0 };
  const preview = JSON.parse(key.previewAction(JSON.stringify(request), JSON.stringify({
    ...context, ...counts, ownerKeys: owners.map(slot),
  })));
  check(Number.isSafeInteger(preview.gas), `${what}: missing signing keys`);
  check(preview.balanceAfter !== null, `${what}: the balance ${sender.balance} does not cover it`);
  const signed = signWith(request, owners);
  const amount = preview.waits ? 0n : BigInt(preview.totalAmount);
  const { status, block, after } = await settleAction(what, key.address, sender, request, preview.gas, signed, amount, counts);
  return { preview, status, block, after };
}

async function changePolicy(what, network, key, proposedPolicy, policy) {
  const sender = await call("spq_getAccount", { address: key.address });
  const request = {
    chainId: network.chain_id, nonce: sender.nonce, price: network.fee_params.min_price,
    signingMode: "owner", action: { kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy },
  };
  const { after, status, block, preview } = await sendAction(what, key, request, {
    policy, balance: sender.balance,
  });
  check(!preview.waits && preview.totalAmount === "0", "unexpected payment in policy preview");
  check(!("cancel_count" in after), "the account view exposed the cancellation counter");
  console.log(`ok  ${what}: nonce ${request.nonce}, gas ${preview.gas}, block ${status.inclusion.height}`);
  return { after, block };
}

await init({ module_or_path: readFileSync(new URL("../signer-pkg/demo_wallet_signer_bg.wasm", import.meta.url)) });
const network = await call("spq_getNetwork");
check(
  Array.isArray(network.tx_versions) && network.tx_versions.includes(WALLET_TX_VERSION),
  `the node must accept transaction version ${WALLET_TX_VERSION}, got ${JSON.stringify(network.tx_versions)}`,
);
console.log(`network ${network.chain_id}, ${network.funded_accounts} funded accounts, API ${network.api_version}`);

/** A key of `scheme`, the first when left out, from a fresh random seed. */
const freshKey = (scheme = ALL_SCHEMES[0]) => {
  const seed = webcrypto.getRandomValues(new Uint8Array(seedLength(scheme)));
  return WalletKey.fromSeed(scheme, "0x" + Buffer.from(seed).toString("hex"));
};

// One of odd index has a guardian, which co-signs its transfers; the faucet is even, so its
// owner signs alone.
check(Number(network.funded_accounts) === 2, "expected the faucet and simulator source at genesis");
const faucetIndex = 0;
const fundedKey = (index) => WalletKey.funded(network.chain_id, index);
const faucet = fundedKey(faucetIndex);
const faucetState = await call("spq_getAccount", { address: faucet.address });
check(faucetState.exists && BigInt(faucetState.balance) > 0n, `funded account ${faucetIndex} holds nothing at ${faucet.address}`);
console.log(`ok  funded account ${faucetIndex} holds ${faucetState.balance} at ${faucet.address}`);

const own = freshKey("SLH-BLAKE2s-128s");
// Cover each account's setup and payments, including the eighteen-signature transfer.
const funding = 10_000_000n * BigInt(network.fee_params.min_price);
const mint = await pay("mint to a new account", network, faucet, own.address, funding);
const first = await pay("the account's first payment", network, own, faucet.address, 1_000n);
const second = await pay("the account's second payment", network, own, faucet.address, 1_000n);
check(first.gas === second.gas, "first and second payments must cost the same");
check(mint.newAccountGas === 1_000_000 && second.newAccountGas === 0, "only the mint creates a record");

const oddIndex = 501;
const odd = fundedKey(oddIndex);
await pay("fund a shared demo account", network, faucet, odd.address, funding);
const account0 = faucet;
check(odd.guardian === account0.address, `funded account ${oddIndex} names ${odd.guardian} as its guardian, not account 0`);
const delayed = await coSignedPay(
  `funded account ${oddIndex}, co-signed by account 0`,
  network,
  odd,
  account0,
  faucet.address,
  // Even the largest amount can wait. Adding it to the fee here would overflow.
  (1n << 128n) - 1n,
);

const active = JSON.parse(odd.setupChange());
const cancel = await changePolicy("cancel the waiting transfer", network, odd, active, active);
check(cancel.after.waiting_fees === "0", `the policy change left waiting fees of ${cancel.after.waiting_fees}`);
const canceled = (await call("spq_getTransactionStatus", { hash: delayed.hash })).delayed;
check(
  canceled?.release_at > cancel.block.timestamp &&
    ((canceled.outcome === null && canceled.reason === null && canceled.release_block === null) ||
      (canceled.outcome === "dropped" && canceled.reason === "canceled" && typeof canceled.release_block?.hash === "string")),
  `the canceled transfer is ${JSON.stringify(canceled)}`,
);
const pendingCancel = cancel.after.policy_state.pending_change;
check(pendingCancel?.triplet_index === 0, "missing pending cancellation");
const delaySeconds = oddIndex % 4 === 3 ? 1800 : 600;
check(pendingCancel.own_due_at === cancel.block.timestamp + delaySeconds, "unexpected policy deadline");

// No fee fits a cap of one base unit, so the node refuses a transfer that would wait and names the cap.
const uncovered = freshKey();
await pay("fund an account with a tiny delayed fee cap", network, faucet, uncovered.address, funding);
const tinyCap = {
  ...JSON.parse(uncovered.setupChange()),
  transferTriplets: [{ guardianRequired: false, ownerThreshold: 1, delayLevel: 1 }],
  delayedFeeCap: "1",
};
const tinyCapInForce = await changePolicy("take a tiny delayed fee cap", network, uncovered, tinyCap);
const capRefusal = await sendAction("a transfer over the delayed fee cap", uncovered, {
  chainId: network.chain_id, nonce: tinyCapInForce.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner",
  action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: faucet.address, amount: "1000" }] },
}, { policy: tinyCap, balance: tinyCapInForce.after.balance }).then(() => "none", (error) => error.message);
check(capRefusal.includes("DELAYED_FEE_CAP_EXCEEDED"), `a transfer over the delayed fee cap: the refusal is ${capRefusal}`);
console.log("ok  a transfer over the delayed fee cap is refused");

/** The policy keys, one slot each, in the order the ledger requires. */
const policyKeys = (keys) => keys
  .map((key) => ({ slots: [slot(key)] }))
  .sort((first, second) => (first.slots[0].publicKey < second.slots[0].publicKey ? -1 : 1));

const watcher = freshKey();
await pay("fund a watcher", network, faucet, watcher.address, funding);
const optedIn = await changePolicy("enable alerts", network, watcher, {
  ...JSON.parse(watcher.setupChange()), thresholdAsWatcher: 1,
});
check(optedIn.after.policy_state.in_force.threshold_as_watcher === 1, "watcher threshold is disabled");
const owners = [own, freshKey(own.scheme), freshKey(own.scheme)];
const follower = {
  ...JSON.parse(own.setupChange()),
  keys: policyKeys(owners),
  transferTriplets: [{ guardianRequired: false, ownerThreshold: 3, delayLevel: 0 }],
  watchers: [watcher.address],
};
const changed = await changePolicy("follow a watcher", network, own, follower);
check(changed.after.policy_state.in_force.watchers[0] === watcher.address, "missing watcher");

const transfers = [faucet.address, odd.address].sort().map((recipient) => ({ recipient, amount: "1000" }));
const standard = await sendAction("three keys pay two recipients", own, {
  chainId: network.chain_id, nonce: changed.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner", action: { kind: "transfers", tripletIndex: 0, transfers },
}, { policy: follower, numWatchers: 1, balance: changed.after.balance }, owners);
if (own.scheme === "SLH-BLAKE2s-128s") {
  check(standard.preview.gas === 178_828, "unexpected standard payment gas");
}
console.log(`ok  three keys, two recipients and one watchtower: gas ${standard.preview.gas}`);

const raised = await sendAction("raise the two-hour alert", watcher, {
  chainId: network.chain_id, nonce: optedIn.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner", action: { kind: "alert", level: 3 },
}, { balance: optedIn.after.balance });
check(raised.after.alert?.level === 3 && raised.after.alert.level_set_at === raised.block.timestamp, "incorrect alert");

const followerAccount = await call("spq_getAccount", { address: own.address, include_watcher_delay_level: true });
check(followerAccount.watcher_delay_level === 3 && followerAccount.alert === null, "incorrect follower delay");
check(followerAccount.watcher_alert_levels.length === 1 && followerAccount.watcher_alert_levels[0] === 3,
  "incorrect watcher levels");

const followed = await sendAction("pay under an active alert", own, {
  chainId: network.chain_id, nonce: standard.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner",
  action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: faucet.address, amount: "1000" }] },
}, {
  policy: follower, waits: followerAccount.watcher_delay_level > 0, numWatchers: 1, balance: followerAccount.balance,
}, owners);
const queued = followed.status.delayed;
check(queued?.outcome === null && queued.release_at === followed.block.timestamp + 7200, "wrong follower release time");
console.log("ok  fees match the signer preview and the follower waits exactly two hours");

// Recovery: a fresh account names account 0 its guardian, with a change rule the guardian signs
// alone; account 0 then replaces the account's key with a new one, which pays for it. Every rule
// is immediate, so nothing here waits for a delay.
const lost = freshKey();
await pay("fund the account to recover", network, faucet, lost.address, funding);
const initial = JSON.parse(lost.setupChange());
const owner = { guardianRequired: false, ownerThreshold: 1, delayLevel: 0 };
const guarded = {
  ...initial,
  transferTriplets: [owner],
  changePolicyTriplets: [owner, { guardianRequired: true, ownerThreshold: 0, delayLevel: 0 }],
  guardian: account0.address,
};
const recoveryOn = await changePolicy("the account to recover takes account 0 as guardian, with recovery on", network, lost, guarded);
check(recoveryOn.after.policy_state.in_force.guardian === account0.address, "the guardian is not in force");

const replacement = freshKey();
const recoveredPolicy = {
  ...guarded,
  keys: [{ slots: [{ schemeType: initial.keys[0].slots[0].schemeType, publicKey: replacement.publicKey }] }],
};
const recovery = {
  chainId: network.chain_id, nonce: recoveryOn.after.nonce, price: network.fee_params.min_price,
  signingMode: "guardian", sender: lost.address,
  action: { kind: "changePolicy", tripletIndex: 1, stopActions: true, proposedPolicy: recoveredPolicy },
};
const recoveryPreview = JSON.parse(account0.previewAction(JSON.stringify(recovery), JSON.stringify({
  guardianKeys: [slot(account0)], policy: guarded, balance: recoveryOn.after.balance,
})));
const recovered = await settleAction(
  "the guardian alone recovers the account", lost.address, recoveryOn.after, recovery, recoveryPreview.gas,
  signWith(recovery, [], [account0]),
);
// A change with no delay takes effect in the block that includes it.
check(
  recovered.after.policy_state.in_force.keys?.[0]?.[0]?.public_key === replacement.publicKey,
  `the recovered account's keys in force are ${JSON.stringify(recovered.after.policy_state.in_force.keys)}`,
);
console.log(`ok  the guardian alone recovers the account: gas ${recoveryPreview.gas}, block ${recovered.status.inclusion.height}`);

const withReplacement = {
  chainId: network.chain_id, nonce: recovered.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner", sender: lost.address,
  action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: faucet.address, amount: "1000" }] },
};
const lostKeyPays = signWith(withReplacement, [lost]);
const lostRefusal = await call("spq_submitTransaction", { transaction: lostKeyPays.raw }).then(
  () => undefined,
  (error) => String(error.message),
);
check(
  lostRefusal?.startsWith("spq_submitTransaction: UNAUTHORIZED_KEY ") === true,
  `the node answered a payment signed by the key the recovery replaced with ${lostRefusal ?? "acceptance"}, not UNAUTHORIZED_KEY`,
);
console.log(`ok  the replaced key no longer pays: ${lostRefusal}`);
const replacementPreview = JSON.parse(replacement.previewAction(JSON.stringify(withReplacement), JSON.stringify({
  ownerKeys: [slot(replacement)], policy: recoveredPolicy, balance: recovered.after.balance,
})));
const paid = await settleAction(
  "the recovered account pays with its new key", lost.address, recovered.after, withReplacement, replacementPreview.gas,
  signWith(withReplacement, [replacement]), 1000n,
);
console.log(`ok  the recovered account pays with its new key: nonce ${withReplacement.nonce}, block ${paid.status.inclusion.height}`);

// Key rotation: the owner, signing with the recovery's key, replaces it with another under the
// owner's change rule, and the new key pays.
// The new key is of another scheme than the account's, as a wallet's rotation may pick.
const rotated = freshKey(ALL_SCHEMES.at(-1));
const rotatedPolicy = {
  ...recoveredPolicy,
  keys: [{ slots: [slot(rotated)] }],
};
const rotation = {
  chainId: network.chain_id, nonce: paid.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner", sender: lost.address,
  action: { kind: "changePolicy", tripletIndex: 0, stopActions: true, proposedPolicy: rotatedPolicy },
};
const rotationPreview = JSON.parse(replacement.previewAction(JSON.stringify(rotation), JSON.stringify({
  ownerKeys: [slot(replacement)], policy: recoveredPolicy, balance: paid.after.balance,
})));
const rotatedAccount = await settleAction(
  "the owner rotates the account's key", lost.address, paid.after, rotation, rotationPreview.gas,
  signWith(rotation, [replacement]),
);
check(
  rotatedAccount.after.policy_state.in_force.keys?.[0]?.[0]?.public_key === rotated.publicKey,
  `the rotated account's keys in force are ${JSON.stringify(rotatedAccount.after.policy_state.in_force.keys)}`,
);
console.log(`ok  the owner rotates the account's key to ${rotated.scheme}: gas ${rotationPreview.gas}, block ${rotatedAccount.status.inclusion.height}`);

const withRotated = {
  chainId: network.chain_id, nonce: rotatedAccount.after.nonce, price: network.fee_params.min_price,
  signingMode: "owner", sender: lost.address,
  action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: faucet.address, amount: "1000" }] },
};
const rotatedPreview = JSON.parse(rotated.previewAction(JSON.stringify(withRotated), JSON.stringify({
  ownerKeys: [slot(rotated)], policy: rotatedPolicy, balance: rotatedAccount.after.balance,
})));
const paidRotated = await settleAction(
  "the rotated key pays", lost.address, rotatedAccount.after, withRotated, rotatedPreview.gas,
  signWith(withRotated, [rotated]), 1000n,
);
console.log(`ok  the rotated key pays: nonce ${withRotated.nonce}, block ${paidRotated.status.inclusion.height}`);

// The most signatures a transaction carries: an account of twelve keys whose transfer rule asks
// all twelve and its guardian, an account of six keys that approves with all six. Each account
// adds its keys by a change its first key signs alone, under the initial policy.
const MAX_OWNER_SIGNATURES = 12;
const MAX_GUARDIAN_SIGNATURES = 6;
const freshKeys = (count) => Array.from({ length: count }, () => freshKey());
const guardianKeys = freshKeys(MAX_GUARDIAN_SIGNATURES);
const [multiKeyGuardian] = guardianKeys;
await pay("fund a guardian of six keys", network, faucet, multiKeyGuardian.address, funding);
const guardianInForce = await changePolicy("the guardian takes six keys and approves with all six", network, multiKeyGuardian, {
  ...JSON.parse(multiKeyGuardian.setupChange()), keys: policyKeys(guardianKeys), thresholdAsGuardian: MAX_GUARDIAN_SIGNATURES,
});
check(
  guardianInForce.after.policy_state.in_force.keys?.length === MAX_GUARDIAN_SIGNATURES &&
    guardianInForce.after.policy_state.in_force.threshold_as_guardian === MAX_GUARDIAN_SIGNATURES,
  `the guardian's policy in force is ${JSON.stringify(guardianInForce.after.policy_state.in_force)}`,
);

const multiKeys = freshKeys(MAX_OWNER_SIGNATURES);
const [multiKeyAccount] = multiKeys;
await pay("fund an account of twelve keys", network, faucet, multiKeyAccount.address, funding);
const multiPolicy = {
  ...JSON.parse(multiKeyAccount.setupChange()),
  keys: policyKeys(multiKeys),
  transferTriplets: [{ guardianRequired: true, ownerThreshold: MAX_OWNER_SIGNATURES, delayLevel: 0 }],
  guardian: multiKeyGuardian.address,
};
const multiInForce = await changePolicy("the account takes twelve keys and the guardian of six", network, multiKeyAccount, multiPolicy);
check(multiInForce.after.policy_state.in_force.keys?.length === MAX_OWNER_SIGNATURES, "the twelve keys are not in force");

const multiPayment = {
  chainId: network.chain_id, nonce: multiInForce.after.nonce, price: network.fee_params.min_price,
  signingMode: "both", sender: multiKeyAccount.address,
  action: { kind: "transfers", tripletIndex: 0, transfers: [{ recipient: faucet.address, amount: "1000" }] },
};
const multiPreview = JSON.parse(multiKeyAccount.previewAction(JSON.stringify(multiPayment), JSON.stringify({
  ownerKeys: multiKeys.map(slot), guardianKeys: guardianKeys.map(slot),
  policy: multiPolicy, balance: multiInForce.after.balance,
  numOwnerSignatures: MAX_OWNER_SIGNATURES, numGuardianSignatures: MAX_GUARDIAN_SIGNATURES,
})));
const multiSigned = signWith(multiPayment, multiKeys, guardianKeys);
const paidMulti = await settleAction(
  "eighteen signatures pay", multiKeyAccount.address, multiInForce.after, multiPayment, multiPreview.gas, multiSigned, 1000n,
  { numOwnerSignatures: MAX_OWNER_SIGNATURES, numGuardianSignatures: MAX_GUARDIAN_SIGNATURES },
);
console.log(
  `ok  twelve owner keys and a guardian of six keys pay: gas ${multiPreview.gas}, ` +
    `${multiSigned.transactionBytes} bytes, block ${paidMulti.status.inclusion.height}`,
);

# Demo wallet (dev and testing only)

A web wallet for testing Starknet L1 transactions on a devnet by hand: a tool for developers
and testers, not for users. It signs with devnet keys, keeps their seeds unencrypted in the
browser's storage, and must never touch anything of value.

- Status: make an account in the browser, mint tokens into it from the devnet's faucet, send
  transfers to up to 16 recipients and follow each transaction to its block. Send combines
  payments by address and sorts them before review. Remove the last recipient to advance
  the nonce without paying anyone. The usual fee and delay rules apply.
  Send takes optional metadata, `0x` and 64 hex digits, which is signed with the
  transaction and public in the chain.
- **Wallet and Explorer.** Switch tabs to keep a search open alongside your wallet session.
  Follow a transaction hash, block or account address into Explorer. The adjacent icon
  copies the value. Links in an open form use another tab so the draft stays in place.
  The live block in the header always opens the latest block. Expand **Node** in
  the wallet footer for connection details and the scheme for new accounts.
- **Appearance.** The wallet follows your device by default. Click the sun or moon to switch
  themes. Switching back to the device theme restores automatic changes.
- **Activity.** In-progress transactions come first. **Awaiting block** means the
  transaction has no known inclusion yet. For a delayed transfer, the countdown
  starts once the node reports its earliest release. The progress bar measures
  time from the inclusion block when the wallet has that exact block available.
  **Cancel all** beside **Delayed transfers** resubmits the current policy. Review the
  fee and the outgoing transfer delay before signing. If several policy-change rules
  are available, choose one first. Cancellation covers every transfer still waiting
  for release when the change is included, even those sent from another browser.
  Use **Policy** → **Cancel transfers** when Activity shows no delayed transfers.
- **Block explorer.** Choose **Block** and scroll **Recent blocks** to load earlier
  heights. **List** shows transaction counts and ages. Genesis is not mined and
  its timestamp is a setting, so its age is omitted. Bars scale to the busiest block in the loaded range.
  **Forks** draws the current chain and any competing blocks known to this node.
  Branches at different heights can share the right column. Use the arrows to
  switch between overlapping branches or jump to another fork, and **Latest** to
  return to the head.
  A partial view means the node found more than 64 competing blocks in the range.
  Search by height
  (`42` or `#42`), a full `0x` block hash or `latest`. **Network stats** shows pace,
  throughput and fill. Open **Block details** for gas, timing and identifiers. Transactions
  appear five at a time, yours first. Expand a transaction for recipients, fees and metadata.
  Choose **Transaction** and paste a full transaction hash, or select **View status**
  in an expanded row. Inclusion and payment are separate. A delayed transfer may still
  be waiting, released or dropped. Activity and Explorer count down to the earliest
  release time. After that, a block must still confirm release or cancellation.
  Pending policies have a separate activation countdown.
  When there is no inclusion the node cannot distinguish
  a pooled transaction from one it has never seen.
  Choose **Account** and enter a full address to inspect the balance,
  nonce, rules, signing keys, watchtowers and alerts. **Pending policy** highlights
  changes and shows the expected activation time. Initial public keys can be unavailable.
  Results refresh when the head changes. Inspecting an account leaves the active account
  and watch list unchanged.

It signs and prices transactions with `starknet-pq-ledger-core` itself, compiled to WebAssembly, so its
encoding, hashes, signatures and gas are the node's.

The wallet signs version 1 transactions. It warns that it needs an update if the node's
`spq_getNetwork.tx_versions` list omits 1. When several transfer rules are active, choose one in Send.
The wallet signs with as many of the account's keys as the rule asks (for an alert, as its watcher
threshold asks) and as many of the guardian's keys as the guardian's threshold, up to the ledger's
twelve owner and six guardian signatures, when this browser holds them. A required guardian can
sign here or in a second wallet.

## Accounts and Mint

The wallet displays amounts in STRK. Enter STRK in Send, pasted lists, Mint and the
delayed fee cap, with up to 18 decimal places. The signer and node use integer base units (10¹⁸ per STRK).
Each Send starts at the network minimum price per gas. Enter a price in STRK within
the displayed range or select **Use minimum** to reset it. Inclusion charges the bid
times the gas used. Review shows an estimated fee and a maximum fee. The estimate uses the actual
signing keys, policy, watchtowers and recipient records at one chain head. The
maximum covers changes in state before inclusion for those same signing keys.
For an external approval, the wallet estimates fees when the policy determines the
signing keys. Otherwise fees stay pending. It recalculates after verifying the approval.

- **Addresses.** An address is the hash of the original public key. Genesis funds only
  the faucet and the simulator source. Other accounts start empty with one key,
  no guardian and no delay. A payment with one SLH-BLAKE2s-128s key to an existing
  recipient costs 60,580 gas without metadata and 61,092 with it.
- **Demo account numbers.** On a devnet, a number from `0` to `511` names a demo account wherever
  the wallet takes an address. Anyone can derive those accounts' keys. On a network whose
  `spq_getNetwork.funded_accounts` is null, the wallet refuses every number, loads none of those
  keys and does not offer the **Use Account 0 preset** of a guardian.
- **Accounts made in the browser.** The wallet draws the seed with `crypto.getRandomValues`
  and stores it in this browser, with the address the seed gives. Pick the signature
  scheme of the first account beside **Create an account**.
  Choose **+ New account** beside the current account to create another and switch to it.
  To change the scheme first, expand **Node**. The switcher lists accounts created or
  imported in this browser.
- **Account backup.** Expand **Account backup** below **Watching**. **Export accounts**
  writes these accounts, the watch list and the keys this browser made for recoveries, key
  rotations and added keys to a JSON file, seeds included; **Import accounts** adds a file's
  accounts to those the browser holds, and refuses the file if an account's seed gives another
  address or the seed of one of those keys does not load. What the browser holds wins over the file.
- **Guardians.** Every account can send immediately under its initial policy. In **Policy → Security**,
  enter a full address. Choose which actions require co-signing.
  Use **Rules** to configure individual triplets.
  The current policy determines who signs a change, even when replacing the guardian.
- **Co-signing.** One confirmation uses every key the action needs if this browser has them:
  as many of the account's keys as the rule's owner threshold, and as many of the guardian's keys
  as its guardian threshold. Funded devnet keys are public. Otherwise choose **Request approval**,
  keep the review open and share the JSON file.
  In the other wallet, select the guardian account and choose **Approve as guardian → Open request**.
  Verify the sender, action, fee and rule before choosing **Sign & return**, which signs with as
  many of the guardian's keys as its threshold asks. Import the signed reply
  in the original review and confirm; the wallet refuses a reply with another number of guardian
  signatures, or one from a key the guardian's policy in force does not name. These files contain
  transaction data, never seeds.
  A guardian-only approval can be submitted by anyone with the file. For external recovery,
  the wallet keeps the replacement keys before sharing the request for that reason.
- **Delayed transfers.** Inclusion
  charges the fee. Release attempts the payment from the then-current balance.
  The wallet reads `effect` beside the block entry's body to identify immediate
  payments without a separate status lookup for each incoming transfer.
  When bodies are missing, the chain panel marks the block as incomplete and keeps
  the hashes in their original slots. If the node rejects an oversized block batch
  (`-32011`), the wallet halves that batch until each read fits or one block
  still fails. It keeps the other blocks and never retries submissions this way.
  Activity lists the known transfers in the
  details without assigning the entire balance change to one sender.
  Activity shows a queued payment as **Delayed**. It shows **Canceled** before the queue
  processes it when the same head confirms a later policy request from this account or
  zero waiting fees. The countdown stops and the cancellation review omits that payment.
  If the account and receipt disagree on the head or a gap in the account's history
  could hide a cancellation, Activity shows **Uncertain** and omits the payment from the
  review too. A delayed transfer with no recipients still appears in the review with its
  nonce. **Cancel all** cancels every live wait, even one missing from the list.
  Activity keeps checking until the node reports **Dropped** or **Released**.
  A recipient's Activity shows the amount as received in the block that released it, and
  names its sender from the block that included it: the release block lists the transaction
  (`spq_getBlock` with `releases`). The transaction status gives both the original inclusion
  height and the final release height. Once included, that status determines when
  the amounts moved, even if the preview predicted a different delay. After detecting
  a chain reorganization the wallet rechecks affected inclusions and releases.
  It resumes tracking absent submissions because absence from the chain says
  nothing about eviction. It also recalculates Activity from the latest balance
  observed on both branches. This keeps a reversed payment from appearing as a
  deposit. If there is no shared balance, Activity marks the interval incomplete
  and starts tracking changes from the next successful balance read.
- **Policy.** Open **Current policy** to see the active rules. **Rules** edits up to six
  alternatives each for transfers and policy changes. Each specifies the required owner
  signatures, whether a guardian signs and the delay. Authorize the proposal with a rule
  already in force. In **Watchtowers**, choose suggestions or enter a full `0x` address. Follow up to six distinct addresses. **Security** controls
  alert signing, guardian recovery and the account's keys. Rotation replaces the account's keys by
  one made in this browser. **Add keys made in this browser** (**More new keys, beside the new
  key** while rotating), under **Signing keys**, adds more beside the keys in force or the
  rotated one, up to the twelve a policy holds. Choose one **Primary signature scheme**
  and an optional **Backup scheme** for all new keys. Recovery offers the same choices. Each
  new owner gets a fresh primary and, if selected, a fresh backup from a different hash family.
  A backup counts toward the same owner. It signs only if the primary's scheme is listed as unsafe
  in the next block and its own is not. Existing keys keep their schemes. With
  more than one key the rules and the watcher threshold offer values up to the number of keys, and
  the guardian threshold up to six of them. Once the change takes effect the wallet signs with the
  keys this browser holds and keeps the same address.
  **Review changes** compares the current policy with the proposal before signing. Changes shows
  only added and removed key slots and watchtowers. Identical rules stay out of the diff when
  other rules shift their indices. Reordering rules is shown explicitly. Expand **Watchtowers**
  to check full addresses, or select **Full policy** to see the entire proposal.
  **Delayed fee cap**, under **Rules**, is the most the account's waiting transfers may have paid in
  fees together. An account's first policy starts from 10,000 STRK. The node refuses 0 if a delayed
  rule or a watchtower can make a transfer wait. The form and the review warn when
  some transfers could never wait under the cap, and when the owner keys of a transfer that can wait
  can also change the policy or send alerts alone, since no cap limits those fees. Send shows what a
  transfer that waits leaves under the cap. With checks on, it stops one whose fee does not fit.
  Every change the wallet sends sets `stop_actions`, so resubmitting the active policy
  cancels earlier queued payments and the pending change blocks outgoing transfers until
  activation. Only another client can send a change that keeps them, and under one this
  wallet still sends transfers. A shorter base delay
  can replace it immediately and an equal one after five minutes.
- **Recovery.** Turning recovery on adds a change rule that the guardian signs
  alone. It starts with the first change rule’s delay and can be edited independently. **Recover** makes in this
  browser a new key for each of the account's keys, of any scheme, and has
  the guardian sign a change alone that makes them the account's keys, so that its rules and
  thresholds still hold. The account pays the fee. The wallet keeps the new keys'
  seeds before sharing or submitting a recovery. For a locally signed recovery,
  it marks the keys refused if submission fails definitively. Once the account's policy in force
  names those keys, the wallet signs for the account with them. Each action then
  names the account as its sender, since a key's own address is another. Until
  then, or if an owner's change replaces the recovery, the current keys keep
  signing. With the checks off, Recover on an account without a recovery
  rule signs for its owner rule, and the node refuses it.
- **Alerts.** Enable the account's watcher threshold to issue alerts. A strict
  increase applies immediately. A decrease or clear requires the current
  duration to have elapsed from the last change. Alerts persist until changed.
  Send and guardian approvals request `watcher_delay_level` with the sender’s policy at the
  same head. This prices a payment with an active alert as delayed. The home banner
  uses `watcher_alert_levels` from the same response to link each active watchtower.
- **The faucet.** With `NEXT_PUBLIC_SPQ_FAUCET_URL` set, Mint asks that
  [faucet service](../../docs/DEVNET.md#a-faucet) for a payout, once a day for each account. The
  service signs and pays, and the wallet asks it once per block interval how far the payout is until
  a block has it. The payout can move to another transaction, and Activity shows the current one.
  Without the variable, a network without demo accounts has no Mint. On a devnet, Mint then signs
  with the key of account 0, which anyone can derive, and account 0 pays the fee. Mint sends
  10 STRK by default and up to 1,000 STRK.
  Only one mint can use the next nonce. A busy faucet retries in the next block, up to
  five attempts. The faucet and account 1 (the simulator source) each start with
  10 billion STRK at genesis.
- **Watching.** The count stays visible when the list is closed. Expand it to add a full address
  (`0x` and 64 hex digits). You can watch your own accounts, including the active one.
  The copy button beside a shortened address copies its full value.
- **Rename an account.** Select the pencil beside its name, edit the name and select **Save**.
  This changes the label in this browser and future exports. The address stays the same.

## Checks off

The header's **Checks** switch turns the wallet's own checks off, to send transactions the node
must refuse and see how it answers. A chain block never holds a transaction that fails: the node
refuses it when it is submitted, so the refusal is what there is to see.

- **What changes.** Send no longer stops a transfer the balance does not cover, one that waits with
  a fee over the delayed fee cap, one to the account itself, an explicit zero amount, or one using a
  nonce this wallet already submitted.
  You can open Send with an empty balance and Alert without the watcher role.
  A **Break it** list puts one fault in the transfer on purpose: an amount above the balance or of
  0, a spent nonce or one ahead, a price outside the network bounds, a replacement that does not
  outbid the pool transaction, a transfer of an account with a guardian signed by the owner
  alone, a broken signature or malformed bytes (`lib/faults.ts`).
  In Policy you can test rejection of an excessive bid. The network maximum price does not apply to alerts.
- **Testing policy limits.** In **Rules**, set the owner count independently of the guardian
  requirement, try a transfer delay over a week, repeat a rule or remove the last one. Zero
  owners and a required guardian means the guardian signs alone. Zero owners without a guardian
  leaves no signer. In **Security**, **Off** disables the watcher or guardian role while **0**
  tests an explicit zero threshold. The owner and role selectors go up to 13, one above the
  logical key limit. Try a thirteenth key, a seventh rule or watchtower, or a duplicate watchtower address.
- **Where the test runs.** Review shows the diff and predicts the refusal. For structurally
  invalid policies, **Send unchecked** sends the draft unsigned. The node decodes the policy
  before checking signatures. The wallet shows the RPC answer without saving new keys,
  reserving a nonce or creating an Activity entry. **Edit policy** keeps the draft.
  Structurally valid changes use the usual signing and submission flow.
- **What it expects.** The RPC checks the encoding and body, including the price, then verifies
  the supplied signatures. The node then checks the nonce, selected row, required roles,
  pending changes, balance, delayed fee cap and any competing submission. Account reads show
  chain state only. A locally pending transaction might have left the pool, so a retry can
  succeed or return `REPLACEMENT_UNDERPRICED` or `REPLACEMENT_NOT_ALLOWED` with the competing hash.
  After sending, the sheet shows
  the node's answer against the prediction, and Activity keeps the fault
  with the transaction. An answer the rules do not give is worth a look: the bug is in the node or
  in the wallet.
- **What stays.** Mint is always checked: the faucet is shared, and a broken nonce there would
  stop everyone's mints. The checks come back on when the page reloads.

## The node API

The browser calls the [node API](../../docs/API.md#wallet-and-explorer-rpc) directly.
Set `NEXT_PUBLIC_SPQ_RPC_URL` to the read endpoint ending in `/v0`. The wallet appends
`/submit` for transactions. `lib/nodeApi.ts` handles the wire format and error codes. The app is a static site: no
server route, no token. A deployment's endpoint may answer only some networks; the wallet says so
when it gets a 403.

## Layout

| Path | What |
| --- | --- |
| `signer/` | Rust compiled to WebAssembly with wasm-bindgen. The signer uses [the shared devnet key derivation](../../crates/starknet-pq-devnet-accounts/src/funded_account.rs) and `starknet-pq-ledger-core` to build, price, sign and decode transactions. It also derives accounts from browser-generated seeds. The mnemonic reference implementation in `mnemonic_account.rs` follows [the derivation guide](../../docs/WALLET_KEY_DERIVATION.md). The wallet pages do not use it yet. |
| `lib/` | The TypeScript side: the node API client (`nodeApi.ts`), the faucet service's client (`faucetApi.ts`), the chain panel's figures (`chain.ts`), the faults and the answers they should get (`faults.ts`), accounts and the faucet, the file of exported accounts (`cast.ts`), the signer worker (`signer/`), amounts, balance tracking and the log of sent transactions. |
| `components/`, `app/` | The Next.js app: the wallet screen (`WalletApp`), its activity rows (`ActivityList`), the status line and chain panel (`ChainPanel`), the copy chips (`Copy`), and the Send and Mint flows. |
| `scripts/` | `build-signer.sh` builds `signer/` into `signer-pkg/` and `public/signer/`; `vercel-build.sh` is Vercel's build; `verify-devnet.mjs` sends payments, policy changes, a transfer over its delayed fee cap, an alert, a recovery, a key rotation and a payment of eighteen signatures signed by the built signer to a running devnet. |

## Run it locally

Needs the repository's Rust toolchain with the WebAssembly target, wasm-pack, Node 22 or later
and pnpm 9:

```bash
rustup target add wasm32-unknown-unknown
```

```bash
pnpm install
```

```bash
NEXT_PUBLIC_SPQ_RPC_URL=http://127.0.0.1:9545/v0 pnpm dev
```

`pnpm dev` builds the signer, then serves the wallet on http://localhost:3000. It needs a node
that serves the API at that URL, and building one needs a C++ compiler and libclang (the
[root README](../../README.md#quickstart) names the packages). From the repository root run

```bash
API_PORT=9545 scripts/devnet.sh 1
```

The faucet and the simulator use separate genesis accounts. Choose **Mint** to
fund your new account.

| Variable | What | Default |
| --- | --- | --- |
| `NEXT_PUBLIC_SPQ_RPC_URL` | The node API's URL, which the browser calls | `http://127.0.0.1:9545/v0` |
| `NEXT_PUBLIC_SPQ_FAUCET_URL` | The RPC URL of a faucet service (`…/v0`), which the browser calls for Mint | none: Mint signs with the devnet's faucet key, and is hidden on a network without demo accounts |
| `NEXT_PUBLIC_NETWORK_LABEL` | The devnet's name in the top bar | `devnet` |
| `NEXT_PUBLIC_SCHEME` | The scheme a new account's key is of until another is picked. A rotation or recovery starts from the account's own scheme | `SLH-BLAKE2s-128s` |

## Test it

```bash
cd signer && cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked
```

```bash
pnpm run build:signer && pnpm run typecheck && pnpm test && pnpm exec next build --webpack
```

The TypeScript tests load the built signer in Node, so they need `pnpm run build:signer` first.
The build uses webpack: Turbopack's production build copies the signer worker's TypeScript as a
raw file instead of bundling it, and the page then has no signer. The [CI workflow](../../.github/workflows/demo-wallet.yml)
runs these checks when the demo wallet, `crates/starknet-pq-ledger-core`, `crates/starknet-pq-devnet-accounts`,
`crates/starknet-pq-devnet/src/funded_addresses.in`, `docs/wallet_key_derivation_vectors.json`
or the workflow itself changes.

None of those checks runs a node. To check the built signer against one, start a devnet as above
and run:

```bash
node scripts/verify-devnet.mjs
```

The script compares the signed wallet preview with the actual debit for first and
repeat payments, delayed transfers, alerts, policy changes, recovery and key rotation.
It checks that a co-signed transfer queues the largest possible amount and charges
only the fee at inclusion. It also checks a three-key payment to two existing
recipients with one watchtower, the two-hour delay after an alert, and a payment
with twelve owner keys and six guardian keys.
Pass the node API URL as the script argument for a different endpoint.

## Deploy on Vercel

A Vercel project with Root Directory `devtools/demo-wallet` and the variables above. The site is
static (`output: "export"`). `vercel.json` sets pnpm and `scripts/vercel-build.sh`, which installs
Rust and wasm-pack before the build, since Vercel's image has neither.

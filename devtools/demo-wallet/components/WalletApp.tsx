"use client";

import { errorText } from "@/lib/errorText";
import { Activity, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import {
  type AccountChoice,
  type ActiveAccount,
  type OwnAccount,
  type ReplacementKey,
  fundedKeyRef,
  mergeOwnAccounts,
  withImportedAccounts,
  withImportedKeys,
  mergeReplacementKeys,
  usableReplacementKeys,
  nextOwnLabel,
  MAX_ACCOUNT_NAME,
  accountNameError,
  randomSeedHex,
  withWatched,
} from "@/lib/accounts";
import { activityOf, ownRowHashes, waitingTransfer } from "@/lib/activity";
import { formatAmount, formatStrkValue, formatDelta } from "@/lib/amounts";
import { type BalanceChange, type BalanceSnapshot, type TrackedBalance, recoverBalance, rewindBalance, withSnapshot } from "@/lib/balanceHistory";
import {
  POLL_MS,
  RECEIVED_LOOKUPS,
  RELEASED_LOOKUPS,
  changeHeights,
  chainWindow,
  type IncomingLookup,
  heightsToRead,
  inWindow,
  lookupIncoming,
  releasedHashes,
  replacedFrom,
  summarize,
  headHealth,
  withBlocks,
} from "@/lib/chain";
import { DEMO_ACCOUNTS, hasDemoAccounts } from "@/lib/faucet";
import { configuredFaucet } from "@/lib/faucetApi";
import {
  type AccountState,
  type ActivePolicy,
  type PaymentOrigin,
  type BlockInfo,
  NODE_API_URL,
  NodeApi,
  type NetworkInfo,
  type Head,
  type TxStatus,
  WALLET_TX_VERSION,
} from "@/lib/nodeApi";
import { levelText } from "@/lib/alerts";
import { guardianWallet, signsFor } from "@/lib/guardian";
import { GuardianApproval } from "./GuardianSigning";
import { DELAY_SECONDS, formatDuration } from "@/lib/duration";
import { parseRecipient, shortAddress } from "@/lib/recipient";
import {
  type SentTransaction,
  holdsNonce,
  isOpen,
  mergeSentLogs,
  withSent,
  withStatuses,
} from "@/lib/sentLog";
import { SignerClient } from "@/lib/signer/signerClient";
import { MAX_CAST_BYTES, type WatchedEntry, castJson, parseCast } from "@/lib/cast";
import { globalKey, loadJson, networkKey, removeStored, saveJson } from "@/lib/storage";

import { ActivityList } from "./ActivityList";
import { ChainPanel, type ExplorerMode, StatusStrip } from "./ChainPanel";
import { CopyChip, CopyFull } from "./Copy";
import { Icon } from "./Icons";
import { ImportButton } from "./ImportButton";
import { AlertNote, AlertSheet } from "./AlertSheet";
import { BlockLink, ExplorerLink, InWalletSheet, explorerTarget } from "./ExplorerLink";
import { PolicySheet, PendingNote } from "./PolicySheet";
import { RecoverSheet } from "./RecoverSheet";
import { FaucetMintSheet } from "./FaucetMintSheet";
import { MintSheet } from "./MintSheet";
import { SchemeSelect } from "./SchemeSelect";
import { SendSheet } from "./SendSheet";
import { useFaucetPayout } from "./useFaucetPayout";

/** The most block reads one refresh runs back to back: one asked during another, or a reorganization's. */
const MAX_BLOCK_READ_ROUNDS = 3;
/** The devnet's name, which the API does not report. */
const NETWORK_LABEL = process.env.NEXT_PUBLIC_NETWORK_LABEL ?? "devnet";
/** Wallet preference for a new seed, when enabled by the network. */
const DEFAULT_SCHEME = process.env.NEXT_PUBLIC_SCHEME ?? "SLH-BLAKE2s-128s";

/** What the wallet knows of one account: its last read and the changes it saw. */
interface Tracked extends TrackedBalance {
  account: AccountState | undefined;
}

/** The balance and nonce observed together at the head of an account read. */
function snapshotOf(state: AccountState): BalanceSnapshot {
  return { balance: state.balance, nonce: state.nonce, height: state.headHeight, hash: state.headHash };
}

/** Each held child also confirms its parent hash, even when the parent body is missing. */
function linkedHashes(held: ReadonlyMap<number, BlockInfo>, anchor?: Pick<Head, "height" | "hash">) {
  const hashes = new Map<number, string>();
  if (!anchor) return hashes;
  hashes.set(anchor.height, anchor.hash);
  for (const block of chainWindow(held, anchor)) {
    if (block.height > 0) hashes.set(block.height - 1, block.parentHash);
  }
  return hashes;
}

/** Accounts whose old release could be counted as income until its receipt is checked. */
function unresolvedReleases(log: SentTransaction[], pending: Set<string>, statuses?: Map<string, TxStatus>) {
  return new Set(log.filter((entry) =>
    pending.has(entry.hash) && !statuses?.has(entry.hash) &&
    entry.status?.kind === "included" && entry.status.delayed?.state === "released",
  ).map((entry) => entry.from));
}

/** The signer reports the scheme of the loaded key, including for funded accounts. */
type LoadedAccount = ActiveAccount & { scheme: string };

type Theme = "auto" | "light" | "dark";

export function WalletApp() {
  const api = useMemo(() => new NodeApi(), []);
  const faucet = useMemo(configuredFaucet, []);
  const [signer, setSigner] = useState<SignerClient>();
  const [network, setNetwork] = useState<NetworkInfo>();
  const [head, setHead] = useState<Head>();
  // What the poll last failed with: the node does not answer.
  const [nodeError, setNodeError] = useState<string>();
  // A failure of this browser's own work, such as the signer: the node may be fine.
  const [appError, setAppError] = useState<string>();
  // What the last block read failed with: the chain panel and the senders lookup are stale.
  const [blockError, setBlockError] = useState<string>();
  // Heights a block read found no block at, as after a devnet restart to a shorter chain.
  const [unavailable, setUnavailable] = useState<ReadonlySet<number>>(() => new Set());
  const [ownAccounts, setOwnAccounts] = useState<OwnAccount[]>([]);
  const [replacementKeys, setReplacementKeys] = useState<ReplacementKey[]>([]);
  const [creatingAccount, setCreatingAccount] = useState(false);
  const [choice, setChoice] = useState<AccountChoice>();
  const [active, setActive] = useState<LoadedAccount>();
  const [watched, setWatched] = useState<WatchedEntry[]>([]);
  // What the last import of accounts did, or why it did nothing.
  const [castNote, setCastNote] = useState<string>();
  const [tracked, setTracked] = useState<Record<string, Tracked>>({});
  // The policy in force, as last read, of each account this browser holds a replacement key for. It
  // goes through its text, so a read that changes nothing chooses no key anew.
  const replacedPoliciesText = JSON.stringify(
    [...new Set(usableReplacementKeys(replacementKeys).map((each) => each.address))].flatMap((address) => {
      const inForce = tracked[address]?.account?.policyState.inForce;
      return inForce === undefined ? [] : [[address, inForce]];
    }),
  );
  const replacedPolicies = useMemo(
    () => new Map<string, ActivePolicy>(JSON.parse(replacedPoliciesText)),
    [replacedPoliciesText],
  );
  const [sent, setSent] = useState<SentTransaction[]>([]);
  const [sheet, setSheet] = useState<"send" | "receive" | "mint" | "policy" | "cancel" | "alert" | "recover" | "approve">();
  // Resolve legacy labels for pending changes, even with the sheet closed.
  const [fundedLabels, setFundedLabels] = useState<ReadonlyMap<string, number>>(new Map());

  // Off only until the page reloads: nobody keeps sending broken transactions by forgetting it.
  const [checksOff, setChecksOff] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const [loaded, setLoaded] = useState(false);
  // The blocks the wallet read, by height: the window up to the head and any read on demand.
  const [held, setHeld] = useState<Map<number, BlockInfo>>(() => new Map());
  // The height of the block that includes each transaction whose delayed transfers a looked-up
  // change's blocks released, by hash: the transfers' recipients and amounts are in its body.
  // `null` for one the node says no block includes, which the wallet gives up on.
  const [releaseOrigins, setReleaseOrigins] = useState<ReadonlyMap<string, PaymentOrigin>>(() => new Map());
  // Counts the reads of those heights that ended, so the effect that asks for them runs again
  // after each, for what was found missing while one ran.
  const [originReadsDone, setOriginReadsDone] = useState(0);
  const [blockGasLimit, setBlockGasLimit] = useState<number>();
  const [maxTxGas, setMaxTxGas] = useState<number>();
  const [view, setView] = useState<"Wallet" | "Explorer">("Wallet");
  const [explorerMode, setExplorerMode] = useState<ExplorerMode>("Block");
  const [lookup, setLookup] = useState<ReturnType<typeof explorerTarget>>();
  // The block the chain panel shows; `undefined` follows the head.
  const [pickedBlock, setPickedBlock] = useState<number | BlockInfo>();
  const selectedHeight = typeof pickedBlock === "number" ? pickedBlock : pickedBlock?.height;

  const scheme = network === undefined || network.schemes.includes(DEFAULT_SCHEME)
    ? DEFAULT_SCHEME
    : network.schemes[0];
  const activeScheme = active?.scheme ?? scheme;
  // The scheme a new account's key is of: the one picked, while the network accepts it.
  const [pickedScheme, setPickedScheme] = useState<string>();
  const newKeyScheme = pickedScheme !== undefined && network?.schemes.includes(pickedScheme) ? pickedScheme : scheme;

  const people = network !== undefined && hasDemoAccounts(network) ? DEMO_ACCOUNTS : undefined;
  // Without a faucet service, account 0 pays a mint. Until the network is read, it may have one.
  const canMint = network === undefined || people !== undefined || faucet !== undefined;
  useEffect(() => {
    if (signer === undefined || network === undefined || people === undefined) return;
    let live = true;
    void (async () => {
      const labels = new Map<string, number>();
      for (const index of [...people.pickable, people.faucet]) {
        try {
          const info = await signer.loadKey(
            fundedKeyRef(network.chainId, network.schemes, index),
          );
          labels.set(info.address, index);
        } catch {
          // A key that does not load leaves its address unnamed.
        }
      }
      if (live) setFundedLabels(labels);
    })();
    return () => {
      live = false;
    };
  }, [signer, network, people]);
  const labelOf = useCallback(
    (address: string, fallback?: string) =>
      fundedLabels.has(address) ? "Account " + fundedLabels.get(address)
        : ownAccounts.find((a) => a.address === address)?.label ?? fallback ?? shortAddress(address),
    [fundedLabels, ownAccounts],
  );
  // Depends on the chain alone: a change of the unsafe schemes must not read storage again.
  const storeKey = useCallback(
    (name: string) =>
      network === undefined ? undefined : networkKey(network.chainId, network.genesisHash, name),
    [network?.chainId, network?.genesisHash],
  );

  // The signer worker lives as long as the page.
  useEffect(() => {
    const client = new SignerClient();
    setSigner(client);
    client.blockGasLimit().then(setBlockGasLimit, () => setBlockGasLimit(undefined));
    client.maxTxGas().then(setMaxTxGas, () => setMaxTxGas(undefined));
    return () => client.terminate();
  }, []);

  // The clock behind "38 s ago".
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1_000);
    return () => clearInterval(timer);
  }, []);

  // What the wallet kept for this network, once it knows the network.
  useEffect(() => {
    const choiceKey = storeKey("choice");
    if (choiceKey === undefined) {
      return;
    }
    setOwnAccounts(loadJson<OwnAccount[]>(storeKey("own-accounts") ?? "", []));
    setReplacementKeys(loadJson<ReplacementKey[]>(storeKey("replacement-keys") ?? "", []));
    // A choice made while the network was still being read wins over the stored one.
    setChoice((previous) => previous ?? loadJson<AccountChoice | undefined>(choiceKey, undefined));
    setWatched(loadJson<WatchedEntry[]>(storeKey("watched") ?? "", []));
    setSent(loadJson<SentTransaction[]>(storeKey("sent") ?? "", []));
    setTracked(loadJson<Record<string, Tracked>>(storeKey("tracked") ?? "", {}));
    setLoaded(true);
  }, [storeKey]);

  // Each value is written when it changes, not with the others. The two that may have no other
  // copy, the accounts made here and the sent log, are merged with what storage holds, so a tab
  // that loaded before another tab added to them never erases what it added.
  const persist = useCallback(
    (name: string, value: unknown) => {
      const key = storeKey(name);
      if (loaded && key !== undefined && value !== undefined) saveJson(key, value);
    },
    [loaded, storeKey],
  );
  useEffect(() => persist("choice", choice), [persist, choice]);
  useEffect(() => persist("watched", watched), [persist, watched]);
  useEffect(() => persist("tracked", tracked), [persist, tracked]);
  useEffect(() => {
    const key = storeKey("own-accounts") ?? "";
    persist("own-accounts", mergeOwnAccounts(loadJson<OwnAccount[]>(key, []), ownAccounts));
  }, [persist, storeKey, ownAccounts]);
  useEffect(() => {
    const key = storeKey("replacement-keys") ?? "";
    persist("replacement-keys", mergeReplacementKeys(loadJson<ReplacementKey[]>(key, []), replacementKeys));
  }, [persist, storeKey, replacementKeys]);
  // A replacement key is written to storage at once, not on the next render, since the change that
  // installs it (a recovery, a key rotation or one that adds keys) is submitted right after. Dropping
  // one marks it refused, in storage too, since the write above, here or in another tab, merges what
  // storage holds back in.
  const keepReplacementKey = useCallback(
    (key: ReplacementKey) => {
      const name = storeKey("replacement-keys");
      if (name !== undefined) saveJson(name, mergeReplacementKeys(loadJson<ReplacementKey[]>(name, []), [key]));
      setReplacementKeys((previous) => mergeReplacementKeys(previous, [key]));
    },
    [storeKey],
  );
  const dropReplacementKey = useCallback(
    (key: ReplacementKey) => {
      const refused = [{ ...key, refused: true as const }];
      const name = storeKey("replacement-keys");
      if (name !== undefined) saveJson(name, mergeReplacementKeys(loadJson<ReplacementKey[]>(name, []), refused));
      setReplacementKeys((previous) => mergeReplacementKeys(previous, refused));
    },
    [storeKey],
  );
  useEffect(() => {
    const key = storeKey("sent") ?? "";
    persist("sent", mergeSentLogs(loadJson<SentTransaction[]>(key, []), sent));
  }, [persist, storeKey, sent]);

  // The account the wallet acts as, with its key loaded in the worker.
  useEffect(() => {
    if (signer === undefined || network === undefined || choice === undefined) {
      setActive(undefined);
      return;
    }
    let cancelled = false;
    void (async () => {
      try {
        let next: LoadedAccount;
        if (choice.kind === "own") {
          const own = ownAccounts.find((account) => account.address === choice.address);
          if (own === undefined) return;
          const key = { kind: "seed", scheme: own.scheme, seed: own.seed } as const;
          const info = await signer.loadKey(key);
          // The wallet never acts under an address its key does not give, nor goes on as the
          // account it acted as before this one was chosen.
          if (info.address !== own.address) {
            if (!cancelled) setActive(undefined);
            return;
          }
          next = { label: own.label, badge: accountBadge(ownAccounts.indexOf(own)), address: own.address, scheme: info.scheme, key, ownerKeys: [key], keySlot: info.keySlot };
        } else {
          // Keep a previously selected shared account active until the user switches away.
          // Drop invalid choices, including the faucet, so the next load cannot reopen them.
          if (!people?.pickable.includes(choice.index)) {
            const choiceKey = storeKey("choice");
            if (choiceKey !== undefined) removeStored(choiceKey);
            if (!cancelled) setChoice(undefined);
            return;
          }
          const keyOf = (index: number) =>
            fundedKeyRef(network.chainId, network.schemes, index);
          const key = keyOf(choice.index);
          const info = await signer.loadKey(key);
          next = { label: `Account ${choice.index}`, badge: String(choice.index), address: info.address, scheme: info.scheme, key, ownerKeys: [key], keySlot: info.keySlot };
          if (info.setup) next.setup = info.setup;
        }
        // After a change in force that gave the account keys made in this browser, by a recovery,
        // a key rotation or added keys, each of those the account's policy names signs for it
        // beside the key its address comes from, while the policy still names that one; until
        // then, and when none of these keys signs, that key alone does.
        const policy = replacedPolicies.get(next.address);
        const candidates = usableReplacementKeys(replacementKeys).filter((each) => each.address === next.address);
        if (policy !== undefined && candidates.length > 0) {
          const loadedKeys = [{ key: next.key, info: await signer.loadKey(next.key) }];
          for (const each of [...candidates].reverse()) {
            const seedKey = { kind: "seed", scheme: each.scheme, seed: each.seed } as const;
            loadedKeys.push({ key: seedKey, info: await signer.loadKey(seedKey) });
          }
          const signingKeys = loadedKeys.filter(({ info }) =>
            signsFor(network, next.address, policy, { ...info, keyHash: info.address }));
          const [first] = signingKeys;
          if (first !== undefined) {
            // The account's own key signs first; a replacement may be of another scheme than it.
            next = first.key === next.key
              ? { ...next, ownerKeys: signingKeys.map(({ key }) => key) }
              : {
                  ...next, key: first.key, keySlot: first.info.keySlot, scheme: first.info.scheme, sender: next.address,
                  ownerKeys: signingKeys.map(({ key }) => key),
                };
          }
        }
        if (!cancelled) {
          setActive(next);
          // The signer works again: an earlier failure no longer holds.
          setAppError(undefined);
        }
      } catch (error) {
        if (!cancelled) setAppError(`The signer failed: ${errorText(error)}`);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [signer, network, choice, ownAccounts, people, storeKey, replacementKeys, replacedPolicies]);

  // Follow a rewound head for height navigation. Exact hash results stay separate from the canonical cache.
  const aboveHead = selectedHeight !== undefined && head !== undefined && selectedHeight > head.height;
  const selection = aboveHead ? undefined : selectedHeight;
  useEffect(() => {
    if (aboveHead && typeof pickedBlock === "number" && !lookup) setPickedBlock(undefined);
  }, [aboveHead, pickedBlock, lookup]);

  // The active account's activity, and the received changes whose senders the wallet looks for:
  // the newest `RECEIVED_LOOKUPS` of the ones Activity shows as received.
  const myChanges = active === undefined ? undefined : tracked[active.address]?.changes;
  const activity = useMemo(
    () => (active === undefined ? [] : activityOf(active.address, sent, myChanges ?? [])),
    [active, sent, myChanges],
  );
  const lookedUpChanges = useMemo(
    () =>
      activity
        .flatMap((item) => (item.kind === "received" ? [item.change] : []))
        .slice(0, RECEIVED_LOOKUPS),
    [activity],
  );

  // The transactions Activity already shows as the active account's own rows: what it sent, and
  // its mints. A transfer into it from another account of this browser is still received.
  const ownRows = useMemo(() => (active === undefined ? new Set<string>() : ownRowHashes(sent, active.address)), [sent, active]);

  // The transactions whose delayed transfers the looked-up changes' blocks released, as far as
  // the wallet holds those blocks, newest change first: the first `RELEASED_LOOKUPS` are
  // followed, and the rest given up. Each list keeps its identity while its contents do, so a
  // read that stores no new block starts no other read.
  const releasedRef = useRef<{ followed: string[]; skipped: string[] }>({ followed: [], skipped: [] });
  const released = useMemo(() => {
    const hashes =
      active === undefined
        ? []
        : [
            ...new Set(
              lookedUpChanges.flatMap((change) => {
                const blocks = changeHeights(change).map((height) => held.get(height));
                return releasedHashes(blocks, ownRows);
              }),
            ),
          ];
    const previous = releasedRef.current;
    const next = {
      followed: sameItems(previous.followed, hashes.slice(0, RELEASED_LOOKUPS)),
      skipped: sameItems(previous.skipped, hashes.slice(RELEASED_LOOKUPS)),
    };
    if (next.followed !== previous.followed || next.skipped !== previous.skipped) releasedRef.current = next;
    return releasedRef.current;
  }, [active, lookedUpChanges, held, ownRows]);
  const releasedInLookups = released.followed;
  // The origins the lookup reads: a release past the ones followed is given up, unless its
  // height was read while it was followed, which it keeps.
  const lookupOrigins = useMemo(() => {
    const unresolved = released.skipped.filter((hash) => !releaseOrigins.has(hash));
    return unresolved.length === 0
      ? releaseOrigins
      : new Map([...releaseOrigins, ...unresolved.map((hash) => [hash, null] as const)]);
  }, [releaseOrigins, released]);

  // The blocks Activity and the chain panel ask for beyond the window: the ones a received
  // change holds, and the ones that include what they released, to name who sent it, and the
  // block the panel shows. The list keeps its identity while its heights do.
  const wantedRef = useRef<number[]>([]);
  const wantedHeights = useMemo(() => {
    const heights = new Set<number>();
    lookedUpChanges.forEach((change) => changeHeights(change).forEach((height) => heights.add(height)));
    // Every height read stays wanted while its release is in the looked-up changes, followed or
    // not: at most the RELEASED_LOOKUPS asked for at each head.
    for (const hash of [...released.followed, ...released.skipped]) {
      const origin = releaseOrigins.get(hash);
      if (origin) heights.add(origin.height);
    }
    // The panel's block, and its parent for the time between them.
    if (selection !== undefined) {
      heights.add(selection);
      if (selection > 0) heights.add(selection - 1);
    }
    wantedRef.current = sameItems(wantedRef.current, [...heights].sort((first, second) => first - second));
    return wantedRef.current;
  }, [lookedUpChanges, released, releaseOrigins, selection]);

  // The heights of the transactions released in the looked-up changes, asked for the ones
  // followed; the ones no longer released there, followed or not, are dropped. Each is asked for at most once per head: one whose read failed
  // leaves its sender "reading" and is asked again at the next head, not in a loop. One the node
  // gives another status than included is given up. A read that ends runs the effect again, for
  // a hash that appeared while it ran.
  const resolvingOrigins = useRef(false);
  const askedOrigins = useRef(new Map<string, number>());
  const headHeight = head?.height;
  useEffect(() => {
    if (headHeight === undefined || resolvingOrigins.current) return;
    const wanted = new Set([...released.followed, ...released.skipped]);
    for (const hash of askedOrigins.current.keys()) if (!wanted.has(hash)) askedOrigins.current.delete(hash);
    const missing = releasedInLookups.filter(
      (hash) => !releaseOrigins.has(hash) && askedOrigins.current.get(hash) !== headHeight,
    );
    if (missing.length === 0) return;
    for (const hash of missing) askedOrigins.current.set(hash, headHeight);
    resolvingOrigins.current = true;
    void api
      .paymentOrigins(missing)
      .then((found) => {
        setReleaseOrigins((before) => {
          const kept = [...before].filter(([hash]) => wanted.has(hash));
          // Nothing new and nothing dropped: the same map, so the effect does not run again.
          if (found.size === 0 && kept.length === before.size) return before;
          return new Map([...kept, ...found]);
        });
      })
      .catch(() => undefined)
      .finally(() => {
        resolvingOrigins.current = false;
        setOriginReadsDone((count) => count + 1);
      });
  }, [api, released, releasedInLookups, releaseOrigins, headHeight, originReadsDone]);

  // The poll reads the latest state through a ref, so the interval never sees stale values.
  const latest = useRef({ network, active, watched, sent, wantedHeights, tracked });
  latest.current = { network, active, watched, sent, wantedHeights, tracked };

  // A fork can undo a release even if the original inclusion survives. Include open sends
  // too, since an earlier poll can still return a final receipt while the blocks are read.
  const rechecks = useRef(new Set<string>());
  const requestRead = useRef<() => void>(() => {});
  const rewindBalances = useCallback((
    anchor?: Pick<Head, "height" | "hash">,
    beforeRollback?: Record<string, Tracked>,
  ) => {
    // A receipt may need a full recheck even when an earlier balance can still be
    // matched by hash to the rollback head or one of its linked ancestors.
    const shared = linkedHashes(heldNow.current, anchor);
    const head = polledHead.current;
    // An extension can confirm a newer account read, but only the rollback head
    // and its ancestors can supply the balance from before the fork.
    const linkedHead = anchor && head && linkedHashes(heldNow.current, head).get(anchor.height) === anchor.hash
      ? head.hash
      : undefined;
    const seenAt = Date.now();
    const unresolved = unresolvedReleases(latest.current.sent, rechecks.current);
    setTracked((previous) => {
      const next = { ...previous };
      for (const [address, tracked] of Object.entries(previous)) {
        const prior = beforeRollback?.[address] ?? tracked;
        const baseline = rewindBalance(prior, shared, head?.height ?? 0);
        // An account read can finish while its block is in flight. Recompute the
        // change from its verified balance, never from a delta across the two branches.
        const read = tracked.account;
        const balance = prior !== tracked && read && !unresolved.has(address) &&
          (shared.get(read.headHeight) === read.headHash || linkedHead === read.headHash)
          ? withSnapshot(baseline, snapshotOf(read), seenAt)
          : baseline;
        next[address] = { ...balance, account: tracked.account };
      }
      return next;
    });
  }, []);

  const recheckFrom = useCallback((
    height: number,
    anchor?: Pick<Head, "height" | "hash">,
    beforeRollback?: Record<string, Tracked>,
  ) => {
    const pending = new Set(rechecks.current);
    for (const entry of latest.current.sent) {
      const { status } = entry;
      if (isOpen(entry) || (status?.kind === "included" && (status.delayed?.blockHeight ?? status.height) >= height)) {
        pending.add(entry.hash);
      }
    }
    rechecks.current = pending;
    rewindBalances(anchor, beforeRollback);
    // Block reads can finish during or after the poll. Wake the serial reader in either case.
    requestRead.current();
  }, [rewindBalances]);

  // Block reads run one at a time, so no answer applies over a newer one: a read asked for while
  // one runs runs again after it, from the state as it is then. `heldNow` is the held blocks as
  // the last read or rollback left them, ahead of the next render.
  const readingBlocks = useRef<Promise<void> | undefined>(undefined);
  const blocksAgain = useRef(false);
  const heldNow = useRef(held);
  // Polls can run again before React commits the previous head.
  const polledHead = useRef(head);

  // The window's missing or unlinked blocks and the wanted ones, with their bodies; the rest of
  // what the wallet holds is dropped. A failed read leaves them missing, the next tick reads them
  // again, and it never fails the poll: `blockError` shows it.
  const readBlocksOnce = useCallback(
    async (currentHead: Head) => {
      const blocks = heldNow.current;
      const wanted = latest.current.wantedHeights;
      const heights = new Set(heightsToRead(blocks, currentHead));
      for (const height of wanted) {
        if (height <= currentHead.height && !blocks.has(height)) heights.add(height);
      }
      if (heights.size === 0) {
        // Nothing to read: an error from a read of a height no longer wanted no longer holds.
        setBlockError(undefined);
        return;
      }
      const asked = [...heights];
      try {
        const reads = await api.blocks(asked, true);
        const read = reads.blocks;
        // The heights wanted now, not when this read began: a block picked meanwhile is kept.
        const wantedNow = new Set(latest.current.wantedHeights);
        // And the window around the head now: a poll may have moved it during the read.
        const headNow = polledHead.current ?? currentHead;
        const previous = heldNow.current;
        // After a reorganization, a block kept outside the window may be the old branch's, and
        // nothing links it to the chain: drop those, and the next read takes them again. With one
        // read at a time, a block this read replaces is one an earlier, older read stored.
        const fork = replacedFrom(previous, read);
        const reorganized = fork !== undefined;
        const next = withBlocks(
          previous,
          read,
          (height) =>
            inWindow(height, headNow.height) || (wantedNow.has(height) && (!reorganized || read.has(height))),
        );
        heldNow.current = next;
        // The same read may also have supplied previously missing ancestors.
        if (reorganized) {
          const block = read.get(fork);
          recheckFrom(fork, fork > 0 && block ? { height: fork - 1, hash: block.parentHash } : undefined);
        } else if (read.size > 0) {
          // Filling an absent block replaces no held block, but can link a prior rollback.
          const linked = linkedHashes(next, headNow);
          const seenAt = Date.now();
          setTracked((previous) => {
            let updated = previous;
            for (const [address, item] of Object.entries(previous)) {
              const restored = recoverBalance(item, linked, seenAt);
              if (restored === item) continue;
              if (updated === previous) updated = { ...previous };
              updated[address] = { ...restored, account: item.account };
            }
            return updated;
          });
        }
        setHeld(next);
        setUnavailable((before) => {
          const after = new Set([...before].filter((height) => !next.has(height)));
          // Only a height the node answered it has no block at, and that the wallet does not
          // hold: a failed read says nothing of the block, and is read again.
          for (const height of reads.missing) if (!next.has(height)) after.add(height);
          return after;
        });
        setBlockError(reads.problem === undefined ? undefined : `Cannot read ${reads.problem}`);
        // Blocks dropped as stale and still wanted are read at once, not at the next tick.
        // An advancing head can reveal a different parent. Read it now to locate the fork.
        if (reorganized || heightsToRead(next, headNow).some((height) => next.has(height) && !heights.has(height))) {
          blocksAgain.current = true;
        }
      } catch (error) {
        setBlockError(`Cannot read blocks: ${errorText(error)}`);
      }
    },
    [api, recheckFrom],
  );

  const refreshBlocks = useCallback(
    (currentHead: Head) => {
      if (readingBlocks.current) {
        blocksAgain.current = true;
        // A rollback must check the held chain after the in-flight read, too.
        return readingBlocks.current;
      }
      const readRounds = async () => {
        let headToRead = currentHead;
        // At most a few rounds here; a chain that keeps changing under the reads waits for the
        // next poll rather than holding this one up.
        for (let round = 0; round < MAX_BLOCK_READ_ROUNDS; round++) {
          blocksAgain.current = false;
          await readBlocksOnce(headToRead);
          headToRead = polledHead.current ?? headToRead;
          if (!blocksAgain.current) break;
        }
      };
      readingBlocks.current = readRounds().finally(() => {
        readingBlocks.current = undefined;
      });
      return readingBlocks.current;
    },
    [readBlocksOnce],
  );

  // A block newly wanted, such as one picked in the chain panel, is read at once, not at the
  // next tick.
  useEffect(() => {
    const current = polledHead.current;
    if (current !== undefined) void refreshBlocks(current);
  }, [wantedHeights, refreshBlocks]);

  const refreshAccounts = useCallback(
    async () => {
      const { active: current, watched: watchList, sent: log } = latest.current;
      const addresses = [...new Set([current?.address, ...watchList.map((entry) => entry.address)])].filter(
        (address): address is string => address !== undefined,
      );
      const pending = rechecks.current;
      const hashes = log.filter((entry) => isOpen(entry) || pending.has(entry.hash)).map((entry) => entry.hash);
      const [accounts, statuses] = await Promise.all([
        addresses.length > 0
          ? api.accounts(addresses, undefined, current?.address)
          : Promise.resolve(new Map<string, AccountState | Error>()),
        hashes.length > 0 ? api.statuses(hashes) : Promise.resolve(new Map<string, TxStatus>()),
      ]);
      const seenAt = Date.now();
      // A fork detected during this read already queued a fresh read against the new branch.
      if (pending !== rechecks.current) return;
      // A stale release would be added back as income. Refresh the displayed balance,
      // but defer its change until the receipt has also been checked on the new chain.
      const unresolved = unresolvedReleases(log, pending, statuses);
      setTracked((previous) => {
        const next = { ...previous };
        for (const [address, state] of accounts) {
          if (state instanceof Error) continue;
          const prior = next[address];
          if (prior && unresolved.has(address)) {
            next[address] = { ...prior, account: state };
            continue;
          }
          next[address] = { ...withSnapshot(prior, snapshotOf(state), seenAt), account: state };
        }
        return next;
      });
      // Keep failed reads for the next tick. Only a new fork replaces the set.
      for (const hash of pending) {
        if (statuses.has(hash) || !hashes.includes(hash)) pending.delete(hash);
      }
      if (statuses.size > 0) {
        setSent((previous) => withStatuses(previous, statuses));
      }
    },
    [api],
  );

  // Every read behind the tracked balances and statuses goes through the poll, one at a time, so
  // those reads never overlap and the last one applied is the newest. (The sheets read the node
  // for their own forms; they write none of this state.) The accounts and the network are read
  // again until both reads succeed at the current head, not only when the head moves. A changed
  // account, watch entry or fork requests an immediate read. `readRequestsServed` counts the
  // requests a read covered.
  const polling = useRef(false);
  const refreshedHead = useRef<string | undefined>(undefined);
  const readRequests = useRef(0);
  const readRequestsServed = useRef(0);
  const poll = useCallback(async () => {
    if (polling.current) return;
    polling.current = true;
    try {
      let readAgain = true;
      while (readAgain) {
        readAgain = false;
        const nextHead = await api.head();
        const before = polledHead.current;
        const changed = nextHead.hash !== before?.hash;
        const rollback = changed && before !== undefined && nextHead.height <= before.height;
        const heldHead = heldNow.current.get(nextHead.height);
        if (rollback) {
          // Returning to a cached block replaces no held block. Only skip it if it
          // links to the previous head. An unread branch may have replaced it in between.
          if (heldHead?.hash === nextHead.hash) {
            const shared = chainWindow(heldNow.current, before).includes(heldHead);
            recheckFrom(shared ? nextHead.height + 1 : 0, nextHead);
          }
          if (nextHead.height < before.height) {
            // A return to these heights must read new blocks, even when the shorter
            // window is complete and readBlocksOnce has nothing to fetch.
            const kept = new Map([...heldNow.current].filter(([height]) => height <= nextHead.height));
            heldNow.current = kept;
            setHeld(kept);
          }
        }
        if (changed) {
          polledHead.current = nextHead;
          setHead(nextHead);
        }
        // Balances and Send do not wait on block reads. If the rollback head was missing,
        // match its newly read chain against observations from before this poll.
        const checks = rechecks.current;
        const prior = latest.current.tracked;
        void refreshBlocks(nextHead).then(() => {
          if (!rollback) return;
          // The new branch may have grown while we read its rollback head.
          const anchor = heldNow.current.get(nextHead.height)?.hash === nextHead.hash ? nextHead : undefined;
          if (checks === rechecks.current && heldHead?.hash !== nextHead.hash) {
            recheckFrom(0, anchor, prior);
          } else if (anchor) {
            // A fork detected during the read already queued receipt checks. Revisit
            // only balances, since a later round may have filled a gap in the chain.
            rewindBalances(anchor, prior);
          }
        });
        const requests = readRequests.current;
        const isUnreadHead = nextHead.hash !== refreshedHead.current;
        if (isUnreadHead || requests !== readRequestsServed.current || rechecks.current.size > 0) {
          await refreshAccounts();
          if (isUnreadHead) {
            // Only the unsafe schemes can change. A new object would load every key again.
            const nextNetwork = await api.network();
            if (latest.current.network?.unsafeSchemes.join() !== nextNetwork.unsafeSchemes.join()) setNetwork(nextNetwork);
          }
          refreshedHead.current = nextHead.hash;
          readRequestsServed.current = requests;
          // An ask made during this read is served now, not at the next tick.
          readAgain = readRequests.current !== requests;
        }
      }
      setNodeError(undefined);
    } catch (error) {
      setNodeError(`Cannot read the node: ${errorText(error)}`);
    } finally {
      polling.current = false;
    }
  }, [api, refreshAccounts, refreshBlocks, recheckFrom, rewindBalances]);

  useEffect(() => {
    requestRead.current = () => {
      readRequests.current += 1;
      void poll();
    };
    void poll();
    const timer = setInterval(() => void poll(), POLL_MS);
    return () => {
      requestRead.current = () => {};
      clearInterval(timer);
    };
  }, [poll]);

  const faucetPayout = useFaucetPayout({
    faucet, address: active?.address, blockIntervalSeconds: network?.blockIntervalSeconds, sent, setSent,
  });
  const hasUnreadPayout = sent.some((entry) => entry.payout === "current" && entry.status === undefined);

  // A new account, a watch entry added or moved to another address, or the transaction of a payout
  // is read at once, not at the next block. Through the poll, so its errors show like any other
  // read's, and a failed read is tried again next tick.
  const watchedAddresses = watched.map((entry) => entry.address).join(",");
  useEffect(() => {
    requestRead.current();
  }, [active?.address, watchedAddresses, hasUnreadPayout]);

  const myTracked = active === undefined ? undefined : tracked[active.address];
  const myAccount = myTracked?.account;
  const balanceText = myAccount === undefined ? "…" : formatStrkValue(myAccount.balance);
  const [blockNotice, setBlockNotice] = useState<string>();
  const positions = useRef({ Wallet: 0, Explorer: 0 });
  useLayoutEffect(() => {
    const remember = () => { positions.current[view] = window.scrollY; };
    if (window.scrollY !== positions.current[view]) window.scrollTo({ top: positions.current[view] });
    window.addEventListener("scroll", remember);
    return () => window.removeEventListener("scroll", remember);
  }, [view]);

  useEffect(() => {
    function navigate() {
      const target = explorerTarget(location.hash);
      setView(target || location.hash === "#explorer" ? "Explorer" : "Wallet");
      if (!target) return;
      positions.current.Explorer = 0;
      setLookup(target);
      setExplorerMode(target.kind);
      setBlockNotice(undefined);
      if (target.kind === "Block") {
        setPickedBlock(target.height);
        if (target.blockHash) setBlockNotice("Looking up block…");
      }
      if (window.scrollY) window.scrollTo({ top: 0 });
    }
    const restoration = history.scrollRestoration;
    history.scrollRestoration = "manual";
    navigate();
    window.addEventListener("hashchange", navigate);
    return () => {
      window.removeEventListener("hashchange", navigate);
      history.scrollRestoration = restoration;
    };
  }, []);

  function showView(next: "Wallet" | "Explorer") {
    if (next === view) return;
    history.pushState(null, "", next === "Explorer" ? "#explorer" : location.pathname + location.search);
    setView(next);
  }

  // A hash may name a block outside the current chain. Never substitute a height lookup.
  useEffect(() => {
    if (lookup?.kind !== "Block" || !lookup.blockHash) return;
    let live = true;
    api.blockByHash(lookup.blockHash).then((block) => {
      if (!live) return;
      if (block) setPickedBlock(block);
      setBlockNotice(block ? undefined : "No block found for this hash.");
    }).catch((error) => {
      if (live) setBlockNotice(errorText(error));
    });
    return () => { live = false; };
  }, [api, lookup]);

  function changeExplorer(mode: ExplorerMode) {
    if (explorerTarget(location.hash)) {
      history.replaceState(history.state, "", "#explorer");
    }
    setLookup(undefined);
    setBlockNotice(undefined);
    setExplorerMode(mode);
  }

  const address = myAccount?.policyState.inForce.guardian;
  const current = active && address ? {
    ...active, guardian: { address, label: labelOf(address), keys: [] },
  } : active;
  const guardians = useMemo(() => network && signer
    ? guardianWallet(api, signer, network, fundedLabels, ownAccounts, replacementKeys)
    : undefined, [api, signer, network, fundedLabels, ownAccounts, replacementKeys]);
  const myWatchtower = myAccount?.policyState.inForce.thresholdAsWatcher != null;
  const submitted = sent.find(
    (entry) => entry.kind !== "mint" && entry.from === active?.address && isOpen(entry) && entry.status?.kind !== "included" &&
      (myAccount === undefined || entry.nonce === myAccount.nonce),
  );
  const waiting = !checksOff && submitted !== undefined && holdsNonce(submitted);

  async function createAccount() {
    if (!loaded || !signer || !network || creatingAccount) return;
    setCreatingAccount(true);
    try {
      const seed = randomSeedHex(await signer.seedLength(newKeyScheme));
      const info = await signer.loadKey({ kind: "seed", scheme: newKeyScheme, seed });
      // The label is given in the update below, from the list as it is then.
      const account: Omit<OwnAccount, "label"> = {
        scheme: newKeyScheme,
        seed,
        address: info.address,
        createdAt: Date.now(),
      };
      setOwnAccounts((previous) => {
        const latest = browserAccounts(previous);
        const label = nextOwnLabel(latest);
        return [...latest, { ...account, label }];
      });
      setChoice({ kind: "own", address: account.address });
      setAppError(undefined);
    } catch (error) {
      setAppError(`Could not make an account: ${errorText(error)}`);
    } finally {
      setCreatingAccount(false);
    }
  }

  // The accounts and keys this browser holds: those of storage with `held`, this tab's, as the
  // writes above merge them, so what another tab stored since this one loaded is in them too.
  const browserAccounts = (held: OwnAccount[]) =>
    mergeOwnAccounts(loadJson<OwnAccount[]>(storeKey("own-accounts") ?? "", []), held);
  const browserKeys = (held: ReplacementKey[]) =>
    mergeReplacementKeys(loadJson<ReplacementKey[]>(storeKey("replacement-keys") ?? "", []), held);

  /** Downloads the accounts this browser holds for the network as a JSON file. */
  function exportCast() {
    const text = castJson({ ownAccounts: browserAccounts(ownAccounts), watched, replacementKeys: browserKeys(replacementKeys) });
    const link = document.createElement("a");
    link.href = URL.createObjectURL(new Blob([text], { type: "application/json" }));
    link.download = "demo-wallet-accounts.json";
    link.click();
    URL.revokeObjectURL(link.href);
  }

  /**
   * Adds the accounts of an exported file to those this browser holds. The file is refused whole
   * if an account's seed does not give its address, since the wallet would never act as it, or if
   * a replacement key's seed does not load, since the account it signs for could then never load.
   * What the browser holds wins over the file: a key or an account of the same seed keeps its entry.
   */
  async function importCast(file: File) {
    // Before storage is read, the lists are empty, and its read would replace what this adds.
    if (signer === undefined || !loaded) return setCastNote("The wallet is not ready yet.");
    if (file.size > MAX_CAST_BYTES) return setCastNote(`Not imported: the file is over ${MAX_CAST_BYTES} bytes.`);
    try {
      const cast = parseCast(await file.text());
      for (const account of cast.ownAccounts) {
        const info = await signer.loadKey({ kind: "seed", scheme: account.scheme, seed: account.seed });
        if (info.address !== account.address) {
          return setCastNote(`Not imported: the seed of ${account.label} gives another address than its own.`);
        }
      }
      for (const key of cast.replacementKeys) {
        await signer.loadKey({ kind: "seed", scheme: key.scheme, seed: key.seed });
      }
      // Merged into what the browser holds, not this tab alone, so an entry another tab stored
      // keeps its place over the file's, and a label it took is not taken again.
      setOwnAccounts((previous) => withImportedAccounts(browserAccounts(previous), cast.ownAccounts));
      setWatched((previous) => cast.watched.reduce(withWatched, previous));
      setReplacementKeys((previous) => withImportedKeys(browserKeys(previous), cast.replacementKeys));
      // Counted on the lists as this render holds them: what the updates above add to them.
      const heldAccounts = browserAccounts(ownAccounts);
      const heldKeys = browserKeys(replacementKeys);
      const accountsAdded = withImportedAccounts(heldAccounts, cast.ownAccounts).length - heldAccounts.length;
      const watchedAdded = cast.watched.reduce(withWatched, watched).length - watched.length;
      const keysAdded = withImportedKeys(heldKeys, cast.replacementKeys).length - heldKeys.length;
      setCastNote(`Added ${accountsAdded} accounts, ${watchedAdded} watched and ${keysAdded} replacement keys.`);
    } catch (error) {
      setCastNote(`Not imported: ${errorText(error)}`);
    }
  }

  async function resolveAccount(input: string): Promise<WatchedEntry> {
    // Until the network is read, a number may name an account: below, the person is told to try again.
    const parsed = parseRecipient(input, network === undefined || people !== undefined);
    if (parsed.kind === "invalid") throw new Error(parsed.reason);
    if (parsed.kind === "address") return { address: parsed.address, index: undefined };
    if (signer === undefined || network === undefined) throw new Error("The signer is not ready yet.");
    try {
      const key = await signer.loadKey(fundedKeyRef(network.chainId, network.schemes, parsed.index));
      return { address: key.address, index: parsed.index };
    } catch (error) {
      throw new Error(`Could not derive account ${parsed.index}: ${errorText(error)}`);
    }
  }

  async function addWatch(input: string): Promise<string | undefined> {
    try {
      if (!loaded) return "Wait for the wallet to finish loading.";
      const text = input.trim();
      if (text.includes("…") || text.includes("...")) return "Copy the full address using the copy button beside it.";
      const entry = await resolveAccount(text.replace(/^(?:0x)?([0-9a-f]{64})$/i, "0x$1"));
      if (withWatched(watched, entry) === watched) return "Already watching this account.";
      setWatched((previous) => withWatched(previous, entry));
      return undefined;
    } catch (error) {
      return errorText(error);
    }
  }

  const ready = signer !== undefined && network !== undefined && head !== undefined;
  const windowBlocks = useMemo(() => (head === undefined ? [] : chainWindow(held, head)), [held, head]);
  const summary = useMemo(() => summarize(windowBlocks, blockGasLimit), [windowBlocks, blockGasLimit]);
  const health = headHealth(head?.timestamp, now, network?.blockIntervalSeconds, nodeError === undefined);
  const myHashes = useMemo(() => new Set(sent.map((entry) => entry.hash)), [sent]);
  const lookedUp = useMemo(
    () => new Set(lookedUpChanges.map((change) => `${change.height}:${change.seenAt}`)),
    [lookedUpChanges],
  );
  const incoming = (change: BalanceChange): IncomingLookup => {
    if (active === undefined || !lookedUp.has(`${change.height}:${change.seenAt}`)) return "too old";
    // Until the first head read, a change the wallet will look up is still being read.
    if (head === undefined) return "reading";
    return lookupIncoming(change, held, head.height, unavailable, active.address, ownRows, lookupOrigins);
  };
  const lastChange = myTracked?.changes[0];

  return (
    <>
      <header className="topbar">
        <div className="topbar-inner">
          <div className="brand">
            <svg className="brand-mark" width="24" height="24" viewBox="0 0 32 32" aria-hidden="true">
              <path fill="currentColor" fillRule="evenodd" d="M1 1h14v14H1ZM17 1h14v14H17ZM1 17h14v14H1ZM17 17h14v14H17ZM9 9h14v14H9Z" />
            </svg>
            <span className="brand-name">Demo wallet</span>
            <span className="brand-short">PQ</span>
            <span className="network-label">{NETWORK_LABEL}</span>
          </div>
          <nav className="wallet-nav" aria-label="Main">
            {(["Wallet", "Explorer"] as const).map((name) => (
              <button key={name} aria-pressed={view === name} onClick={() => showView(name)}>{name}</button>
            ))}
          </nav>
          <StatusStrip
            avgIntervalSecs={summary.avgIntervalSecs}
            health={health}
            chainId={network?.chainId}
            head={head}
            now={now}
            onLatest={() => {
              positions.current.Explorer = 0;
              if (view === "Explorer" && window.scrollY) window.scrollTo({ top: 0 });
              setPickedBlock(undefined);
              changeExplorer("Block");
              showView("Explorer");
            }}
          />
          <button className="checks" role="switch" aria-checked={!checksOff} onClick={() => setChecksOff(!checksOff)}>
            Checks
          </button>
          <ThemeToggle />
        </div>
        {checksOff && (
          <div className="checks-band" role="status">
            <Icon name="alert" size={14} />
            <span>
              Checks off. Faults can be signed and submitted, except in Mint. Reload to reset.
            </span>
            <button className="btn link" onClick={() => setChecksOff(false)}>
              Turn on
            </button>
          </div>
        )}
      </header>

      <main className="page">
        {nodeError !== undefined && <div className="banner">{nodeError}</div>}
        {appError !== undefined && <div className="banner">{appError}</div>}
        {blockError !== undefined && nodeError === undefined && <div className="banner">{blockError}</div>}
        {network !== undefined && !network.txVersions.includes(WALLET_TX_VERSION) && (
          <div className="banner">
            This node does not accept transaction version {WALLET_TX_VERSION}, which this wallet signs.
            The wallet needs an update.
          </div>
        )}

        <Activity mode={view === "Explorer" ? "visible" : "hidden"}>
          <ChainPanel
            linkedTarget={lookup}
            blockNotice={aboveHead && lookup?.kind === "Block" && lookup.height !== undefined
              ? "This block is above the current head."
              : blockNotice}
            mode={explorerMode}
            onMode={changeExplorer}
            resolveAccount={resolveAccount}
            head={head}
            now={now}
            summary={summary}
            window={windowBlocks}
            held={held}
            targetSecs={network?.blockIntervalSeconds}
            blockGasLimit={blockGasLimit}
            selectedHeight={selection}
            onSelect={setPickedBlock}
            exact={typeof pickedBlock === "object" ? pickedBlock : undefined}
            unavailable={unavailable}
            api={api}
            chainId={network?.chainId}
            labelOf={labelOf}
            onClose={() => showView("Wallet")}
            me={active?.address}
            myHashes={myHashes}
          />
        </Activity>
        <div className="wallet-layout" hidden={view !== "Wallet"}>
          <section className="account-panel" aria-label="Account">
            <AccountChooser
              onRename={(address, label) => {
                const latest = browserAccounts(ownAccounts);
                if (accountNameError(latest, label, address)) {
                  setOwnAccounts(latest);
                  return false;
                }
                const renamedAt = Date.now();
                setOwnAccounts(latest.map((account) =>
                  account.address === address ? { ...account, label, renamedAt } : account
                ));
                return true;
              }}
              ownAccounts={ownAccounts}
              choice={choice}
              active={current}
              canCreate={loaded && signer !== undefined && network !== undefined}
              canMint={canMint}
              creatingAccount={creatingAccount}
              schemes={network?.schemes ?? []}
              newKeyScheme={newKeyScheme}
              onNewKeyScheme={setPickedScheme}
              onCreate={() => void createAccount()}
              onChoose={setChoice}
            />
            {active !== undefined && (
              <>
                <div className="balance-block">
                  <div className="balance-heading">
                    Balance
                    {myAccount && <span className="mono">Nonce {myAccount.nonce}</span>}
                  </div>
                  <div className="balance-line">
                    <span className={balanceText.length > 16 ? "balance long" : "balance"}>
                      {balanceText}
                    </span>
                    <span className="units">STRK</span>
                  </div>
                  {myAccount === undefined ? (
                    <span className="label">Reading the account…</span>
                  ) : !myAccount.exists ? (
                    <span className="label">No on-chain record yet.{canMint && " Use Mint to add tokens."}</span>
                  ) : lastChange && (
                    <span className="label">
                      <span className="num">{formatDelta(BigInt(lastChange.delta))}</span>
                      {" in "}<BlockLink height={lastChange.height}>block {lastChange.height.toLocaleString("en-US")}</BlockLink>
                    </span>
                  )}
                </div>
                {myAccount?.policyState.pendingChange !== undefined && (
                  <PendingNote now={now} pending={myAccount.policyState.pendingChange} labelOf={labelOf} />
                )}
                {myWatchtower && myAccount !== undefined && (
                  <AlertNote alert={myAccount.alert} />
                )}
                {myAccount !== undefined && <FollowedAlertsNote account={myAccount} labelOf={labelOf} />}
                {canMint && myAccount?.exists && myAccount.balance === "0" && (
                  <p className="note" style={{ marginTop: 16, marginBottom: 0 }}>
                    Use Mint to add tokens from the faucet.
                  </p>
                )}
                {submitted && (
                  <div className="pending-line" role="status">
                    <Icon name="clock" size={18} />
                    <span>
                      <strong>
                        {submitted.kind === "transfer" ? "Transfer" : submitted.kind === "alert" ? "Alert"
                          : submitted.cancellation ? "Cancellation" : "Policy change"} pending
                      </strong>
                      <span>{submitted.change?.find((line) => line.startsWith("Guardian · "))?.concat(" · ")}
                        {submitted.answer.kind === "unconfirmed" ? "Submission unconfirmed" : "Waiting for inclusion"}</span>
                    </span>
                    <ExplorerLink className="btn link" kind="tx" value={submitted.hash}>
                      View transaction <Icon name="right" size={15} />
                    </ExplorerLink>
                  </div>
                )}
                <div className="actions account-actions">
                  <button className="btn primary" onClick={() => setSheet("send")}
                    disabled={!ready || waiting || myAccount === undefined || (!checksOff && myAccount.balance === "0")}>
                    <Icon name="out" /> Send
                  </button>
                  <button className="btn" onClick={() => setSheet("receive")}>
                    <Icon name="in" />
                    Receive
                  </button>
                  {canMint && (
                    <button
                      className={myAccount?.balance === "0" ? "btn primary" : "btn"}
                      onClick={() => setSheet("mint")}
                      disabled={!ready || myAccount === undefined}
                    >
                      <Icon name="plus" />
                      Mint
                    </button>
                  )}
                  <button
                    className="btn"
                    onClick={() => setSheet("policy")}
                    disabled={!ready || waiting || myAccount === undefined || network === undefined}
                  >
                    <Icon name="shield" /> Policy
                  </button>
                  {current?.guardian !== undefined && (
                    <button
                      className="btn"
                      onClick={() => setSheet("recover")}
                      disabled={!ready || waiting || myAccount === undefined || network === undefined}
                    >
                      Recover
                    </button>
                  )}
                  {(myWatchtower || checksOff) && (
                    <button className="btn" onClick={() => setSheet("alert")} disabled={!ready || waiting || myAccount === undefined}>
                      Alert
                    </button>
                  )}
                </div>
              </>
            )}
          </section>

          {active !== undefined && (
            <ActivityList
              items={activity}
              onCancelAll={ready && !waiting && myAccount ? () => setSheet("cancel") : undefined}
              incompleteThrough={myTracked?.incompleteThrough}
              sender={myAccount}
              headHeight={head?.height}
              now={now}
              incoming={incoming}
              labelOf={labelOf}
              held={held}
            />
          )}
          <aside className="side">
            <section className="watching" aria-labelledby="watching-title">
              <h2 className="visually-hidden" id="watching-title">Watching</h2>
              <details>
                <summary className="side-row">
                  <Icon name="eye" size={17} />
                  Watching
                  <span className="watch-count">{watched.length}</span>
                  <Icon name="down" size={16} />
                </summary>
                <WatchList
                  watched={watched}
                  labelOf={labelOf}
                  tracked={tracked}
                  onAdd={addWatch}
                  onRemove={(address) => setWatched((previous) => previous.filter((entry) => entry.address !== address))}
                />
              </details>
            </section>

            {current && guardians && (
              <button className="side-row" aria-haspopup="dialog" onClick={() => setSheet("approve")}>
                <Icon name="shield" size={17} /> Approve as guardian <Icon name="right" />
              </button>
            )}
            <details className="backup">
              <summary className="side-row">
                <Icon name="key" size={17} /> Account backup <Icon name="down" />
              </summary>
              <div className="footnote">
                <p>Signing happens in this browser. Clearing site data deletes your local keys.</p>
                <p>Exports contain your account seeds. Keep the file private.</p>
                <div className="backup-actions">
                  {/* Until storage is read, the lists are empty and so would the file be. */}
                  <button className="btn" onClick={exportCast} disabled={!loaded}>Export accounts</button>
                  <ImportButton label="Import accounts" busy={!loaded} onFile={importCast} />
                </div>
              </div>
            </details>
            <div role="status" className="footnote">{castNote && <p>{castNote}</p>}</div>
            <p className="footnote dev-only">
              <Icon name="alert" size={15} />
              <span><strong>Devnet only.</strong> Never use this wallet for anything of value.</span>
            </p>
          </aside>
        </div>
      </main>

      <footer className="node-footer" hidden={view !== "Wallet"}>
        <details className="node" onToggle={(event) => {
          if (event.currentTarget.open) event.currentTarget.scrollIntoView?.({ block: "nearest" });
        }}>
          <summary>
            <Icon name="layers" size={14} /> Node
            <span>{NETWORK_LABEL}</span>
            <Icon name="down" size={14} />
          </summary>
          <div className="facts-list">
            <Fact label="Endpoint" value={NODE_API_URL.replace(/^https?:\/\//, "")} />
            <Fact label="Network" value={network === undefined ? "…" : `${network.chainId} · ${NETWORK_LABEL}`} />
            {active === undefined
              ? <Fact label="New account scheme" value={network === undefined ? "…" : newKeyScheme} />
              : <Fact label="Active key scheme" value={active.scheme} />}
            {active?.sender !== undefined && <Fact label="Signing key" value="A replacement, made in this browser" />}
            {active !== undefined && active.ownerKeys.length > 1 && (
              <Fact label="Owner keys" value={`${active.ownerKeys.length} in this browser`} />
            )}
            <Fact
              label="Target block time"
              value={network?.blockIntervalSeconds === undefined ? "–" : `${network.blockIntervalSeconds} s`}
            />
            <div>
              <span className="label">Genesis</span>
              {network?.genesisHash === undefined ? (
                <span className="value">–</span>
              ) : (
                <CopyChip explore="block" value={network.genesisHash} what="genesis hash" />
              )}
            </div>
            <div>
              <span className="label">Node commit</span>
              {network?.nodeCommit === undefined ? (
                <span className="value">not reported</span>
              ) : (
                <CopyChip value={network.nodeCommit} what="node commit" />
              )}
            </div>
          </div>
          {/* Before an account is chosen, the picker beside Create an account sets the same scheme. */}
          {choice !== undefined && network !== undefined && network.schemes.length > 1 && (
            <SchemeSelect id="node-new-scheme" label="Scheme of new accounts" schemes={network.schemes}
              value={newKeyScheme} onChange={setPickedScheme} />
          )}
        </details>
      </footer>

      <InWalletSheet.Provider value>
      {sheet === "approve" && current && guardians && (
        <GuardianApproval key={current.address} wallet={guardians} me={current} labelOf={labelOf}
          onClose={() => setSheet(undefined)} />
      )}
      {sheet === "send" && current !== undefined && myAccount !== undefined && head !== undefined && signer !== undefined && network !== undefined && (
        <SendSheet
          key={current.address}
          guardians={guardians}
          scheme={activeScheme}
          api={api}
          signer={signer}
          chainId={network.chainId}
          feeParams={network.feeParams}
          schemes={network.schemes}

          me={current}
          myAccount={myAccount}
          submission={submitted}
          hasDemoAccounts={people !== undefined}
          checksOff={checksOff}
          onClose={() => setSheet(undefined)}
          onSent={(entry) => setSent((previous) => withSent(previous, entry))}
        />
      )}

      {sheet === "mint" && active !== undefined && faucet !== undefined && (
        <FaucetMintSheet
          faucetPayout={faucetPayout}
          accountLabel={active.label}
          onClose={() => setSheet(undefined)}
        />
      )}

      {sheet === "mint" && faucet === undefined && active !== undefined && signer !== undefined && network !== undefined && people !== undefined && (
        <MintSheet
          api={api}
          signer={signer}
          chainId={network.chainId}
          feeParams={network.feeParams}
          schemes={network.schemes}
          faucetIndex={people.faucet}
          blockIntervalSeconds={network.blockIntervalSeconds}
          me={active}
          onClose={() => setSheet(undefined)}
          onMinted={(entry) => setSent((previous) => withSent(previous, entry))}
        />
      )}

      {(sheet === "policy" || sheet === "cancel") &&
        current !== undefined &&
        myAccount !== undefined &&
        head !== undefined &&
        signer !== undefined &&
        network !== undefined && (
          <PolicySheet
            cancelTransfers={sheet === "cancel"
              ? activity.flatMap((item) => waitingTransfer(item)?.transfers ?? [])
              : undefined}
            guardians={guardians}
            guardianChoices={ownAccounts.map((account) => account.address)}
            watcherChoices={ownAccounts.filter((account) => account.address !== current.address).map((account) => account.address)}

            timestamp={head.timestamp}
            // Another account starts a sheet of its own, so a review never signs as an account it did not show.
            key={current.address}
            api={api}
            signer={signer}
            chainId={network.chainId}
          feeParams={network.feeParams}
            maxTxGas={maxTxGas}
            scheme={activeScheme}
            schemes={network.schemes}
            me={current}
            myAccount={myAccount}
            submission={submitted}
            hasDemoAccounts={people !== undefined}
            checksOff={checksOff}
            labelOf={labelOf}
            onClose={() => setSheet(undefined)}
            onSent={(entry) => setSent((previous) => withSent(previous, entry))}
            onKeepReplacementKey={keepReplacementKey}
            onDropReplacementKey={dropReplacementKey}
          />
        )}

      {sheet === "recover" &&
        current !== undefined &&
        myAccount !== undefined &&
        head !== undefined &&
        signer !== undefined &&
        network !== undefined && (
          <RecoverSheet
            guardians={guardians}
            // Another account starts a sheet of its own, so a review never signs for an account it did not show.
            key={current.address}
            api={api}
            signer={signer}
            chainId={network.chainId}
          feeParams={network.feeParams}
            scheme={activeScheme}
            schemes={network.schemes}
            me={current}
            myAccount={myAccount}
            submission={submitted}
            checksOff={checksOff}
            onClose={() => setSheet(undefined)}
            onSent={(entry) => setSent((previous) => withSent(previous, entry))}
            onKeepReplacementKey={keepReplacementKey}
            onDropReplacementKey={dropReplacementKey}
          />
        )}

      {sheet === "alert" &&
        active !== undefined &&
        myAccount !== undefined &&
        head !== undefined &&
        signer !== undefined &&
        network !== undefined && (
          <AlertSheet
            guardians={guardians}
            timestamp={head.timestamp}
            // Another account starts a sheet of its own, so a review never signs as an account it did not show.
            key={active.address}
            api={api}
            signer={signer}
            chainId={network.chainId}
          feeParams={network.feeParams}
            scheme={activeScheme}
            me={active}
            myAccount={myAccount}
            submission={submitted}
            checksOff={checksOff}
            onClose={() => setSheet(undefined)}
            onSent={(entry) => setSent((previous) => withSent(previous, entry))}
          />
        )}

      {sheet === "receive" && active !== undefined && <ReceiveSheet me={active} onClose={() => setSheet(undefined)} />}
      </InWalletSheet.Provider>
    </>
  );
}

function ThemeToggle() {
  const [theme, setTheme] = useState<Theme>();
  const [deviceDark, setDeviceDark] = useState(false);
  useLayoutEffect(() => {
    const saved = loadJson<Theme>(globalKey("theme"), "auto");
    setTheme(saved === "light" || saved === "dark" ? saved : "auto");
    const media = window.matchMedia?.("(prefers-color-scheme: dark)");
    if (!media) return;
    const syncDevice = () => setDeviceDark(media.matches);
    syncDevice();
    media.addEventListener("change", syncDevice);
    return () => media.removeEventListener("change", syncDevice);
  }, []);
  useLayoutEffect(() => {
    if (theme === undefined) return;
    if (theme === "auto") delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = theme;
  }, [theme]);

  if (theme === undefined) return <span className="theme" aria-hidden="true" />;
  const dark = theme === "auto" ? deviceDark : theme === "dark";
  const label = dark ? "Switch to light mode" : "Switch to dark mode";
  function toggleTheme() {
    // Switching back to the device's appearance resumes following its changes.
    const next = dark !== deviceDark ? "auto" : dark ? "light" : "dark";
    setTheme(next);
    saveJson(globalKey("theme"), next);
  }
  return (
    <button className="theme" type="button" title={label} aria-label={label} onClick={toggleTheme}>
      <Icon name={dark ? "sun" : "moon"} size={18} />
    </button>
  );
}

function Fact(props: { label: string; value: string }) {
  return (
    <div>
      <span className="label">{props.label}</span>
      <span className="value num">{props.value}</span>
    </div>
  );
}

function AccountChooser(props: {
  onRename: (address: string, label: string) => boolean;
  ownAccounts: OwnAccount[];
  choice: AccountChoice | undefined;
  active: ActiveAccount | undefined;
  canCreate: boolean;
  /**
   * Whether to offer Mint: a faucet service or the demo account 0 can pay it, or the network, which
   * says whether it has demo accounts, is not read yet.
   */
  canMint: boolean;
  creatingAccount: boolean;
  /** The schemes the network accepts; empty until the node says. */
  schemes: string[];
  /** The scheme a new account's key is of. */
  newKeyScheme: string;
  onNewKeyScheme: (scheme: string) => void;
  onCreate: () => void;
  onChoose: (choice: AccountChoice) => void;
}) {
  const [draft, setDraft] = useState<string>();
  const editButton = useRef<HTMLButtonElement>(null);
  const finish = () => {
    setDraft(undefined);
    editButton.current?.focus();
  };
  const createLabel = props.choice ? <span>New<span className="account-word"> account</span></span> : "Create an account";
  const createButton = (
    <button
      type="button"
      className={props.choice ? "btn new-account" : "btn primary new-account"}
      onClick={props.onCreate}
      disabled={!props.canCreate || props.creatingAccount}
      aria-busy={props.creatingAccount}
      aria-label={props.choice && !props.creatingAccount ? "New account" : undefined}
    >
      {!props.creatingAccount && <Icon name="plus" />}
      {props.creatingAccount ? "Creating…" : createLabel}
    </button>
  );
  const selectedAddress = props.choice?.kind === "own" ? props.choice.address : undefined;
  useEffect(() => setDraft(undefined), [selectedAddress]);
  const canSwitch = props.ownAccounts.some((account) => account.address !== selectedAddress);
  const name = props.active?.label ?? "Loading…";
  const picker = canSwitch && (
    <AccountMenu
      accounts={props.ownAccounts}
      selected={selectedAddress}
      name={props.choice ? name : undefined}
      disabled={props.creatingAccount}
      onChoose={(address) => props.onChoose({ kind: "own", address })}
    />
  );

  if (props.choice === undefined) {
    return (
      <div className="chooser">
        <div className="account">
          <AccountTile badge="M1" />
          <h2>Start with an account</h2>
        </div>
        <p>Your key stays in this browser.{props.canMint && " Use Mint to add tokens."}</p>
        {props.schemes.length > 1 && (
          <SchemeSelect id="new-scheme" label="Signature scheme" schemes={props.schemes}
            value={props.newKeyScheme} onChange={props.onNewKeyScheme} />
        )}
        {createButton}
        {picker}
      </div>
    );
  }
  const label = draft?.trim() ?? "";
  const error = accountNameError(props.ownAccounts, label, selectedAddress);
  return (
    <>
      <div className="account">
        <AccountTile badge={props.active?.badge ?? ""} />
        <div className="account-id">
          <div className="account-title">
            {picker || <span className="account-picker account-name">{name}</span>}
            {selectedAddress && props.active?.address === selectedAddress && (
              <button type="button" className="icon-btn" aria-label="Rename account" title="Rename account"
                ref={editButton} aria-expanded={draft !== undefined}
                onClick={() => draft === undefined ? setDraft(name) : finish()}>
                <Icon name="edit" size={16} />
              </button>
            )}
          </div>
          {props.active === undefined ? (
            <span className="label">Loading the key…</span>
          ) : (
            <CopyChip explore="account" value={props.active.address} what="my address" />
          )}
          {props.active?.guardian !== undefined && (
            <span className="label">Guardian · <ExplorerLink kind="account" value={props.active.guardian.address}>{props.active.guardian.label}</ExplorerLink></span>
          )}
        </div>
        {createButton}
      </div>
      {draft !== undefined && selectedAddress && (
        <form onSubmit={(event) => {
          event.preventDefault();
          if (!label || !!error) return;
          if (label !== name && !props.onRename(selectedAddress, label)) return;
          finish();
        }} onKeyDown={(event) => {
          if (event.key === "Escape") finish();
        }}>
          <div className="inline">
            <input aria-label="Account name" maxLength={MAX_ACCOUNT_NAME} autoFocus onFocus={(event) => event.target.select()}
              value={draft} onChange={(event) => setDraft(event.target.value)} aria-invalid={!!error} />
            <button className="btn primary" disabled={!label || !!error}>Save</button>
            <button className="btn" type="button" onClick={finish}>Cancel</button>
          </div>
          {error && <span className="label" role="alert">{error}</span>}
        </form>
      )}
    </>
  );
}

function accountBadge(index: number) {
  return `M${index + 1}`;
}

function AccountMenu(props: {
  accounts: OwnAccount[];
  selected: string | undefined;
  name: string | undefined;
  disabled: boolean;
  onChoose: (address: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const welcome = props.name === undefined;
  const label = welcome ? "Or open an existing account" : "Switch account";

  useLayoutEffect(() => {
    if (!open) return;
    const panel = menu.current!;
    const current = panel.querySelector<HTMLButtonElement>('[aria-checked="true"]');
    (current ?? panel.querySelector("button"))?.focus();
    function dismissOutside(event: Event) {
      const target = event.target as Node;
      if (!panel.contains(target) && !trigger.current?.contains(target)) setOpen(false);
    }
    document.addEventListener("pointerdown", dismissOutside);
    document.addEventListener("focusin", dismissOutside);
    return () => {
      document.removeEventListener("pointerdown", dismissOutside);
      document.removeEventListener("focusin", dismissOutside);
    };
  }, [open]);

  function close() {
    setOpen(false);
    trigger.current?.focus();
  }

  return (
    <div className={welcome ? "account-menu welcome-menu" : "account-menu"}>
      <button
        type="button"
        className="account-picker"
        ref={trigger}
        aria-label={label}
        aria-description={props.name}
        aria-haspopup="menu"
        aria-expanded={open}
        disabled={props.disabled}
        onClick={() => setOpen(!open)}
        onKeyDown={(event) => {
          if (event.key === "ArrowDown" || event.key === "ArrowUp") {
            event.preventDefault();
            setOpen(true);
          }
        }}
      >
        <span className="account-name">{props.name ?? label}</span>
        <Icon name="down" size={15} />
      </button>
      {open && (
        <div
          className="account-options"
          role="menu"
          aria-label={label}
          ref={menu}
          onKeyDown={(event) => {
            if (event.key === "Tab") {
              close();
              return;
            }
            const items = Array.from(event.currentTarget.querySelectorAll("button"));
            const index = items.findIndex((item) => item === event.target);
            if (event.key === "Escape") close();
            else if (event.key === "ArrowDown") items[(index + 1) % items.length]?.focus();
            else if (event.key === "ArrowUp") items.at(index - 1)?.focus();
            else if (event.key === "Home") items[0]?.focus();
            else if (event.key === "End") items.at(-1)?.focus();
            else return;
            event.preventDefault();
          }}
        >
          {props.accounts.map((account, index) => (
            <button
              type="button"
              role="menuitemradio"
              title={account.address}
              aria-checked={props.selected === account.address}
              key={account.address}
              tabIndex={-1}
              onClick={() => {
                close();
                if (props.selected !== account.address) props.onChoose(account.address);
              }}
            >
              <AccountTile badge={accountBadge(index)} />
              <span>{account.label}<span className="mono">{shortAddress(account.address)}</span></span>
              {props.selected === account.address && <Icon name="check" size={19} />}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/** Mirror three columns of pixels to give each account badge a consistent tile. */
function AccountTile({ badge }: { badge: string }) {
  const pattern = Number.parseInt(badge, 36) * 23477;
  return (
    <svg className="account-tile" aria-hidden="true" viewBox="0 0 5 5" fill="currentColor">
      {Array.from({ length: 25 }, (_, index) => {
        const x = index % 5;
        const y = Math.floor(index / 5);
        const bit = y * 3 + Math.min(x, 4 - x);
        return (pattern >> bit) & 1 ? <rect key={index} x={x} y={y} width="1" height="1" /> : null;
      })}
    </svg>
  );
}

function WatchList(props: {
  watched: WatchedEntry[];
  labelOf: (address: string, fallback: string) => string;
  tracked: Record<string, Tracked>;
  onAdd: (input: string) => Promise<string | undefined>;
  onRemove: (address: string) => void;
}) {
  const [input, setInput] = useState("");
  const [error, setError] = useState<string>();
  const [addingWatch, setAddingWatch] = useState(false);
  async function add() {
    if (addingWatch) return;
    setAddingWatch(true);
    const problem = await props.onAdd(input);
    setAddingWatch(false);
    setError(problem);
    if (problem === undefined) setInput("");
  }
  return (
    <>
      {props.watched.length > 0 && (
        <div>
          {props.watched.map((entry) => {
            const info = props.tracked[entry.address];
            const last = info?.changes[0];
            const name = entry.index === undefined
              ? props.labelOf(entry.address, "Address")
              : `Account ${entry.index}`;
            return (
              <div key={entry.address} className="watch-row">
                <div className="row-main">
                  <div className="watch-head">
                    <span>{name}</span>
                    <span className="num" style={{ fontWeight: 600 }}>
                      {info?.account === undefined ? "" : formatAmount(info.account.balance)}
                    </span>
                  </div>
                  <span>
                    <CopyChip explore="account" value={entry.address} what={`${name} address`} />
                  </span>
                  <span className="label">
                    {info?.account === undefined
                      ? "Reading…"
                      : last === undefined
                        ? `Nonce ${info.account.nonce}${info.incompleteThrough === undefined ? "" : " · incomplete history"}`
                        : <>{formatDelta(BigInt(last.delta))} in block <BlockLink height={last.height} /> · nonce {info.account.nonce}</>}
                  </span>
                </div>
                <button
                  type="button"
                  className="icon-btn"
                  aria-label={`Stop watching ${name}`}
                  onClick={() => props.onRemove(entry.address)}
                >
                  <Icon name="x" size={14} />
                </button>
              </div>
            );
          })}
        </div>
      )}
      <div className="inline">
        <input
          aria-label="Account to watch"
          placeholder="Account address"
          autoComplete="off"
          readOnly={addingWatch}
          spellCheck={false}
          autoCapitalize="none"
          aria-invalid={error !== undefined}
          value={input}
          onChange={(event) => {
            setInput(event.target.value);
            setError(undefined);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") void add();
          }}
        />
        <button className="btn" disabled={addingWatch} onClick={() => void add()}>
          Watch
        </button>
      </div>
      {error !== undefined && <p role="alert" className="error">{error}</p>}
    </>
  );
}

function ReceiveSheet(props: { me: ActiveAccount; onClose: () => void }) {
  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="receive-title">
      <div className="sheet">
        <h2 id="receive-title">Receive</h2>
        <div className="step">{props.me.label}</div>
        <CopyFull explore="account" value={props.me.address} what="my address" />
        <p className="small">Anyone on the devnet can pay this address.</p>
        <div className="sheet-actions">
          <button className="btn primary" onClick={props.onClose}>
            Done
          </button>
        </div>
      </div>
    </div>
  );
}

function FollowedAlertsNote({ account, labelOf }: { account: AccountState; labelOf: (address: string) => string }) {
  const { watcherDelayLevel, watcherAlertLevels } = account;
  if (!watcherDelayLevel || !watcherAlertLevels) return null;
  const active = account.policyState.inForce.watchers.flatMap((address, index) => {
    const level = watcherAlertLevels[index];
    return level ? [{ address, level }] : [];
  });
  return (
    <p className="note warn">
      {active.map(({ address, level }, index) => (
        <span key={address}>
          {index > 0 && ". "}<ExplorerLink kind="account" value={address}>{labelOf(address)}</ExplorerLink> · {levelText(level)}
        </span>
      ))}
      . Transfers and policy changes wait at least {formatDuration(DELAY_SECONDS[watcherDelayLevel]!)} from their request.
    </p>
  );
}

/** `previous` when `next` holds the same items in the same order, else `next`. */
function sameItems<Item>(previous: Item[], next: Item[]): Item[] {
  return previous.length === next.length && previous.every((item, index) => item === next[index]) ? previous : next;
}

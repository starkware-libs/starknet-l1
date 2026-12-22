"use client";

import { Fragment, useEffect, useRef, useState } from "react";
import type { WatchedEntry } from "@/lib/cast";
import { errorText } from "@/lib/errorText";
import { shortAddress } from "@/lib/recipient";
import { formatAmount } from "@/lib/amounts";
import {
  type ChainSummary,
  SPARKLINE_BLOCKS,
  type HeadHealth,
  blockStats,
  inWindow,
  touches,
  txKindLabel,
} from "@/lib/chain";
import type { BlockInfo, BlockTx, Head, NodeApi } from "@/lib/nodeApi";
import { timeAgo } from "@/lib/timeAgo";

import {
  AccountResult,
  Facts,
  TransactionResult,
  transactionTerms,
  useExplorerResult,
  type AccountTarget,
  type TransactionTarget,
} from "./ExplorerResults";
import { ForkGraph } from "./ForkGraph";
import { HistoryRows } from "./HistoryRows";
import { useBlockHistory, useBlockRows, type BlockHistory } from "./useBlockHistory";
import { ExplorerLink, type explorerTarget } from "./ExplorerLink";
import { CopyChip, CopyFull } from "./Copy";
import { Icon, MiniButton, type IconName } from "./Icons";

/** How many transactions fit on one page. */
const LISTED_TXS = 5;

const fmt = (value: number | bigint) => value.toLocaleString("en-US");

/** `count` and `word`, plural unless the count is 1: "1 transaction", "3 transactions". */
function counted(count: number | bigint, word: string): string {
  return `${fmt(count)} ${count === 1 || count === 1n ? word : `${word}s`}`;
}

/** The latest time a JavaScript date can hold, in milliseconds: beyond it a date is invalid. */
const MAX_DATE_MS = 8.64e15;

/** A block's time of day, in UTC; "–" for a timestamp no date can hold. */
function clock(timestampSecs: number): string {
  const ms = timestampSecs * 1_000;
  if (!Number.isFinite(ms) || Math.abs(ms) > MAX_DATE_MS) return "–";
  return `${new Date(ms).toISOString().slice(11, 19)} UTC`;
}

function seconds(value: number | undefined): string {
  return value === undefined ? "–" : `${value.toFixed(1)} s`;
}

/** A share, 0 to 1, as a percentage with the digits a small one needs. */
function percent(share: number): string {
  const value = share * 100;
  return `${value >= 10 ? value.toFixed(0) : value >= 1 ? value.toFixed(1) : value.toFixed(2)}%`;
}

interface StripProps {
  avgIntervalSecs: number | undefined;
  health: HeadHealth;
  networkId: number | undefined;
  head: Head | undefined;
  now: number;
  onLatest: () => void;
}

/** The live block always opens the latest block, even after a search. */
export function StatusStrip(props: StripProps) {
  const { head, health } = props;
  const elapsed = head && Math.max(0, Math.floor(props.now / 1000) - head.timestamp);
  if (health === "starting") {
    return (
      <button type="button" className="strip" onClick={props.onLatest}>
        <span className="dot starting" aria-hidden="true" />
        <span>Connecting to the node…</span>
      </button>
    );
  }
  if (health === "down") {
    return (
      <button
        type="button"
        className="strip down"
        onClick={props.onLatest}
      >
        <span className="dot down" aria-hidden="true" />
        <strong style={{ color: "inherit" }}>No answer from the node</strong>
        {head !== undefined && (
          <>
            <span className="sep" aria-hidden="true">
              |
            </span>
            <span className="num">
              last block {fmt(head.height)}, {timeAgo(head.timestamp * 1_000, props.now)}
            </span>
          </>
        )}
      </button>
    );
  }
  return (
    <button
      type="button"
      className={health === "late" ? "strip late" : "strip"}
      title="View latest block"
      onClick={props.onLatest}
    >
      <span className={health === "late" ? "dot late" : "dot"} aria-hidden="true" />
      <span className="network-id">Network {props.networkId ?? "…"}</span>
      <span className="sep" aria-hidden="true">
        |
      </span>
      <span>
        Block <strong className="num">{head === undefined ? "…" : fmt(head.height)}</strong>
      </span>
      {head !== undefined && (
        <span className="block-timing num">
          <span className={health === "late" ? "late-age" : undefined}>
            {elapsed !== undefined && elapsed < 120 ? `${elapsed}s ago` : timeAgo(head.timestamp * 1_000, props.now)}
          </span>
          <span aria-hidden="true">·</span>
          <span title="Average block time">Avg {seconds(props.avgIntervalSecs)}</span>
        </span>
      )}
    </button>
  );
}

const modes = ["Block", "Transaction", "Account"] as const;
export type ExplorerMode = (typeof modes)[number];

interface PanelProps {
  linkedTarget?: ReturnType<typeof explorerTarget>;
  blockNotice?: string | undefined;
  mode: ExplorerMode;
  onMode: (mode: ExplorerMode) => void;
  resolveAccount: (input: string) => Promise<WatchedEntry>;
  head: Head | undefined;
  now: number;
  summary: ChainSummary;
  window: BlockInfo[];
  /** Every block the wallet holds, by height: the window and any read on demand. */
  held: ReadonlyMap<number, BlockInfo>;
  targetSecs: number | undefined;
  blockGasLimit: number | undefined;
  selectedHeight: number | undefined;
  onSelect: (selection: number | BlockInfo | undefined) => void;
  exact?: BlockInfo;
  api: Pick<NodeApi, "forks" | "blocks" | "blockByHash" | "transactionStatus" | "account">;
  unavailable: ReadonlySet<number>;
  networkId: number | undefined;
  labelOf: (address: string) => string;
  onClose: () => void;
  /** The account the wallet acts as, whose transactions the panel marks. */
  me: string | undefined;
  /** The hashes this browser sent. */
  myHashes: ReadonlySet<string>;
}

type ChainStatus = "current" | "off-chain" | "unconfirmed";

function hashStatus(
  exact: BlockInfo | undefined,
  canonical: BlockInfo | undefined,
  head: Head | undefined
): ChainStatus {
  if (!exact) return "current";
  // The lookup may have reached a newer block than the latest head poll.
  if (head && exact.height <= head.height) {
    const currentHash = head.height === exact.height ? head.hash : canonical?.hash;
    if (currentHash !== undefined) return currentHash === exact.hash ? "current" : "off-chain";
  }
  // The node returns null releases for a fork. A list only proves membership at lookup
  // time, since the hash stays pinned across a change of head.
  return exact.releases === undefined ? "off-chain" : "unconfirmed";
}

/** The explorer pane with network figures, recent blocks and the selected result. */
export function ChainPanel(props: PanelProps) {
  const { head, mode, onMode } = props;
  const [transaction, setTransaction] = useState<TransactionTarget>();
  const [account, setAccount] = useState<AccountTarget>();
  const link = props.linkedTarget;
  // Use the incoming reference immediately and retain it when switching search modes.
  useEffect(() => {
    if (link?.kind === "Transaction") setTransaction(link);
    if (link?.kind === "Account") setAccount(link);
  }, [link]);
  const target = link && link.kind !== "Block" ? link
    : mode === "Transaction" ? transaction : mode === "Account" ? account : undefined;
  const result = useExplorerResult(props.api, target, head?.hash);
  function showTransaction(hash: string) {
    setTransaction({ kind: "Transaction", hash });
    onMode("Transaction");
  }
  function showAccount(entry: WatchedEntry) {
    setAccount({ kind: "Account", ...entry });
    onMode("Account");
  }
  const choose: PanelProps["onSelect"] = (selection) => {
    props.onSelect(selection);
    onMode("Block");
  };
  const [network, setNetwork] = useState(false);
  const selectedHeight = props.selectedHeight ?? head?.height;
  // Within the window's heights only the window's block, which is on the current chain: while
  // the window is short or empty (as mid-repair of a replaced head), a held block there may be the
  // old branch's, and the panel waits for the read. Below the window, the held one.
  const canonical =
    selectedHeight === undefined || head === undefined
      ? undefined
      : inWindow(selectedHeight, head.height)
        ? props.window.find((block) => block.height === selectedHeight)
        : props.held.get(selectedHeight);
  // A pinned side block may have joined the chain since its hash lookup. Prefer
  // the refreshed current copy for its transaction results in that case.
  const block = props.exact && props.exact.hash !== canonical?.hash ? props.exact : canonical;
  const height = block?.height ?? selectedHeight;
  const status = hashStatus(props.exact, canonical, head);
  const lookupKey = target?.kind === "Account" ? target.address : target?.hash;
  const blockKey = (link?.kind === "Block" ? link.blockHash : undefined) ?? props.exact?.hash ?? props.selectedHeight ?? "latest";
  return (
    <section id="chain" className="chain" aria-label="Chain">
      <div className="explore">
        <header className="explore-head">
          <h2>Block explorer</h2>
          <span className="spacer" />
          <ExplorerLookup
            key={mode === "Block" ? blockKey : mode + lookupKey}
            {...props}
            onSelect={choose}
            showTransaction={showTransaction}
            showAccount={showAccount}
          />
          <button className="network-toggle" aria-expanded={network} onClick={() => setNetwork(!network)}>
            <Icon name="activity" size={16} />
            Network stats
            <Icon name="down" size={14} />
          </button>
          <MiniButton name="x" label="Back to wallet" onClick={props.onClose} />
        </header>
        {network && (
          <Network
            {...props}
            onSelect={(value) => {
              choose(value);
              setNetwork(false);
            }}
          />
        )}
        <div className={mode === "Block" ? "explore-body" : "explore-body searching"}>
          {mode === "Block" && (
            <BlockList {...props} block={block} height={height} onSelect={choose} />
          )}
          {mode === "Block" && props.blockNotice ? (
            <p className="tx-empty" role="status">{props.blockNotice}</p>
          ) : mode === "Block" ? (
            <BlockInspector
              {...props}
              block={block}
              height={height}
              status={status}
              onSelect={choose}
              showTransaction={showTransaction}
            />
          ) : !target ? (
            <p className="tx-empty">
              {mode === "Account"
                ? "Enter a full account address."
                : "Enter a full transaction hash."}
            </p>
          ) : !result ? (
            <p className="tx-empty" role="status">
              Looking up {mode.toLowerCase()}…
            </p>
          ) : result.kind === "error" ? (
            <p className="note warn" role="alert">
              {result.message}{" "}
              <button
                className="jump"
                onClick={() => (target.kind === "Transaction" ? showTransaction(target.hash) : showAccount(target))}
              >
                Try again
              </button>
            </p>
          ) : result.kind === "Account" ? (
            <AccountResult
              key={result.account.address}
              {...result}
              now={props.now}
              labelOf={props.labelOf}
              showAccount={showAccount}
            />
          ) : (
            <TransactionResult
              key={result.hash}
              {...result}
              now={props.now}
              api={props.api}
              held={props.held}
              labelOf={props.labelOf}
              showAccount={showAccount}
              choose={choose}
            />
          )}
        </div>
      </div>
    </section>
  );
}

const number = (n: number | bigint | undefined) => (n === undefined ? "—" : fmt(n));
const txTotal = (transaction: BlockTx) =>
  transaction.transfers.reduce((sum, transfer) => sum + BigInt(transfer.amount), 0n);

type ShowTransaction = { showTransaction: (hash: string) => void };

function ExplorerLookup({
  api,
  head,
  onSelect: choose,
  mode,
  onMode,
  resolveAccount,
  showTransaction,
  showAccount,
}: PanelProps & ShowTransaction & { showAccount: (account: WatchedEntry) => void }) {
  const placeholder = {
    Block: "Block number or hash",
    Transaction: "Transaction hash",
    Account: "Account address",
  }[mode];
  const [query, setQuery] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  // Typing another query or navigating away invalidates a lookup still in flight.
  const version = useRef(0);
  function edit(text: string) {
    version.current++;
    setBusy(false);
    setError("");
    setQuery(text);
  }
  async function lookup() {
    const value = query.trim().toLowerCase();
    if (!value || busy) return;
    const request = ++version.current;
    const isHash = /^0x[0-9a-f]{64}$/.test(value);
    try {
      if (mode === "Transaction") {
        if (!isHash) {
          setError("Enter 0x followed by 64 hex digits.");
          return;
        }
        showTransaction(value);
      } else if (mode === "Account") {
        setBusy(true);
        const entry = await resolveAccount(value);
        if (!input.current || request !== version.current) return;
        showAccount(entry);
      } else if (value === "latest") {
        choose(undefined);
      } else if (/^#?\d+$/.test(value)) {
        const height = Number(value.replace(/^#/, ""));
        if (!head || !Number.isSafeInteger(height) || height > head.height) {
          setError(head ? "Enter a block number from 0 to " + head.height + "." : "Waiting for the latest block.");
          return;
        }
        choose(height);
      } else if (isHash) {
        setBusy(true);
        const found = await api.blockByHash(value);
        if (!input.current || request !== version.current) return;
        if (!found) {
          setError("No block found for this hash.");
          return;
        }
        choose(found);
      } else {
        setError("Enter a block number, a full 0x block hash or latest.");
        return;
      }
      edit("");
    } catch (error) {
      if (request === version.current) setError(errorText(error));
    } finally {
      if (request === version.current) setBusy(false);
    }
  }
  return (
    <div className="block-lookup" role="search">
      <div className="inline">
        <div className="seg" role="group" aria-label="Search by">
          {modes.map((option) => (
            <button key={option} type="button" aria-pressed={mode === option} onClick={() => onMode(option)}>
              {option}
            </button>
          ))}
        </div>
        <div className="search-wrap">
          <Icon name="search" size={16} />
          <input
            aria-label={placeholder}
            placeholder={placeholder}
            autoComplete="off"
            autoCorrect="off"
            spellCheck={false}
            ref={input}
            value={query}
            onChange={(event) => edit(event.target.value)}
            aria-invalid={!!error}
            onKeyDown={(event) => {
              if (event.key === "Enter") lookup();
              if (event.key === "Escape") {
                edit("");
              }
            }}
          />
          <button
            type="button"
            className="lookup-go"
            aria-label={"Find " + mode.toLowerCase()}
            disabled={busy || !query.trim()}
            onClick={lookup}
          >
            <Icon name="arrow" size={16} />
          </button>
        </div>
      </div>
      {busy && (
        <span className="hint" role="status">
          Looking up {mode.toLowerCase()}…
        </span>
      )}
      {error && (
        <div className="error" role="alert">
          {error}
        </div>
      )}
    </div>
  );
}

function Network(props: PanelProps) {
  const { summary, head } = props;
  const { busiest, longestGap: gap } = summary;
  const spark = props.window.slice(-SPARKLINE_BLOCKS);
  const most = Math.max(1, ...spark.map((block) => block.txHashes.length));
  function blockLink(height: number) {
    return (
      <button className="btn link" onClick={() => props.onSelect(height)}>
        Block {fmt(height)}
      </button>
    );
  }
  return (
    <div className="network-info">
      <div>
        <h3>Network {props.networkId ?? "…"}</h3>
        <div className="hint">Last {counted(props.window.length, "block")}</div>
        {spark.length > 0 && (
          <span className="spark" aria-hidden="true">
            {spark.map((block) => (
              <span key={block.hash} style={{ height: 3 + Math.round((block.txHashes.length / most) * 15) }} />
            ))}
          </span>
        )}
      </div>
      <Facts
        pairs={[
          ["Latest block", head ? blockLink(head.height) : "—"],
          ["Average block time", seconds(summary.avgIntervalSecs)],
          ["Target block time", seconds(props.targetSecs)],
          ["Throughput", summary.txPerSec === undefined ? "—" : summary.txPerSec.toFixed(2) + " tx/s"],
        ]}
      />
      <Facts
        pairs={[
          ["Average gas used", summary.avgFill === undefined ? "—" : percent(summary.avgFill)],
          [
            "Most transactions",
            busiest ? (
              <>
                {busiest.txHashes.length} in {blockLink(busiest.height)}
              </>
            ) : (
              "—"
            ),
          ],
          [
            "Longest gap",
            gap ? (
              <>
                {gap.secs} s before {blockLink(gap.block.height)}
              </>
            ) : (
              "—"
            ),
          ],
        ]}
      />
      <p className="hint">
        {counted(summary.txsInSpan, "transaction")} over {counted(summary.numIntervals, "interval")}.
        {props.blockGasLimit !== undefined && " Gas limit of " + fmt(props.blockGasLimit) + " per block."}
      </p>
    </div>
  );
}

type SelectionProps = PanelProps & { block: BlockInfo | undefined; height: number | undefined };

function BlockList(props: SelectionProps) {
  const [forks, setForks] = useState(false);
  const history = useBlockHistory(props.api, props.head, props.window, forks);
  // The inspector and search box can also return the explorer to the live head.
  const pinned = props.selectedHeight !== undefined || !!props.exact;
  const wasPinned = useRef(pinned);
  useEffect(() => {
    if (wasPinned.current && !pinned) history.latest();
    wasPinned.current = pinned;
  }, [pinned, history]);

  function latest() {
    history.latest();
    props.onSelect(undefined);
  }
  return (
    <nav className="recent-blocks" aria-label="Recent blocks">
      <div className="recent-head">
        <h3>Recent blocks</h3>
        {(history.range || forks) && (
          <button className="back-head" onClick={latest} aria-label="Show latest blocks">Latest</button>
        )}
        <div className="seg" role="group" aria-label="Block view">
          <button aria-pressed={!forks} onClick={() => setForks(false)}>List</button>
          <button aria-pressed={forks} onClick={() => setForks(true)}><Icon name="fork" size={14} /> Forks</button>
        </div>
      </div>
      {forks ? (
        <ForkGraph history={history} head={props.head} selected={props.block?.hash} />
      ) : (
        <BlockOptions {...props} history={history} />
      )}
    </nav>
  );
}

function BlockOptions(props: SelectionProps & { history: BlockHistory }) {
  const { history } = props;
  const { rows, loading } = useBlockRows(props.api, history.current, props.held);
  const most = Math.max(1, ...rows.map(row => row.block?.txHashes.length ?? 0));
  const mine = (block: BlockInfo) => props.me !== undefined && touches(block, props.me, props.myHashes);
  // Genesis has a fixed timestamp shared by every devnet.
  const age = (block: BlockInfo) => block.height === 0 ? "—" : timeAgo(block.timestamp * 1000, props.now).replace(" ago", "");
  const description = (block: BlockInfo) =>
    `Block ${fmt(block.height)}, ${counted(block.txHashes.length, "transaction")}${mine(block) ? ", with one of yours" : ""}`;
  const { scroller } = history;
  // Scroll on selection or when its block loads. Following the live head should leave manual scrolling alone.
  const selection = props.exact?.hash ?? props.selectedHeight;
  const selectedHash = selection === undefined ? undefined : props.block?.hash;
  useEffect(() => {
    const list = scroller.current;
    const selected = list?.querySelector<HTMLElement>("[aria-pressed=true]");
    if (selection !== undefined && list && selected) {
      const top = selected.offsetTop;
      if (top < list.scrollTop) list.scrollTop = top;
      if (top + selected.clientHeight > list.scrollTop + list.clientHeight)
        list.scrollTop = top + selected.clientHeight - list.clientHeight;
    }
  }, [selection, selectedHash, scroller]);
  return (
    <>
      <span className="with-dot"><span className="mine-dot" /> Yours</span>
      <HistoryRows history={history}>
        {[...rows].reverse().map(({ hash, height, block }) => (
          <button
            key={hash}
            data-height={height}
            className="block-option num"
            aria-label={block ? description(block) : `Block ${fmt(height)}, ${loading ? "loading transactions" : hash}`}
            aria-pressed={props.block?.hash === hash}
            onClick={() => props.onSelect(height)}
          >
            <span className="height-cell">
              #{height}
              {block && mine(block) && <span className="mine-dot" />}
            </span>
            {block ? (
              <>
                <span className="block-age">{age(block)}</span>
                <span className="mini-hist" aria-hidden="true">
                  <span style={{ width: block.txHashes.length / most * 100 + "%" }} />
                </span>
                <span className="count-cell">{block.txHashes.length} tx</span>
              </>
            ) : <span className="history-hash mono">{loading ? "…" : shortAddress(hash)}</span>}
          </button>
        ))}
      </HistoryRows>
    </>
  );
}

function BlockInfoPanel({ block, props, status }: { block: BlockInfo; props: PanelProps; status: ChainStatus }) {
  const stats = blockStats(block, props.held.get(block.height - 1));
  const gasLimit = props.blockGasLimit;
  const used = gasLimit ? block.gas / gasLimit : undefined;
  const interval = stats.intervalSecs;
  const delta = interval === undefined || props.targetSecs === undefined ? undefined : interval - props.targetSecs;
  const time =
    interval === undefined
      ? "—"
      : interval +
        " s" +
        (delta === undefined ? "" : delta === 0 ? " (on target)" : ` (${delta > 0 ? "+" : ""}${delta} s vs target)`);
  const depth =
    status === "current" && props.head && props.head.height >= block.height
      ? props.head.height - block.height + 1
      : undefined;
  return (
    <div className="block-info">
      <div className="gas-line">
        <div className="around">
          <span>Gas used</span>
          <strong>
            {number(block.gas)}
            {used !== undefined && " of " + number(gasLimit) + " (" + percent(used) + ")"}
          </strong>
        </div>
        {used !== undefined && (
          <div className="gasbar">
            <div style={{ width: Math.min(100, used * 100) + "%" }} />
          </div>
        )}
      </div>
      <div className="data-columns">
        <Facts
          pairs={[
            ["Timestamp", clock(block.timestamp)],
            ["Depth", number(depth)],
            ["Block time", time],
            ["Senders", number(stats.senders)],
          ]}
        />
        <Facts
          pairs={[
            ["Transfers", number(stats.transfers)],
            ["Value moved", stats.valueMoved === undefined ? "—" : formatAmount(stats.valueMoved)],
          ]}
        />
      </div>
      <div className="block-ids">
        {(
          [
            ["Block hash", block.hash],
            ["Parent", block.parentHash],
            ["Producer", block.rewardAddress],
          ] as const
        ).map(([label, address]) => (
          <div key={label}>
            <span>{label}</span>
            <CopyChip explore={label === "Producer" ? "account" : "block"}
              value={address}
              what={label === "Parent" ? "parent hash" : label === "Producer" ? "producer address" : "block hash"}
              plain
            />
          </div>
        ))}
      </div>
    </div>
  );
}

function Party({ value, labelOf }: { value: string; labelOf: PanelProps["labelOf"] }) {
  const label = labelOf(value);
  return (
    <ExplorerLink kind="account" value={value} className={label === shortAddress(value) ? "mono" : ""}>
      {label}
    </ExplorerLink>
  );
}

function TransferDetails({
  transaction: tx,
  hash,
  status,
  showTransaction,
}: { transaction: BlockTx | null; hash: string; status: ChainStatus } & ShowTransaction) {
  return (
    <div className="tx-detail">
      <div className="around">
        <span className="hint">Transaction hash</span>
        <button className="jump" onClick={() => showTransaction(hash)}>
          View status <Icon name="arrow" size={14} />
        </button>
      </div>
      <CopyFull explore="tx" what="transaction hash" value={hash} />
      {tx && (
        <>
          <div className="data-columns">
            <Facts
              pairs={[["Sender", <CopyChip explore="account" value={tx.sender} what="sender address" plain />], ...transactionTerms(tx)]}
            />
            <Facts
              pairs={[
                ["Transfers", tx.transfers.length],
                ...(status === "current" && tx.effect ? [["Result", tx.effect === "paid" ? "Paid" : "Delayed"] as [string, string]] : []),
                ...(tx.metadata
                  ? [["Metadata", <CopyChip value={tx.metadata} what="metadata" plain />] as [string, React.ReactNode]]
                  : []),
              ]}
            />
          </div>
          {tx.transfers.map((transfer, i) => (
            <div className="tx-recipient" key={i}>
              <span>To</span>
              <CopyChip explore="account" value={transfer.recipient} what="recipient address" plain />
              <strong>{formatAmount(transfer.amount)}</strong>
            </div>
          ))}
        </>
      )}
    </div>
  );
}

function Transactions({
  block,
  status,
  me,
  myHashes,
  labelOf,
  showTransaction,
}: Pick<PanelProps, "me" | "myHashes" | "labelOf"> & { block: BlockInfo; status: ChainStatus } & ShowTransaction) {
  const [offset, setOffset] = useState(0);
  const [expanded, setExpanded] = useState("");
  const count = block.txHashes.length;
  if (!count) return <p className="tx-empty">This block contains only its reward. No transactions.</p>;
  const ordered = block.txHashes
    .map((hash, index) => {
      const tx = block.transactions?.[index] ?? null;
      const own =
        me !== undefined &&
        (myHashes.has(hash) || tx?.sender === me || !!tx?.transfers.some((t) => t.recipient === me));
      return { tx, hash, own };
    })
    .sort((a, b) => Number(b.own) - Number(a.own));
  return (
    <div className="transactions">
      {(!block.transactions || block.transactions.includes(null)) && (
        <p className="note">Incomplete block data. Some transaction bodies are unavailable.</p>
      )}
      {ordered.slice(offset, offset + LISTED_TXS).map(({ tx, hash, own }) => {
        const action = tx ? (txKindLabel(tx) ?? "Transfer") : "Body unavailable";
        const first = tx?.transfers[0];
        const icon: IconName =
          tx?.action === "change_policy"
            ? "shield"
            : tx?.action === "alert"
              ? "alert"
              : me !== undefined && tx?.sender === me
                ? "out"
                : own
                  ? "in"
                  : "arrow";
        const open = expanded === hash;
        return (
          <Fragment key={hash}>
            <div className="tx-line transaction">
              <span className="action-cell">
                <span className={"action-symbol " + (own ? "own" : "")}>
                  <Icon name={icon} size={16} />
                </span>
                <button className="action-type" onClick={() => setExpanded(open ? "" : hash)} aria-expanded={open}>
                  {action}
                  {own && <span className="pill mine">Yours</span>}
                </button>
              </span>
              <ExplorerLink kind="tx" value={hash} className="tx-id mono">
                {shortAddress(hash)}
              </ExplorerLink>
              <span className="sender-cell">{tx ? <Party labelOf={labelOf} value={tx.sender} /> : "—"}</span>
              <span className="to-cell">
                {first ? (
                  <>
                    <Icon name="arrow" size={13} />
                    <Party labelOf={labelOf} value={first.recipient} />
                    {tx!.transfers.length > 1 && <span className="extra-count">+{tx!.transfers.length - 1}</span>}
                  </>
                ) : (
                  "—"
                )}
              </span>
              <span className="value-cell num">{first ? formatAmount(txTotal(tx!)) : "—"}</span>
              <span className="tx-chevron">
                <Icon name="right" size={16} />
              </span>
            </div>
            {open && <TransferDetails transaction={tx} status={status} hash={hash} showTransaction={showTransaction} />}
          </Fragment>
        );
      })}
      {count > LISTED_TXS && (
        <div className="pagination">
          <span className="hint num">
            {offset + 1}–{Math.min(offset + LISTED_TXS, count)} of {count}
          </span>
          <MiniButton
            name="left"
            label="Previous transactions"
            disabled={!offset}
            onClick={() => {
              setOffset(offset - LISTED_TXS);
              setExpanded("");
            }}
          />
          <MiniButton
            name="right"
            label="Next transactions"
            disabled={offset + LISTED_TXS >= count}
            onClick={() => {
              setOffset(offset + LISTED_TXS);
              setExpanded("");
            }}
          />
        </div>
      )}
    </div>
  );
}

function BlockInspector(props: SelectionProps & { status: ChainStatus } & ShowTransaction) {
  const { block, height, head, onSelect: choose, status } = props;
  const [details, setDetails] = useState(false);
  if (height === undefined) return <p className="tx-empty">Waiting for the latest block…</p>;
  return (
    <section className="inspector" aria-label="Selected block">
      <div className="block-title">
        <h3 aria-live="polite">
          <ExplorerLink kind="block" value={props.exact?.hash ?? height}>Block {fmt(height)}</ExplorerLink>
        </h3>
        {props.selectedHeight === undefined && !props.exact ? (
          <span className="pill now">Latest</span>
        ) : (
          <button className="back-head" onClick={() => choose(undefined)}>
            Go to latest
          </button>
        )}
        {block && (
          <span className="hint num" title={clock(block.timestamp)}>
            {timeAgo(block.timestamp * 1000, props.now)}
          </span>
        )}
        <span className="spacer" />
        <div className="block-arrows">
          <MiniButton name="left" label="Previous block" disabled={height === 0} onClick={() => choose(height - 1)} />
          <MiniButton
            name="right"
            label="Next block"
            disabled={!head || height >= head.height}
            onClick={() => choose(height + 1)}
          />
        </div>
      </div>
      {status !== "current" && (
        <p className="note warn">
          {status === "off-chain"
            ? "This hash is outside the current chain."
            : "Cannot confirm whether this hash is on the current chain."}{" "}
          The arrows browse the current chain by height.
        </p>
      )}
      {!block ? (
        <p className="tx-empty">
          {props.unavailable.has(height) ? `Block ${fmt(height)} is unavailable.` : `Reading block ${fmt(height)}…`}
        </p>
      ) : (
        <>
          <div className="tab-row" role="group" aria-label="Block content">
            <button aria-pressed={!details} onClick={() => setDetails(false)}>
              Transactions <span className="num">{block.txHashes.length}</span>
            </button>
            <button aria-pressed={details} onClick={() => setDetails(true)}>
              Block details
            </button>
          </div>
          {details ? (
            <BlockInfoPanel block={block} props={props} status={status} />
          ) : (
            <Transactions
              key={block.hash}
              block={block}
              status={status}
              me={props.me}
              showTransaction={props.showTransaction}
              myHashes={props.myHashes}
              labelOf={props.labelOf}
            />
          )}
        </>
      )}
    </section>
  );
}

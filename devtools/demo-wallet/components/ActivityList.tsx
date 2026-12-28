"use client";

import { Fragment, type ReactNode, useState } from "react";

import { type ActivityItem, waitingTransfer } from "@/lib/activity";
import { formatAmount, formatDelta } from "@/lib/amounts";
import type { BalanceChange } from "@/lib/balanceHistory";
import { BLOCKS_PER_LOOKUP, type IncomingLookup, type IncomingTransfer } from "@/lib/chain";
import type { AccountState, BlockInfo } from "@/lib/nodeApi";
import { type SentPill, type SentTransaction, recipientsOf, sentState } from "@/lib/sentLog";
import { timeAgo } from "@/lib/timeAgo";

import { Countdown } from "./Countdown";
import { BlockLink, ExplorerLink } from "./ExplorerLink";
import { CopyChip, CopyFull } from "./Copy";
import { Icon, type IconName } from "./Icons";

type Filter = "all" | "sent" | "received" | "mint";


const FILTERS: { key: Filter; label: string }[] = [
  { key: "all", label: "All" },
  { key: "sent", label: "Sent" },
  { key: "received", label: "Received" },
  { key: "mint", label: "Mints" },
];

const PILL_CLASS: Record<SentPill, string> = {
  Included: "now",
  Pending: "pool",
  Unconfirmed: "wait",
  Replaced: "can",
  Refused: "bad",
  Delayed: "wait",
  Canceled: "can",
  Uncertain: "wait",
  Released: "now",
  Dropped: "can",
};

interface ActivityListProps {
  items: ActivityItem[];
  onCancelAll?: (() => void) | undefined;
  labelOf: (address: string) => string;
  held: ReadonlyMap<number, Pick<BlockInfo, "timestamp" | "hash">>;
  /** Last height where no shared balance was available after a chain change. */
  incompleteThrough?: number;
  /** The nonce and the head at which the account was read. */
  sender: Pick<AccountState, "nonce" | "headHash"> | undefined;
  /** The head's height, for how deep a block is. */
  headHeight: number | undefined;
  now: number;
  /**
   * The transfers into the account in a change's blocks, found in their bodies; "reading" until
   * those blocks are read, "too old" for a change older than the blocks the wallet reads.
   */
  incoming: (change: BalanceChange) => IncomingLookup;
}

/** The account's activity: one row per transaction or change, each with its details. */
export function ActivityList(props: ActivityListProps) {
  const [filter, setFilter] = useState<Filter>("all");
  const [expanded, setExpanded] = useState<string>();
  const delayed: ActivityRow[] = [];
  const ongoing: ActivityRow[] = [];
  const history: ActivityRow[] = [];
  for (const item of props.items) {
    if (!matches(item, filter)) continue;
    const view = rowView({ ...props, item });
    const groupRows = waitingTransfer(item) ? delayed : view.inFlight ? ongoing : history;
    groupRows.push({ ...view, key: activityKey(item) });
  }
  function group(title: string, rows: ActivityRow[]) {
    if (rows.length === 0) return null;
    return (
      <>
        {rows === delayed ? (
          <div className="delayed-heading">
            <h3>{title}</h3>
            <button className="btn link" aria-haspopup="dialog" disabled={!props.onCancelAll} onClick={props.onCancelAll}>
              <Icon name="undo" size={16} /> Cancel all
            </button>
          </div>
        ) : <h3>{title}</h3>}
        <ul className="rows">
          {rows.map((view) => (
            <li key={view.key}>
              <Row view={view} now={props.now} labelOf={props.labelOf} expanded={expanded === view.key}
                onToggle={() => setExpanded(expanded === view.key ? undefined : view.key)} />
            </li>
          ))}
        </ul>
      </>
    );
  }
  return (
    <section className="activity" aria-label="Activity">
      <div className="card-head">
        <h2>Activity</h2>
        <div className="seg" role="group" aria-label="Show">
          {FILTERS.map((option) => (
            <button key={option.key} aria-pressed={filter === option.key} onClick={() => setFilter(option.key)}>
              {option.label}
            </button>
          ))}
        </div>
      </div>
      {props.incompleteThrough !== undefined && (
        <p className="empty">
          Activity is incomplete through block <BlockLink height={props.incompleteThrough} />. No shared balance was available after the chain changed.
        </p>
      )}
      {!delayed.length && !ongoing.length && !history.length && props.incompleteThrough === undefined && (
        <p className="empty">
          {props.items.length === 0
            ? "No activity yet."
            : "No matching activity."}
        </p>
      )}
      {group("Delayed transfers", delayed)}
      {group("In progress", ongoing)}
      {group(history.every((row) => row.pill === "Included" || row.pill === "Released") ? "Completed" : "History", history)}
    </section>
  );
}

function matches(item: ActivityItem, filter: Filter): boolean {
  switch (filter) {
    case "all":
      return true;
    case "sent":
      return item.kind === "sent" || item.kind === "elsewhere";
    case "received":
      return item.kind === "received";
    case "mint":
      return item.kind === "minted";
  }
}

function activityKey(item: ActivityItem): string {
  switch (item.kind) {
    case "sent":
      return `sent-${item.entry.hash}`;
    case "minted":
      return `mint-${item.entry.hash}`;
    case "received":
      return `in-${item.change.height}-${item.change.seenAt}`;
    case "elsewhere":
      return `out-${item.change.height}-${item.change.seenAt}`;
    case "replaced":
      return `re-${item.change.height}-${item.change.seenAt}`;
  }
}

/** What one row shows, whatever its kind. */
interface RowView {
  icon: IconName;
  tone: "out" | "in" | "mint" | "pending" | "replaced" | "refused";
  title: ReactNode;
  party: { value: string; what: string } | undefined;
  /** How many more distinct counterparties than the chip shows. */
  more: number;
  hash: string | undefined;
  where: ReactNode;
  releaseAt?: number | undefined;
  includedAt?: number | undefined;
  at: number;
  amount: string;
  amountClass: string;
  pill: SentPill;
  inFlight: boolean;
  note: string | undefined;
  details: ReactNode;
}

type ActivityRow = RowView & { key: string };

function Row(props: Pick<ActivityListProps, "now" | "labelOf"> & {
  view: RowView;
  expanded: boolean;
  onToggle: () => void;
}) {
  const { view, now } = props;
  return (
    <>
      <div className="row-grid">
        <span className={`kind-icon ${view.releaseAt === undefined ? view.tone : "delayed"}`} aria-hidden="true">
          <Icon name={view.icon} />
        </span>
        <div className="row-main">
          <div className="row-title">
            <span>{view.title}</span>
            {view.party !== undefined && (
              <CopyChip {...view.party} explore="account" label={props.labelOf(view.party.value)} plain />
            )}
            {view.more > 0 && <span className="label">+{view.more} more</span>}
          </div>
          <div className="row-meta label">
            {view.hash !== undefined && (
              <CopyChip explore="tx" value={view.hash} what="transaction hash" plain />
            )}
            {view.pill === "Pending" ? <span>{timeAgo(view.at, now)}</span> :
              <span>{view.where} · {timeAgo(view.at, now)}</span>}
          </div>
        </div>
        <div className="row-end">
          {view.amount && <span className={`amount ${view.amountClass}`}>{view.amount}</span>}
          <span className={`activity-status ${PILL_CLASS[view.pill]}`}>
            {view.pill === "Pending" ? "Awaiting block" : view.pill}
          </span>
        </div>
        <button
          type="button"
          className="icon-btn"
          aria-expanded={props.expanded}
          aria-label={props.expanded ? "Hide details" : "Show details"}
          onClick={props.onToggle}
        >
          <Icon name="down" className={props.expanded ? "chevron open" : "chevron"} />
        </button>
      </div>
      {view.releaseAt !== undefined && (
        <div className="delay-progress">
          {view.includedAt !== undefined && view.releaseAt > view.includedAt && (
            <progress aria-label="Elapsed transfer delay" max={view.releaseAt - view.includedAt}
              value={Math.max(0, Math.min(view.releaseAt, Math.floor(now / 1000)) - view.includedAt)} />
          )}
          <Countdown at={view.releaseAt} now={now} />
        </div>
      )}
      {props.expanded && (
        <div className="details">
          {view.pill === "Pending" && <Cell label="Status">{view.where}</Cell>}
          {view.note !== undefined && <div className="note-text">{view.note}</div>}
          {view.details}
        </div>
      )}
    </>
  );
}

function rowView(props: ActivityListProps & { item: ActivityItem }): RowView {
  const { item } = props;
  switch (item.kind) {
    case "sent":
    case "minted":
      return sentView(item, props);
    case "received":
      return receivedView(item.change, item.amount, item.besideMyTransfer, props);
    case "elsewhere":
      return {
        icon: "out",
        tone: "out",
        title: "Sent from somewhere else",
        party: undefined,
        more: 0,
        hash: undefined,
        where: blockWhere(item.change.height),
        at: item.change.seenAt,
        amount: formatDelta(BigInt(item.change.delta)),
        amountClass: "",
        pill: "Included",
        inFlight: false,
        note: `The nonce went from ${item.change.nonceBefore} to ${item.change.nonceAfter} without a transaction this browser sent. Is someone else using this account?`,
        details: <BlockCell height={item.change.height} />,
      };
    case "replaced":
      return {
        icon: "undo",
        tone: "replaced",
        title: <>Block <BlockLink height={item.change.height} /> was replaced</>,
        party: undefined,
        more: 0,
        hash: undefined,
        where: "another block at its height",
        at: item.change.seenAt,
        amount: formatDelta(BigInt(item.change.delta)),
        amountClass: "",
        pill: "Replaced",
        inFlight: false,
        note: `Another block at that height changed the balance${
          item.change.nonceAfter === item.change.nonceBefore
            ? ""
            : ` and the nonce (${item.change.nonceBefore} → ${item.change.nonceAfter})`
        }. Balances alone cannot tell what each block held.`,
        details: undefined,
      };
  }
}

function sentView(item: Extract<ActivityItem, { kind: "sent" | "minted" }>, props: ActivityListProps): RowView {
  const { entry } = item;
  const mint = item.kind === "minted";
  // A mint's sender is the faucet, whose nonce the wallet does not read.
  const state = sentState(entry, mint ? undefined : props.sender, mint ? undefined : item.cancellation);
  const setup = entry.kind === "setup";
  const sign = mint ? "+" : "−";
  const void_ =
    state.pill === "Replaced" || state.pill === "Refused" || state.pill === "Dropped" || state.pill === "Canceled";
  const status = entry.status?.kind === "included" ? entry.status : undefined;
  const block = status && props.held.get(status.height);
  // Only measure elapsed time from the block on the receipt, even across a fork.
  const includedAt = block && block.hash === status?.blockHash ? block.timestamp : undefined;
  const recipients = recipientsOf(entry);
  const first = recipients[0];
  const whom = recipients.length > 1 ? ` ${recipients.length} accounts` : "";
  if (entry.kind === "change" || entry.kind === "alert") return actionView(entry, state, void_, status, props);
  return {
    icon: state.pill === "Refused" ? "x" : void_ ? "undo" : state.inFlight ? "clock" : mint ? "plus" : "out",
    tone: state.pill === "Refused" ? "refused" : void_ ? "replaced" : state.inFlight ? "pending" : mint ? "mint" : "out",
    title: setup ? "Guardian setup" : first === undefined ? "Transfer without recipients" : mint
      ? <ExplorerLink kind="account" value={entry.from}>{state.pill === "Refused"
        ? "Mint refused"
        : void_
          ? "Mint not included"
          : state.inFlight
            ? "Minting from the faucet"
            : "Minted from the faucet"}</ExplorerLink>
      : !void_ && recipients.length === 1 ? "To"
      : `${void_ ? "Not sent to" : state.inFlight ? "Sending to" : "Sent to"}${whom}`,
    party: mint || first === undefined ? undefined : { value: first, what: "recipient address" },
    more: recipients.length > 1 ? recipients.length - 1 : 0,
    hash: entry.hash,
    where: status ? blockWhere(status.height) : state.where,
    includedAt,
    releaseAt: state.pill === "Delayed" ? status?.delayed?.releaseAt : undefined,
    at: entry.sentAt,
    amount: first === undefined ? "" : `${sign}${formatAmount(entry.amount)}`,
    amountClass: void_ ? "void" : mint ? "plus" : "",
    pill: state.pill,
    inFlight: state.inFlight,
    note: state.pill === "Pending" && entry.kind === "transfer"
      ? "If a delay applies, the countdown starts when a block includes the transfer."
      : state.note,
    details: (
      <>
        <Cell wide label="Transaction">
          <CopyFull explore="tx" value={entry.hash} what="transaction hash" />
        </Cell>
        <Cell wide label={mint ? `From the ${entry.fromLabel.replace(/^Faucet/, "faucet")}` : "From"}>
          <CopyFull explore="account" value={entry.from} what={mint ? "faucet address" : "sender address"} />
        </Cell>
        {entry.transfers.length === 1 && first !== undefined ? (
          <Cell wide label="To">
            <CopyFull explore="account" value={first} what="recipient address" />
          </Cell>
        ) : (
          entry.transfers.map((transfer, index) => (
            <Cell
              key={`${transfer.to}-${index}`}
              wide
              label={`Transfer ${index + 1} of ${entry.transfers.length} · ${formatAmount(transfer.amount)}`}
            >
              <CopyFull explore="account" value={transfer.to} what={`recipient ${index + 1} address`} />
            </Cell>
          ))
        )}
        <Cell label="Nonce">
          <span className="num">{entry.nonce}</span>
        </Cell>
        <FeeCell entry={entry} />
        {status !== undefined && (
          <Cell label="Block">
            <PositionLink height={status.height} position={status.position} head={props.headHeight} depth={status.depth} />
          </Cell>
        )}
        {status?.delayed?.blockHeight !== undefined && (
          <Cell label={status.delayed.state === "dropped" ? "Dropped in block" : "Released in block"}>
            <BlockLink height={status.delayed.blockHeight} />
          </Cell>
        )}
        {entry.payout === undefined && (
          <Cell label="Signed in">
            <span className="num">{(entry.signingMs / 1_000).toFixed(2)} s</span>
          </Cell>
        )}
        {entry.coSignedBy !== undefined && <Cell label="Co-signed by">{entry.coSignedBy}, its guardian</Cell>}
        {entry.fault !== undefined && <Cell label="Fault, on purpose">{entry.fault}</Cell>}
      </>
    ),
  };
}

/** A policy change or an alert this browser sent: it pays no one, and moves the account's nonce. */
function actionView(
  entry: SentTransaction,
  state: ReturnType<typeof sentState>,
  void_: boolean,
  status: Extract<SentTransaction["status"], { kind: "included" }> | undefined,
  props: ActivityListProps,
): RowView {
  const alert = entry.kind === "alert";
  const [subject, inProgress, included] = alert
    ? ["Alert", "Raising an alert", "Raised an alert"]
    : entry.cancellation
      ? ["Cancellation", "Canceling transfers", "Cancellation included"]
      : ["Policy change", "Changing the policy", "Changed the policy"];
  const what = alert ? (entry.alertLevel === 0 ? "Clear alert" : `Set alert to level ${entry.alertLevel ?? "?"}`) : (entry.change ?? []).join(". ");
  return {
    icon: state.pill === "Refused" ? "x" : void_ ? "undo" : state.inFlight ? "clock" : "out",
    tone: state.pill === "Refused" ? "refused" : void_ ? "replaced" : state.inFlight ? "pending" : "out",
    title: state.pill === "Refused" ? subject + " refused"
      : void_ ? subject + " not included"
      : state.inFlight ? inProgress : included,
    party: undefined,
    more: 0,
    hash: entry.hash,
    where: status ? blockWhere(status.height) : state.where,
    at: entry.sentAt,
    amount: "",
    amountClass: "",
    pill: state.pill,
    inFlight: state.inFlight,
    note: state.note,
    details: (
      <>
        <Cell wide label="Transaction">
          <CopyFull explore="tx" value={entry.hash} what="transaction hash" />
        </Cell>
        <Cell wide label={alert ? "Alert" : "Change"}>
          {what}
        </Cell>
        <Cell label="Nonce">
          <span className="num">{entry.nonce}</span>
        </Cell>
        <FeeCell entry={entry} />
        {status !== undefined && (
          <Cell label="Block">
            <PositionLink height={status.height} position={status.position} head={props.headHeight} depth={status.depth} />
          </Cell>
        )}
        <Cell label="Signed in">
          <span className="num">{(entry.signingMs / 1_000).toFixed(2)} s</span>
        </Cell>
        {entry.coSignedBy !== undefined && <Cell label="Co-signed by">{entry.coSignedBy}, its guardian</Cell>}
        {entry.fault !== undefined && <Cell label="Fault, on purpose">{entry.fault}</Cell>}
      </>
    ),
  };
}

function receivedView(
  change: BalanceChange,
  amount: string,
  besideMyTransfer: boolean,
  props: ActivityListProps,
): RowView {
  const result = props.incoming(change);
  const incomplete = typeof result === "object" && "partial" in result;
  const lookup = incomplete ? result.partial : result;
  const transfers = Array.isArray(lookup) ? lookup : undefined;
  const senders = new Set(transfers?.map((transfer) => transfer.sender));
  const only = !incomplete && transfers?.length === 1 ? transfers[0] : undefined;
  const oneSender = !incomplete && transfers !== undefined && transfers.length > 0 && senders.size === 1 ? transfers[0]?.sender : undefined;
  const notes: string[] = [];
  if (incomplete) notes.push("Some transaction bodies are unavailable. Only known transfers are shown.");
  switch (lookup) {
    case "reading":
      notes.push("Reading the block for who sent it…");
      break;
    case "too old":
      notes.push("Older than the changes the wallet looks up, so who sent it is not shown.");
      break;
    case "too wide":
      notes.push(
        `The wallet identifies senders only for changes spanning at most ${BLOCKS_PER_LOOKUP} blocks.`,
      );
      break;
    case "unavailable":
      notes.push("The chain no longer has its block, as after a devnet restart, so who sent it is not shown.");
      break;
    case "replaced":
      notes.push("A reorganization replaced its block since the wallet saw it, so who sent it is not shown.");
      break;
    case "no bodies":
      notes.push("Some transaction bodies are unavailable, so the wallet could not identify the sender.");
      break;
    default:
      if (lookup.length === 0) {
        notes.push("No transfer to this account was found in its block: it may have been replaced since.");
      }
  }
  if (besideMyTransfer) {
    notes.push("This balance change also holds a transaction of yours, so this is the amount received net of its fee.");
  }
  return {
    icon: "in",
    tone: "in",
    title:
      !incomplete && transfers !== undefined && transfers.length > 1
        ? `Received ${transfers.length} transfers${oneSender === undefined ? "" : " from"}`
        : oneSender === undefined
          ? "Received"
          : "Received from",
    party: oneSender === undefined ? undefined : { value: oneSender, what: "sender address" },
    more: 0,
    hash: only?.txHash,
    where: receivedWhere(change, incomplete ? undefined : transfers),
    at: change.seenAt,
    amount: formatDelta(BigInt(amount)),
    amountClass: "plus",
    pill: "Included",
    inFlight: false,
    note: notes.length === 0 ? undefined : notes.join(" "),
    details:
      transfers === undefined || transfers.length === 0 ? (
        <BlockCell height={change.height} />
      ) : (
        transfers.map((transfer, index) => (
          <TransferCells key={`${transfer.txHash}-${index}`} transfer={transfer} {...props} />
        ))
      ),
  };
}

function TransferCells(props: ActivityListProps & { transfer: IncomingTransfer }) {
  const { transfer } = props;
  return (
    <>
      <Cell wide label="Transaction">
        <CopyFull explore="tx" value={transfer.txHash} what="transaction hash" />
      </Cell>
      <Cell wide label="From">
        <CopyFull explore="account" value={transfer.sender} what="sender address" />
      </Cell>
      <Cell label="Amount">
        <span className="num">{formatAmount(transfer.amount)}</span>
      </Cell>
      <Cell label={transfer.releasedAt === undefined ? "Block" : "Included in block"}>
        <PositionLink height={transfer.height} position={transfer.position} head={props.headHeight} />
      </Cell>
      {transfer.releasedAt !== undefined && (
        <Cell label="Released in block">
          <BlockLink height={transfer.releasedAt}>{`${transfer.releasedAt.toLocaleString("en-US")}${depthText(transfer.releasedAt, props.headHeight)}`}</BlockLink>
        </Cell>
      )}
    </>
  );
}

function PositionLink({ height, position, head, depth }: {
  height: number;
  position: number;
  head: number | undefined;
  depth?: number;
}) {
  return (
    <BlockLink height={height}>
      {height.toLocaleString("en-US")} · position {position}{depthText(height, head, depth)}
    </BlockLink>
  );
}

function BlockCell(props: { height: number }) {
  return (
    <Cell label="Block">
      <BlockLink height={props.height} />
    </Cell>
  );
}

/** The most `entry` could pay; nothing for a payout, whose fee the wallet does not know. */
function FeeCell({ entry }: { entry: SentTransaction }) {
  return entry.maxFee !== undefined && (
    <Cell label="Fee, at most">
      <span className="num">{formatAmount(entry.maxFee)}</span>
    </Cell>
  );
}

function Cell(props: { label: string; wide?: boolean; children: ReactNode }) {
  return (
    <div className={props.wide ? "cell wide" : "cell"}>
      <span className="label">{props.label}</span>
      {props.children}
    </div>
  );
}

/**
 * Where a received change happened: the block that paid the transfers found for it (the one
 * that released a transfer that waited), else its block, or the blocks it may have come in when
 * the wallet read the account across several.
 */
function receivedWhere(change: BalanceChange, transfers: IncomingTransfer[] | undefined): ReactNode {
  const heights = [...new Set(transfers?.map((transfer) => transfer.releasedAt ?? transfer.height))];
  if (heights.length === 1 && heights[0] !== undefined) return blockWhere(heights[0]);
  if (heights.length > 1) {
    return <>blocks {heights.map((height, i) => (
      <Fragment key={height}>{i > 0 && ", "}<BlockLink height={height} /></Fragment>
    ))}</>;
  }
  return change.height - change.heightBefore > 1
    ? <>blocks <BlockLink height={change.heightBefore + 1} />–<BlockLink height={change.height} /></>
    : blockWhere(change.height);
}

/**
 * " · N deep" for a block at `height` under a head at `headHeight` (1 is the head), or `fallback`
 * without a head; nothing for a block above the head, which the current chain does not have.
 */
function depthText(height: number, headHeight: number | undefined, fallback?: number): string {
  if (headHeight === undefined) return fallback === undefined ? "" : ` · ${fallback} deep`;
  return height > headHeight ? "" : ` · ${headHeight - height + 1} deep`;
}

function blockWhere(height: number) {
  return <BlockLink height={height}>block {height.toLocaleString("en-US")}</BlockLink>;
}

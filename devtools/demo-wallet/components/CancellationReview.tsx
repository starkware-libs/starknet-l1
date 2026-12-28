import type { ActiveAccount } from "@/lib/accounts";
import { formatAmount } from "@/lib/amounts";
import { DELAY_SECONDS, formatDuration } from "@/lib/duration";
import { ruleSigners } from "@/lib/policyChange";
import { shortAddress } from "@/lib/recipient";
import type { SentTransaction } from "@/lib/sentLog";
import type { Triplet } from "@/lib/signer/protocol";

import { Icon } from "./Icons";

/** A delayed transaction consumes waiting fees even when it has no recipients. */
export type WaitingTransaction = Pick<SentTransaction, "nonce" | "transfers">;

export function CancellationReview(props: {
  account: ActiveAccount;
  transactions: WaitingTransaction[];
  labelOf: (address: string) => string;
  rule: Triplet;
  watcherDelayLevel: number | undefined;
  replaces: boolean;
}) {
  const baseDelay = DELAY_SECONDS[props.rule.delayLevel]!;
  const delay = Math.max(baseDelay, DELAY_SECONDS[props.watcherDelayLevel ?? 0]!);
  return (
    <div className="policy-review cancellation-review">
      <header>
        <div className="title-line">
          <span className="policy-mark"><Icon name="undo" size={22} /></span>
          <div>
            <h2 id="policy-title">Cancel all waiting transfers?</h2>
            <div className="byline">{props.account.label} · {shortAddress(props.account.address)}</div>
          </div>
        </div>
      </header>
      <div className="note warn policy-warning">
        <Icon name="alert" size={17} />
        <div>
          <strong>{delay === 0
            ? "Cancellation adds no extra delay"
            : `Outgoing transfers will be blocked for ${delayDuration(delay)}`}</strong>
          <p>{delay === 0
            ? "Your usual transfer rules still apply, including any delay before funds are released."
            : "The wait starts when a block includes the cancellation. You can still receive funds."}</p>
          {props.watcherDelayLevel !== undefined && <p>
            {delay > baseDelay
              ? "A watchtower alert sets this delay. Further alerts can extend the wait."
              : "Watchtower alerts can extend the wait."}
          </p>}
          {props.replaces && <p>This also replaces your pending policy change.</p>}
        </div>
      </div>
      <p>
        Resubmitting your current policy cancels every transfer still waiting for release, even if
        it’s missing from this list or marked Uncertain. It can’t reverse released transfers.
      </p>
      {props.transactions.length === 0 ? (
        <p role="alert" className="error">No transfers are still waiting in Activity. Go back to check their status.</p>
      ) : (
        <>
          <strong>Waiting transfers shown here</strong>
          <ul className="review-transfers">
            {props.transactions.flatMap(({ nonce, transfers }) =>
              transfers.length === 0 ? (
                <li key={nonce}>
                  <Icon name="clock" size={16} />
                  <span>Transfer without recipients · Nonce {nonce}</span>
                </li>
              ) : transfers.map(({ to, amount }) => (
                <li key={`${nonce}-${to}`}>
                  <Icon name="clock" size={16} />
                  <span title={to}>{props.labelOf(to)}</span>
                  <span className="spacer" />
                  <strong className="num">{formatAmount(amount)}</strong>
                </li>
              ))
            )}
          </ul>
        </>
      )}
      <div className="policy-item">
        Approval
        <strong>{!props.rule.guardianRequired && props.rule.ownerThreshold === 1 ? "Owner only" : ruleSigners(props.rule)}</strong>
      </div>
    </div>
  );
}

function delayDuration(seconds: number) {
  return formatDuration(seconds).replace(/ min$/, " minutes").replace(/ h$/, " hours");
}

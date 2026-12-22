import { useRef, useState } from "react";
import { type ActiveAccount, signsWithDevnetKey } from "@/lib/accounts";
import { formatAmount } from "@/lib/amounts";
import { errorText } from "@/lib/errorText";
import { type GuardianWallet, type SigningPlan, reviewRequest } from "@/lib/guardian";
import { describeRule } from "@/lib/policyChange";
import type { ActionPreview, ReviewPreview } from "@/lib/signer/protocol";
import { CopyChip, CopyFull } from "./Copy";
import { ExplorerLink } from "./ExplorerLink";
import { Icon } from "./Icons";
import { PolicyComparison } from "./PolicyComparison";
import { Portrait } from "./Watchtowers";

function ImportButton({ label, busy, onFile }: { label: string; busy: boolean; onFile: (file: File) => void }) {
  const input = useRef<HTMLInputElement>(null);
  return (
    <>
      <button className="btn" disabled={busy} onClick={() => input.current?.click()}>
        {label}
      </button>
      <input
        type="file"
        hidden
        ref={input}
        aria-label={label + " file"}
        accept="application/json,.json"
        onChange={(e) => {
          const file = e.target.files?.[0];
          e.target.value = "";
          if (file) onFile(file);
        }}
      />
    </>
  );
}

function SignerLine({
  account,
  role,
  source,
}: {
  account: { label: string; address: string };
  role: string;
  source: string;
}) {
  return (
    <div className="sign-line">
      <Portrait address={account.address} known={source !== "Other wallet"} />
      <span>
        <strong><ExplorerLink kind="account" value={account.address}>{account.label}</ExplorerLink></strong>
        <span className="small">{role}</span>
      </span>
      <span className={source === "Verified" ? "tag ready" : "tag"}>{source}</span>
    </div>
  );
}

export function FeeEstimate({ preview }: { preview: ReviewPreview }) {
  return (
    <>
      <dt>{preview.signersPending ? "Fee" : "Estimated fee"}</dt>
      <dd>{preview.signersPending ? "Awaiting signing keys" : formatAmount(preview.estimatedFee)}</dd>
    </>
  );
}

export function SigningActions(props: {
  plan: SigningPlan;
  onPreview: (preview: ActionPreview) => void;
  signing: boolean;
  disabled: boolean;
  unchecked: boolean;
  scheme?: string;
  onBack: () => void;
  onConfirm: (approval?: string) => void;
}) {
  const { owner, guardian, request, external, counts } = props.plan;
  const alone = request.signingMode === "guardian";
  const devnetGuardian = guardian !== undefined && signsWithDevnetKey(guardian);
  const numKeys = counts.numOwnerSignatures + counts.numGuardianSignatures;
  const withKeys = (role: string, count: number) => (count > 1 ? `${role} · ${count} keys` : role);
  const policy = request.action.kind === "changePolicy";
  const [hash, setHash] = useState<string>();
  const [approval, setApproval] = useState<string>();
  const [reading, setReading] = useState(false);
  const [error, setError] = useState<string>();
  const busy = props.signing || reading;
  async function exchange(file?: File) {
    if (!external) return;
    setReading(true);
    setError(undefined);
    try {
      if (file) setApproval(await external.verify(file, props.onPreview));
      else setHash(await external.download());
    } catch (e) {
      setError(errorText(e));
    } finally {
      setReading(false);
    }
  }
  function actionLabel() {
    if (props.unchecked) return "Send unchecked";
    if (approval) return alone ? "Submit approval" : "Sign & send";
    if (alone) return "Sign as the guardian";
    if (numKeys === 1) return "Confirm";
    return numKeys === 2 && guardian ? "Sign with both keys" : `Sign with ${numKeys} keys`;
  }
  return (
    <>
      {guardian && (
        <div className="signers">
          <h3>{policy ? "Who signs this change" : "Signatures"}</h3>
          {!alone && <SignerLine account={owner} role={withKeys("Owner", counts.numOwnerSignatures)} source="This wallet" />}
          <SignerLine
            account={guardian}
            role={withKeys(policy ? "Current guardian" : "Guardian", counts.numGuardianSignatures)}
            source={
              approval
                ? "Verified"
                : external
                  ? "Other wallet"
                  : devnetGuardian
                    ? "Devnet key"
                    : "This wallet"
            }
          />
          <details className="address-toggle">
            <summary>
              Full guardian address <Icon name="down" size={14} />
            </summary>
            <CopyFull explore="account" value={guardian.address} what="guardian address" />
          </details>
          {devnetGuardian && <p className="small">Anyone can derive this funded devnet key.</p>}
          {!external && !alone && (
            <p className="small">
              One confirmation signs with {numKeys === 2 ? "both" : `all ${numKeys}`} keys and sends the transaction.
            </p>
          )}
          {alone && (
            <p className="note warn">
              The guardian’s {counts.numGuardianSignatures > 1 ? "signatures" : "signature"} alone{" "}
              {counts.numGuardianSignatures > 1 ? "authorize" : "authorizes"} this transaction.
            </p>
          )}
        </div>
      )}
      {external && (
        <div className="transcript">
          {hash && (
            <div className="around">
              Transaction hash <CopyChip explore="tx" value={hash} what="transaction hash" />
            </div>
          )}
          <div className="around">
            From <CopyChip explore="account" value={owner.address} what="owner address" />
          </div>
          <div className="around">
            Nonce <span>{request.nonce}</span>
          </div>
          <p>
            {approval
              ? "Approval verified against this transaction and the guardian’s keys in force."
              : "Send the request file to your guardian. Ask them to choose Approve as guardian in their wallet, then import their reply here. Keep this review open."}
          </p>
        </div>
      )}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="sheet-actions signing-actions">
        <button className="btn" disabled={busy} onClick={props.onBack}>
          Back
        </button>
        {external && !approval ? (
          <>
            <button
              className={hash ? "btn" : "btn primary"}
              disabled={busy || props.disabled}
              onClick={() => exchange()}
            >
              {hash ? "Download again" : "Request approval"}
            </button>
            {hash && <ImportButton label="Import approval" busy={busy} onFile={exchange} />}
          </>
        ) : (
          <button
            className={props.unchecked ? "btn warn big" : "btn primary big"}
            disabled={busy || props.disabled}
            onClick={() => props.onConfirm(approval)}
          >
            {props.signing
              ? props.scheme
                ? "Signing with " + props.scheme + "…"
                : "Signing as the guardian…"
              : actionLabel()}
          </button>
        )}
      </div>
    </>
  );
}

export function GuardianApproval({
  wallet,
  me,
  labelOf,
  onClose,
}: {
  wallet: GuardianWallet;
  me: ActiveAccount;
  labelOf: (address: string) => string;
  onClose: () => void;
}) {
  const [review, setReview] = useState<Awaited<ReturnType<typeof reviewRequest>>>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  async function read(file?: File) {
    setBusy(true);
    setError(undefined);
    try {
      if (file) setReview(await reviewRequest(wallet, file, me));
      else if (review) {
        await review.approve();
        onClose();
      }
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }
  const tx = review?.tx;
  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="approve-title">
      <div className="sheet guardian-approval">
        <div className="title-line">
          <span className="policy-mark">
            <Icon name="shield" size={22} />
          </span>
          <div>
            <h2 id="approve-title">Approve as guardian</h2>
            <div className="byline">
              {me.label} · Network {wallet.network.networkId}
            </div>
          </div>
        </div>
        <CopyFull explore="account" value={me.address} what="guardian address" />
        {review && tx ? (
          <>
            <h3>From <ExplorerLink kind="account" value={tx.sender}>{labelOf(tx.sender)}</ExplorerLink></h3>
            <CopyFull explore="account" value={tx.sender} what="sender address" />
            {tx.proposedPolicy ? (
              <>
                <PolicyComparison
                  guardianReview
                  before={review.before}
                  after={tx.proposedPolicy}
                  account={labelOf(tx.sender)}
                  labelOf={labelOf}
                  cancelOnly={false}
                />
                <p className="note warn">
                  This change cancels all waiting transfers and replaces any pending policy change.
                </p>
              </>
            ) : (
              <>
                <h3>Transfers</h3>
                {tx.transfers.length === 0 && <p>No recipients. The sender pays the fee.</p>}
                {tx.transfers.map(({ amount, recipient }) => (
                  <div key={recipient}>
                    <strong>{formatAmount(amount)}</strong> to{" "}
                    <CopyFull explore="account" value={recipient} what="recipient address" />
                  </div>
                ))}
              </>
            )}
            <dl className="facts">
              <dt>Rule {(tx.tripletIndex ?? 0) + 1}</dt>
              <dd>{describeRule(review.row)}</dd>
              {review.preview.waits && (
                <>
                  <dt>Payment</dt>
                  <dd>Delayed</dd>
                </>
              )}
              <dt>Guardian keys</dt>
              <dd>{review.numGuardianSignatures}</dd>
              <dt>Price per gas</dt>
              <dd>{formatAmount(tx.price)}</dd>
              <FeeEstimate preview={review.preview} />
              {!review.preview.signersPending && (
                <>
                  <dt>Maximum fee</dt>
                  <dd>{formatAmount(review.preview.maxFee)}</dd>
                </>
              )}
              <dt>Nonce</dt>
              <dd>{tx.nonce}</dd>
            </dl>
            {tx.metadata && (
              <p>
                Metadata <CopyFull value={tx.metadata} what="metadata" />
              </p>
            )}
            <div className="transcript">
              Transaction hash <CopyFull explore="tx" value={tx.hash} what="transaction hash" />
            </div>
            {review.row.ownerThreshold === 0 && (
              <p className="note warn">
                Anyone with this signed file can submit the transaction without an owner signature.
              </p>
            )}
            <p>Return the signed approval file to the requester. This wallet won’t submit it.</p>
          </>
        ) : (
          <p>Open the request file from the account you guard to review the transaction.</p>
        )}
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        <div className="sheet-actions">
          <button className="btn" disabled={busy} onClick={onClose}>
            {review ? "Decline" : "Cancel"}
          </button>
          {review ? (
            <button className="btn primary" disabled={busy} onClick={() => read()}>
              {busy ? "Signing…" : "Sign & return"}
            </button>
          ) : (
            <ImportButton label="Open request" busy={busy} onFile={read} />
          )}
        </div>
      </div>
    </div>
  );
}

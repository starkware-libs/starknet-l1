"use client";

import { CopyChip, CopyFull } from "./Copy";
import { errorText } from "@/lib/errorText";
import { useEffect, useRef, useState } from "react";

import { type ActiveAccount, fundedKeyRef } from "@/lib/accounts";
import { describeAmountInputError, formatAmount, formatStrkValue, parseAmountInput } from "@/lib/amounts";
import { DEFAULT_MINT_AMOUNT, MAX_MINT_AMOUNT, MAX_MINT_ATTEMPTS, isFaucetBusy } from "@/lib/faucet";
import { accountIn, type AccountState, type FeeParams, type NodeApi } from "@/lib/nodeApi";
import { type SentTransaction, describeSent } from "@/lib/sentLog";
import type { SignerClient } from "@/lib/signer/signerClient";
import { waitForNewHead } from "@/lib/waitForHead";

interface MintSheetProps {
  api: NodeApi;
  signer: SignerClient;
  networkId: number;
  feeParams: FeeParams;
  schemes: readonly string[];
  /** The funded index of the faucet that pays the mint. */
  faucetIndex: number;
  /** The network's block interval in seconds: how long to wait for a block. */
  blockIntervalSeconds: number;
  /** The account that receives the mint. */
  me: ActiveAccount;
  onClose: () => void;
  onMinted: (sent: SentTransaction) => void;
}

type Step =
  | { kind: "form"; error: string | undefined }
  | { kind: "working"; message: string }
  | { kind: "done"; sent: SentTransaction }
  | { kind: "failed"; reason: string };

/**
 * Mint: a transfer from the devnet's faucet, a genesis-funded account whose key every wallet
 * derives, to the person's own account. The faucet pays the fee.
 */
export function MintSheet(props: MintSheetProps) {
  const faucetKey = fundedKeyRef(props.networkId, props.schemes, props.faucetIndex);
  const [amountText, setAmountText] = useState(formatStrkValue(DEFAULT_MINT_AMOUNT));
  const [faucet, setFaucet] = useState<{ address: string; state: AccountState | undefined }>();
  const [step, setStep] = useState<Step>({ kind: "form", error: undefined });

  // A read that finishes after the sheet closed changes nothing.
  const open = useRef(false);

  async function loadFaucet() {
    try {
      const key = await props.signer.loadKey(faucetKey);
      const state = (await props.api.accounts([key.address])).get(key.address);
      if (open.current) setFaucet({ address: key.address, state: state instanceof Error ? undefined : state });
    } catch (error) {
      if (open.current) setStep({ kind: "failed", reason: `Cannot load the faucet: ${errorText(error)}` });
    }
  }

  useEffect(() => {
    open.current = true;
    void loadFaucet();
    return () => {
      open.current = false;
    };
    // The faucet is read when the sheet opens, and again from Try again when that read failed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  function tryAgain() {
    setStep({ kind: "form", error: undefined });
    // Without the faucet, Mint stays disabled: read it again rather than leave the form dead.
    if (faucet === undefined) void loadFaucet();
  }

  async function mint() {
    const parsed = parseAmountInput(amountText);
    if ("error" in parsed) {
      setStep({ kind: "form", error: describeAmountInputError(parsed.error) });
      return;
    }
    if (BigInt(parsed.amount) > MAX_MINT_AMOUNT) {
      setStep({ kind: "form", error: `Mint at most ${formatAmount(MAX_MINT_AMOUNT)} at a time.` });
      return;
    }
    if (faucet === undefined) {
      return;
    }
    const blockMs = props.blockIntervalSeconds * 1_000;
    // Someone else's mint holds the faucet this block: say so, and wait for the next one.
    const waitForFaucet = async (headHash: string, attempt: number) => {
      setStep({
        kind: "working",
        message: `The faucet is busy this block: someone else is minting. Trying again at the next block, attempt ${attempt + 1} of ${MAX_MINT_ATTEMPTS}.`,
      });
      await waitForNewHead(() => props.api.head(), headHash, 3 * blockMs);
    };
    setStep({ kind: "working", message: "Signing with the faucet's key…" });
    try {
      for (let attempt = 1; attempt <= MAX_MINT_ATTEMPTS; attempt++) {
        const head = await props.api.head();
        const states = await props.api.accounts([faucet.address, props.me.address], head.hash);
        const faucetState = accountIn(states, faucet.address);
        const request = {
          network: props.networkId,
          nonce: faucetState.nonce,
          price: props.feeParams.minPrice,
          transfers: [{ recipient: props.me.address, amount: parsed.amount }],
        };
        const preview = await props.signer.previewTransfer(
          faucetKey,
          request,
          accountIn(states, props.me.address).exists ? [] : [props.me.address],
          faucetState.balance,
        );
        if (preview.balanceAfter === null) {
          setStep({ kind: "failed", reason: `The faucet holds ${formatAmount(faucetState.balance)}, not enough for this mint and its fee.` });
          return;
        }
        const signed = await props.signer.signTransfer(faucetKey, request);
        // Internal errors and missing replies both leave the submission unconfirmed.
        // Stamped before the request: a block can land, and the poll see it, while it is under way.
        const sentAt = Date.now();
        const answer = await props.api.submitSigned(signed.raw, signed.hash);
        if (answer.kind === "accepted" || answer.kind === "unconfirmed") {
          const sent: SentTransaction = {
            kind: "mint",
            hash: signed.hash,
            fromLabel: `Faucet (account ${props.faucetIndex})`,
            from: faucet.address,
            nonce: request.nonce,
            transfers: [{ to: props.me.address, amount: parsed.amount }],
            amount: parsed.amount,
            gas: preview.gas,
            maxFee: preview.maxFee,
            sentAt,
            signingMs: Math.round(signed.signingMs),
            answer,
            status: undefined,
          };
          props.onMinted(sent);
          setStep({ kind: "done", sent });
          return;
        }
        if (!isFaucetBusy(answer) || attempt === MAX_MINT_ATTEMPTS) {
          setStep({ kind: "failed", reason: `The node refused the mint: ${answer.reason}` });
          return;
        }
        await waitForFaucet(head.hash, attempt);
      }
    } catch (error) {
      setStep({ kind: "failed", reason: errorText(error) });
    }
  }

  return (
    <div className="overlay" role="dialog" aria-modal="true" aria-labelledby="mint-title">
      <div className="sheet">
        <h2 id="mint-title">Mint</h2>
        <div className="step">Tokens from the devnet&apos;s faucet, to {props.me.label}</div>

        {step.kind === "form" && (
          <>
            <div className="field">
              <label htmlFor="mint-amount">Amount (STRK)</label>
              <input
                id="mint-amount"
                value={amountText}
                onChange={(event) => setAmountText(event.target.value)}
                inputMode="decimal"
                autoComplete="off"
              />
              <span className="hint">At most {formatAmount(MAX_MINT_AMOUNT)} at a time.</span>
            </div>
            <dl className="facts">
              <dt>From the faucet</dt>
              <dd>
                Account {props.faucetIndex}{" "}
                {faucet === undefined ? "…" : <CopyChip explore="account" value={faucet.address} what="faucet address" />}
              </dd>
              <dt className="small">Faucet balance</dt>
              <dd className="small">{faucet?.state === undefined ? "…" : formatAmount(faucet.state.balance)}</dd>
              <dt className="small">Fee</dt>
              <dd className="small">The faucet pays it</dd>
            </dl>
            <p className="note">
              Every wallet mints from this one account, whose key anyone on the devnet can derive. It sends one
              transaction per block, so when two people mint at once, one waits a block.
            </p>
            {step.error !== undefined && <p className="error">{step.error}</p>}
            <div className="sheet-actions">
              <button className="btn" onClick={props.onClose}>
                Cancel
              </button>
              <button className="btn primary big" onClick={mint} disabled={faucet === undefined}>
                Mint
              </button>
            </div>
          </>
        )}

        {step.kind === "working" && <p className="note">{step.message}</p>}

        {step.kind === "done" && (
          <>
            {step.sent.answer.kind === "unconfirmed" ? (
              <p className="note">
                The mint of {formatAmount(step.sent.amount)} is unconfirmed ({step.sent.answer.reason}).
                The wallet asks for its status, and Activity shows whether it lands.
              </p>
            ) : (
              <p>
                Minted {formatAmount(step.sent.amount)}. {describeSent(step.sent)}: Activity shows when it reaches your
                balance.
              </p>
            )}
            <CopyFull explore="tx" value={step.sent.hash} what="transaction hash" />
            <div className="sheet-actions">
              <button className="btn primary big" onClick={props.onClose}>
                Done
              </button>
            </div>
          </>
        )}

        {step.kind === "failed" && (
          <>
            <p className="error">{step.reason}</p>
            <div className="sheet-actions">
              <button className="btn" onClick={props.onClose}>
                Close
              </button>
              <button className="btn primary big" onClick={tryAgain}>
                Try again
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}


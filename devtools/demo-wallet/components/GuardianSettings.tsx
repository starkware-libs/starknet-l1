import { useEffect, useState } from "react";
import { type ActiveAccount, type Guardian, signsWithDevnetKey } from "@/lib/accounts";
import { errorText } from "@/lib/errorText";
import type { GuardianWallet } from "@/lib/guardian";
import { type PolicyForm, delayText } from "@/lib/policyChange";
import { ExplorerLink } from "./ExplorerLink";
import { parseRecipient, shortAddress } from "@/lib/recipient";
import { isRecoveryRow } from "@/lib/recovery";
import { CopyFull } from "./Copy";
import { Icon } from "./Icons";
import type { RuleKind } from "./RuleList";
import { Portrait } from "./Watchtowers";

interface SettingsProps {
  me: ActiveAccount;
  wallet: GuardianWallet | undefined;
  form: PolicyForm;
  checksOff: boolean;
  choices: string[];

  resolveIndex: (index: number) => Promise<string>;
  labelOf: (address: string) => string;
  onChange: (patch: Partial<PolicyForm>) => void;
  onRules: (kind: RuleKind) => void;
  query: string;
  setQuery: (value: string) => void;
  picking: boolean;
  setPicking: (picking: boolean) => void;
  busy: boolean;
  setBusy: (busy: boolean) => void;
}

export function GuardianSettings(props: SettingsProps) {
  const { form, onChange, me, wallet, picking, setPicking, query, setQuery, busy, setBusy, labelOf } = props;
  const address = form.guardian;
  const [open, setOpen] = useState(false);
  const [error, setError] = useState("");
  const [resolved, setResolved] = useState<Guardian>();
  // Keep the preset only for restored legacy selections until their owner switches away.
  const preset = me.setup;
  const transfers = form.transferTriplets.filter((r) => r.guardianRequired).length;
  const changes = form.changePolicyTriplets.filter((r) => r.guardianRequired).length;
  const rules = () => {
    setPicking(false);
    setQuery("");
    props.onRules(!transfers && changes ? "changePolicyTriplets" : "transferTriplets");
  };

  useEffect(() => {
    if (!address || picking || !wallet) return;
    let live = true;
    setError("");
    setResolved(undefined);
    wallet.resolve(address).then(
      (result) => {
        if (live) setResolved(result);
      },
      (e) => {
        if (live) setError(errorText(e));
      },
    );
    return () => {
      live = false;
    };
  }, [wallet, address, picking]);

  function finish(patch: Partial<PolicyForm>) {
    onChange(patch);
    setPicking(false);
    setQuery("");
    setOpen(false);
    setError("");
  }

  async function choose(input: string, applyPreset = false) {
    setBusy(true);
    try {
      const parsed = parseRecipient(input);
      if (parsed.kind === "invalid") throw new Error(parsed.reason);
      const next = parsed.kind === "index" ? await props.resolveIndex(parsed.index) : parsed.address;
      if (me.address === next && !props.checksOff) throw new Error(me.label + " cannot be its own guardian.");
      if (wallet && !props.checksOff) await wallet.resolve(next, parsed.kind === "index" ? parsed.index : undefined);
      if (applyPreset && preset) {
        if (next !== preset.guardian) throw new Error("The preset does not match this devnet.");
        finish({
          guardian: next,
          transferTriplets: preset.transferTriplets,
          changePolicyTriplets: preset.changePolicyTriplets,
        });
      } else {
        finish({ guardian: next });
      }
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }

  if (!address || picking) {
    const choices = props.choices
      .filter((a) => a !== me.address && a !== address)
      .slice(0, 3);
    return (
      <div className="watch-chooser choose" aria-busy={busy} inert={busy}>
        <div className="around">
          <strong>Choose a guardian</strong>
          {address && (
            <button className="btn link" onClick={() => finish({})}>
              Cancel
            </button>
          )}
        </div>
        <div className="inline">
          <div className="search-wrap">
            <Icon name="search" />
            <input
              aria-label="Guardian address"
              placeholder="0x address"
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
                setError("");
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter" && query.trim()) void choose(query);
                if (e.key === "Escape") finish({});
              }}
            />
          </div>
          <button className="btn add" onClick={() => choose(query)} disabled={!query.trim()}>
            Use
          </button>
        </div>
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        {!query.trim() && (
          <div className="options">
            {choices.map((a) => (
              <div key={a} className="guardian-option">
                <button onClick={() => choose(a)}>
                  <Portrait address={a} />
                  <strong>{labelOf(a)}</strong>
                  <span className="small">Browser key</span>
                  <Icon name="right" size={14} />
                </button>
                <ExplorerLink kind="account" value={a} className="mono">{shortAddress(a)}</ExplorerLink>
              </div>
            ))}
          </div>
        )}
        {preset && (
          <button className="preset" onClick={() => choose("0", true)}>
            <Icon name="clock" />
            <span>
              Use Account 0 preset{" "}
              <span className="hint">· Replaces rules with a {delayText(preset.transferTriplets[0]!.delay)} delay</span>
            </span>
          </button>
        )}
        {address &&
          (props.checksOff || (!transfers && !changes) ? (
            <button className="btn link danger" onClick={() => finish({ guardian: null })}>
              Remove guardian
            </button>
          ) : (
            <p className="hint">
              To remove this guardian, first{" "}
              <button className="btn link" onClick={rules}>
                edit the rules that require it
              </button>
              .
            </p>
          ))}
      </div>
    );
  }

  const guardian = resolved?.address === address ? resolved : wallet ? undefined : me.guardian;
  const external = !guardian?.keys.length;
  const label = guardian?.label ?? labelOf(address);
  const name = label === shortAddress(address) && external ? "External guardian" : label;
  const summary = [
    transfers ? transfers + " transfer rule" + (transfers > 1 ? "s" : "") : "",
    changes ? changes + " policy rule" + (changes > 1 ? "s" : "") : "",
  ]
    .filter(Boolean)
    .join(" · ");
  function toggle(kind: RuleKind, name: string, hint: string) {
    const rows = form[kind];
    const editable = kind === "transferTriplets" ? rows : rows.filter((row) => !isRecoveryRow(row));
    const rule = editable[0];
    if (editable.length !== 1 || !rule || rule.ownerThreshold === 0) return null;
    return (
      <label className="security-row">
        <span>
          <strong>{name}</strong>
          <span className="hint">{hint}</span>
        </span>
        <input
          type="checkbox"
          role="switch"
          aria-label={name}
          checked={rule.guardianRequired}
          onChange={(e) =>
            onChange({ [kind]: rows.map((r) => (r === rule ? { ...r, guardianRequired: e.target.checked } : r)) })
          }
        />
      </label>
    );
  }
  return (
    <>
      <div className="around">
        <h3>Guardian</h3>
        <button
          className="btn link"
          onClick={() => {
            setError("");
            setPicking(true);
          }}
        >
          Change
        </button>
      </div>
      <div className="identity">
        <div className="who">
          <Portrait address={address} known={!external} />
          <div>
            <button aria-expanded={open} onClick={() => setOpen(!open)}>
              <strong>{name}</strong> <Icon name="down" size={13} />
            </button>
            <ExplorerLink kind="account" value={address} className="mono">{shortAddress(address)}</ExplorerLink>
          </div>
        </div>
        {guardian && (
          <span className={external ? "tag remote" : "tag ready"}>
            <Icon name={external ? "out" : "key"} size={14} />
            {external
              ? "Approval required"
              : signsWithDevnetKey(guardian)
                ? "Public devnet key"
                : guardian.keys.length === 1
                  ? "Key in this browser"
                  : `${guardian.keys.length} keys in this browser`}
          </span>
        )}
      </div>
      {open && <CopyFull explore="account" value={address} what="guardian address" />}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="summary-line">
        <span>{summary || "No rule requires this guardian."}</span>
        <button className="btn link" onClick={rules}>
          Edit rules <Icon name="right" size={14} />
        </button>
      </div>
      <div className="security">
        {toggle(
          "transferTriplets",
          "Co-sign transfers",
          "Require the guardian’s signatures as well to send transfers.",
        )}
        {toggle(
          "changePolicyTriplets",
          "Co-sign policy changes",
          "Require the guardian’s signatures as well to edit the policy.",
        )}
      </div>
    </>
  );
}

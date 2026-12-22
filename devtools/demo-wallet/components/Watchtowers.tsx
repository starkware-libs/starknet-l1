import { useRef, useState } from "react";
import { MAX_WATCHERS } from "@/lib/nodeApi";
import { errorText } from "@/lib/errorText";
import { ExplorerLink } from "./ExplorerLink";
import { parseRecipient, shortAddress } from "@/lib/recipient";
import { CopyChip, CopyFull } from "./Copy";
import { Icon } from "./Icons";

export function Portrait({ address, known = true, small = false }: { address: string; known?: boolean; small?: boolean }) {
  // An address has the same symmetric identicon in search and selection.
  const bits = address
    .slice(2, 17)
    .split("")
    .map((char) => parseInt(char, 16));
  return (
    <svg
      className={"portrait " + (small ? "tiny " : "") + (known ? "known" : "custom")}
      viewBox="0 0 32 32"
      aria-hidden="true"
    >
      <rect width="32" height="32" rx="16" fill="var(--wash)" />
      {bits.map((digit, i) =>
        digit < 7 ? null : (
          <path
            key={i}
            opacity={digit > 10 ? 1 : 0.59}
            fill="currentColor"
            d={`M${6 + 4 * (i % 3)} ${6 + Math.floor(i / 3) * 4}h4v4h-4Z M${22 - 4 * (i % 3)} ${6 + Math.floor(i / 3) * 4}h4v4h-4Z`}
          />
        ),
      )}
    </svg>
  );
}

interface WatchtowerProps {
  checksOff?: boolean;
  watchers: string[];
  suggestions: string[];

  labelOf: (address: string) => string;
  resolveIndex: (index: number) => Promise<string>;
  query: string;
  setQuery: (text: string) => void;
  onChange: (watchers: string[]) => void;
}

export function Watchtowers({
  checksOff = false,
  watchers,
  suggestions,

  labelOf,
  resolveIndex,
  query,
  setQuery,
  onChange,
}: WatchtowerProps) {
  const [busy, setBusy] = useState(false);
  function nameFor(address: string) {
    const label = labelOf(address);
    return label === address || label === shortAddress(address) ? "" : label;
  }
  const [showOptions, setShowOptions] = useState(false);
  const [error, setError] = useState("");
  const [opened, setOpened] = useState("");
  const input = useRef<HTMLInputElement>(null);
  const full = watchers.length >= MAX_WATCHERS + Number(checksOff);
  const trimmed = query.trim();
  const parsed = parseRecipient(trimmed.replace(/^account\s+/i, ""));
  const choices = suggestions.filter(
    (address) =>
      parsed.kind !== "address" && !watchers.includes(address) &&
      (!trimmed || labelOf(address).toLowerCase().includes(trimmed.toLowerCase())),
  );
  async function add(address?: string) {
    if (full || busy || (!address && !trimmed)) return;
    setShowOptions(false);
    if (!address && choices.length > 0) {
      if (choices.length > 1) {
        setError("Choose a matching watchtower.");
        setShowOptions(true);
        return;
      }
      address = choices[0];
    }
    if (!address) {
      if (parsed.kind === "invalid") {
        setError(parsed.reason);
        return;
      }
      if (parsed.kind === "address") address = parsed.address;
      else {
        setBusy(true);
        try {
          address = await resolveIndex(parsed.index);
          // Ignore a late result after a policy refresh or a switch to another section.
          if (!input.current) return;
        } catch (error) {
          setError(errorText(error));
          return;
        } finally {
          setBusy(false);
        }
      }
    }
    if (!checksOff && watchers.includes(address)) {
      setError("Already following this address.");
      return;
    }
    onChange([...watchers, address]);
    setQuery("");
    setError("");
    setOpened("");
  }
  function remove(index: number) {
    setError("");
    setOpened("");
    onChange(watchers.filter((_, i) => i !== index));
  }
  const list = watchers.length > 0 && (
    <div className="watch-list">
      {watchers.map((address, index) => (
        <div className="watch-entry" key={address + index}>
          <button
            type="button"
            className="watch-name"
            onClick={() => setOpened(opened === address ? "" : address)}
            aria-expanded={opened === address}
            title={address}
          >
            <Portrait address={address} known={!!nameFor(address)} />
            <span>{nameFor(address) || "Custom address"}</span>
          </button>
          <CopyChip explore="account" value={address} what="watchtower address" plain />
          <button
            type="button"
            className="remove"
            disabled={busy}
            aria-label={"Remove " + (nameFor(address) || shortAddress(address))}
            onClick={() => remove(index)}
          >
            <Icon name="x" size={17} />
          </button>
        </div>
      ))}
    </div>
  );
  const chooser = (
    <div
      className="watch-chooser"
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setShowOptions(false);
      }}
    >
      <div className="inline">
        <div className="search-wrap">
          <Icon name="search" size={17} />
          <input
            ref={input}
            aria-label="Watchtower address"
            placeholder={full ? "Limit reached" : "0x address"}
            autoCorrect="off"
            spellCheck={false}
            autoComplete="off"
            disabled={full || busy}
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
              setError("");
              setShowOptions(true);
            }}
            onClick={() => setShowOptions(true)}
            onFocus={() => setShowOptions(true)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                add();
              }
              if (event.key === "Escape") {
                event.stopPropagation();
                setShowOptions(false);
              }
              if (event.key === "ArrowDown") {
                event.preventDefault();
                setShowOptions(true);
                event.currentTarget
                  .closest(".watch-chooser")
                  ?.querySelector<HTMLButtonElement>(".choices button")
                  ?.focus();
              }
            }}
            aria-invalid={!!error}
            aria-expanded={showOptions && choices.length > 0}
            role="combobox"
            aria-haspopup="grid"
            aria-controls="watch-options"
            aria-autocomplete="list"
          />
          {query && (
            <button
              className="clear-query"
              disabled={busy}
              aria-label="Clear watchtower input"
              onClick={() => {
                setQuery("");
                setError("");
                input.current?.focus();
              }}
            >
              <Icon name="x" size={15} />
            </button>
          )}
        </div>
        <button className="btn add" type="button" onClick={() => add()} disabled={full || busy || !trimmed}>
          <Icon name="plus" size={15} />
          {busy ? "Adding…" : "Add"}
        </button>
      </div>
      {showOptions && choices.length > 0 && !full && (
        <div
          className="choices"
          id="watch-options"
          role="grid"
          aria-label="Suggested watchtowers"
          onKeyDown={(event) => {
            const target = event.target as HTMLElement;
            if (event.key === "Escape") {
              event.stopPropagation();
              input.current?.focus();
              setShowOptions(false);
            }
            if (event.key === "ArrowDown" || event.key === "ArrowUp") {
              event.preventDefault();
              const row = target.closest('[role="row"]');
              const down = event.key === "ArrowDown";
              const next = down ? row?.nextElementSibling : row?.previousElementSibling;
              if (next) next.querySelector<HTMLElement>(target.closest("a") ? "a" : "button")?.focus();
              else if (!down) input.current?.focus();
            }
          }}
        >
          {choices.map((address) => (
            <div key={address} role="row">
              <div role="gridcell">
                <button type="button" onMouseDown={(event) => event.preventDefault()} onClick={() => add(address)}>
                  <Portrait address={address} small /> {labelOf(address)}
                  <Icon name="plus" size={16} />
                </button>
              </div>
              <div role="gridcell">
                <ExplorerLink kind="account" value={address} className="mono">{shortAddress(address)}</ExplorerLink>
              </div>
            </div>
          ))}
        </div>
      )}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {full && (
        <p className="hint" role="status">
          Remove a watchtower before adding another.
        </p>
      )}
    </div>
  );
  return (
    <section className="watch-area">
      <div className="around">
        <h3>Watchtowers</h3>
        <span className="hint num" aria-live="polite">
          {watchers.length} of {MAX_WATCHERS}
        </span>
      </div>
      <p className="hint">Their alerts can delay transfers and policy changes.</p>
      {chooser}
      {list}
      {opened && (
        <div className="show-address">
          <CopyFull explore="account" value={opened} what="full address" />
        </div>
      )}
      {!watchers.length && <p className="empty">You aren’t following any watchtowers.</p>}
    </section>
  );
}

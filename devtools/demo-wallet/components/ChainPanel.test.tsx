// @vitest-environment jsdom
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { POLL_MS, summarize } from "@/lib/chain";
import type { AccountState, BlockInfo, BlockTx, Head, NodeApi, TxStatus } from "@/lib/nodeApi";

import { ChainPanel, StatusStrip, type ExplorerMode } from "./ChainPanel";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const controls = {
  mode: "Block" as const,
  onMode: vi.fn(),
  resolveAccount: vi.fn(),
  api: { forks: vi.fn(), blocks: vi.fn(), blockByHash: async () => undefined, transactionStatus: vi.fn(), account: vi.fn() },
  chainId: "SNL1_DEVNET", unavailable: new Set<number>(), labelOf: String, onClose: () => {},
};

const head: Head = { hash: "0x" + "22".repeat(32), height: 10, timestamp: 1_000 };

/** Block 10 of the branch the head replaced: another hash at the head's height. */
const oldHeadBlock: BlockInfo = {
  hash: "0x" + "99".repeat(32),
  height: 10,
  parentHash: "0x" + "09".repeat(32),
  timestamp: 990,
  gas: 0,

  rewardAddress: "0x" + "00".repeat(31) + "01",
  txHashes: [],
  transactions: [],
  releases: [],
};

function expandTransaction(hash: string) {
  const link = screen.getByTitle(hash);
  expect(link.getAttribute("href")).toBe("#tx/" + hash);
  fireEvent.click(link.closest(".transaction")!.querySelector("button[aria-expanded]")!);
}

it("shows live block age and the Explorer average on the latest block button", () => {
  const props = { head, chainId: "SNL1_DEVNET", onLatest: vi.fn(), health: "ok" as const };
  const { rerender } = render(<StatusStrip {...props} now={1002000} avgIntervalSecs={undefined} />);
  expect(screen.getByText("2s ago")).toBeTruthy();
  expect(screen.getByText("Avg –")).toBeTruthy();
  rerender(<StatusStrip {...props} now={1003000} avgIntervalSecs={12.25} />);
  expect(screen.getByText("3s ago")).toBeTruthy();
  expect(screen.getByText("Avg 12.3 s")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /Block 10/ }));
  expect(props.onLatest).toHaveBeenCalledOnce();
});

describe("ChainPanel", () => {
  it("looks up heights, the latest head and exact hashes without treating a fork as the head", async () => {
    const choose = vi.fn();
    const api = { ...controls.api, blockByHash: vi.fn(async (hash: string) => hash === oldHeadBlock.hash ? oldHeadBlock : undefined) };
    const current = { ...oldHeadBlock, hash: head.hash };
    const props = {
      ...controls, api, head, now: 1_000_000, window: [current], summary: summarize([current], undefined),
      held: new Map([[10, current]]), targetSecs: 10, blockGasLimit: undefined, selectedHeight: undefined,
      onSelect: choose, me: undefined, myHashes: new Set<string>(),
    };
    const { rerender } = render(<ChainPanel {...props} />);
    const enter = (value: string) => {
      const input = screen.getByLabelText("Block number or hash");
      fireEvent.change(input, { target: { value } });
      fireEvent.keyDown(input, { key: "Enter" });
    };
    enter("11");
    expect(screen.getByRole("alert")).toBeTruthy();
    enter("0x12");
    expect(choose).not.toHaveBeenCalled();
    expect(api.blockByHash).not.toHaveBeenCalled();
    enter("#0");
    expect(choose).toHaveBeenLastCalledWith(0);
    enter("latest");
    expect(choose).toHaveBeenLastCalledWith(undefined);
    enter("0x" + "f1".repeat(32));
    await screen.findByText("No block found for this hash.");
    enter(oldHeadBlock.hash);
    await waitFor(() => expect(choose).toHaveBeenLastCalledWith(oldHeadBlock));
    rerender(<ChainPanel {...props} exact={oldHeadBlock} selectedHeight={10} />);
    expect(screen.getByText(/outside the current chain/)).toBeTruthy();
    expect(screen.queryByText("Latest")).toBeNull();
    fireEvent.click(screen.getByText("Block details"));
    expect(screen.getByRole("heading", { name: "Block 10" }).querySelector("a")?.getAttribute("href")).toBe("#block/" + oldHeadBlock.hash);
    expect(screen.getByRole("button", { name: "Copy block hash" })).toBeTruthy();
    expect(props.held.get(10)?.hash).toBe(head.hash);
    fireEvent.click(screen.getByText("Go to latest"));
    expect(choose).toHaveBeenLastCalledWith(undefined);
  });

  it("checks a pinned hash against the new head even before its block loads", () => {
    const props = {
      ...controls, head, now: 1_000_000, summary: summarize([], undefined), window: [],
      held: new Map([[10, oldHeadBlock]]), targetSecs: 10, blockGasLimit: undefined,
      selectedHeight: 10, exact: oldHeadBlock, onSelect: () => {}, me: undefined, myHashes: new Set<string>(),
    };
    render(<ChainPanel {...props} />);
    expect(screen.getByText(/outside the current chain/)).toBeTruthy();
    fireEvent.click(screen.getByText("Block details"));
    expect(screen.getByText("Depth").nextElementSibling?.textContent).toBe("—");
  });

  it("waits for the head poll to catch up when a hash lookup finds a newer block", () => {
    const newer = { ...oldHeadBlock, height: 11, parentHash: head.hash };
    const current = { ...oldHeadBlock, hash: head.hash };
    // WalletApp omits the selected height while the pinned block is ahead of the poll.
    const props = {
      ...controls, head, now: 1_000_000, summary: summarize([current], undefined), window: [current],
      held: new Map([[10, current]]), targetSecs: 10, blockGasLimit: undefined,
      selectedHeight: undefined, exact: newer, onSelect: () => {}, me: undefined, myHashes: new Set<string>(),
    };
    const { rerender } = render(<ChainPanel {...props} />);
    fireEvent.click(screen.getByText("Block details"));
    expect(screen.getByText(/Cannot confirm/)).toBeTruthy();
    expect(screen.queryByText(/outside the current chain/)).toBeNull();
    expect(screen.getByText("Depth").nextElementSibling?.textContent).toBe("—");
    rerender(<ChainPanel {...props} exact={{ ...newer, releases: undefined }} />);
    expect(screen.getByText(/outside the current chain/)).toBeTruthy();
    rerender(<ChainPanel {...props} selectedHeight={11} head={{ ...head, height: 11, hash: newer.hash }} />);
    expect(screen.queryByText(/outside the current chain|Cannot confirm/)).toBeNull();
    expect(screen.getByText("Depth").nextElementSibling?.textContent).toBe("1");
  });

  it("withholds depth until a pinned hash below the window can be checked by height", () => {
    const props = {
      ...controls, head: { ...head, height: 50 }, now: 1_000_000, summary: summarize([], undefined), window: [],
      held: new Map<number, BlockInfo>(), targetSecs: 10, blockGasLimit: undefined,
      selectedHeight: 10, exact: oldHeadBlock, onSelect: () => {}, me: undefined, myHashes: new Set<string>(),
    };
    const { rerender } = render(<ChainPanel {...props} />);
    fireEvent.click(screen.getByText("Block details"));
    const depth = () => screen.getByText("Depth").nextElementSibling?.textContent;
    expect(screen.getByText(/Cannot confirm/)).toBeTruthy();
    expect(depth()).toBe("—");
    rerender(<ChainPanel {...props} held={new Map([[10, oldHeadBlock]])} />);
    expect(screen.queryByText(/Cannot confirm/)).toBeNull();
    expect(depth()).toBe("41");
    rerender(<ChainPanel {...props} held={new Map([[10, { ...oldHeadBlock, hash: head.hash }]])} />);
    expect(screen.getByText(/outside the current chain/)).toBeTruthy();
    expect(depth()).toBe("—");
    rerender(<ChainPanel {...props} exact={{ ...oldHeadBlock, releases: undefined }} />);
    expect(screen.getByText(/outside the current chain/)).toBeTruthy();
    expect(depth()).toBe("—");
  });

  it("preserves manual scrolling as the head advances and follows explicit selections", () => {
    const block = { ...oldHeadBlock, hash: head.hash };
    const next = { ...block, hash: "0x" + "33".repeat(32), height: 11, parentHash: block.hash };
    const panel = (latest: BlockInfo, selectedHeight?: number) => {
      const blocks = latest === block ? [block] : [block, latest];
      return <ChainPanel {...controls} head={{ ...head, height: latest.height, hash: latest.hash }}
        now={1_000_000} summary={summarize(blocks, undefined)} window={blocks}
        held={new Map(blocks.map(item => [item.height, item]))} targetSecs={10} blockGasLimit={undefined}
        selectedHeight={selectedHeight} onSelect={() => {}} me={undefined} myHashes={new Set<string>()} />;
    };
    const { rerender } = render(panel(block));
    const scroller = screen.getByRole("button", { name: /Block 10,/ }).parentElement!;
    scroller.scrollTop = 120;
    rerender(panel(next));
    expect(scroller.scrollTop).toBe(120);
    rerender(panel(block, 10));
    expect(scroller.scrollTop).toBe(0);
    scroller.scrollTop = 90;
    rerender(panel(next, 10));
    expect(scroller.scrollTop).toBe(90);
    rerender(panel(next));
    expect(scroller.scrollTop).toBe(0);
  });

  it("puts this wallet’s hashes first and pages through even missing bodies", () => {
    const hashes = Array.from({ length: 7 }, (_, n) => "0x" + n.toString().repeat(64));
    const block = { ...oldHeadBlock, hash: head.hash, txHashes: hashes, transactions: undefined };
    render(<ChainPanel {...controls} head={head} now={1_000_000} window={[block]} summary={summarize([block], undefined)}
      held={new Map([[10, block]])} targetSecs={10} blockGasLimit={undefined} selectedHeight={undefined}
      onSelect={() => {}} me="0xab" myHashes={new Set([hashes[6]!])} />);
    expect(screen.getByText("1–5 of 7")).toBeTruthy();
    expect(screen.getByTitle(hashes[6]!)).toBeTruthy();
    expect(screen.queryByTitle(hashes[5]!)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Next transactions" }));
    expect(screen.getByText("6–7 of 7")).toBeTruthy();
    expandTransaction(hashes[5]!);
    expect(screen.getByRole("button", { name: "Copy transaction hash" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Previous transactions" }));
    expect(screen.queryByText("Transaction hash")).toBeNull();
  });

  it("does not show a replaced block as the head while the window is empty", () => {
    render(
      <ChainPanel
        {...controls}
        head={head}
        now={1_000_000}
        summary={summarize([], undefined)}
        window={[]}
        held={new Map([[10, oldHeadBlock]])}
        targetSecs={10}
        blockGasLimit={undefined}
        selectedHeight={undefined}
        onSelect={() => {}}
        me={undefined}
        myHashes={new Set()}
      />,
    );
    expect(screen.getByText("Reading block 10…")).toBeDefined();
    expect(screen.queryByTitle(oldHeadBlock.hash)).toBeNull();
  });

  it("shows the metadata of a transaction that carries some, and none for one that carries none", () => {
    const payment = (hash: string): BlockTx => ({
      hash,
      sender: "0x" + "aa".repeat(32),
      nonce: 0,
      price: "2",
      action: "transfer",
      transfers: [{ recipient: "0x" + "bb".repeat(32), amount: "5" }],
    });
    const metadata = "0x" + "4a".repeat(32);
    // 32 zero bytes are metadata, not none.
    const zeros = "0x" + "00".repeat(32);
    const withMetadata: BlockTx = { ...payment("0x" + "c1".repeat(32)), metadata };
    const withZeros: BlockTx = { ...payment("0x" + "c2".repeat(32)), metadata: zeros };
    const without = payment("0x" + "c3".repeat(32));
    const missing = "0x" + "c4".repeat(32);
    const headBlock: BlockInfo = {
      ...oldHeadBlock,
      hash: head.hash,
      txHashes: [withMetadata.hash, missing, withZeros.hash, without.hash],
      transactions: [withMetadata, null, withZeros, without],
    };
    render(
      <ChainPanel
        {...controls}
        head={head}
        now={1_000_000}
        summary={summarize([headBlock], undefined)}
        window={[headBlock]}
        held={new Map([[10, headBlock]])}
        targetSecs={10}
        blockGasLimit={undefined}
        selectedHeight={undefined}
        onSelect={() => {}}
        me={undefined}
        myHashes={new Set()}
      />,
    );
    expect(screen.getByText(/Incomplete block data/)).toBeDefined();
    expect(screen.getByText("Body unavailable")).toBeDefined();
    expect(screen.getByTitle(missing)).toBeDefined();
    // Without an active account, a missing body has the same neutral icon as any other transfer.
    const icon = (hash: string) => screen.getByTitle(hash).closest(".transaction")!.querySelector(".action-symbol svg");
    expect(icon(missing)?.isEqualNode(icon(without.hash))).toBe(true);
    for (const tx of [withMetadata, withZeros, without]) {
      expandTransaction(tx.hash);
      if (tx.metadata !== undefined) {
        expect(screen.getByRole("button", { name: "Copy metadata" })).toBeDefined();
        expect(screen.getByTitle(tx.metadata)).toBeDefined();
      } else {
        expect(screen.queryByText("Metadata")).toBeNull();
      }
    }
  });
});

describe("Explorer search", () => {
  const hash = "0x" + "ab".repeat(32);
  const recipient = "0x" + "44".repeat(32);
  const sender = "0x" + "45".repeat(32);
  const inclusion = { kind: "included" as const, headHash: head.hash, blockHash: head.hash, height: 10, position: 0, depth: 1 };
  const block: BlockInfo = {
    ...oldHeadBlock, hash: head.hash, txHashes: [hash],
    transactions: [{
      hash, sender, nonce: 5, price: "2", action: "transfer", effect: "delayed",
      transfers: [{ recipient, amount: "9007199254740993" }],
    }],
  };
  it("withdraws a pinned transaction result on a reorg and restores it on return", () => {
    const props = {
      ...controls, head, now: 1_000_000, summary: summarize([block], undefined), window: [block],
      held: new Map([[10, block]]), targetSecs: 10, blockGasLimit: undefined, exact: block,
      selectedHeight: 10, onSelect: vi.fn(), me: undefined, myHashes: new Set<string>(),
    };
    const { rerender } = render(<ChainPanel {...props} />);
    fireEvent.click(screen.getByText("Transfer"));
    expect(screen.getByText("Delayed")).toBeDefined();
    rerender(<ChainPanel {...props} head={{ ...head, hash: oldHeadBlock.hash }} window={[oldHeadBlock]} />);
    expect(screen.queryByText("Delayed")).toBeNull();
    rerender(<ChainPanel {...props} exact={{ ...block, transactions: undefined }} />);
    expect(screen.getByText("Delayed")).toBeDefined();
  });

  const rule = { ownerThreshold: 1, guardianRequired: false, delayLevel: 0 };
  const policy = {
    keys: [{ slots: [{ schemeType: 2, publicKey: hash }] }],
    guardian: null, thresholdAsGuardian: 1, thresholdAsWatcher: null,
    delayedFeeCap: "100000000000000000000",
    watchers: [sender], transferTriplets: [rule], changePolicyTriplets: [rule],
  };
  const account: AccountState = {
    address: recipient, balance: "12345", nonce: 8, waitingFees: "0", exists: true, headHeight: 10, headHash: head.hash,
    policyState: { historyWatchers: [], inForce: policy, pendingChange: undefined },
  };

  function setup(held: BlockInfo = block) {
    const api = {
      forks: vi.fn(),
      blocks: vi.fn(),
      blockByHash: vi.fn(async (): Promise<BlockInfo | undefined> => block),
      transactionStatus: vi.fn(async (): Promise<{ headHeight: number; status: TxStatus }> => ({
        headHeight: 10, status: { ...inclusion, delayed: { releaseAt: 600, state: "waiting", reason: undefined } },
      })),
      account: vi.fn(async (): Promise<AccountState> => account),
    };
    const resolveAccount = vi.fn(async (value: string) =>
      value === "#502" ? { address: recipient, index: 502 } : { address: value, index: undefined });
    const choose = vi.fn();
    function Panel({ current }: { current: Head }) {
      const [mode, setMode] = useState<ExplorerMode>("Block");
      return <ChainPanel {...controls} api={api} mode={mode} onMode={setMode} resolveAccount={resolveAccount}
        labelOf={value => value === sender ? "Account 501" : "Account 502"} head={current}
        now={1_000_000} window={[held]} summary={summarize([held], undefined)}
        held={new Map([[held.height, held]])} targetSecs={10} blockGasLimit={undefined}
        selectedHeight={undefined} onSelect={choose} me={undefined} myHashes={new Set()} />;
    }
    const { rerender } = render(<Panel current={head} />);
    return { api, resolveAccount, choose, moveHead: (current: Head) => rerender(<Panel current={current} />) };
  }

  function search(value: string) {
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value } });
    fireEvent.keyDown(input, { key: "Enter" });
  }

  it("links an expanded row to the delayed transfer, its recipient and the exact inclusion block", async () => {
    const { api, choose } = setup();
    expandTransaction(hash);
    fireEvent.click(screen.getByText("View status"));
    await screen.findByText("Waiting for release");
    expect(screen.getByText("Awaiting release block")).toBeTruthy();
    expect(screen.getByText("Included")).toBeTruthy();
    expect(screen.getByText("Earliest release").nextElementSibling?.textContent).toBe("1 Jan · 00:10:00 UTC");
    expect(screen.getByText("Position in block").nextElementSibling?.textContent).toBe("1 of 1");
    expect(screen.getByText("0.009007199254740993 STRK")).toBeTruthy();
    expect(api.transactionStatus).toHaveBeenCalledWith(hash);
    expect(api.blockByHash).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("Account 502"));
    await screen.findByText("0.000000000000012345 STRK");
    expect(api.account).toHaveBeenCalledWith(recipient);
    fireEvent.click(screen.getByText("Transaction"));
    fireEvent.click(await screen.findByText("Block 10"));
    expect(choose).toHaveBeenCalledWith(block);
  });

  it("validates the hash, surfaces read errors and follows head replacements at the same height", async () => {
    const { api, moveHead } = setup();
    fireEvent.click(screen.getByText("Transaction"));
    search("0x12");
    expect(screen.getByRole("alert").textContent).toBe("Enter 0x followed by 64 hex digits.");
    expect(api.transactionStatus).not.toHaveBeenCalled();
    api.transactionStatus.mockRejectedValueOnce(new Error("Node offline"));
    search(" " + hash.toUpperCase() + " ");
    await screen.findByText("Node offline");
    expect(screen.queryByText("Not included")).toBeNull();
    api.transactionStatus.mockResolvedValueOnce({ headHeight: 10, status: { kind: "absent", headHash: head.hash } });
    fireEvent.click(screen.getByText("Try again"));
    await screen.findByText("Not included");
    expect(api.transactionStatus).toHaveBeenLastCalledWith(hash);
    moveHead({ ...head, hash: oldHeadBlock.hash });
    await screen.findByText("Waiting for release");
    expect(screen.queryByText("Not included")).toBeNull();
  });

  it("uses an exact hash on a fork and never attributes an unrelated body to the result", async () => {
    const { api } = setup(oldHeadBlock);
    api.blockByHash.mockResolvedValue({ ...block, txHashes: [sender] });
    api.transactionStatus.mockResolvedValue({ headHeight: 11, status: {
      ...inclusion, depth: 2, delayed: { releaseAt: 600, state: "dropped", blockHeight: 11, reason: "insufficient_funds" },
    } });
    fireEvent.click(screen.getByText("Transaction"));
    search(hash);
    await screen.findByText("The inclusion block does not match this transaction.");
    expect(api.blockByHash).toHaveBeenCalledWith(head.hash);
    expect(screen.getByText("Dropped")).toBeTruthy();
    expect(screen.getByText("Insufficient funds")).toBeTruthy();
    expect(screen.queryByText("From")).toBeNull();
  });

  it("keeps release information, retries a failed block read on refresh and reuses the result", async () => {
    const { api, moveHead } = setup(oldHeadBlock);
    api.blockByHash.mockRejectedValueOnce(new Error("No body"));
    function advance(height: number) {
      api.transactionStatus.mockResolvedValueOnce({ headHeight: height, status: {
        ...inclusion, depth: height - inclusion.height + 1,
        delayed: { releaseAt: 600, state: "released", blockHeight: 11, reason: undefined },
      } });
      moveHead({ ...head, height, hash: "0x" + String(height).repeat(32) });
    }

    fireEvent.click(screen.getByText("Transaction"));
    advance(11);
    search(hash);
    await screen.findByText("No body");
    expect(screen.getByText("Released in").nextElementSibling?.textContent).toBe("Block 11");
    expect(api.blockByHash).toHaveBeenCalledTimes(1);

    advance(12);
    await screen.findByText("0.009007199254740993 STRK");
    expect(screen.queryByText("No body")).toBeNull();
    expect(api.blockByHash).toHaveBeenLastCalledWith(head.hash);
    advance(13);
    expect((await screen.findByRole("link", { name: "13" })).getAttribute("href")).toBe("#block/13");
    expect(api.blockByHash).toHaveBeenCalledTimes(2);
  });

  it("ignores a transaction response that arrives after a newer search", async () => {
    const { api } = setup();
    let finish: () => void;
    api.transactionStatus.mockImplementationOnce(() => new Promise(resolve => {
      finish = () => resolve({ headHeight: 10, status: inclusion });
    }));
    fireEvent.click(screen.getByText("Transaction"));
    search(recipient);
    search(hash);
    await screen.findByText("Waiting for release");
    await act(async () => finish());
    expect(screen.getByText(hash)).toBeTruthy();
    expect(screen.getByText("Waiting for release")).toBeTruthy();
  });

  it("shows each current and pending rule, key rotation, watcher links and alert", async () => {
    const { api, resolveAccount } = setup();
    api.account.mockResolvedValueOnce({
      ...account, alert: { level: 3, levelSetAt: 60 }, policyState: {
        historyWatchers: [], inForce: policy, pendingChange: {
          tripletIndex: 0, stopActions: true, requestedAt: 10, ownDueAt: 600, expectedActivationAt: 660,
          proposedPolicy: {
            ...policy, watchers: [], transferTriplets: [{ ...rule, delayLevel: 1 }, { ...rule, delayLevel: 2 }],
            keys: [{ slots: [{ schemeType: 3, publicKey: recipient }] }],
            delayedFeeCap: "7000000000000000000",
          },
        },
      },
    });
    fireEvent.click(screen.getByText("Account"));
    search("#502");
    await screen.findByText("Current policy");
    expect(resolveAccount).toHaveBeenCalledWith("#502");
    expect(api.account).toHaveBeenCalledWith(recipient);
    expect(screen.getByText("Nonce").nextElementSibling?.textContent).toBe("8");
    expect(screen.getByText("Level 3 · 2 h since 1 Jan · 00:01:00 UTC")).toBeTruthy();
    fireEvent.click(screen.getByText("Pending policy"));
    expect(screen.getByText("Awaiting activation block")).toBeTruthy();
    expect(screen.getByText("1 Jan · 00:11:00 UTC")).toBeTruthy();
    expect(screen.getByText("Transfer rule 2").nextElementSibling?.textContent).toBe("+ 1 owner · 30 min");
    expect(screen.getByText("10 min")).toBeTruthy();
    expect(screen.getByText("100 STRK")).toBeTruthy();
    expect(screen.getByText("7 STRK")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Copy current public key" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Copy proposed public key" })).toBeTruthy();
    fireEvent.click(screen.getByText("Account 501"));
    await waitFor(() => expect(api.account).toHaveBeenLastCalledWith(sender));
  });

  it("distinguishes an unpublished key from an unknown account", async () => {
    const { api } = setup();
    api.account.mockResolvedValueOnce({
      ...account, policyState: { historyWatchers: [], inForce: { ...policy, keys: null, delayedFeeCap: null }, pendingChange: undefined },
    });
    fireEvent.click(screen.getByText("Account"));
    search(recipient);
    await screen.findByText(/no public key for the original policy/);
    expect(screen.getByText("Delayed fee cap").nextElementSibling?.textContent).toBe("None");
    api.account.mockResolvedValueOnce({ ...account, address: sender, exists: false, nonce: 0, balance: "0" });
    search(sender);
    await screen.findByText("No account recorded at this address.");
    expect(screen.queryByText("Current policy")).toBeNull();
  });
});

it("scrolls past the live window with bounded ranges, selects an older block and returns to latest", async () => {
  const blocks = Array.from({ length: 106 }, (_, height) => ({
    ...oldHeadBlock, height, hash: "block-" + height, parentHash: "block-" + (height - 1),
    txHashes: height === 66 ? ["mine", "other"] : height === 85 ? ["one"] : [],
  }));
  const latest = { ...head, hash: "block-105", height: 105 };
  const recent = blocks.slice(-20);
  const forks = vi.fn(async ({ fromHeight, toHeight }: { fromHeight: number; toHeight: number }) => ({
    current: blocks.slice(fromHeight, toHeight + 1), blocks: [], head: latest, truncated: false,
    olderHeight: null, newerHeight: null,
  }));
  const read = vi.fn(async (heights: number[]) => ({
    blocks: new Map(heights.map(height => [height, blocks[height]!])),
    missing: [], failed: [], problem: undefined,
  }));
  const onSelect = vi.fn();
  render(<ChainPanel
    {...controls} api={{ ...controls.api, forks, blocks: read }} head={latest} now={1_000_000} window={recent}
    summary={summarize(recent, undefined)} held={new Map(recent.map(block => [block.height, block]))}
    targetSecs={10} blockGasLimit={undefined} selectedHeight={undefined} onSelect={onSelect}
    me="account" myHashes={new Set(["mine"])}
  />);
  expect(forks).not.toHaveBeenCalled();
  expect(read).not.toHaveBeenCalled();
  const list = screen.getByRole("region", { name: "Block history" });
  Object.defineProperties(list, { clientHeight: { value: 400 }, scrollHeight: { value: 900 } });
  fireEvent.scroll(list, { target: { scrollTop: 498 } });
  const row = await screen.findByLabelText("Block 66, 2 transactions, with one of yours");
  expect(row.querySelector(".height-cell")?.textContent).toBe("#66");
  expect(forks).toHaveBeenCalledWith({ fromHeight: 66, toHeight: 105 });
  expect(read).toHaveBeenCalledWith(blocks.slice(66, 86).map(block => block.height), false);
  expect(row.querySelector(".count-cell")?.textContent).toBe("2 tx");
  expect(row.querySelector(".block-age")?.textContent).toBe("10 s");
  expect(row.querySelector<HTMLElement>(".mini-hist span")?.style.width).toBe("100%");
  const half = screen.getByLabelText("Block 85, 1 transaction");
  expect(half.querySelector<HTMLElement>(".mini-hist span")?.style.width).toBe("50%");
  expect(screen.getByLabelText("Block 67, 0 transactions").textContent).toContain("0 tx");
  fireEvent.click(row);
  expect(onSelect).toHaveBeenCalledWith(66);
  for (const height of [46, 26, 6, 0]) {
    fireEvent.click(screen.getByText("Older blocks"));
    await screen.findByLabelText("Block " + height + ", 0 transactions");
  }
  const genesis = screen.getByLabelText("Block 0, 0 transactions");
  expect(genesis.querySelector(".block-age")?.textContent).toBe("—");
  expect(genesis.querySelector(".count-cell")?.textContent).toBe("0 tx");
  expect(read.mock.calls.map(([heights]) => heights.length)).toEqual([20, 20, 20, 20, 6]);
  expect(list.querySelectorAll("[data-height]")).toHaveLength(80);
  expect(screen.queryByText("Older blocks")).toBeNull();
  fireEvent.scroll(list, { target: { scrollTop: 0 } });
  await screen.findByText("#99");
  expect(forks).toHaveBeenLastCalledWith({ fromHeight: 20, toHeight: 99 });
  fireEvent.click(screen.getByLabelText("Show latest blocks", { selector: "button" }));
  expect(onSelect).toHaveBeenLastCalledWith(undefined);
  expect(list.querySelectorAll("[data-height]")).toHaveLength(20);
  expect(screen.getByText("#105")).toBeDefined();
});

it("retries missing counts, discards another branch’s answer and reuses matching blocks on refresh", async () => {
  vi.useFakeTimers();
  const current = { ...oldHeadBlock, hash: head.hash, txHashes: ["first", "second"] };
  const latest = { ...current, height: 11, hash: "latest", parentHash: head.hash, txHashes: [] };
  const { height, hash, parentHash } = current;
  const forks = vi.fn(async () => ({
    head: latest, current: [{ height, hash, parentHash }, latest], blocks: [],
    olderHeight: null, newerHeight: null, truncated: false,
  }));
  const answer = (block: BlockInfo) => ({
    blocks: new Map([[height, block]]), missing: [], failed: [], problem: undefined,
  });
  const blocks = vi.fn<NodeApi["blocks"]>()
    .mockRejectedValueOnce(new Error("offline"))
    .mockResolvedValueOnce(answer(oldHeadBlock))
    .mockResolvedValueOnce(answer(current));
  render(<ChainPanel
    {...controls} api={{ ...controls.api, forks, blocks }} head={{ ...head, ...latest }} now={1_000_000}
    window={[latest]} summary={summarize([latest], undefined)} held={new Map([[10, oldHeadBlock], [11, latest]])}
    targetSecs={10} blockGasLimit={undefined} selectedHeight={undefined} onSelect={vi.fn()}
    me={undefined} myHashes={new Set()}
  />);
  const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
  fireEvent.click(screen.getByText("Older blocks"));
  await advance(0);
  const row = screen.getByText("#10").closest("button")!;
  expect(row.querySelector(".count-cell")).toBeNull();
  await advance(POLL_MS);
  expect(row.querySelector(".count-cell")).toBeNull();
  await advance(POLL_MS);
  expect(row.querySelector(".count-cell")?.textContent).toBe("2 tx");
  await advance(POLL_MS);
  expect(blocks.mock.calls).toEqual([[[10], false], [[10], false], [[10], false]]);
});

it("keeps counts as a block leaves the live window while the next history snapshot is pending", async () => {
  const chain = Array.from({ length: 22 }, (_, height) => ({
    ...oldHeadBlock, height, hash: "b" + height, parentHash: "b" + (height - 1),
    txHashes: height === 1 ? ["first", "second"] : [],
  }));
  const snapshot = (height: number) => ({
    head: chain[height]!, blocks: [], truncated: false, olderHeight: null, newerHeight: null,
    current: chain.slice(0, 21).map(({ height, hash, parentHash }) => ({ height, hash, parentHash })),
  });
  let refresh!: () => void;
  const forks = vi.fn<NodeApi["forks"]>().mockResolvedValueOnce(snapshot(20))
    .mockReturnValueOnce(new Promise(resolve => { refresh = () => resolve(snapshot(21)); }));
  const blocks = vi.fn<NodeApi["blocks"]>().mockResolvedValue({
    blocks: new Map([[0, chain[0]!]]), missing: [], failed: [], problem: undefined,
  });
  const api = { ...controls.api, forks, blocks };
  function panel(height: number) {
    const recent = chain.slice(height - 19, height + 1);
    return <ChainPanel {...controls} api={api} head={{ ...head, ...chain[height]! }} now={1_000_000}
      window={recent} summary={summarize(recent, undefined)} held={new Map(recent.map(block => [block.height, block]))}
      targetSecs={10} blockGasLimit={undefined} selectedHeight={undefined} onSelect={vi.fn()}
      me={undefined} myHashes={new Set()} />;
  }
  const { rerender } = render(panel(20));
  fireEvent.click(screen.getByText("Older blocks"));
  await screen.findByLabelText("Block 0, 0 transactions");
  rerender(panel(21));
  const row = screen.getByText("#1").closest("button")!;
  expect(row.querySelector(".count-cell")?.textContent).toBe("2 tx");
  expect(row.querySelector(".block-age")?.textContent).toBe("10 s");
  expect(row.querySelector<HTMLElement>(".mini-hist span")?.style.width).toBe("100%");
  await act(async () => refresh());
  expect(screen.getByLabelText("Block 1, 2 transactions")).toBe(row);
  expect(blocks.mock.calls).toEqual([[[0], false]]);
});

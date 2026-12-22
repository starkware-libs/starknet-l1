# Working documents of the coding agents

These files are what the coding agents and the review bots work from in this repository, and
the agents keep them in step with the code. They are not a specification and not official
Starknet documentation, and they change without notice.

| File | What |
|---|---|
| [`WORKING_DESIGN.md`](WORKING_DESIGN.md) | The protocol as the code implements it today. Code comments cite it as "design §N" or by item number. A change to the protocol updates it in the same pull request. |
| [`RELIABILITY_CHECKLIST.md`](RELIABILITY_CHECKLIST.md) | Checks an author or a reviewer runs on a change, chosen by what its diff touches. |
| [`ACCOUNT_TX_DESIGN.md`](ACCOUNT_TX_DESIGN.md) | The account model, transaction format, delayed transfer queue, policy changes, recovery, tests and open questions. |
| [`GAS_PRICING.md`](GAS_PRICING.md) | Draft gas schedule for transactions and delayed releases. |
| [`BRIDGE_DESIGN.md`](BRIDGE_DESIGN.md) | The design of the SN-Bridge, the STRK bridge between SNL2 and SNL1, a draft in seven parts with its terms and its questions: D1, both flows state by state, D2, the SNBL2's interfaces, D3, the release field by field, D4, which transfers to the SNBL1 are locks, D5, the SNBL1's account, D6, the threat model, and D7, the supply's accounting. Nothing in it is implemented. |

[`AGENTS.md`](../../AGENTS.md) has the rules that point here. A guide for people who run the
software is in [`../DEVNET.md`](../DEVNET.md).

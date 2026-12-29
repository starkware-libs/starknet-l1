# Code style

## Naming

- A name says what the value is, readable on its own line: `public_key_bytes`, not `pk_b` or `data`.
- Spell out shortened words such as `val`, `res` and `tmp`. Keep established domain abbreviations
  such as `tx` and `RPC`, and the short time unit at the end of a constant's name (`_MS`,
  `_SECS`).
- No standalone adjectives (`pending`, `valid`); pair them with the noun (`pending_signatures`).
- No single-letter locals, except short closure params and names that mirror the spec's math (`k`,
  `eta`, `rho` in an ML-KEM routine). When mirroring a spec, cite the section in a comment.
- Distinguish counts from collections: `num_coefficients` vs `coefficients`.
- A function's name covers its effects: what it changes, consumes, sends or writes. It takes a
  verb for them, and so does a function that runs a procedure: builds, executes, verifies,
  signs, searches (`build_block`, not `block_fields`). One that only reads or derives a value
  takes the value's name (`head`, `block_hash`), and Rust's own forms keep their meaning
  (`new`, `from_`, `to_`, `as_`, `into_`, `with_`). Only an effect that changes no later result
  (a cache filled, a log line, a metric) is left to the doc comment, under any name, and no
  name claims an effect the function lacks (`send` for one that sends nothing).
- A name that asks a question (`is_`, `has_`, `holds_`) only answers it. One with an effect
  that the rule above puts in the name is named for the effect: `mark_known`, not `known`.
- A past-tense name reads as a notice. A function that makes something happen is the verb
  (`drop_peer`, not `peer_gone`). A handler of something that happened is `on_<event>`
  (`on_proof_verdict`) whatever it does in response, which its doc comment says: it is the one
  name that neither covers its effects nor takes a verb.
- A name says what a function is for, not each step it takes: `pay`, not
  `sign_and_verify_and_send`. Two verbs joined by `and` are the most a name holds
  (`sign_and_record`); a function that would need a third is named for its purpose or split.
- One term per concept across the codebase. A rename is applied everywhere in the same PR.

## Layout

- `lib.rs` holds the crate doc, `mod` declarations and re-exports only; code goes in modules.
- A module file is named after the main thing it defines (`batch_prover.rs` for `BatchProver`),
  not a generic word like `types.rs` or `mock.rs`.
  Small wrapper types of one family share a file named after the family (`quantities.rs` for
  `GasAmount` and `GasPrice`), not a file each.
- Put a struct or enum's `impl` blocks immediately after its definition in the same module.
  Keep inherent and trait implementations together, including specializations of generic
  types. Put unrelated types, constants and helper functions outside the group.
  The P2P `Node` keeps its main implementation next to the struct. Its focused
  submodules may hold coordination methods that span subsystems. Put a helper that
  only needs one component's state with that component.
- Public entry points come first in a module, before the private helpers they call, so a
  reader meets the flow before its details. A file that mirrors a spec keeps the spec's order.
- `use` statements sit at the top of the module, or of the sibling `*_test.rs` file, never
  inside a function body. Signatures and bodies use the imported short name, not an inline
  path such as `crate::block::Header`, unless two items of one name meet in the file.
- No separator comments (`// -----`, `// =====`): blank lines and modules divide a file.

## Simplicity and reuse

- Solve the current problem. Add an abstraction when it names a useful operation, isolates
  complexity, protects an invariant or serves several callers.
- Prefer standard library operations and derived traits when their semantics match. A form
  that the change itself introduces, such as the JSON of a type, has no semantics to match
  yet: choose the form the derive gives, unless that would put a secret in the output. Derive
  `Default` only when it constructs a valid value.
- Remove code, comments and lint suppressions made obsolete by the change. Where the change
  alters what a comment or doc comment describes, update the comment in the same change.
- Give protocol parameters, limits and repeated values with non-obvious meanings named constants.
- Search the workspace for a helper before writing one. Share an implementation when callers
  follow the same rule, even if today's code is short.
- Inline a trivial expression used once when the binding adds no meaning. Keep a name that
  explains a calculation or gives its units.
- Prefer early returns for failed preconditions when they keep the main path easy to follow.
  The constant-time rule for secret data still applies.
- Join conditions in a let-chain (`if let Some(header) = stored && header.height > floor`)
  rather than nesting one `if` in another.
- Take the elements of a sequence of known length by pattern (`let [only] = items else { .. }`),
  not by index.
- Code that must handle every field of a struct (a conversion to another type such as a result
  of the API, an encoding, a hash, a `Debug` or `Display` written by hand, a check of each
  field) takes the struct apart by a pattern without `..`:
  `let Transfer { recipient, amount } = transfer;`. A field added later then fails to compile
  there until it is handled, where `transfer.amount` would keep compiling and leave the new
  field out. For the same reason a `match` there names every variant, with no `_` arm.

## Ownership and performance

- Borrow when the caller retains ownership. Prefer `&[T]` for read-only access to a sequence.
  Pass small `Copy` values by value and move owned data when the callee consumes it.
- Avoid unnecessary clones, intermediate collections and repeated passes. Keep iterators lazy
  until a caller needs the collection. Preallocate only from a known, bounded size.
- Choose collections for their access patterns. Consider a vector for dense, bounded indices.
  Be ready to explain the cost of extra allocations or indirection on a hot path.

## API design

- Use the narrowest visibility callers need. Check downstream uses and public re-exports
  before removing or restricting an item. Identify and justify breaking changes in the PR.
- Keep independent choices separate in types and function signatures.
- Let callers express their intent. For example, a caller asking for blocks after a height
  passes that height. The implementation handles the exclusive bound and the maximum height.
- Use `Option` when absence has a distinct meaning. If omission always means the same default,
  apply it at the boundary and pass the resulting value on.

## Async

- At each `select!`, check what happens to the losing futures. Dropping one must leave shared
  state consistent and preserve work the caller still owes, including partially written data.
- Release locks before `.await` unless the operation requires holding one across the wait.
  In that case, explain why and check that the awaited operation can finish with the lock held.

## Types and errors

- Never use `as` to narrow a number or to convert between numeric types when the
  conversion can lose data. Use `TryFrom` or an equivalent checked conversion.
  For deliberate bit extraction, select the required bits or bytes explicitly.
- Prefer `From` or `Into` when widening. Use `as` only for a lossless widening
  when those conversions are unavailable, such as in a constant expression.
  Extracting an enum discriminant at its representation width is also fine.
- Encode invariants in types: fixed-size arrays or newtypes for keys, signatures, and seeds, not
  `Vec<u8>`.
- A quantity of the protocol has one type, a wrapper around one integer width, used wherever
  the quantity is held or passed, from the encoding to the API: `Amount`, `GasAmount`,
  `GasPrice`, `Height`, `Nonce`. No field or parameter holds one as a bare `u64` or `u128`,
  and no quantity has two widths. Arithmetic between two quantities is a method that names
  its result (`GasAmount::checked_mul(GasPrice) -> Option<Amount>`), so a price is never
  added to a balance. A quantity that has no type yet gets one before its second use.
- Library code returns `Result` with a typed error. `unwrap` is for tests alone: clippy
  refuses it elsewhere, in every workspace (`unwrap_used`). No `expect` on input-derived
  data; it is allowed only for invariants the code itself guarantees, with the reason in the
  message.
- Secret-holding types do not derive `Debug`, `Display`, or `Clone` without a reason, and are
  zeroized on drop.

## Untrusted input

- Treat every external byte string as adversarial. Check lengths before parsing, and cap
  allocations derived from input with explicit constants.
- Follow input-derived values through the calls they reach. Bound the work and concurrent tasks
  a request can trigger, even when the request itself is small.
- Check input-derived indices and slice bounds before use unless an invariant guarantees them.
  Return a typed error for invalid input.
- Prefer rejecting non-canonical encodings to normalizing them.

## Out-of-range values

- A value is checked where it enters: a transaction, a block, a peer message, a stored row or a
  configuration. One out of range is refused there with a typed error, against a named bound
  that keeps every later computation on it in range (`MAX_DELAY_BOUND_SECS` in
  `AccountDelays::new`). A request whose release point could pass `u64::MAX` is refused
  when it is made; it does not wait for a time that never comes.
- Code that relies on a bound takes a type that only the checking constructor builds
  (`DelayParams`), not a bare integer it would clamp.
- Past the entry point, a case the code guarantees cannot happen is a typed error that names the
  broken invariant (`TxFailure::NoSlotOfAction`), or an `expect` that names the guarantee. It is
  never a plausible substitute: `false`, `0`, `MAX`, a default, `None` meaning "never", a
  skipped item, a saturated, clamped, wrapped or truncated value, or an error dropped or
  reported as another. No doc comment promises one.
- Release builds do not check overflow. Where only a bound rules out an overflow, write
  `checked_*(..).expect("<the bound>")`, not a bare `+`, `-` or `*`.
- Exceptions, each with a comment that names it: arithmetic that is modular by its
  specification; metrics and log fields; local timers, deadlines and backoff, which decide no
  block and no state; a local bound on a cache, a queue or an allocation, where the substitute
  is the safe side; and a `min`, `max` or `unwrap_or` that is itself the rule (an account with no
  row is the empty record). A row the code itself writes and requires is never read as empty:
  its absence is a broken invariant.

## Documentation

- Explain decisions and constraints a reader cannot infer from the code. Remove comments that
  merely repeat the operation.
- Every sentence of a comment or doc comment starts with a capital letter and ends with a
  period.
- Document protocol ordering, storage layouts, encoding conventions and cryptographic choices
  where the code relies on them. Cite the specification section that requires the choice, if any.
- Doc comments use the exact parameter names and state what the type does not say: units,
  inclusive or exclusive bounds, what `None` means, and which spec section is implemented.

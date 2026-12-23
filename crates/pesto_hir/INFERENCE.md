# How inference publishes results

## Writers and revisions

Salsa provides parsed files, lowered modules, scopes and builtin definitions. Each IDE snapshot holds a `GlobalContext` handle to shared state for a fixed set of inputs. Every input change installs a new context. Edits to existing files can carry forward unaffected results. File creation or removal, prelude configuration, builtin or stub replacement and explicit repository invalidation start cold. Old snapshots retain their own context. Options are fixed when the analysis is constructed. Bazel rule refreshes and stub scans update their own Salsa inputs independently. A later stub event supersedes an unfinished scan.

File checks, document scans and CLI analysis share one writer. A revision creates a second writer on the first interactive type query so a hover can run during a file check. Each snapshot uses the same writer throughout recursive lookups and imports. Both writers see the same inputs, cancellation state and specialization budget. Each owns a separate cache of inferred values (its memo). This can duplicate work and memory when both cover the same files. The number of memos per revision stays bounded at two regardless of the worker count.

`with_tcx` locks the selected writer, moves its memo into a fresh query and restores the memo only after the query returns and revision cancellation is checked. An unwind drops that writer's entire memo. The next query can rebuild it from the same inputs. Cycle sentinels, load stacks, flow approximations, speculative parameters and diagnostic builders are query-local. Keep the existing re-entry guard when formatting types.

While waiting for the writer, check cancellation at 2 ms intervals. Cancelling one request lets an active transaction finish and preserve valid results, then stops the request before the next lookup. Cancelling the revision interrupts active queries at their cancellation checks. Drain the writers one at a time and keep admission closed until the last cancellation guard drops. Never hold both writer locks.

Each file publishes an immutable diagnostic slice. A hover may discover an error before a file check, so a successful query also saves pending diagnostics for files it visited. The first complete check walks statements and publishes an export summary. Later checks reuse both results. An importer checks for cycles before using the public binding's interned type or function handle. Missing entries use lazy resolution.

## What survives an edit

1. Both writers share a dependency graph. Ordinary loads record the source and each remote symbol read, including aliases. Use `TyContext::load_dependency` for operations that can inspect a whole module, including MODULE builtins and extension checks. Termination proofs record a named dependency only when the exported function is eligible for reuse. A specialization can store caller-owned types in the callee's cache, so link those files in both directions. A whole-file dependency takes precedence over all named reads on that edge. An opaque use of a known symbol affects only that symbol.
2. With the old revision cancelled, drain each writer separately. Transfer the memos, graph and specialization budget to the next revision. Merge any edited inputs still awaiting validation. Identical contents leave the input unchanged.
3. Before either writer enters, one worker checks each distinct missing disk path once and compares eligible bindings of edited modules. Verify tracked builtin producers here. Function and lambda handles get their metadata from the owning lowered module on demand. No disk or Salsa lookup runs under a writer or graph lock during validation. Finish all fallible work before modifying either memo.
4. Start with edited files, readers of recovered or uncertain paths, transient failures and cycle participants. Follow readers transitively. If the active prelude is affected, start cold since an implicit global can affect any BUILD file. Keep the edges of surviving readers, including the dependencies of reusable bindings in a file that needs a fresh diagnostic pass.
5. Evict affected files' expression, assignment, parameter, evidence, return, flow, usage, termination, export and diagnostic tables together. Load and specialization tables are shared with speculative queries and still require filtering by owner. Prune weak specialization entries after both writers have dropped old results.

### When a binding can survive

For each name, compare the ordered assignments in both revisions. The comparison covers integers, strings, booleans, None, nonempty homogeneous lists of these literals and fixed tuples of literals. Match nested tuple unpacking positionally. Count every target, including assignments whose source cannot be proved. Reject incomplete histories, repeated names in a single pattern and ambiguous shadowing for the affected names. A function can see multiple assignments, so comparing only the final value is insufficient. Transfer assignment completion markers only for unique direct scalar bindings whose inferred values match.

### Function bodies

Compare the exact source and function handles of each named definition and its nested functions. Walk each lexical scope separately. Collect local bindings before resolving references to enclosing scopes and module globals. Treat the outer definition and its nonescaping nested functions as a unit. Rebuild that unit if a captured value or local definition changes.

Track both sides of conditional calls and follow assignments to local function variables. Resolve module alias chains in declaration order. Calls through a parameter or a computed target also depend on how the call dispatched. Both writers and speculative child contexts record unverified dispatches. For example, calling an alias of `struct` can construct an inline type with a reference to the old call site. Withdraw the body's proof if an indirect call site made such a call. Discard these site IDs when evicting their file.

A caller reads the callee's return type. In the reverse direction, a parameterized function can infer its parameters from direct callers in the same file. Group references through aliases under their original definitions for invalidation. The parameter inference algorithm still uses only the calls it can resolve. Preserve caller order and the number of visible definitions of each argument source at a top-level call. Moving a call across a rebinding can change its evidence without changing the text of the call or the assignments.

Start with matching definitions and remove any that depend on a changed or unverified input. Follow reverse dependencies until no more names can be removed. This keeps direct and mutual recursion warm as a group. Changing one member invalidates the component and its dependents.

### Imports and re-exports

Compare ordered load statements, paths, local aliases and remote names in both revisions. Require a unique import in both snapshots. Record the most restrictive observed read for each remote name, across both writers.

- A verified symbol can survive changes to its source if its definition and dependencies stay stable.
- Data owned by an unchanged source, including dictionaries, computed scalar values and otherwise unsupported named functions, can survive edits to the importer. When the source changes, invalidate those uses and inspect the next read again.
- An opaque constructor can embed IDs from the importing file. Invalidate its dependents even on importer edits. Continue to assess unrelated names on the same load independently.

If a producer has no reusable bindings, compare its load topology only when a direct reader has independent bindings to preserve. Otherwise defer lowering the producer until a request needs it.

When a producer changes, remove affected aliases and propagate the loss through the wrapper's dependencies. Revisit readers if a second edit in the batch removes more names. Keep the edges of surviving bodies even if no request visits the wrapper between edits. Changed load lists, nested loads, import cycles, unsupported module control flow and whole-file reads require broader checks.

### Memo migration

Resolve statements, parameters and literals in the new lowering. Transfer only portable return types, parameter types with their evidence and literal expression types. Recompute uses, control flow, exports and diagnostics. Keep specializations, fallback reservations and the shared shape budget together under the same function handle. A specialization can contain caller-owned types. Keep its reverse edge and withdraw the affected function's proof when that caller changes.

The server checks publication status and the primary writer's completed export summaries before skipping a diagnostic job. BUILD visibility is an independent input. See [server scheduling](../pesto/SERVER.md).

## Where to make changes

All modules below share the input lifetime above. IDs for expressions, statements, flow nodes, loads and parameters are scoped to a file. A flow lookup also includes execution scope and name.

| Module under `src/typeck` | Inputs and recursion behavior |
| --- | --- |
| `session` | Own the two writers, shared budget, cancellation checks, memo publication and diagnostic buffers. Keep speculative state local to one query. |
| `session/invalidation` | Record readers, invalidate transitive dependencies, transfer committed results and verify their Salsa inputs. |
| `session/bindings`, `session/constants`, `session/bodies`, `session/inputs` | Compare binding histories and function dependencies and map surviving values to fresh IDs. |
| `type_refs`, `fields` and `params` | Resolve named types and project fields, signatures and return types from an existing type. |
| `infer/expressions` and `infer/operators` | Dispatch on the lowered expression and cache completed results. The `access` module handles field, index and slice operations. The `calls` module handles argument checking, call results and active parameters. |
| `infer/assignments` and `infer/containers` | Follow assignment sources, destructuring and container mutations. Stop when a source or refinement is already active. |
| `infer/flow` and `termination` | Iterate over provisional loop types. Apply condition and literal tests in `infer/flow/narrowing`. Bound non-returning call proofs by depth and steps. Cache only completed proofs. |
| `infer/functions` | Infer unannotated returns. Active definitions break recursion. A specialization gets isolated body state and shares the shape budget with nested calls. |
| `infer/callers` | Discover calls to a resolved definition in the same file. Collect arguments before inferring their types. Both named parameters and `**kwargs` use this walk. |
| `infer/parameters` and `evidence` | Collect usage in `usage` and combine evidence in `merge`. Active parameters stop recursive searches. Record a bounded sample for explanations. |
| `infer/loads` | Resolve file and load-item IDs. The active import path supplies cycle diagnostics. |
| `infer/kwargs` and `rules` | The `syntax` and `body` modules track aliases and local uses. `forwarding` follows downstream calls and `validation` checks arguments. Retain at most 256 known dictionary keys. Ambiguous transition owners fall back to generic attributes. |
| `infer/statements` | Walk a file once for return, reachability and unused-definition checks. Apply line suppressions before collecting diagnostics. |

A specialization key includes the definition, widened argument bindings and specialized parameters of lexical parents. Positions for enclosing parameters follow the inner parameters, from the nearest parent outward. Seed the child with those same bindings so equal inner arguments under different outer calls retain their distinct types. Each definition gets at most 16 distinct shapes per revision and 128 KiB of estimated work, measured as source span times shape count. Depth is limited to three. Repeated shapes reuse the cache. An over-budget request gets the general return type. The byte limit estimates work. It does not bound memory.

Both writers consult one set of admitted keys. Hold the budget lock only during admission and release it before recursively inferring a body. The shared table has weak references. A memo retains strong references to keys it specializes and to the keys responsible for a cached fallback. An aborted query can release unused reservations without changing another writer's answers.

## How to verify changes

Run `cargo test -p pesto_hir --lib`, `cargo test -p pesto_ide --lib` and `cargo test -p pesto --test workspace_io`. Pair a failing example with a valid control. Compare warm and fresh analyses after changes and vary whether a hover, file check or import comes first. Exercise both default and preview diagnostics.

Run `cargo test -p pesto_ide --lib inference_tests::incremental` for cache hit assertions and comparisons with fresh analysis. Run `cargo test -p pesto_ide --lib inference_tests::concurrency` to exercise simultaneous imports, edits, cancellation and specialization. Use the scheduling tests in the [server guide](../pesto/SERVER.md) for admission and fairness.

`RUST_LOG=pesto::commands::check=debug pesto check --no_fetch .` prints query counts, accumulated and maximum mutex wait in microseconds, expression, file and export lookups, and specialization fallbacks. The server logs the same counters on shutdown. Counters span revisions and cover successful queries. The totals include the interactive subset reported by `interactive_queries`, `interactive_wait_us` and `interactive_max_wait_us`. Measure client latency separately. Accumulated waits from concurrent workers can exceed elapsed time.

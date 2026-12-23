# How inference publishes results

## One writer per input revision

Salsa provides parsed files, lowered modules, scopes and builtin definitions. IDE snapshots share one `GlobalContext` for a fixed set of inputs. A file creation, edit, deletion, prelude change, builtin or stub replacement, or explicit repository invalidation swaps in an empty context. Old snapshots retain the old context. Options are fixed when the analysis is constructed. Bazel rule refreshes and stub scans update their own Salsa inputs independently. A later stub event supersedes an unfinished scan.

`with_tcx` locks that revision, moves its memo into a fresh query and restores the memo only after the query returns and cancellation is checked. An unwind drops the entire memo. The next query can rebuild it from the same inputs. Cycle sentinels, load stacks, flow approximations, speculative parameters and diagnostic builders are query-local. Keep the existing re-entry guard when formatting types.

Each file publishes an immutable diagnostic slice. A hover may discover an error before a file check, so a successful query also saves pending diagnostics for files it visited. The first complete check walks statements and publishes an export summary. Later checks reuse both results. An importer checks for cycles before using the public binding's interned type or function handle. Missing entries use lazy resolution. Summaries are valid only in the same revision. An unchanged public signature alone cannot establish that dependent bodies, type explanations or diagnostics are still current.

## Where to make changes

All modules below share the input lifetime above. IDs for expressions, statements, flow nodes, loads and parameters are scoped to a file. A flow lookup also includes execution scope and name.

| Module under `src/typeck` | Inputs and recursion behavior |
| --- | --- |
| `infer/expressions` and `infer/operators` | Resolve lowered expressions, argument slots and operand types. Cache completed expression results. Delegate cycles to the binding, flow or function being resolved. |
| `infer/assignments` and `infer/containers` | Follow assignment sources, destructuring and container mutations. Stop when a source or refinement is already active. |
| `infer/flow` and `termination` | Iterate over provisional loop types. Bound non-returning call proofs by depth and steps. Cache only completed proofs. |
| `infer/functions` | Infer unannotated returns. Active definitions break recursion. A specialization gets isolated body state and shares the shape budget with nested calls. |
| `infer/parameters` and `evidence` | Combine annotations, rule declarations, docstrings, defaults, usage and callers. Active parameters stop recursive searches. Record a bounded sample for explanations. |
| `infer/loads` | Resolve file and load-item IDs. The active import path supplies cycle diagnostics. |
| `infer/kwargs` and `rules` | Follow forwarding paths and project declared rule fields. Retain at most 256 known dictionary keys. Ambiguous transition owners fall back to generic attributes. |
| `infer/statements` | Walk a file once for return, reachability and unused-definition checks. Apply line suppressions before collecting diagnostics. |

A specialization key consists of a definition and its widened argument bindings. Each definition gets at most 16 distinct shapes per revision and 128 KiB of estimated work, measured as source span times shape count. Depth is limited to three. Repeated shapes reuse the cache. An over-budget request gets the general return type. The byte limit estimates work. It does not bound memory.

## How to verify changes

Run `cargo test -p pesto_hir --lib`, `cargo test -p pesto_ide --lib` and `cargo test -p pesto --test workspace_io`. Pair a failing example with a valid control. Compare warm and fresh analyses after changes and vary whether a hover, file check or import comes first. Exercise both default and preview diagnostics.

`RUST_LOG=pesto::commands::check=debug pesto check --no_fetch .` prints query counts, accumulated and maximum mutex wait in microseconds, expression, file and export lookups, and specialization fallbacks. The server logs the same counters on shutdown. Counters span revisions and cover successful queries. Include both hits and misses when computing rates. Compare interactive latency and contention on both small and large workspaces before moving to parallel body inference.

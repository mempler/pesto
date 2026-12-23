# Working on Pesto's language server

The event loop owns one mutable `Server` per connection. It applies document changes and publishes worker results. Interactive requests run against a `ServerSnapshot`. Blocking workspace work uses a separate pool so a slow Bazel invocation leaves capacity for local navigation.

## Configuration

| Change | Where it belongs under `src/` |
| --- | --- |
| CLI options and defaults | `commands/server.rs`. Both `pesto` and `pesto server` use the same Clap defaults. |
| Shared type inference flags | `commands.rs`. The conversion to IDE options is shared by the server and `check`. |
| Providers the server advertises | `config/capabilities.rs`. Keep the semantic token legend aligned with the IDE encoder. |
| Features a client supports | `config.rs`. Read each capability and opt-in separately during initialization. |
| Root and Bazel command | `Startup` in `config.rs`. An explicit root wins. A single workspace folder can supply a missing root. |
| Effective settings | `ServerConfig` in `config.rs`. The server and its snapshots share these settings. Keep runtime state out of them. |

## Background work

`server/lifecycle.rs` governs Bazel initialization. Local analysis starts immediately. Local-only sessions stay local after a retry or configuration edit. For other sessions, the initial load goes from idle to loading. Success installs the workspace metadata and starts dependent services. Failure returns to idle with an error status and leaves local analysis available.

A manual retry during a load shares the current attempt. A real configuration change supersedes that load. Discard its result, clear stale repository mappings and start one replacement after it finishes. An rc or version change can invalidate the output base and rule definitions. Keep unsaved documents and the local index alive during that transition.

| Work | Owner and invariant |
| --- | --- |
| Target queries | `server/targets.rs` tracks package scope, drafts, one active query and a trailing refresh. A timer wakes the loop even when a save is the last event. |
| Fetches and repository mappings | `server/repositories.rs` checks generations and tracks failed attempts. Respect the configured fetch policy on retry. |
| Registry metadata | `server/registry.rs` batches requests and refreshes diagnostics only for affected module documents. |
| Workspace scans | `server/index.rs` tracks local and external scans independently. A stale result cannot establish rename coverage. |
| Work progress | `server/progress.rs` gates messages on negotiated client support. Pair each begin with an end, including failure and supersession. |

## Worker pools and admission

The CPU pool uses the available core count clamped to 3–8 workers. The blocking I/O pool uses 3–4 workers. Formatting runs on its own tool supervisor. Keep a CPU slot available for one diagnostic job. After an edit, check the most recently changed open buffer first among the documents that need diagnostics.

The event loop starts with the open buffers for each generation. After debounce, one CPU job validates the primary inference cache and identifies documents that can stay quiet. A document needs a successful publication for the exact open session and version, a complete surviving type check and current visibility inputs. The event loop ignores a stale selection. It forgets publication state on dispatch and restores it only when the final diagnostics reach the client, including empty results. This keeps superseded native and Buildifier work eligible after a burst of edits.

MODULE extension reads enter the inference graph. The workspace index tracks actual cross-package visibility reads, including references to absent targets. Registry updates and explicit refreshes bypass selection for the requested files. Documents without a completed type check, including rc files, are rechecked conservatively. File creation, removal or a mapping refresh still invalidates inference globally. See [what survives an edit](../pesto_hir/INFERENCE.md#what-survives-an-edit) before adding a new input.

`RequestWork::class` in `dispatcher.rs` controls both admission and the [inference writer](../pesto_hir/INFERENCE.md). Treat whole-document and workspace walks as scans, including semantic tokens, inlay hints, references and target listings. Scans leave at least one request slot for interactive work such as hover. Each class keeps FIFO order. While both classes are eligible, a waiting scan gets at least every fourth admission.

The queue holds up to 64 waiting client requests. The last eight places are reserved for interactive work. One coalesced index summary can also wait in the scan queue. It takes a scan slot when admitted and captures the latest revision then. Queued work holds no analysis snapshot. Keep completion accounting paired with admission even on cancellation or supersession.

## Requests and shutdown

Register a request in `event_loop.rs`. The dispatcher owns queue limits, cancellation and stale responses. Put protocol conversion in `handlers/requests/` under completion, document features, edits, hierarchy or navigation. Shared helpers in `handlers/requests.rs` release the document lock before querying analysis and convert UTF-16 positions. Keep language behavior in the [IDE layer](../pesto_ide/README.md).

Shutdown stops admission and drops the server. Each outstanding request receives a cancellation response before the shutdown acknowledgement. The transport then waits up to 30 seconds for exit, ignores late notifications and rejects new requests. Exit before shutdown is an error.

## Focused tests

Run these commands from the repository root. The stdio tests use disposable workspaces and controlled tools.

```sh
cargo test -p pesto --bin pesto lsp_tests::lifecycle
cargo test -p pesto_ide --lib inference_tests::concurrency
cargo test -p pesto_ide --lib inference_tests::incremental
cargo test -p pesto --test workspace_io lifecycle::
cargo test -p pesto --test workspace_io configuration_changes_during_startup
cargo test -p pesto --test workspace_io request_handlers::
```

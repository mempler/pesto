# Pesto

Pesto is a Language Server (LSP), Debug Adapter (DAP), and CLI typechecker for Bazel Starlark. It is forked from [`starpls`](https://github.com/withered-magic/starpls) and scoped exclusively to Bazel.

## Supported Files

| Pattern | Bazel context |
| --- | --- |
| `BUILD`, `BUILD.bazel`, `BUILD.*`, `*.BUILD`, `*.BUILD.bazel` | `BUILD` |
| `*.bzl` | `.bzl` extensions and rules |
| `*.scl` | Starlark configuration files |
| `MODULE.bazel`, `*.MODULE.bazel` | Bzlmod module definition |
| `REPO.bazel` | Repository metadata |
| `VENDOR.bazel` | Vendor configuration |
| `*.cquery`, `*.query.bzl` | `cquery` Starlark output formatters |
| `tools/build_rules/prelude_bazel` | Prelude file |
| `WORKSPACE`, `WORKSPACE.bazel`, `WORKSPACE.bzlmod` | Legacy workspace files |
| `.bazelrc`, `*.bazelrc`, `.bazelrc.*` | Bazel rc configuration (live flags via `bazel help flags-as-proto`) |
| `.bazeliskrc`, `*.bazeliskrc` | Bazelisk configuration |

## Capabilities

- **Analysis & Diagnostics**: Error-resilient incremental parsing, type inference with rule `ctx` attribute inference and code-flow analysis with type-guard narrowing (both enabled by default), PEP 484 type comments, validation of `struct`s, providers, rules, and call arguments, plus optional `buildifier` lint diagnostics.
- **Navigation & Refactoring**: Go to definition, declaration, and type definition; find references; rename with `prepareRename`; call hierarchy; document and workspace symbols; document links; linked editing ranges; `willRenameFiles` updates to `load()` labels; quick fixes and organize imports.
- **Editor Assistance**: Completions (variables, builtins, attributes, provider/struct fields, optional workspace labels, snippets), hover documentation, signature help, semantic tokens, inlay hints, folding and selection ranges, document highlights, `BUILD` CodeLens (`Build`/`Test`/reference counts), and `buildifier` formatting.
- **Bzlmod & Bazel 8/9**: Bazel Central Registry (BCR) metadata prefetching, module/version completions, hover docs, and diagnostics for `MODULE.bazel` / `*.MODULE.bazel`, `MODULE.bazel.lock` watching, automatic external repository fetching (including during `pesto check`), nested local repository support, batched background repo-mapping cache prefetching, and invalidation on save/change.
- **`.bazelrc` & `.bazeliskrc`**: First-class parsing, diagnostics, completions, hover docs, go to definition, document links, document symbols, config rename, semantic tokens, folding ranges, and quick fixes. Bazel commands and flags are fetched dynamically via `bazel help flags-as-proto` (never hardcoded) and refreshed when `.bazeliskrc` or `.bazelversion` changes.
- **Starlark Debugger (DAP)**: `pesto dap` adapts the Debug Adapter Protocol over stdio or TCP to Bazel's `--experimental_skylark_debug` server.

## Installation

### Prebuilt Binary

Download the archive for your OS and architecture from [GitHub Releases](https://github.com/mempler/pesto/releases), make it executable, and place it on `PATH`:

```sh
chmod +x pesto
```

On macOS, if Gatekeeper blocks the unsigned binary, clear the quarantine attribute or allow it via Finder (`Right-click > Open`):

```sh
xattr -d com.apple.quarantine pesto
```

### Build from Source

```sh
bazelisk build -c opt //crates/pesto
```

To build and copy the binary to `editors/code/bin/pesto`:

```sh
bazelisk run -c opt //editors/code:copy_pesto
```

## Editor Setup

### VS Code

Use the first-party extension in [`editors/code/`](editors/code/README.md) (targets VS Code `>= 1.151.1`). It manages the `pesto` binary, exposes all server settings, adds a **Bazel Targets** Explorer view, registers Bazel tasks and problem matchers, and configures the Starlark DAP debugger.

Alternatively, launch `pesto` through [`vscode-bazel`](https://github.com/bazelbuild/vscode-bazel) (`>= 0.10.0`):

```jsonc
{
  "bazel.lsp.command": "pesto",
  // The "server" subcommand is required when passing server flags.
  "bazel.lsp.args": ["server", "--experimental_use_code_flow_analysis"]
}
```

If another editor task runs Bazel on startup, server initialization may wait for the Bazel lock to clear.

### Neovim

With Neovim's native LSP configuration (`nvim-lspconfig`):

```lua
vim.lsp.config("pesto", {
  cmd = { "pesto", "server" },
  filetypes = { "bzl" },
  root_markers = { "MODULE.bazel", "REPO.bazel", "WORKSPACE.bazel", "WORKSPACE" },
})
vim.lsp.enable("pesto")
```

### Zed

Install the [`zed-starlark`](https://github.com/zaucy/zed-starlark) extension and configure it to launch `pesto server`.

## CLI Reference

Subcommands:

- `pesto` / `pesto server [FLAGS]` — start the LSP server over stdio.
- `pesto dap [--bazel_path <PATH>] [--port <PORT>]` — start the Starlark DAP adapter over stdio (or listen on `127.0.0.1:<PORT>`).
- `pesto check [FLAGS] <PATHS>...` — run static analysis and print diagnostics.
- `pesto version` — print the version string and exit.

### `pesto server` Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--bazel_path <PATH>` | `bazel` | Path to the Bazel binary. |
| `--bazel_startup_arg=<ARG>` | none | Pass one startup argument before each Bazel command. Repeat for additional arguments. Also supported by `pesto check`. |
| `--buildifier_path <PATH>` | `buildifier` | Path to `buildifier` for formatting and linting. |
| `--enable_buildifier_lint` | `false` | Emit `buildifier` lint diagnostics. |
| `--disable_inlay_hints` | `false` | Disable inlay hints. |
| `--disable_semantic_tokens` | `false` | Disable semantic token highlighting. |
| `--disable_code_lens` | `false` | Disable `BUILD` target CodeLens. |
| `--disable_workspace_indexing` | `false` | Disable background indexing of workspace Starlark files. |
| `--local_only` | `false` | Skip Bazel and registry network requests for analysis. |
| `--no_fetch` | `false` | Skip explicit requests for missing external repositories. |
| `--disable_bcr_network` | `false` | Disable network requests to the Bazel Central Registry. |
| `--preview_diagnostics` | `false` | Check every known union arm, unsafe optional access and arithmetic, and reachable fallthrough in annotated functions. Also available in `pesto check`. |
| `--disable_infer_ctx_attributes` | `false` | Disable inference of rule `ctx.attr` fields (enabled by default). |
| `--disable_code_flow_analysis` | `false` | Disable code-flow analysis and type-guard narrowing (enabled by default; `--experimental_use_code_flow_analysis` is still accepted for compatibility). |
| `--experimental_enable_label_completions` | `false` | Augment local targets with Bazel query results at startup. BUILD saves refresh affected packages. |
| `--experimental_goto_definition_skip_re_exports` | `false` | Skip re-exported `load()` statements on Go to Definition. |
| `--analysis_debounce_interval <MS>` | `250` | Wait time after an edit before re-running diagnostics. |
| `--stub_paths <PATHS>` | none | Comma-separated Starlark/Python stub files or directories providing extra builtins. |

### Workspace startup and offline analysis

Local navigation starts while Bazel loads. The language server reports the workspace path and Bazel state in the client log. Changes to `.bazelversion`, `.bazeliskrc` or Bazel rc files reload the workspace configuration while preserving open drafts.

After a repository fetch or mapping lookup fails, Pesto reports partial coverage. Once the dependency is available, choose **Retry Bazel** in the VS Code language status menu. The server retries failed requests and rechecks open files. With automatic fetching disabled, populate the repository first. Retry respects that setting.

Use `pesto server --local_only`, `pesto check --local_only .` or the VS Code setting `pesto.localOnly` to analyze local sources without starting Bazel or contacting registries. Expect limited external definitions, rule information and completions. Local Buildifier, explicit Bazel tasks and debugging are separate.

Both commands support `--no_fetch` (`pesto.repositoryFetch.enable` set to false). This disables Pesto's automatic requests for missing repositories. Bazel metadata commands can still access the network. The server's `--disable_bcr_network` (`pesto.bcrNetwork.enable` set to false) controls registry network requests independently. The CLI check already uses local registry data only. Standalone nested workspaces resolve dependencies already on disk. Automatic fetching is limited to the main workspace.

### Workspace targets

Pesto uses the nearest Bazel workspace root and keeps standalone nested workspaces separate. The CLI and editor skip hidden directories, `bazel-*` directories, `target`, `node_modules` and directory prefixes listed in `.bazelignore`. Directory scans do not follow symlinks. You can still open or explicitly check a file. Open documents take priority over disk results, including during a rescan.

Background discovery reads up to 5,000 local files and 300 external Starlark modules, each up to 1 MiB. The Targets view indexes literal declarations. Computed names, parse errors and incomplete local scans can make coverage partial. Bazel can confirm a target even if a macro generated it and there is no literal source location. The local index does not establish that a workspace builds.

Other LSP clients can opt in with `initializationOptions.workspaceIndex = true`. Check for `capabilities.experimental.pestoWorkspaceIndex` before using these requests.

| Request | Input and result |
| --- | --- |
| `pesto/workspaceStatus` | Send `{}` for the root URI, Bazel and index states, revision and repositories. The `pesto/workspaceChanged` notification has the same payload. |
| `pesto/targets` | Omit `package` to list packages. Use an empty string for the root package or `*` to search across packages. Optional fields are `repository`, `search`, zero-based `offset` and `limit` (default 100, maximum 500). Compare the returned revision before combining pages. |
| `pesto/targetAtCursor`, `pesto/resolveLabel`, `pesto/inferredType` | Send standard text document position parameters to inspect a target, explain label resolution or read an inferred type. |
| `pesto/explainType` | Send text document position parameters when `capabilities.experimental.pestoTypeExplanation` is true. Returns `inferredType`, `evidence`, optional `declaration` and `unknownReason`, or `null` when there is no expression. |
| `pesto/retryWorkspace` | Send `{}` to retry failed startup, target queries, repository fetches or mapping lookups. Monitor `pesto/workspaceChanged` for the result. |

### `pesto check` Example

`pesto check` requires at least one path. Omitting all paths exits with status 2 before Bazel starts. Use `.` to check the current directory and nested local repositories. Pesto fetches missing external repositories automatically unless you pass `--no_fetch`.

```sh
pesto check .
```

If an automatic fetch fails, Pesto warns once per repository that analysis may be incomplete.
Warnings alone leave the exit status at 0. Analysis errors still exit with status 1.
With `--no_fetch` or `--local_only`, unresolved imports can still produce warnings.

Use `--bazel_path <PATH>` to select the Bazel executable or `--disable_code_flow_analysis` to turn off flow analysis.
Use `pesto check --output_base "/path/to/bazel cache" .` to select a Bazel output base.
You can also pass it through `--bazel_startup_arg`. Supplying both forms together
is an error. With `--local_only`, Pesto skips Bazel and ignores its startup options.

### Inspecting inferred types

Use **Pesto: Show Inferred Type** in VS Code to inspect the type at the cursor, the declaration and available inference evidence. Older servers continue to return the type alone. For stricter checks enable `pesto.previewDiagnostics.enable` or run `pesto check --preview_diagnostics .`. A guard such as `if x == None: return` can make later use of a local value safe. Narrowing is more limited for repeated attribute lookups.

The language server reloads configured stubs on save or when a client reports watched file changes. The extension watches configured files and the `.bzl`, `.star` and `.pyi` files under configured stub directories in trusted workspaces.

### PEP 484 Type Comments

Pesto reads [PEP 484 type comments](https://peps.python.org/pep-0484/#type-comments) for variables, parameters, and return values:

```python
def _impl(ctx):
    # type: (ctx) -> Unknown
    ctx.actions.write(...)
```

For rule implementations defined with `rule(implementation = _impl, attrs = { ... })`, `ctx.attr` attributes are inferred automatically unless `--disable_infer_ctx_attributes` is set.

## Debugging Starlark

`pesto dap` uses stdio by default. `pesto dap --port 4711` serves one DAP client over loopback. The editor connection and the Bazel debug server use separate ports. In VS Code, choose **Debug Bazel Target (Starlark)** or configure [launch or attach](editors/code/README.md#launchjson-starlark-dap).

Breakpoints stay unverified until Bazel reports a hit. Stack, scope and variable handles last through paging and expire when their thread resumes, stops again or the target changes. Evaluate requires a current top frame. Bazel exposes only the selected thread's current environment and can reject expressions involving local variables. Pesto can still display a matching bare local from that frame when Bazel reports it as undefined.

### Testing the adapter

The Rust suite exercises DAP framing over loopback against a protobuf peer. The Python smoke test creates a temporary module and uses an installed Bazel to launch a real analysis-only debug build, set a conditional breakpoint, inspect the frame, evaluate a local, step and resume.

```sh
cargo test --locked -p pesto --bin pesto dap::
cargo build --locked --release --bin pesto
python3 crates/pesto/tests/debug_smoke.py target/release/pesto
```

For an offline fixture, add `--offline --platforms /absolute/path/to/platforms` with a local copy of `@platforms`. To exercise a separate Bazel process, start its Starlark debug server and pass `--attach-port`, `--workspace`, `--target`, `--source`, `--line` and `--expression`. Pick a line that will run in that build. The harness requires a real stop and a clean exit for builds it launches.

## Development

### Prerequisites

- Bazelisk (Bazel version pinned in `.bazelversion`: `9.4.0`)
- Rust nightly toolchain (pinned in `rust-toolchain.toml`, managed automatically by Bazel or `rustup`)
- `pnpm` (for `editors/code`)

### Common Commands

```sh
# Build and test everything with Bazel
bazelisk build //...
bazelisk test //...

# VS Code extension checks (typecheck, lint, unit tests)
pnpm --dir editors/code install
pnpm --dir editors/code run test

# Bundle extension output
pnpm --dir editors/code run compile
```

For interactive extension debugging in VS Code, run `Run and Debug > Run Extension (Debug Build)`.

The [server guide](crates/pesto/SERVER.md) covers startup, configuration, request handling and shutdown. See the [IDE development guide](crates/pesto_ide/README.md) for completions, navigation and edits, and the [inference design notes](crates/pesto_hir/INFERENCE.md) for caching, invalidation and cycle handling.

### Repository Layout

| Path | Purpose |
| --- | --- |
| `crates/pesto` | LSP server, DAP adapter, and CLI binary |
| `crates/pesto_ide` | IDE features (completions, hover, diagnostics, navigation, bzlmod, CodeLens) |
| `crates/pesto_hir` | Name resolution, type inference, and code-flow analysis |
| `crates/pesto_bazel` | Bazel CLI integration, label parsing, builtins, BCR client, Starlark debug client |
| `crates/pesto_syntax` | Typed AST and CST utilities |
| `crates/pesto_parser` | Error-resilient Starlark parser |
| `crates/pesto_lexer` | Starlark lexer |
| `crates/pesto_common` | Shared types, Salsa database traits, diagnostics |
| `crates/pesto_intern` | String interning |
| `editors/code` | VS Code extension |

## Known Limitations

- If an expression or type exceeds the parser's nesting limit, Pesto reports a diagnostic and resumes at a recovery point. Split the expression into smaller assignments or simplify the type to restore full analysis.
- Brand-new, experimental, or custom Bazel APIs that are not yet present in the bundled `builtin.pb` can be supplemented with `--stub_paths`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

## Acknowledgements

- Forked from [`starpls`](https://github.com/withered-magic/starpls).
- Architecture follows patterns from [`rust-analyzer`](https://github.com/rust-lang/rust-analyzer).
- Type inference design draws from [`Pyright`](https://github.com/microsoft/pyright).

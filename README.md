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

## Capabilities

- **Analysis & Diagnostics**: Error-resilient incremental parsing, type inference with rule `ctx` attribute inference (enabled by default), PEP 484 type comments, optional code-flow analysis, validation of `struct`s, providers, rules, and call arguments, plus optional `buildifier` lint diagnostics.
- **Navigation & Refactoring**: Go to definition, declaration, and type definition; find references; rename with `prepareRename`; call hierarchy; document and workspace symbols; document links; linked editing ranges; `willRenameFiles` updates to `load()` labels; quick fixes and organize imports.
- **Editor Assistance**: Completions (variables, builtins, attributes, provider/struct fields, optional workspace labels, snippets), hover documentation, signature help, semantic tokens, inlay hints, folding and selection ranges, document highlights, `BUILD` CodeLens (`Build`/`Test`/reference counts), and `buildifier` formatting.
- **Bzlmod & Bazel 8/9**: Bazel Central Registry (BCR) metadata prefetching, module/version completions, hover docs, and diagnostics for `MODULE.bazel` / `*.MODULE.bazel`, `MODULE.bazel.lock` watching, automatic external repository fetching, and repo-mapping cache invalidation on save/change.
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
| `--buildifier_path <PATH>` | `buildifier` | Path to `buildifier` for formatting and linting. |
| `--enable_buildifier_lint` | `false` | Emit `buildifier` lint diagnostics. |
| `--disable_inlay_hints` | `false` | Disable inlay hints. |
| `--disable_semantic_tokens` | `false` | Disable semantic token highlighting. |
| `--disable_code_lens` | `false` | Disable `BUILD` target CodeLens. |
| `--disable_workspace_indexing` | `false` | Disable background indexing of workspace Starlark files. |
| `--disable_bcr_network` | `false` | Disable network requests to the Bazel Central Registry. |
| `--disable_infer_ctx_attributes` | `false` | Disable inference of rule `ctx.attr` fields (enabled by default). |
| `--experimental_use_code_flow_analysis` | `false` | Enable code-flow analysis during type checking. |
| `--experimental_enable_label_completions` | `false` | Enable workspace target label completions (queries all targets). |
| `--experimental_goto_definition_skip_re_exports` | `false` | Skip re-exported `load()` statements on Go to Definition. |
| `--analysis_debounce_interval <MS>` | `250` | Wait time after an edit before re-running diagnostics. |
| `--stub_paths <PATHS>` | none | Comma-separated Starlark/Python stub files or directories providing extra builtins. |

### `pesto check` Example

```sh
pesto check --experimental_use_code_flow_analysis .
```

### PEP 484 Type Comments

Pesto reads [PEP 484 type comments](https://peps.python.org/pep-0484/#type-comments) for variables, parameters, and return values:

```python
def _impl(ctx):
    # type: (ctx) -> Unknown
    ctx.actions.write(...)
```

For rule implementations defined with `rule(implementation = _impl, attrs = { ... })`, `ctx.attr` attributes are inferred automatically unless `--disable_infer_ctx_attributes` is set.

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

- Type guards are not implemented.
- Type checking can emit false positives where Bazel's generated builtin definitions are incomplete or inaccurate; some checks are downgraded to warnings for this reason.
- Type checking and Go to Definition for external repositories require those repositories to be fetched in the Bazel output base (`bazel fetch //...`).
- Nested local repositories are not yet supported.
- First-time analysis of a file under Bzlmod can be slower while `bazel mod dump_repo_mappings` populates the repo-mapping cache.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

## Acknowledgements

- Forked from [`starpls`](https://github.com/withered-magic/starpls).
- Architecture follows patterns from [`rust-analyzer`](https://github.com/rust-lang/rust-analyzer).
- Type inference design draws from [`Pyright`](https://github.com/microsoft/pyright).

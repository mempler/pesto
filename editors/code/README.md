# Pesto — Bazel Starlark

VS Code extension for Bazel Starlark backed by the `pesto` language server (`pesto server`) and Starlark debugger (`pesto dap`).

## Get started

Open a folder containing `MODULE.bazel` or `WORKSPACE`. You can also open a package folder inside that workspace.

1. Choose **Pesto: Go to Bazel Target…** in the Command Palette. Type a label like `//app:server` or a rule kind like `cc_test`. Press Enter to open the definition.
2. In Explorer, expand **Bazel Targets**. The funnel filters the tree and **Clear Target Filter** restores the package list. The magnifying glass opens the target picker without changing your filter.
3. In a BUILD file, right-click and choose **Pesto** for label, type and task actions. Use **Pesto: Workspace Actions…** to run a check, review output or change settings.

Choose **Pesto: Get Started** to reopen the walkthrough. In Restricted Mode, highlighting stays available while server and task commands are disabled.

## Requirements

- Visual Studio Code `1.151.1` or newer.
- A `pesto` executable resolved in the following order:
  1. `__PESTO_SERVER_DEBUG` environment variable (development override).
  2. `pesto.serverPath` setting (trusted workspaces only).
  3. Bundled binary at `<extension>/bin/pesto` (`pesto.exe` on Windows).
  4. `pesto` on `PATH`.
- Optional: `buildifier` for document formatting and lint diagnostics (`pesto.buildifierLint.enable`).

## Supported Files

- **Starlark (`starlark`)**: `*.bzl`, `*.scl`, `*.cquery`, `*.query.bzl`, `BUILD`, `BUILD.bazel`, `BUILD.*`, `*.BUILD`, `*.BUILD.bazel`, `MODULE.bazel`, `*.MODULE.bazel`, `REPO.bazel`, `VENDOR.bazel`, `WORKSPACE`, `WORKSPACE.bazel`, `WORKSPACE.bzlmod`, `prelude_bazel`.
- **Bazel RC (`bazelrc`)**: `.bazelrc`, `*.bazelrc`, `.bazelrc.*`.
- **Bazelisk RC (`bazeliskrc`)**: `.bazeliskrc`, `*.bazeliskrc`.
- **JSON (`json`)**: `MODULE.bazel.lock`.

Default editor indentation for `[starlark]` is set to 4 spaces.

## Features

- **LSP Support**: Completions, hover documentation, go to definition/declaration/type definition, find references, rename (`prepareRename`), document and workspace symbols, call hierarchy, semantic tokens, inlay hints, folding and selection ranges, document links, linked editing, code actions, organize imports, `willRenameFiles` updates to `load()` labels, `BUILD` CodeLens, and `buildifier` formatting/linting.
- **Bazel 8/9 & Bzlmod**: File watchers for Starlark files, `MODULE.bazel.lock`, `.bazelrc`, `.bazeliskrc`, and `.bazelversion`; Bzlmod/Bazel directive highlighting, BCR metadata prefetching and diagnostics, `bazel mod tidy`, and `bazel fetch`.
- **`.bazelrc` & `.bazeliskrc`**: TextMate syntax highlighting, language configuration, and full LSP support powered dynamically by `bazel help flags-as-proto`.
- **Bazel Targets View** lists packages and targets on demand in Explorer. Build, Test, Run, Debug, and Copy Label use the selected workspace and repository.
- **Tasks & Problem Matchers**: `bazel` task provider (`build`, `test`, `run`, `mod tidy`, `fetch`), `pesto check` task, `$bazel-starlark` (`ERROR`/`WARNING`), and `$bazel-starlark-traceback` matchers.
- **Starlark Debugger (DAP)**: Launch or attach to Bazel's `--experimental_skylark_debug` server via `type: "starlark"`.
- **Status & Logging** shows the active editor's Bazel root, server version, binary source, workspace mode, Bazel availability and indexing state in the language status menu. Use **Retry Bazel** there after fixing a failed initialization.
- **Inspection & Navigation**: Virtual documents for HIR (`pesto-hir`) and syntax trees (`pesto-syntax-tree`), plus `Go to Bazel Rules Referencing File`.
- **Workspace Trust & Agent Mode**: `untrustedWorkspaces: "limited"` keeps syntax highlighting active while disabling process execution and restricting executable/stub path settings. Toast notifications are routed to logs when `workspace.isAgentManaged` is true.

## Settings

Choose **Pesto: Open Settings**. Settings are grouped under **Editor**, **Workspace**, **Analysis**, **Bazel** and **Tools and logging**. To work without Bazel, turn on **Local Only** under **Workspace**.

| Setting | Type | Default | Scope | Description |
| --- | --- | --- | --- | --- |
| `pesto.serverPath` | `string` | — | `machine-overridable` | Custom path to `pesto` (supports `${workspaceFolder}`, `~`). Restricted in untrusted workspaces. |
| `pesto.bazelPath` | `string` | — | `machine-overridable` | Custom path to Bazel (supports `${workspaceFolder}`, `~`). Restricted in untrusted workspaces. |
| `pesto.buildifierPath` | `string` | — | `machine-overridable` | Custom path to `buildifier` (supports `${workspaceFolder}`, `~`). Restricted in untrusted workspaces. |
| `pesto.buildifierLint.enable` | `boolean` | `false` | `resource` | Enable `buildifier` lint diagnostics. |
| `pesto.inlayHints.enable` | `boolean` | `true` | `resource` | Enable inlay hints for parameters, inferred types, and BCR metadata. |
| `pesto.semanticTokens.enable` | `boolean` | `true` | `resource` | Enable semantic token highlighting. |
| `pesto.codeLens.enable` | `boolean` | `true` | `resource` | Enable Build/Test/reference Code Lenses in `BUILD` files. |
| `pesto.workspaceIndexing.enable` | `boolean` | `true` | `resource` | Enable background indexing of workspace Starlark files. |
| `pesto.localOnly` | `boolean` | `false` | `resource` | Skip Bazel and registry network access for the server and checks. Local Buildifier, explicit Bazel tasks and debugging are independent. |
| `pesto.repositoryFetch.enable` | `boolean` | `true` | `resource` | Fetch missing external repositories for analysis. Disabling this still allows Bazel metadata commands and their network access. |
| `pesto.bcrNetwork.enable` | `boolean` | `true` | `resource` | Allow network requests to the Bazel Central Registry for `MODULE.bazel` features. |
| `pesto.previewDiagnostics.enable` | `boolean` | `false` | `resource` | Preview stricter diagnostics for unions, optional values and missing returns in the server and checker. |
| `pesto.inferCtxAttributes.enable` | `boolean` | `true` | `resource` | Infer `ctx.attr` fields on rule implementation functions. |
| `pesto.useCodeFlowAnalysis.enable` | `boolean` | `true` | `resource` | Enable code-flow analysis and type-guard narrowing during type checking. |
| `pesto.enableLabelCompletions` | `boolean` | `false` | `resource` | Enable experimental workspace target label completions. |
| `pesto.gotoDefinitionSkipReExports` | `boolean` | `false` | `resource` | Skip re-exported `load()` statements during Go to Definition. |
| `pesto.analysisDebounceInterval` | `number` | `250` | `resource` | Delay in milliseconds after an edit before re-running diagnostics (`>= 0`). |
| `pesto.stubPaths` | `string[]` | `[]` | `resource` | Extra files or directories providing builtins. Saving a configured file or a `.bzl`, `.star` or `.pyi` file in a configured directory reloads the definitions. Restricted in untrusted workspaces. |
| `pesto.bazel.startupArgs` | `string[]` | `[]` | `resource` | Startup flags for analysis, checks, tasks and debug launches. Each entry is one argument before the Bazel subcommand. Explicit task or launch `startupArgs` overrides this list. |
| `pesto.bazel.buildArgs` | `string[]` | `[]` | `resource` | Extra flags passed to `bazel build` tasks. |
| `pesto.bazel.testArgs` | `string[]` | `[]` | `resource` | Extra flags passed to `bazel test` tasks. |
| `pesto.bazel.runArgs` | `string[]` | `[]` | `resource` | Extra flags passed to `bazel run` tasks. |
| `pesto.restartOnConfigChange` | `"prompt" \| "auto" \| "never"` | `"prompt"` | `window` | Behavior when server startup settings change. |
| `pesto.trace.server` | `"off" \| "messages" \| "verbose"` | `"off"` | `window` | LSP message tracing level. |

## Commands

| Command | Title |
| --- | --- |
| `pesto.workspaceActions` | Pesto: Workspace Actions… |
| `pesto.goToTarget` | Pesto: Go to Bazel Target… |
| `pesto.clearTargetFilter` | Pesto: Clear Target Filter |
| `pesto.openSettings` | Pesto: Open Settings |
| `pesto.getStarted` | Pesto: Get Started |
| `pesto.restartServer` | Pesto: Restart Language Server |
| `pesto.showOutputChannel` | Pesto: Show Language Server Output |
| `pesto.showVersion` | Pesto: Show Language Server Version |
| `pesto.showHir` | Pesto: Show HIR |
| `pesto.showSyntaxTree` | Pesto: Show Syntax Tree |
| `pesto.openBazelRules` | Pesto: Go to Bazel Rules Referencing File |
| `pesto.bazelBuild` | Pesto: Build Bazel Target |
| `pesto.bazelTest` | Pesto: Test Bazel Target |
| `pesto.bazelRun` | Pesto: Run Bazel Target |
| `pesto.bazelDebug` | Pesto: Debug Bazel Target (Starlark) |
| `pesto.bazelModTidy` | Pesto: Tidy Bazel Module (`bazel mod tidy`) |
| `pesto.bazelFetch` | Pesto: Fetch External Repositories (`bazel fetch`) |
| `pesto.copyLabel` | Pesto: Copy Bazel Label |
| `pesto.searchTargets` | Pesto: Filter Bazel Targets… |
| `pesto.explainLabel` | Pesto: Why Is This Label Unresolved? |
| `pesto.openResolvedRepository` | Pesto: Open Resolved Repository |
| `pesto.showInferredType` | Pesto: Show Inferred Type |
| `pesto.debugTargetAtCursor` | Pesto: Debug Target at Cursor |
| `pesto.refreshTargets` | Pesto: Refresh Bazel Targets |
| `pesto.runCheck` | Pesto: Run Pesto Check |

## Finding targets and inspecting labels

Expand **Bazel Targets** in Explorer. In a multi-root workspace, select a
folder and, where applicable, a nested Bazel repository. Expand a package to
request its targets or **More…** for the next page. Build and Test on
a package include subpackages. Hover a target to check whether Bazel
confirmed it. The tree keeps targets without definitions available for
actions such as copying labels.

**Go to Bazel Target…** searches all indexed folders and nested repositories
for definitions. Each search requests the first 100 matches per repository
and shows up to 200 navigable results in total. Narrow your search if
results are limited. A partial index can omit matches. Opening a result
leaves the Explorer filter unchanged.

Place the cursor on a label and use **Why Is This Label Unresolved?** for the
server's explanation or **Open Resolved Repository** to reveal its directory
in the system file manager.

**Show Inferred Type** reports the type at the cursor. Servers advertising
`pestoTypeExplanation` also show available evidence, such as a parameter
default, a caller argument or a guard that narrows the type. When a type
is unknown, the explanation identifies missing information. Use **Go to
Declaration** to inspect the source when a declaration is available.

**Debug Target at Cursor** only launches for an indexed target declaration or label reference. **Debug Bazel Target (Starlark)** also accepts a label manually.

These features require a server advertising the Pesto workspace index.
Older servers retain standard LSP support and explicit task labels. They
may need upgrading before configuring `pesto.bazel.startupArgs` or enabling
`pesto.previewDiagnostics.enable`. Restricted
Mode provides syntax highlighting and language configuration only.

## Debugging & Tasks

Explorer, target tree and CodeLens actions use the selected resource. Palette
commands use the active document and ask you to choose a workspace when the
origin is ambiguous. Cancelling leaves all workspaces untouched.

Labels and default working directories use the nearest Bazel root, even when
you open a subfolder in VS Code. For example, opening `editors/code` inside
Pesto keeps the target label `//editors/code:bundle`. **Run Pesto Check**
checks the Bazel root with the selected folder's `pesto.bazelPath`.
Settings and `${workspaceFolder}` still refer to the VS Code folder. An
explicit `cwd` in a task or debug configuration overrides the default.

### `launch.json` (Starlark DAP)

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "starlark",
      "request": "launch",
      "name": "Debug Bazel Starlark",
      "targets": ["//pkg:target"],
      "cwd": "${workspaceFolder}",
      "nobuild": true,
      "resetAnalysis": true
    }
  ]
}
```

Launch starts Bazel in the selected workspace and defaults to analysis only. Use `nobuild: false` to run build actions as well. Attach connects to a server started separately, for example with `bazel build --experimental_skylark_debug --experimental_skylark_debug_server_port=7300 --nobuild //pkg:target`. Both modes require a trusted workspace.

When Bazel sees a different source tree, supply `pathMappings` on either configuration. The longest matching root wins. For example, an attach configuration for a forwarded port can use

```json
{
  "type": "starlark",
  "request": "attach",
  "name": "Attach to Bazel",
  "host": "127.0.0.1",
  "port": 7300,
  "pathMappings": [
    { "localRoot": "${workspaceFolder}", "remoteRoot": "/work/project" }
  ]
}
```

- Bazel acknowledges the entire breakpoint list. Pesto marks an individual breakpoint verified on its first hit. Only the last condition per source line applies. Hit counts and logpoints are unsupported.
- **Continue** resumes all threads by default. A single-thread action leaves the other pauses intact. A new stop invalidates earlier frame and variable handles for that thread.
- Evaluate targets the current top frame. Some Bazel versions report local names as undefined even when Variables lists them. Pesto can recover an unambiguous bare local. Compound expressions still depend on Bazel's evaluator.
- Restart begins a fresh configuration. Attach reconnects to an independently available debug server. Stopping an attached session leaves the external process under its owner's control.

### `tasks.json` (Bazel Task)

```json
{
  "version": "2.0.0",
  "tasks": [
    {
      "type": "bazel",
      "command": "build",
      "targets": ["//..."],
      "group": "build"
    }
  ]
}
```

## Development

```sh
pnpm install
pnpm run compile   # bundle dist/main.js with esbuild
pnpm run test      # typecheck, eslint, and Node unit tests
pnpm run vsix      # build optimized native Pesto and the matching VSIX
```

### Packaging and rollback

Run these commands from `editors/code` with Node 26 and pnpm 12.
`pnpm run package` uses the existing native executable in `bin/`.
Pass `--binary` to package a specific build and `--out` to select an output
directory. The packager checks the binary format, architecture and CLI version,
then bundles the extension in an empty staging directory. A mismatched host,
target or CLI stops packaging.

For example, to package a Cargo release build on Apple silicon and exercise
the installed extension with an isolated VS Code profile, run

```sh
pnpm run package --target darwin-arm64 --binary ../../target/release/pesto --out ../../target/vsix
version=$(node -p "require('./package.json').version")
vsix="../../target/vsix/pesto-darwin-arm64-$version.vsix"
python3 test/verify_vsix.py darwin-arm64 ../../target/release/pesto "$vsix"
node test/installed.mjs "$vsix" "/Applications/Visual Studio Code.app/Contents/MacOS/Code"
```

The release workflow builds `linux-x64`, `linux-arm64`, `darwin-x64`,
`darwin-arm64` and `win32-x64` on native runners. Each archive contains one
`bin/pesto` (`bin/pesto.exe` on Windows). The release gate checks the archived
bytes against the Bazel output, then runs installation, workspace trust, server
path and debugger tests in the declared minimum and stable VS Code versions.

Before upgrading, keep the last working package for your platform. Rebuilding
the same version locally saves the previous archive with a `.previous-<timestamp>.vsix`
suffix. Release tags keep earlier packages and each new release includes
`SHA256SUMS`. To roll back, verify the saved package and run
`code --install-extension /path/to/previous.vsix --force`, then reload the
window. Clear `pesto.serverPath` if you want to use the restored bundled CLI.

With Bazel:

```sh
bazelisk build //editors/code/...
bazelisk test //editors/code/...
```

On macOS, run the grammar snapshots with the tokenizer bundled in VS Code
from the extension directory.

```sh
ELECTRON_RUN_AS_NODE=1 '/Applications/Visual Studio Code.app/Contents/MacOS/Code' test/grammar.test.mjs
```

## License

Dual-licensed under MIT or Apache-2.0.

# Changelog

## Unreleased

- Keep unaffected diagnostics and inferred types when editing aliases, callbacks, nested functions, repeated assignments and imports with mixed types.
- Preserve captured argument types when a nested function is called with the same arguments under different outer calls.

- Keep diagnostics for unaffected open files after an edit. Refresh callers of changed functions and packages that read changed visibility, including when a previously missing target appears.
- Reuse inference for unchanged functions with branches, loops and recursion. Refresh affected callers when imported values, helpers or local argument types change.
- Report an undefined list element at its source without also flagging the loop variable and its uses.
- Keep readers of unchanged constants warm when editing a .bzl file. Reuse unchanged literal assignments after line moves and refresh only affected readers when a missing module appears.
- Fix a crash when inspecting a cached function or lambda after editing another file.

- Reuse type information for unaffected files after an edit. Refresh dependent files through transitive imports and recheck missing modules without repeating repository fetches.
- Keep hover and completion responsive during diagnostics and document scans. Check the edited buffer first and cancel waiting requests promptly.
- Avoid missing symbols when two workers load the same module concurrently.
- Keep the current Bazel load when **Retry Bazel** is pressed repeatedly. Reload once if workspace configuration changes during startup.
- Cancel outstanding requests on shutdown and tolerate late editor notifications while waiting for exit.
- Use the same 250 ms analysis delay for both server entry points.
- Exclude named parameters from inferred `**kwargs` keys when a caller unpacks a dictionary. For complete dictionary literals, infer the value type from the remaining entries.
- Preserve quotes and replace the entire escaped name when moving a loaded file, renaming an import or updating a module version.
- Follow module overrides and recognize keyword paths in module file moves. Target actions now select the dependency under the cursor inside a `select()` branch.
- Complete BUILD labels with rule details and documentation. Replace the segment under the cursor and preserve aliases when completing `load()` symbols.
- Hover over target declarations and references to see the source location, visibility and input counts. Follow labels directly to the target name.
- Skip label actions in ordinary strings such as tags and avoid visibility warnings for computed values.
- Find references and rename targets used by `rules_rust` through `lint_config` in local-only mode, including aliased imports.
- Match file references by repository, package and rule input. Ignore unrelated strings and files with the same basename.
- Show one set of targets and CodeLenses in overlapping folders. Apply folder changes received during server startup or restart.
- Keep sibling-package commands attached to the originating Bazel workspace and omit automatic Bazel tasks for unrelated folders.
- Recover failed repository fetches and mapping lookups with **Retry Bazel**. Refresh workspace metadata when Bazel version or rc files change.
- Report excessive syntax nesting and continue parsing later statements.
- Jump to Bazel targets across folders, filter the Explorer tree and clear the active filter in one step.
- Find analysis, setup and recovery actions in the language status menu, workspace picker and getting started guide.
- Group settings by task and move editor actions into one Pesto submenu.
- Fix duplicate rule lookup commands in multi-root projects and match folder names containing glob characters literally.

## 0.1.22

- Targeted VS Code `^1.151.1` with Workspace Trust (`untrustedWorkspaces: "limited"`), `restrictedConfigurations`, `LogOutputChannel`, `LanguageStatusItem`, and `workspace.isAgentManaged` support.
- Bundled the extension with `esbuild` into `dist/main.js` and added `.vscodeignore` for clean `.vsix` packaging.
- Added full Pesto server configuration mappings (`bcrNetwork`, `inferCtxAttributes`, `useCodeFlowAnalysis`, `analysisDebounceInterval`, `stubPaths`, `trace.server`, `restartOnConfigChange`, and Bazel task args).
- Added multi-root Bazel workspace support, clean restart/error handling, and automatic binary resolution (debug env, configured path, bundled binary, `PATH`).
- Added modern Bazel 8/9 & Bzlmod support: `MODULE.bazel.lock` JSON association, syntax highlighting for Bzlmod/Bazel directives, `bazel mod tidy` and `bazel fetch` commands/tasks, workspace mode detection (`Bzlmod` / `WORKSPACE`) in Language Status, `WARNING` + `$bazel-starlark-traceback` problem matchers, and full `MODULE.bazel` / `*.MODULE.bazel` / `REPO.bazel` / `VENDOR.bazel` / `.scl` / `.cquery` coverage.
- Added the **Bazel Targets** Explorer tree view, **Bazel** task provider with `$bazel-starlark` and `$bazel-starlark-traceback` problem matchers, `pesto check` task, and improved Starlark DAP configuration provider.
- Exposed `Pesto: Go to Bazel Rules Referencing File`, `Pesto: Copy Bazel Label`, `Pesto: Run Bazel Target`, `Pesto: Restart Language Server`, and `Pesto: Show Language Server Output`.
- Fixed the `pesto.gotoBazelRules` command collision, `isStarlarkDocument` type typo, and virtual document listener/timer leaks.
- Added Node unit tests integrated with both `pnpm run test` and `bazelisk test //editors/code/...`.

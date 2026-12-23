# Changelog

## Unreleased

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

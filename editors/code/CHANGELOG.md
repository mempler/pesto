# Changelog

## Unreleased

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

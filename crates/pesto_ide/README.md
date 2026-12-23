# Working on Pesto editor features

Start with the method on `AnalysisSnapshot` in [lib.rs](src/lib.rs). It runs against a snapshot that can contain unsaved text. The IDE works with file IDs and byte ranges. The [language server](../pesto/src/handlers/requests.rs) converts those to URIs and editor positions.

## Where a change belongs

| Change | Start here |
| --- | --- |
| Decide which suggestions apply at the cursor | [Completion context](src/completions/context.rs) |
| Add a symbol, field, named argument or type suggestion | [Names](src/completions/names.rs) |
| Change imports, aliases or module path suggestions | [Loads](src/completions/loads.rs) |
| Change BUILD target matching or package file suggestions | [Labels](src/completions/labels.rs) |
| Recognize a MODULE directive or argument | [Bzlmod](src/bzlmod.rs) and [module completions](src/completions/modules.rs) |
| Recognize a rule attribute that accepts labels | [Attribute classification](src/build_targets/attributes.rs) |
| Change where a label leads | [Target navigation](src/build_targets/navigation.rs) |
| Change which files, targets or references are indexed | [Workspace index](src/build_targets/index.rs) |

The [completion dispatcher](src/completions.rs) chooses one provider. Keep registry lookups, directory listings and type inference inside the provider that needs them. Preserve the difference between an unavailable result and an empty list. The [completion tests](src/completions/tests.rs) cover both cases.

## Resolving a label

The [BUILD parser](src/build_targets.rs) collects declarations, source ranges and visibility. The index tracks syntax per file, with lookup scoped to the caller's repository. Attribute checks can require semantic queries. Run them outside the index lock. A visitor passed to `for_each_label` runs under that lock.

Hover uses the indexed declaration. Go to Definition and document links share `destination`, which can also follow source files and external BUILD declarations. Keep both the enclosing rule range and the target name range so clients can show context and select the name.

Use `LabelUse::Navigate` for inspecting a dependency inside a `select()` branch. Use `LabelUse::Edit` when proving which occurrences can be rewritten. A target returned by Bazel query can be selected for a build even when it has no editable declaration.

## Editing a string

Use [`ast::String`](../pesto_syntax/src/ast.rs) to get the source span. For instance, `"f\x6fo"` decodes to `foo`, but replacing three source bytes would leave part of the escape behind.

- Use `content_range()` when completion must work before the closing quote.
- Use `value_and_range()` for a decoded value and the exact source span inside its delimiters.
- For a partial replacement, verify that the affected source segment matches the decoded spelling before using a decoded length.

The [reference finder](src/find_references.rs) follows the resolved import binding. A [local rename](src/rename.rs) can introduce a local alias while preserving the original string. Renaming the exported symbol updates the string and preserves existing aliases.

## Focused checks

Run these from the repository root. Add an IDE test for the behavior, then a server test when URI conversion, UTF-16 offsets or document versions matter.

```sh
cargo test --locked -p pesto_syntax --lib
cargo test --locked -p pesto_ide --lib -- completions:: build_targets:: escaped_load will_rename_files::
cargo test --locked -p pesto --test workspace_io build_labels::
```

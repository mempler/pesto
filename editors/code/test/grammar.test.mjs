// Run with VS Code's own tokenizer and Oniguruma engine. On macOS:
// ELECTRON_RUN_AS_NODE=1 "/Applications/Visual Studio Code.app/Contents/MacOS/Code" test/grammar.test.mjs
// Plain Node also works with vscode-textmate and vscode-oniguruma installed.
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import test from "node:test";

const require = createRequire(import.meta.url);
const app = process.resourcesPath && join(process.resourcesPath, "app");
const modules = app ? join(app, existsSync(join(app, "node_modules.asar")) ? "node_modules.asar" : "node_modules") : "";
const textmate = require(join(modules, "vscode-textmate"));
const onig = require(join(modules, "vscode-oniguruma"));
await onig.loadWASM(readFileSync(require.resolve(join(modules, "vscode-oniguruma/release/onig.wasm"))));

const registry = new textmate.Registry({
  onigLib: Promise.resolve(onig),
  loadGrammar: async (scope) => {
    const file = new URL("../syntaxes/" + scope.slice("source.".length) + ".tmLanguage.json", import.meta.url);
    return textmate.parseRawGrammar(readFileSync(file, "utf8"), file.pathname);
  },
});

// Check scopes on complete lexemes, carrying the tokenizer stack over physical lines.
async function check(language, lines, expected) {
  const grammar = await registry.loadGrammar("source." + language);
  let state = textmate.INITIAL;
  const actual = [];
  for (const line of lines) {
    const { tokens, ruleStack } = grammar.tokenizeLine(line, state);
    state = ruleStack;
    for (const { startIndex, endIndex, scopes } of tokens) {
      const word = line.slice(startIndex, endIndex);
      if (Object.hasOwn(expected, word)) actual.push([word, scopes.at(-1)]);
    }
  }
  assert.deepEqual(actual, Object.entries(expected).map(([word, scope]) => [word, scope + "." + language]));
}

test("Starlark numbers follow the lexer, including signed exponents", async () => {
  await check("starlark", ["x = [42, 0xA, 0o7, 1e1, 3E-2, .5, 5., 3.14e+4, 1e]"], {
    "42": "constant.numeric.decimal",
    "0xA": "constant.numeric.hex",
    "0o7": "constant.numeric.octal",
    "1e1": "constant.numeric.float",
    "3E-2": "constant.numeric.float",
    ".5": "constant.numeric.float",
    "5.": "constant.numeric.float",
    "3.14e+4": "constant.numeric.float",
    "1e": "invalid.illegal.name",
  });
});

test("Starlark raw strings, multiline strings and escapes", async () => {
  await check("starlark", ["a = r'raw'", 'b = """first', 'second"""', 'c = "\\n\\a\\123\\x41\\u0041\\U00000042\\q"'], {
    raw: "string.quoted.raw.single",
    first: "string.quoted.multi",
    second: "string.quoted.multi",
    "\\n": "constant.character.escape",
    "\\a": "constant.character.escape",
    "\\123": "constant.character.escape",
    "\\x41": "constant.character.escape",
    "\\u0041": "constant.character.escape",
    "\\U00000042": "constant.character.escape",
    "\\q": "invalid.illegal.character.escape",
  });
});

test("load aliases, Bazel labels, rule declarations and type comments", async () => {
  await check("starlark", [
    'load("@rules//defs:file.bzl", local = "upstream")',
    "my_rule = rule(implementation = _impl)",
    'deps = [":helper", "//pkg:target"]  # type: list[str]',
  ], {
    "@rules//defs:file.bzl": "constant.other.label",
    local: "variable.other.alias",
    my_rule: "entity.name.function",
    ":helper": "constant.other.label",
    "//pkg:target": "constant.other.label",
    "type:": "keyword.other.type-comment",
    list: "support.type",
    str: "support.type",
  });
});

test("raw multiline strings, ordinary keyword arguments and label boundaries", async () => {
  await check("starlark", [
    's = r"""raw',
    'contents"""',
    'f(ordinary = "path/to/file", label = "@@mod+//:name")',
    'x = ":not a label"',
  ], {
    raw: "string.quoted.raw.multi",
    contents: "string.quoted.raw.multi",
    ordinary: "meta.parameter.keyword",
    "path/to/file": "string.quoted.single",
    "@@mod+//:name": "constant.other.label",
    ":not a label": "string.quoted.single",
  });
});

test("bazelrc imports, configs and continued lines", async () => {
  await check("bazelrc", ["try-import %workspace%/foo", "build:ci --keep_going \\", "  --config=base"], {
    "try-import": "keyword.control.import",
    "%workspace%": "constant.language.placeholder",
    ci: "entity.name.type.config",
    "--keep_going": "variable.parameter.flag",
    "\\": "constant.character.escape.line-continuation",
    "--config": "variable.parameter.flag",
    base: "entity.name.type.config",
  });
});

test("bazelrc flag values leave a trailing continuation visible", async () => {
  await check("bazelrc", ["build --copt=-O2\\", "  --config debug"], {
    "-O2": "string.unquoted.value",
    "\\": "constant.character.escape.line-continuation",
    debug: "entity.name.type.config",
  });
});

test("bazeliskrc versions starting with one are not booleans", async () => {
  await check("bazeliskrc", ["USE_BAZEL_VERSION=1.2.3", "BAZELISK_NOJDK=true"], {
    "USE_BAZEL_VERSION": "support.constant.option",
    "1.2.3": "constant.numeric.version",
    true: "constant.language.boolean",
  });
});

function luminance(hex) {
  const [r, g, b] = hex.slice(1).match(/../g).map((pair) => {
    const channel = parseInt(pair, 16) / 255;
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

// Exercise theme resolution without a language server or semantic highlighting.
for (const name of ["light_vs", "dark_vs", "hc_light", "hc_black"]) {
  test("TextMate fallback colors in " + name, { skip: !process.resourcesPath }, async () => {
    const file = join(app, "extensions", "theme-defaults", "themes", name + ".json");
    const theme = JSON.parse(readFileSync(file, "utf8"));
    const foreground = theme.colors["editor.foreground"] ?? "#000000";
    const background = theme.colors["editor.background"] ?? "#FFFFFF";
    registry.setTheme({ settings: [{ settings: { foreground, background } }, ...theme.tokenColors] });
    const grammar = await registry.loadGrammar("source.starlark");
    const { tokens } = grammar.tokenizeLine2('my_rule = rule(x = 1e1, y = "//pkg:target")', textmate.INITIAL);
    const colors = registry.getColorMap();
    const seen = new Set();
    for (let i = 1; i < tokens.length; i += 2) {
      // TextMate packs the foreground color index into metadata bits 15–23.
      const color = colors[(tokens[i] >>> 15) & 0x1ff];
      const fg = luminance(color);
      const bg = luminance(background);
      const contrast = (Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05);
      assert.ok(contrast >= 3, color + " has low contrast against " + background);
      seen.add(color);
    }
    assert.ok(seen.size >= 3);
  });
}

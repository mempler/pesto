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
  const entries = Array.isArray(expected) ? expected : Object.entries(expected);
  const words = new Set(entries.map(([word]) => word));
  const actual = [];
  for (const line of lines) {
    const { tokens, ruleStack } = grammar.tokenizeLine(line, state);
    state = ruleStack;
    for (const { startIndex, endIndex, scopes } of tokens) {
      const word = line.slice(startIndex, endIndex);
      if (words.has(word)) actual.push([word, scopes.at(-1)]);
    }
  }
  assert.deepEqual(actual, entries.map(([word, scope]) => [word, scope + "." + language]));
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

test("bitwise, shift and augmented operators are single tokens", async () => {
  await check("starlark", [
    "mask = (a | b) & ~c ^ (d << 1) >> 2",
    "a |= b", "a &= b", "a ^= b", "a <<= b", "a >>= b",
    "ok = a <= b and c > d",
  ], {
    "|": "keyword.operator.bitwise",
    "&": "keyword.operator.bitwise",
    "~": "keyword.operator.bitwise",
    "^": "keyword.operator.bitwise",
    "<<": "keyword.operator.bitwise",
    ">>": "keyword.operator.bitwise",
    "|=": "keyword.operator.assignment",
    "&=": "keyword.operator.assignment",
    "^=": "keyword.operator.assignment",
    "<<=": "keyword.operator.assignment",
    ">>=": "keyword.operator.assignment",
    "<=": "keyword.operator.comparison",
    ">": "keyword.operator.comparison",
  });
});

test("byte prefixes belong to strings and raw bytes preserve backslashes", async () => {
  await check("starlark", [
    'a = b"\\x41"', "b1 = br'\\n'", 'c = rb"""first', 'second"""',
    "d = b'''binary'''", 'e = b"//pkg:bytes"', 'f = br"//pkg:raw"',
    'g = r"//pkg:rule"', "bravo = 1",
  ], {
    "\\x41": "constant.character.escape",
    "\\n": "string.quoted.raw.single",
    rb: "storage.type.string",
    first: "string.quoted.raw.multi",
    second: "string.quoted.raw.multi",
    binary: "string.quoted.multi",
    "//pkg:bytes": "string.quoted.single",
    "//pkg:raw": "string.quoted.raw.single",
    "//pkg:rule": "constant.other.label",
    bravo: "variable.other",
  });
  await check("starlark", ['a = b"abc"', 'b1 = br"""raw"""'], {
    b: "storage.type.string",
    br: "storage.type.string",
  });
});

test("lambda parameters end at the colon and leave the enclosing call intact", async () => {
  await check("starlark", [
    "items = sorted(xs, key = lambda item: item_id(item), reverse = True)",
    "transform = lambda first, second = 2: result",
  ], [
    ["lambda", "keyword.control.flow"],
    ["item", "variable.parameter"],
    ["item_id", "entity.name.function"],
    ["item", "variable.other"],
    ["reverse", "meta.parameter.keyword"],
    ["lambda", "keyword.control.flow"],
    ["first", "variable.parameter"],
    ["second", "variable.parameter"],
    ["result", "variable.other"],
  ]);
});

test("Bazel labels accept target punctuation and stay within the string", async () => {
  await check("starlark", [
    'target = Label("//pkg:foo=bar")',
    'deps = [":node_modules/@types/node", "//package=invalid"]',
    "more = [':a,b', '@@rules+//pkg:bin[dbg]', '//pkg:bad target', 'prefix //pkg:foo']",
  ], {
    Label: "support.function.bazel",
    "//pkg:foo=bar": "constant.other.label",
    ":node_modules/@types/node": "constant.other.label",
    "//package=invalid": "string.quoted.single",
    ":a,b": "constant.other.label",
    "@@rules+//pkg:bin[dbg]": "constant.other.label",
    "//pkg:bad target": "string.quoted.single",
    "prefix //pkg:foo": "string.quoted.single",
  });
  await check("starlark", ["other = pkg.Label(value)"], { Label: "entity.name.type" });
});

test("bazelrc carries arguments across continuations and resumes at the next command", async () => {
  await check("bazelrc", [
    "build -c opt --test_arg \\",
    "  continued --copt=-DNAME=a\\ b --foo=a#b # comment",
    "test --config=\"debug\"",
  ], {
    opt: "string.unquoted.value",
    continued: "string.unquoted.value",
    "-DNAME=a\\ b": "string.unquoted.value",
    "a#b": "string.unquoted.value",
    "# comment": "comment.line.number-sign",
    test: "entity.name.section.command",
    debug: "entity.name.type.config",
  });
});

test("bazelrc compiler arguments stay whole alongside short Bazel flags", async () => {
  await check("bazelrc", [
    "build:asan --copt -fsanitize=address --linkopt -fno-omit-frame-pointer",
    "test -c opt -j8",
  ], {
    "--copt": "variable.parameter.flag",
    "-fsanitize=address": "string.unquoted.value",
    "--linkopt": "variable.parameter.flag",
    "-fno-omit-frame-pointer": "string.unquoted.value",
    "-c": "variable.parameter.flag.short",
    "-j": "variable.parameter.flag.short",
  });
});

test("bazelrc recovers after unfinished quotes and escaped backslashes", async () => {
  await check("bazelrc", [
    'build --test_env="unfinished',
    "test --flag=path\\\\",
    "run --//pkg:setting=ok",
  ], {
    test: "entity.name.section.command",
    "path\\\\": "string.unquoted.value",
    run: "entity.name.section.command",
    "--//pkg:setting": "entity.name.tag.starlark-flag",
  });
});

test("bazeliskrc scopes version values separately from booleans and paths", async () => {
  await check("bazeliskrc", [
    "USE_BAZEL_VERSION=9.*",
    "USE_BAZEL_FALLBACK_VERSION=warn:latest-1",
    "USE_BAZEL_VERSION=abcd01230123abcd01230123abcd01230123abcd",
    "BAZELISK_HOME=/tools/1/latest",
    "BAZELISK_NOJDK=false",
  ], {
    "9.*": "constant.numeric.version",
    "latest-1": "constant.numeric.version",
    abcd01230123abcd01230123abcd01230123abcd: "constant.numeric.version",
    "/tools/1/latest": "string.unquoted.value",
    false: "constant.language.boolean",
  });
});

test("Starlark rules and macros use the theme's function scopes", () => {
  const { contributes } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  const mapping = contributes.semanticTokenScopes?.find(entry => entry.language === "starlark");
  assert.ok(mapping);
  for (const selector of ["function.bazelRule", "function.defaultLibrary.bazelRule"]) {
    assert.deepEqual(mapping.scopes[selector], ["entity.name.function.rule.starlark"]);
  }
  assert.deepEqual(mapping.scopes.macro, ["entity.name.function.macro.starlark"]);
  assert.deepEqual(mapping.scopes.method, ["entity.name.function.member.starlark"]);
  assert.deepEqual(mapping.scopes["function.defaultLibrary"], ["support.function.starlark"]);
  assert.ok(contributes.semanticTokenModifiers.some(modifier => modifier.id === "bazelRule"));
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

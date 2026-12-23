import * as assert from 'node:assert/strict';
import * as path from 'node:path';
import { describe, it } from 'node:test';
import {
  BAZEL_WORKSPACE_MARKERS,
  computeLabelForFile,
  computePackagePath,
  findTargetAtLine,
  formatTargetLabel,
  isBazeliskrcFileName,
  isBazelrcFileName,
  isBuildFileName,
  parseBuildFileTargets,
} from '../src/bazel.js';

describe('BAZEL_WORKSPACE_MARKERS', () => {
  it('prioritizes modern Bzlmod markers over legacy WORKSPACE', () => {
    assert.deepEqual(BAZEL_WORKSPACE_MARKERS, [
      'MODULE.bazel',
      'REPO.bazel',
      'WORKSPACE.bazel',
      'WORKSPACE',
    ]);
  });
});

describe('isBuildFileName', () => {
  it('recognizes valid Bazel BUILD file names', () => {
    assert.equal(isBuildFileName('BUILD'), true);
    assert.equal(isBuildFileName('BUILD.bazel'), true);
    assert.equal(isBuildFileName('BUILD.foo'), true);
    assert.equal(isBuildFileName('foo.BUILD'), true);
    assert.equal(isBuildFileName('foo.BUILD.bazel'), true);
  });

  it('rejects non-BUILD file names', () => {
    assert.equal(isBuildFileName('BUILDING'), false);
    assert.equal(isBuildFileName('BUILD.'), false);
    assert.equal(isBuildFileName('.BUILD'), false);
    assert.equal(isBuildFileName('fooBUILD'), false);
    assert.equal(isBuildFileName('foo.bzl'), false);
  });
});

describe('isBazelrcFileName & isBazeliskrcFileName', () => {
  it('recognizes .bazelrc and .bazeliskrc variants', () => {
    assert.equal(isBazelrcFileName('.bazelrc'), true);
    assert.equal(isBazelrcFileName('ci.bazelrc'), true);
    assert.equal(isBazelrcFileName('.bazelrc.user'), true);
    assert.equal(isBazelrcFileName('bazelrc'), false);
    assert.equal(isBazelrcFileName('.bazelrc.'), false);

    assert.equal(isBazeliskrcFileName('.bazeliskrc'), true);
    assert.equal(isBazeliskrcFileName('ci.bazeliskrc'), true);
    assert.equal(isBazeliskrcFileName('bazeliskrc'), false);
    assert.equal(isBazeliskrcFileName('.bazeliskrc.bak'), false);
  });
});

describe('parseBuildFileTargets', () => {
  it('only advertises complete literal target names', () => {
    const targets = parseBuildFileTargets([
      'cc_test(name = "abc" + "_test")',
      'cc_test(name = "%s" % suffix)',
      'cc_test(name = "abc" if flag else "xyz")',
      'cc_test(name = "complete" # trailing comment',
      '  , srcs = [])',
      'cc_test(name = "unfinished',
    ].join('\n'));
    assert.deepEqual(targets.map((target) => target.name), ['complete']);
  });

  it('extracts top-level rules and ignores load/package/comments/nested calls', () => {
    const content = [
      'load("@rules_rust//rust:defs.bzl", "rust_library", "rust_test")',
      '',
      'package(default_visibility = ["//visibility:public"])',
      '',
      '# rust_library(name = "commented_out")',
      'rust_library(',
      '    name = "mylib",',
      '    srcs = glob(["src/**/*.rs"]),',
      '    deps = select({',
      '        "//conditions:default": [],',
      '    }),',
      ')',
      '',
      'rust_test(',
      "    name = 'mytest',",
      '    crate = ":mylib",',
      ')',
      '',
      'rust_binary(',
      '    name = "mybin",',
      '    deps = [":mylib"],',
      ')',
      '',
      'test_suite(name = "all_tests", tests = [":mytest"])',
      'exports_files(["README.md"])',
    ].join('\n');

    const targets = parseBuildFileTargets(content);
    assert.deepEqual(targets, [
      { name: 'mylib', ruleKind: 'rust_library', line: 5, endLine: 11, isTest: false, isBinary: false },
      { name: 'mytest', ruleKind: 'rust_test', line: 13, endLine: 16, isTest: true, isBinary: false },
      { name: 'mybin', ruleKind: 'rust_binary', line: 18, endLine: 21, isTest: false, isBinary: true },
      { name: 'all_tests', ruleKind: 'test_suite', line: 23, endLine: 23, isTest: true, isBinary: false },
    ]);

    assert.equal(findTargetAtLine(targets, 7)?.name, 'mylib');
    assert.equal(findTargetAtLine(targets, 14)?.name, 'mytest');
    assert.equal(findTargetAtLine(targets, 12), undefined);
  });
});

describe('label helpers', () => {
  it('computes package path and target labels', () => {
    const ws = path.join('/workspace');
    assert.equal(computePackagePath(ws, ws), '');
    assert.equal(computePackagePath(ws, path.join(ws, 'crates', 'pesto')), 'crates/pesto');
    assert.equal(formatTargetLabel('', 'root'), '//:root');
    assert.equal(formatTargetLabel('crates/pesto', 'pesto'), '//crates/pesto:pesto');
  });

  it('computes file labels relative to nearest package', () => {
    const ws = path.join('/workspace');
    const pkgDir = path.join(ws, 'crates', 'pesto');
    assert.equal(
      computeLabelForFile(ws, path.join(pkgDir, 'src', 'main.rs'), pkgDir),
      '//crates/pesto:src/main.rs',
    );
    assert.equal(computeLabelForFile(ws, path.join('/outside', 'foo.rs'), pkgDir), undefined);
  });
});

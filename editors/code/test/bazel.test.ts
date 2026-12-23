import * as assert from 'node:assert/strict';
import * as path from 'node:path';
import { describe, it } from 'node:test';
import {
  BAZEL_WORKSPACE_MARKERS,
  computeLabelForFile,
  computePackagePath,
  formatTargetLabel,
  isBazeliskrcFileName,
  isBazelrcFileName,
  isBuildFileName,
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

import * as assert from 'node:assert/strict';
import * as path from 'node:path';
import { describe, it } from 'node:test';
import { binaryFileName, parseVersionString, resolveServerBinary } from '../src/binary.js';

describe('binaryFileName', () => {
  it('returns platform-specific executable names', () => {
    assert.equal(binaryFileName('linux'), 'pesto');
    assert.equal(binaryFileName('darwin'), 'pesto');
    assert.equal(binaryFileName('win32'), 'pesto.exe');
  });
});

describe('parseVersionString', () => {
  it('extracts clean semver tags from pesto version output', () => {
    assert.equal(parseVersionString('pesto version: v0.1.22'), 'v0.1.22');
    assert.equal(parseVersionString('0.1.22\n'), 'v0.1.22');
    assert.equal(parseVersionString('pesto 1.2.3-rc.1'), 'v1.2.3-rc.1');
  });

  it('falls back to trimmed raw output when no semver is present', () => {
    assert.equal(parseVersionString('  dev build  '), 'dev build');
  });
});

describe('resolveServerBinary', () => {
  it('prefers __PESTO_SERVER_DEBUG over configured, bundled, and PATH', () => {
    const res = resolveServerBinary({
      extensionPath: '/ext',
      configuredPath: '/custom/pesto',
      debugEnvPath: '/debug/pesto',
      isTrusted: true,
      platform: 'linux',
      envPath: '/usr/bin',
      isExecutable: () => true,
    });
    assert.deepEqual(res, { found: true, path: '/debug/pesto', source: 'debug' });
  });

  it('uses configured path when workspace is trusted and expands variables', () => {
    const res = resolveServerBinary({
      extensionPath: '/ext',
      configuredPath: '${workspaceFolder}/bin/pesto',
      workspaceFolder: '/ws',
      isTrusted: true,
      platform: 'linux',
      envPath: '/usr/bin',
      isExecutable: (p) => p === '/ws/bin/pesto',
    });
    assert.deepEqual(res, { found: true, path: '/ws/bin/pesto', source: 'config' });
  });

  it('returns explicit error when configured path in trusted workspace is missing', () => {
    const res = resolveServerBinary({
      extensionPath: '/ext',
      configuredPath: '/missing/pesto',
      isTrusted: true,
      platform: 'linux',
      envPath: '/usr/bin',
      isExecutable: (p) => p === '/usr/bin/pesto',
    });
    assert.equal(res.found, false);
    if (!res.found) {
      assert.match(res.reason, /Configured pesto\.serverPath/);
    }
  });

  it('ignores configured path in untrusted workspace and falls back to bundled', () => {
    const bundled = path.posix.join('/ext', 'bin', 'pesto');
    const res = resolveServerBinary({
      extensionPath: '/ext',
      configuredPath: '/untrusted/pesto',
      isTrusted: false,
      platform: 'linux',
      envPath: '/usr/bin',
      isExecutable: (p) => p === bundled || p === '/untrusted/pesto',
    });
    assert.deepEqual(res, { found: true, path: bundled, source: 'bundled' });
  });

  it('falls back to PATH when bundled binary does not exist', () => {
    const res = resolveServerBinary({
      extensionPath: '/ext',
      isTrusted: true,
      platform: 'linux',
      envPath: '/opt/bin:/usr/local/bin',
      isExecutable: (p) => p === '/usr/local/bin/pesto',
    });
    assert.deepEqual(res, { found: true, path: '/usr/local/bin/pesto', source: 'path' });
  });

  it('uses .exe and semicolon separator on Windows', () => {
    const res = resolveServerBinary({
      extensionPath: 'C:\\ext',
      isTrusted: true,
      platform: 'win32',
      envPath: 'C:\\tools;C:\\bin',
      isExecutable: (p) => p.endsWith('pesto.exe') && p.startsWith('C:\\bin'),
    });
    assert.equal(res.found, true);
    if (res.found) {
      assert.equal(res.source, 'path');
      assert.ok(res.path.endsWith('pesto.exe'));
    }
  });
});

it('selects the exact bundled Windows executable before PATH on any test host', () => {
  const expected = String.raw`C:\Program Files\Pesto\bin\pesto.exe`;
  const result = resolveServerBinary({
    extensionPath: String.raw`C:\Program Files\Pesto`,
    envPath: String.raw`D:\tools`,
    isTrusted: true,
    platform: 'win32',
    isExecutable: (candidate) => candidate === expected || candidate.startsWith('D:'),
  });
  assert.deepEqual(result, { found: true, source: 'bundled', path: expected });
});

it('resolves relative custom paths in trusted folders and refuses ambiguous ones without a folder', () => {
  const config = {
    extensionPath: '/ext',
    configuredPath: 'local tools/pesto',
    isTrusted: true,
    platform: 'linux' as const,
    isExecutable: () => true,
  };
  assert.deepEqual(resolveServerBinary({ ...config, workspaceFolder: '/chosen' }),
    { found: true, source: 'config', path: '/chosen/local tools/pesto' });
  assert.equal(resolveServerBinary(config).found, false);
});

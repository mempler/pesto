import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative } from 'node:path';
import test from 'node:test';

import { resolveHost } from './host.mjs';
import { binaryTarget, executableName, validateTarget } from '../scripts/package-vsix.mjs';

function elf(machine) {
  const b = Buffer.alloc(64);
  b.write('\x7fELF\x02\x01', 'binary');
  b.writeUInt16LE(machine, 18);
  return b;
}

function macho(cpu) {
  const b = Buffer.alloc(32);
  b.writeUInt32LE(0xfeedfacf);
  b.writeUInt32LE(cpu, 4);
  return b;
}

function windows(cpu) {
  const b = Buffer.alloc(256);
  b.write('MZ');
  b.writeUInt32LE(128, 0x3c);
  b.write('PE\x00\x00', 128);
  b.writeUInt16LE(cpu, 132);
  return b;
}

test('native targets identify the OS and architecture of the actual binary', () => {
  for (const [target, bytes] of [
    ['darwin-arm64', macho(0x0100000c)],
    ['darwin-x64', macho(0x01000007)],
    ['linux-arm64', elf(183)],
    ['linux-x64', elf(62)],
    ['win32-x64', windows(0x8664)],
  ]) {
    assert.equal(binaryTarget(bytes), target);
    assert.equal(executableName(target), target === 'win32-x64' ? 'pesto.exe' : 'pesto');
    assert.doesNotThrow(() => validateTarget(target, target, bytes));
  }
});

test('rejects mislabeled, foreign, truncated and unsupported binaries before running them', () => {
  assert.throws(() => validateTarget('linux-x64', 'linux-x64', macho(0x01000007)));
  assert.throws(() => validateTarget('linux-x64', 'linux-arm64', elf(62)));
  assert.throws(() => validateTarget('win32-x64', 'win32-x64', windows(0xaa64)));
  assert.throws(() => validateTarget('linux-x64', 'linux-x64', elf(183)));
  assert.throws(() => validateTarget('web', 'web', Buffer.from('script')));
  assert.throws(() => validateTarget(undefined, undefined, elf(62)));
  assert.throws(() => validateTarget('win32-x64', 'win32-x64', Buffer.from('MZ')));
});

test('installed smoke locates the executable and CLI in current and legacy VS Code layouts', (t) => {
  const temp = realpathSync(mkdtempSync(join(tmpdir(), 'pesto-host-')));
  t.after(() => rmSync(temp, { recursive: true, force: true }));
  const cases = [
    ['darwin', 'MacOS/Electron', 'MacOS/Code', 'Resources/app/out/cli.js'],
    ['darwin', 'MacOS/Electron', 'MacOS/Electron', 'Resources/app/out/cli.js'],
    ['win32', 'Code.exe', 'Code.exe', '39d5031f21/resources/app/out/cli.js'],
    ['win32', 'Code.exe', 'Code.exe', 'resources/app/out/cli.js'],
    ['linux', 'code', 'code', 'resources/app/out/cli.js'],
  ];
  for (const [i, [platform, hint, exe, cli]] of cases.entries()) {
    const dir = join(temp, 'VS Code ' + i);
    for (const name of [exe, cli]) {
      mkdirSync(dirname(join(dir, name)), { recursive: true });
      writeFileSync(join(dir, name), '');
    }
    const paths = resolveHost(join(dir, hint), platform);
    assert.equal(relative(paths.code, join(dir, exe)), '');
    assert.equal(relative(paths.cli, join(dir, cli)), '');
    if (cli.startsWith('39d5031f21/')) {
      const other = join(dir, cli.replace('39d5031f21', 'abab123456'));
      mkdirSync(dirname(other), { recursive: true });
      writeFileSync(other, '');
      assert.throws(() => resolveHost(join(dir, hint), platform), /expected one/i);
    }
  }
});

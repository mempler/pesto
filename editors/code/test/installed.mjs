// Run with Node, a local platform VSIX and the VS Code application executable.
// The install, extension host and settings all belong to a disposable profile.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { resolveHost } from './host.mjs';

const [vsix, app] = process.argv.slice(2);
assert.ok(vsix && app, 'Usage: node test/installed.mjs <vsix> <VS Code executable>');
const { code, cli } = resolveHost(app);
const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-')));
const extensions = path.join(root, 'extensions');
const profile = path.join(root, 'p');
const common = ['--extensions-dir', extensions, '--user-data-dir', profile];
const env = { ...process.env };
for (const key of ['__PESTO_SERVER_DEBUG', 'ELECTRON_RUN_AS_NODE', 'VSCODE_IPC_HOOK_CLI', 'VSCODE_PORTABLE']) {
  delete env[key];
}
const options = { timeout: 90000, stdio: 'inherit', env };
const write = (location, content) => fs.writeFileSync(location, JSON.stringify(content));

try {
  fs.mkdirSync(path.join(profile, 'User'), { recursive: true });
  const settings = {
    'pesto.localOnly': true,
    'security.workspace.trust.startupPrompt': 'never',
    'workbench.startupEditor': 'none',
    'telemetry.telemetryLevel': 'off',
    'update.mode': 'none',
    'extensions.autoCheckUpdates': false,
    'extensions.autoUpdate': 'off',
    'extensions.ignoreRecommendations': true,
    'window.restoreWindows': 'none',
    'git.enabled': false,
    'chat.disableAIFeatures': true,
    'workbench.enableExperiments': false,
  };
  const settingsFile = path.join(profile, 'User/settings.json');
  write(settingsFile, settings);
  // Only the test loader is in development mode. Pesto must come from the VSIX.
  const runner = path.join(root, 'runner');
  fs.mkdirSync(runner);
  write(path.join(runner, 'package.json'), {
    name: 'pesto-installed-tests', publisher: 'local', version: '0.0.1', engines: { vscode: '*' },
  });
  const test = fileURLToPath(new URL('./installed.cjs', import.meta.url));
  const fixture = path.join(root, 'sample.bzl');
  fs.writeFileSync(fixture, 'def identity(value = 1):\n    return value\n');
  execFileSync(code, [cli, ...common, '--install-extension', path.resolve(vsix), '--force'],
    { ...options, env: { ...env, ELECTRON_RUN_AS_NODE: '1' } });
  const installed = fs.readdirSync(extensions).filter((entry) => entry.startsWith('mempler.pesto-'));
  assert.equal(installed.length, 1, 'Expected exactly one installed Pesto VSIX');
  const folder = path.join(extensions, installed[0]);
  const executable = process.platform === 'win32' ? 'pesto.exe' : 'pesto';
  const binary = path.join(folder, 'bin', executable);
  const pkg = JSON.parse(fs.readFileSync(path.join(folder, 'package.json'), 'utf8'));
  const version = execFileSync(binary, ['version'], { ...options, stdio: 'pipe', encoding: 'utf8' });
  assert.ok(version.includes(pkg.version), version);
  execFileSync(binary, ['check', '--local_only', fixture], { ...options, cwd: root });

  // Both roots declare the same target. Treating the first path as a glob
  // would match the second root and exclude the first.
  const roots = ['project [ab]', 'project a'].map((name) => path.join(root, name));
  for (const dir of roots) {
    fs.mkdirSync(path.join(dir, 'pkg'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'MODULE.bazel'), '');
    fs.writeFileSync(path.join(dir, 'pkg/input.txt'), '');
    fs.writeFileSync(path.join(dir, 'pkg/BUILD.bazel'), 'filegroup(name = "shared", srcs = ["input.txt"])\n');
  }
  const multi = path.join(root, 'multi.code-workspace');
  // Open a subfolder in the first project, then navigate to a BUILD in a
  // sibling package. The other project has the same target label.
  const editor = path.join(roots[0], 'editors/code');
  fs.mkdirSync(editor, { recursive: true });
  write(multi, { folders: [{ path: editor }, { path: roots[1] }] });
  const overlap = path.join(root, 'overlap.code-workspace');
  const child = path.join(roots[0], 'pkg');
  const docs = path.join(root, 'docs');
  fs.mkdirSync(docs);
  fs.mkdirSync(path.join(child, '.vscode'));
  write(path.join(child, '.vscode/settings.json'), { 'pesto.bazel.buildArgs': ['--define=scope=child'] });
  write(overlap, { folders: [roots[0], child, roots[1], docs].map(dir => ({ path: dir })) });
  const mock = path.join(root, 'record task.cjs');
  fs.writeFileSync(mock, `
    const fs = require('node:fs');
    const receipt = require('node:path').join(__dirname, 'task.json');
    fs.writeFileSync(receipt + '.tmp',
      JSON.stringify({ cwd: process.cwd(), args: process.argv.slice(2) }));
    fs.renameSync(receipt + '.tmp', receipt);
  `);

  for (const mode of ['restricted', 'bundled', 'multi', 'subfolder', 'overlap', 'custom']) {
    // A fresh folder prevents editors restored from a prior session from
    // activating Pesto before the first debug request.
    const taskMode = mode === 'multi' || mode === 'subfolder' || mode === 'overlap';
    const workspace = mode === 'multi' ? multi : mode === 'overlap' ? overlap :
      mode === 'subfolder' ? path.join(roots[0], 'pkg') : path.join(root, mode);
    if (taskMode) {
      write(settingsFile, { ...settings, 'pesto.bazelPath': process.execPath, 'pesto.bazel.startupArgs': [mock] });
    } else {
      fs.mkdirSync(workspace);
      fs.copyFileSync(fixture, path.join(workspace, 'sample.bzl'));
    }
    if (mode === 'custom') {
      // Moving the installed executable makes any fallback to it fail.
      const relative = path.join('custom path', executable);
      fs.mkdirSync(path.join(workspace, 'custom path'));
      fs.renameSync(binary, path.join(workspace, relative));
      write(settingsFile, { ...settings, 'pesto.serverPath': relative });
    }
    const result = path.join(root, mode + '.json');
    execFileSync(code, [
      ...common, '--disable-updates', '--disable-telemetry', '--disable-gpu', '--skip-welcome',
      '--skip-release-notes', '--new-window',
      ...(mode === 'restricted' ? [] : ['--disable-workspace-trust']),
      '--extensionDevelopmentPath=' + runner, '--extensionTestsPath=' + test, workspace,
    ], { ...options, env: { ...env, PESTO_TEST_ROOT: root, PESTO_TEST_MODE: mode } });
    const output = JSON.parse(fs.readFileSync(result, 'utf8'));
    assert.equal(output.mode, mode);
    assert.equal(path.relative(output.extension, folder), '');
    console.log('Pesto', pkg.version, 'VS Code', output.version, mode, 'passed');
  }
} finally {
  fs.rmSync(root, { force: true, recursive: true, maxRetries: 5, retryDelay: 200 });
}

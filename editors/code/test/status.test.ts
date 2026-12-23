import * as assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import { it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { compileFunction } from 'node:vm';
import { buildSync } from 'esbuild';

const bundle = buildSync({
  entryPoints: [path.resolve(__dirname, '../../src/status.ts')],
  external: ['vscode'],
  platform: 'node',
  bundle: true,
  write: false,
});
const load = compileFunction(bundle.outputFiles[0]?.text ?? '', ['module', 'require']);
const severity = { Information: 0, Warning: 1, Error: 2 };
const root = path.resolve('Bazel projects', 'bolt');
const ready = {
  rootUri: pathToFileURL(root).href, bazel: 'ready', index: 'ready',
  message: 'Workspace configuration loaded.',
};
const actions = { command: 'pesto.workspaceActions', title: 'Workspace Actions…' };

function host() {
  const item = { text: '', detail: '', busy: false, severity: 0, command: { command: '', title: '' } };
  const api = {
    Uri: { parse: (uri: string) => ({ fsPath: fileURLToPath(uri) }) },
    workspace: { isTrusted: true },
    languages: { createLanguageStatusItem: () => item },
    LanguageStatusSeverity: severity,
  };
  interface Controller {
    setRunning(version?: string, source?: string, mode?: string, folder?: string,
      workspace?: typeof ready, localOnly?: boolean): void;
    setStopped(): void;
    setError(detail: string): void;
    setMissingBinary(reason: string): void;
    setRestarting(): void;
  }
  const entry = { exports: {} as { StatusController: new () => Controller } };
  const nodeRequire = createRequire(__filename);
  load(entry, (id: string) => id === 'vscode' ? api : nodeRequire(id));
  const status = new entry.exports.StatusController();
  const running = (state: Partial<typeof ready>, localOnly = false) =>
    status.setRunning('v1.2.3', 'bundled', 'bzlmod', 'old-root', { ...ready, ...state }, localOnly);
  return { status, running, item, workspace: api.workspace };
}

it('shows the active Bazel root, mode and server source with workspace actions', () => {
  const { item, running, status } = host();
  running({});
  assert.match(item.text, /v1\.2\.3.*Ready/);
  assert.ok(item.detail.includes(root));
  assert.match(item.detail, /Bzlmod/);
  assert.match(item.detail, /bundled server/i);
  assert.doesNotMatch(item.detail, /old-root|configuration loaded|file:/);
  assert.deepEqual(item.command, actions);

  // Older language servers do not report workspace status.
  for (const [source, label] of Object.entries({ config: 'Custom server', path: 'PATH', debug: 'Debug server' })) {
    status.setRunning(undefined, source, 'workspace', root);
    assert.ok(item.detail.includes(label));
    assert.ok(item.detail.includes(root));
    assert.match(item.detail, /WORKSPACE/);
    assert.deepEqual(item.command, actions);
  }
});

it('treats intentional local analysis and disabled indexing as settings, even after a failure', () => {
  const { item, running } = host();
  running({ bazel: 'failed' });
  for (const bazel of ['partial', 'failed', 'waiting']) {
    running({ bazel, index: 'disabled', message: 'Bazel unavailable. Retry.' }, true);
    assert.match(item.text, /Local only/);
    assert.match(item.detail, /indexing off/i);
    assert.doesNotMatch(item.detail, /failed|unavailable|retry|waiting/i);
    assert.equal(item.busy, false);
    assert.equal(item.severity, severity.Information);
    assert.deepEqual(item.command, actions);
  }
});

it('distinguishes loading and incomplete results from recoverable Bazel failures', () => {
  const { item, running } = host();
  running({ bazel: 'waiting' });
  assert.match(item.text, /Waiting for Bazel/);
  assert.ok(item.busy);
  running({ index: 'loading' });
  assert.match(item.text, /Indexing/);
  assert.ok(item.busy);
  running({ index: 'partial' });
  assert.match(item.text, /Partial index/);
  assert.equal(item.busy, false);
  assert.deepEqual(item.command, actions);
  for (const bazel of ['partial', 'failed']) {
    running({ bazel, message: 'Bazel query failed' });
    assert.match(item.text, /Bazel/);
    assert.match(item.detail, /Bazel query failed/);
    assert.equal(item.command.command, 'pesto.retryWorkspace');
    assert.equal(item.severity, severity.Warning);
  }
  running({});
  assert.deepEqual(item.command, actions);
  assert.equal(item.severity, severity.Information);
});

it('preserves recovery commands and guards delayed status updates in restricted mode', () => {
  const { status, item, workspace, running } = host();
  status.setRestarting();
  assert.ok(item.busy);
  status.setError('Launch failed');
  assert.equal(item.busy, false);
  assert.equal(item.command.command, 'pesto.showOutputChannel');
  status.setMissingBinary('Check the configured path');
  assert.equal(item.severity, severity.Error);
  assert.equal(item.command.command, 'pesto.showOutputChannel');
  status.setStopped();
  assert.equal(item.command.command, 'pesto.restartServer');
  workspace.isTrusted = false;
  running({});
  assert.equal(item.command.command, 'workbench.trust.manage');
  assert.match(item.detail, /trust/i);
});

import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import { it, TestContext } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { compileFunction } from 'node:vm';
import { buildSync } from 'esbuild';

const bundle = buildSync({
  stdin: {
    contents: [
      'export { activate, deactivate } from "./main.ts";',
      'export { PestoClientManager } from "./client.ts";',
      'export { StatusController } from "./status.ts";',
    ].join('\n'),
    resolveDir: path.resolve(__dirname, '../../src'),
  },
  external: ['vscode', 'vscode-languageclient/node'],
  bundle: true,
  write: false,
  platform: 'node',
});
const load = compileFunction(bundle.outputFiles[0]?.text ?? '', ['module', 'require']);

class Uri {
  readonly scheme = 'file';
  constructor(readonly fsPath: string) {}
  toString() { return pathToFileURL(this.fsPath).href; }
  static parse(value: string) { return new Uri(value.startsWith('file:') ? fileURLToPath(value) : value); }
}

interface Watcher {
  pattern: { root: string; glob: string };
  disposed: boolean;
  dispose(): void;
}

function host(t: TestContext) {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'pesto-client-'));
  t.after(() => fs.rmSync(temp, { recursive: true, force: true }));
  const folder = { uri: new Uri(path.join(temp, 'first')), name: 'first' };
  const other = { uri: new Uri(path.join(temp, 'second')), name: 'second' };
  for (const root of [folder, other]) {
    fs.mkdirSync(root.uri.fsPath);
    fs.writeFileSync(path.join(root.uri.fsPath, 'MODULE.bazel'), '');
  }
  const item = { dispose() {}, text: '', detail: '', command: { command: '' } };
  const activeTextEditor = { document: { uri: folder.uri } };
  const stubPaths: string[] = [];
  const watchers: Watcher[] = [];
  const ready = Promise.withResolvers<void>();
  const registration = () => ({ dispose() {} });
  const commands = new Set<string>();
  const adapters: string[] = [];
  let grant: (() => void) | undefined;
  const api = {
    TreeItem: class {},
    EventEmitter: class { fire() {} dispose() {} },
    commands: {
      executeCommand() {},
      registerCommand(id: string) { commands.add(id); return registration(); },
    },
    debug: {
      registerDebugConfigurationProvider: registration,
      registerDebugAdapterDescriptorFactory(type: string) { adapters.push(type); return registration(); },
    },
    tasks: { registerTaskProvider: registration },
    RelativePattern: class {
      constructor(readonly root: string, readonly glob: string) {}
    },
    window: {
      activeTextEditor, showErrorMessage: assert.fail,
      registerTreeDataProvider: registration,
      onDidChangeActiveTextEditor: registration,
      createOutputChannel: () => ({ info() {}, warn() {}, error() {}, dispose() {} }),
    },
    Uri,
    languages: { createLanguageStatusItem: () => item },
    LanguageStatusSeverity: { Information: 0, Warning: 1, Error: 2 },
    workspace: {
      onDidGrantWorkspaceTrust(handler: () => void) { grant = handler; return registration(); },
      onDidChangeWorkspaceFolders: registration,
      onDidChangeConfiguration: registration,
      onDidChangeTextDocument: registration,
      registerTextDocumentContentProvider: registration,
      textDocuments: [],
      isTrusted: true, workspaceFolders: [folder, other],
      getWorkspaceFolder: (uri: Uri) => uri === folder.uri ? folder : other,
      getConfiguration: (_section: string, scope: unknown) => ({
        get: (name: string, value: unknown) => {
          if (name === 'stubPaths' && scope === folder) {
            return stubPaths;
          }
          return name === 'serverPath' ? process.execPath : value;
        },
      }),
      createFileSystemWatcher: (pattern: Watcher['pattern']) => {
        const watcher = { pattern, disposed: false, dispose() { this.disposed = true; } };
        watchers.push(watcher);
        return watcher;
      },
    },
  };
  const clients: MockClient[] = [];
  class MockClient {
    get initializeResult() { return {
      capabilities: { experimental: { pestoWorkspaceIndex: true } },
      serverInfo: { version: this.options.workspaceFolder.name + '-version' },
    }; }
    notify?: (data: unknown) => void;
    onState?: (state: { newState: number }) => void;
    readonly requests: string[] = [];
    constructor(_id: string, _name: string, _server: unknown, readonly options: {
      workspaceFolder: typeof folder;
      initializationOptions: { workspaceIndex?: boolean };
      synchronize: { fileEvents: Watcher | Watcher[] };
    }) { clients.push(this); }
    setTrace() {}
    stop() {}
    state = 2;
    onDidChangeState(callback: typeof this.onState) { this.onState = callback; return { dispose() {} }; }
    onNotification(id: string, callback: typeof this.notify) {
      assert.equal(id, 'pesto/workspaceChanged');
      this.notify = callback;
      return { dispose() {} };
    }
    start() { this.onState?.({ newState: this.state }); }
    async sendRequest(method: string) {
      this.requests.push(method);
      if (this.options.workspaceFolder === other && method === 'pesto/workspaceStatus') {
        ready.resolve();
      }
      return {
        revision: 1, rootUri: this.options.workspaceFolder.uri.toString(),
        repositories: [''], bazel: 'failed', index: 'partial', message: 'Bazel unavailable',
      };
    }
  }
  const clientApi = { LanguageClient: MockClient, State: { Running: 2 }, Trace: { Off: 0 } };
  interface ClientModule {
    activate(context: unknown): Promise<void>;
    deactivate(): Promise<void>;
    StatusController: new () => unknown;
    PestoClientManager: new (...args: unknown[]) => {
      start(): Promise<void>;
      stop(): Promise<void>;
      retryWorkspace(): Promise<void>;
      refreshStatus(): void;
    };
  }
  const entry = { exports: {} as ClientModule };
  const nodeRequire = createRequire(__filename);
  load(entry, (id: string) => id === 'vscode' ? api :
    id === 'vscode-languageclient/node' ? clientApi : nodeRequire(id));
  const manager = new entry.exports.PestoClientManager(
    { extensionPath: __dirname }, { info() {}, warn() {}, error() {} }, new entry.exports.StatusController(),
  );
  return {
    manager, api, clients, watchers, stubPaths, folder, other, activeTextEditor, item, temp,
    extension: entry.exports, commands, adapters, ready: ready.promise,
    grantTrust() { api.workspace.isTrusted = true; assert.ok(grant); grant(); },
  };
}

it('negotiates the index per client and binds status and retries to the selected root', async (t) => {
  const { manager, clients, watchers, folder, other, activeTextEditor, item } = host(t);
  await manager.start();
  const patterns = watchers.map((w) => w.pattern.glob);
  assert.equal(clients.length, 2);
  assert.equal(patterns.length, 2);
  assert.ok(patterns.every((pattern) => pattern.includes('.bazelignore')));
  assert.ok(clients.every((client) => client.options.initializationOptions.workspaceIndex));
  assert.match(item.text, /first-version/);
  assert.ok(item.detail.includes(folder.uri.fsPath));
  assert.match(item.detail, /partial/i);
  assert.match(item.detail, /Bazel/i);
  assert.equal(item.command.command, 'pesto.retryWorkspace');
  await manager.retryWorkspace();
  assert.ok(clients[0]?.requests.includes('pesto/retryWorkspace'));
  assert.ok(!clients[1]?.requests.includes('pesto/retryWorkspace'));
  clients[1]?.notify?.({
    rootUri: other.uri.toString(), revision: 2, repositories: [''],
    bazel: 'ready', index: 'ready', message: '',
  });
  assert.match(item.text, /first-version/);
  activeTextEditor.document.uri = other.uri;
  manager.refreshStatus();
  assert.match(item.text, /second-version/);
  assert.doesNotMatch(item.detail, /partial/i);
  clients[1]?.notify?.({
    rootUri: other.uri.toString(), revision: 3, repositories: [''],
    bazel: 'partial', index: 'partial', message: 'Bazel query failed',
  });
  assert.equal(item.command.command, 'pesto.retryWorkspace');
  clients[1]?.notify?.({
    rootUri: other.uri.toString(), revision: 2, repositories: [''],
    bazel: 'ready', index: 'ready', message: '',
  });
  assert.match(item.detail, /Bazel query failed/);
});

it('watches configured stub files and directories only for their trusted client', async (t) => {
  const { manager, clients, watchers, stubPaths, folder, temp, api } = host(t);
  const local = path.join(folder.uri.fsPath, 'stubs');
  const external = path.join(temp, 'external');
  fs.mkdirSync(local);
  fs.mkdirSync(external);
  stubPaths.push('${workspaceFolder}/stubs', 'stubs', 'stubs/nested.pyi',
    'direct.pyi', 'defs.bzl', external, path.join(temp, 'custom.star'));
  api.workspace.isTrusted = false;
  await manager.start();
  assert.equal(watchers.length, 0);
  api.workspace.isTrusted = true;
  await manager.start();
  function count(file: string, index = 0) {
    const client = clients[index];
    assert.ok(client);
    const events = client.options.synchronize.fileEvents;
    return (Array.isArray(events) ? events : [events]).filter(({ pattern: { root, glob } }) => {
      const rel = path.relative(root, file);
      return !rel.startsWith('..' + path.sep) && path.matchesGlob(rel, glob);
    }).length;
  }
  for (const dir of [local, external]) {
    for (const name of ['nested.pyi', 'deeper/api.star', 'defs.bzl']) {
      assert.equal(count(path.join(dir, name)), 1, name);
    }
    assert.equal(count(path.join(dir, 'unrelated.py')), 0);
    assert.equal(count(path.join(dir, 'nested.pyi'), 1), 0);
  }
  assert.equal(count(path.join(folder.uri.fsPath, 'direct.pyi')), 1);
  assert.equal(count(path.join(folder.uri.fsPath, 'defs.bzl')), 1);
  assert.equal(count(path.join(folder.uri.fsPath, 'other.pyi')), 0);
  assert.equal(count(path.join(temp, 'custom.star')), 1);
  assert.equal(count(path.join(temp, 'other.star')), 0);
  await manager.stop();
  assert.ok(watchers.every((w) => w.disposed));
});

it('starts clients and registers debugging only after the workspace grants trust', async (t) => {
  const h = host(t);
  const subscriptions: { dispose?(): void }[] = [];
  h.api.workspace.isTrusted = false;
  await h.extension.activate({ extensionPath: __dirname, subscriptions });
  assert.equal(h.item.command.command, 'workbench.trust.manage');
  assert.equal(h.clients.length, 0);
  assert.equal(h.commands.size, 0);
  assert.equal(h.adapters.length, 0);

  h.grantTrust();
  await h.ready;
  assert.equal(h.clients.length, 2);
  assert.ok(h.commands.has('pesto.bazelDebug'));
  assert.deepEqual(h.adapters, ['starlark']);
  await h.extension.deactivate();
  assert.ok(h.watchers.every((watcher) => watcher.disposed));
  for (const resource of subscriptions) {
    resource.dispose?.();
  }
});

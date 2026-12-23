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
  constructor(readonly fsPath: string, readonly scheme = 'file') {}
  static file(value: string) { return new Uri(value); }
  toString() { return this.scheme === 'file' ? pathToFileURL(this.fsPath).href : this.fsPath; }
  static parse(value: string) {
    return value.startsWith('file:') ? new Uri(fileURLToPath(value)) : new Uri(value, value.split(':')[0]);
  }
}

class EventEmitter<T> {
  private readonly listeners = new Set<(event: T) => void>();
  event = (listener: (event: T) => void) => {
    this.listeners.add(listener);
    return { dispose: () => this.listeners.delete(listener) };
  };
  fire(event: T) { this.listeners.forEach(listener => listener(event)); }
  dispose() { this.listeners.clear(); }
}

interface Watcher {
  pattern: { root: string; glob: string };
  disposed: boolean;
  dispose(): void;
}

function host(t: TestContext, failFirst?: 'missing' | 'launch') {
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
  const activeEditors = new EventEmitter<{ document: { uri: Uri; languageId: string } }>();
  const refreshes: [string, string][] = [];
  const configReads = new Map<string, unknown>();
  const stubPaths: string[] = [];
  const watchers: Watcher[] = [];
  const ready = Promise.withResolvers<void>();
  const registration = () => ({ dispose() {} });
  const commands = new Set<string>();
  const handlers = new Map<string, (uri: string) => unknown>();
  const adapters: string[] = [];
  let grant: (() => void) | undefined;
  const api = {
    TreeItem: class {},
    EventEmitter,
    commands: {
      executeCommand() {},
      registerCommand(id: string, handler: (uri: string) => unknown) {
        assert.ok(!commands.has(id), 'Duplicate command ' + id);
        commands.add(id);
        handlers.set(id, handler);
        return registration();
      },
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
      activeTextEditor, showErrorMessage: failFirst ? () => new Promise(() => {}) : assert.fail,
      createTreeView: registration,
      onDidChangeActiveTextEditor: activeEditors.event,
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
      registerTextDocumentContentProvider: (scheme: string, provider: { onDidChange: EventEmitter<Uri>['event'] }) =>
        provider.onDidChange(uri => refreshes.push([scheme, uri.scheme])),
      textDocuments: [],
      isTrusted: true, workspaceFolders: [folder, other],
      getWorkspaceFolder(this: { workspaceFolders: (typeof folder)[] }, uri: Uri) {
        return this.workspaceFolders.toSorted((a, b) => b.uri.fsPath.length - a.uri.fsPath.length)
          .find(entry => uri.fsPath === entry.uri.fsPath || uri.fsPath.startsWith(entry.uri.fsPath + path.sep));
      },
      getConfiguration: (_section: string, scope: unknown) => ({
        get: (name: string, value: unknown) => {
          configReads.set(name, scope);
          if (name === 'stubPaths' && scope === folder) {
            return stubPaths;
          }
          if (failFirst === 'missing' && scope === folder && name === 'serverPath') {
            return path.join(temp, 'missing');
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
  const starts: (() => Promise<void>)[] = [];
  type Capabilities = { executeCommandProvider?: { commands: string[] } };
  class MockClient {
    get initializeResult() { return {
      capabilities: { experimental: { pestoWorkspaceIndex: true } },
      serverInfo: { version: this.options.workspaceFolder.name + '-version' },
    }; }
    notify?: (data: unknown) => void;
    onState?: (state: { newState: number }) => void;
    readonly requests: string[] = [];
    readonly capabilities: Capabilities;
    registerFeature(feature: { preInitialize?: (caps: Capabilities) => void }) {
      feature.preInitialize?.(this.capabilities);
    }
    constructor(_id: string, _name: string, _server: unknown, readonly options: {
      workspaceFolder: typeof folder;
      documentSelector: { scheme: string; pattern?: unknown }[];
      initializationOptions: { workspaceIndex?: boolean };
      synchronize: { fileEvents: Watcher | Watcher[] };
      middleware: {
        didOpen?(doc: { uri: Uri }, next: () => void): Promise<void>;
        didChange?(event: { document: { uri: Uri } }, next: () => void): Promise<void>;
        provideHover?(doc: { uri: Uri }, pos: undefined, token: undefined, next: () => void): unknown;
        provideCodeLenses(doc: { uri: Uri }, token: undefined, next: () => unknown[]): unknown;
        handleDiagnostics?(uri: Uri, items: unknown[], next: () => void): void;
        provideWorkspaceSymbols?(query: string, token: undefined, next: () => unknown[]): unknown;
      };
    }) {
      this.capabilities = {
        executeCommandProvider: { commands: ['pesto.gotoBazelRules', options.workspaceFolder.name + '.other'] },
      };
      clients.push(this);
    }
    setTrace() {}
    stop() { this.state = 0; }
    state = 2;
    onDidChangeState(callback: typeof this.onState) { this.onState = callback; return { dispose() {} }; }
    onNotification(id: string, callback: typeof this.notify) {
      assert.equal(id, 'pesto/workspaceChanged');
      this.notify = callback;
      return { dispose() {} };
    }
    async start() {
      await starts.shift()?.();
      if (failFirst === 'launch' && this.options.workspaceFolder === folder) {
        throw new Error('test launch failure');
      }
      this.onState?.({ newState: this.state });
    }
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
      restart(): Promise<void>;
      readonly bazelFolders: readonly (typeof folder)[];
      stop(): Promise<void>;
      getClientForUri(uri: Uri): MockClient | undefined;
      retryWorkspace(selected?: typeof folder): Promise<void>;
      setOnWorkspaceChanged(handler: () => void): void;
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
    manager, api, clients, starts, watchers, stubPaths, folder, other, activeTextEditor, item, temp,
    activeEditors, refreshes, configReads,
    extension: entry.exports, commands, handlers, adapters, ready: ready.promise,
    grantTrust() { api.workspace.isTrusted = true; assert.ok(grant); grant(); },
  };
}

it('reads trace and restart settings at window scope while preserving folder overrides', async (t) => {
  const { manager, configReads, api, other } = host(t);
  api.workspace.workspaceFolders = [other];
  await manager.start();
  for (const key of ['trace.server', 'restartOnConfigChange']) {
    assert.ok(configReads.has(key));
    assert.equal(configReads.get(key), undefined);
  }
  assert.equal(configReads.get('serverPath'), other);
  assert.equal(configReads.get('stubPaths'), other);
  await manager.stop();
});

it('refreshes each inspection document only through the provider for its own URI scheme', async (t) => {
  const h = host(t);
  const subscriptions: { dispose?(): void }[] = [];
  await h.extension.activate({ extensionPath: __dirname, subscriptions });
  t.after(async () => {
    await h.extension.deactivate();
    subscriptions.forEach(disposable => disposable.dispose?.());
  });
  h.activeEditors.fire({ document: { uri: h.folder.uri, languageId: 'starlark' } });
  assert.deepEqual(h.refreshes, [
    ['pesto-hir', 'pesto-hir'],
    ['pesto-syntax-tree', 'pesto-syntax-tree'],
  ]);
});

it('registers rule lookup once and routes by URI, even when a different editor is active', async (t) => {
  const h = host(t);
  await h.extension.activate({ extensionPath: __dirname, subscriptions: [] });
  t.after(() => h.extension.deactivate());
  for (const client of h.clients) {
    assert.deepEqual(client.capabilities.executeCommandProvider?.commands,
      [client.options.workspaceFolder.name + '.other']);
  }
  const lookup = h.handlers.get('pesto.gotoBazelRules');
  assert.ok(lookup);
  await lookup(h.other.uri.toString());
  assert.ok(!h.clients[0]?.requests.includes('workspace/executeCommand'));
  assert.ok(h.clients[1]?.requests.includes('workspace/executeCommand'));
  assert.deepEqual(await lookup(new Uri(h.temp).toString()), []);
});

it('uses a literal base URI for each multi-root document selector', async (t) => {
  const { manager, clients } = host(t);
  await manager.start();
  for (const client of clients) {
    const { workspaceFolder, documentSelector } = client.options;
    for (const filter of documentSelector.filter(({ scheme }) => scheme === 'file')) {
      assert.deepEqual(filter.pattern, { baseUri: workspaceFolder.uri.toString(), pattern: '**/*' });
    }
  }
});

it('keeps language features and status on a sibling package opened from the target picker', async (t) => {
  const { manager, clients, api, folder, other, activeTextEditor, item, temp } = host(t);
  const editor = { name: 'code', uri: new Uri(path.join(folder.uri.fsPath, 'editors/code')) };
  fs.mkdirSync(editor.uri.fsPath, { recursive: true });
  api.workspace.workspaceFolders = [other, editor];
  await manager.start();
  const sibling = new Uri(path.join(folder.uri.fsPath, 'crates/pesto/BUILD.bazel'));
  activeTextEditor.document.uri = sibling;
  manager.refreshStatus();
  assert.equal(manager.getClientForUri(sibling), clients[1]);
  assert.match(item.text, /code-version/);
  const selector = clients[1]?.options.documentSelector.find(filter => filter.scheme === 'file');
  assert.deepEqual(selector?.pattern, { baseUri: folder.uri.toString(), pattern: '**/*' });
  assert.equal(manager.getClientForUri(new Uri(path.join(temp, 'unrelated/BUILD'))), undefined);
  const nested = path.join(folder.uri.fsPath, 'third_party');
  fs.mkdirSync(nested);
  fs.writeFileSync(path.join(nested, 'MODULE.bazel'), '');
  assert.equal(manager.getClientForUri(new Uri(path.join(nested, 'BUILD'))), undefined);
  await manager.stop();
});

it('does not assign a sibling file to either of two subfolders sharing one Bazel root', async (t) => {
  const { manager, clients, api, folder } = host(t);
  const folders = ['one', 'two'].map(name => ({ name, uri: new Uri(path.join(folder.uri.fsPath, name)) }));
  for (const sub of folders) {
    fs.mkdirSync(sub.uri.fsPath);
  }
  api.workspace.workspaceFolders = folders;
  await manager.start();
  assert.equal(manager.getClientForUri(new Uri(path.join(folder.uri.fsPath, 'BUILD'))), undefined);
  for (const client of clients) {
    const sub = client.options.workspaceFolder;
    assert.equal(manager.getClientForUri(new Uri(path.join(sub.uri.fsPath, 'BUILD'))), client);
    const selector = client.options.documentSelector.find(filter => filter.scheme === 'file');
    assert.deepEqual(selector?.pattern, { baseUri: sub.uri.toString(), pattern: '**/*' });
  }
  await manager.stop();
});

it('keeps unavailable Bazel folders in the index while omitting unmarked folders', async (t) => {
  const { manager, api, temp, folder, other } = host(t, 'missing');
  const plain = { name: 'docs', uri: new Uri(path.join(temp, 'docs')) };
  fs.mkdirSync(plain.uri.fsPath);
  api.workspace.workspaceFolders = [folder, plain, other];
  await manager.start();
  assert.deepEqual(manager.bazelFolders, [folder, other]);
  await manager.stop();
  assert.deepEqual(manager.bazelFolders, []);
});

for (const nestedRepo of [false, true]) {
  it('only serves documents from the closest ' + (nestedRepo ? 'repository' : 'subfolder'), async (t) => {
    const { manager, api, folder, clients } = host(t);
    const nested = { name: 'nested', uri: new Uri(path.join(folder.uri.fsPath, 'pkg')) };
    fs.mkdirSync(nested.uri.fsPath);
    if (nestedRepo) {
      fs.writeFileSync(path.join(nested.uri.fsPath, 'MODULE.bazel'), '');
    }
    api.workspace.workspaceFolders = [folder, nested];
    await manager.start();
    assert.equal(clients.length, 2);
    for (const owner of [folder, nested]) {
      const doc = { uri: new Uri(path.join(owner.uri.fsPath, 'BUILD')) };
      const symbol = { location: doc };
      assert.equal(manager.getClientForUri(doc.uri)?.options.workspaceFolder, owner);
      for (const { options: { workspaceFolder, middleware } } of clients) {
        const events: string[] = [];
        await (middleware.didOpen ?? ((_, next) => next()))(doc, () => events.push('open'));
        await (middleware.didChange ?? ((_, next) => next()))({ document: doc }, () => events.push('change'));
        await (middleware.provideHover ?? ((_, _p, _t, next) => next()))(doc, undefined, undefined,
          () => events.push('hover'));
        await middleware.provideCodeLenses(doc, undefined, () => { events.push('lens'); return []; });
        (middleware.handleDiagnostics ?? ((_, _items, next) => next()))(doc.uri, [], () => events.push('diagnostics'));
        const symbols = await (middleware.provideWorkspaceSymbols ?? ((_, _t, next) => next()))('', undefined, () => [symbol]);
        const owns = workspaceFolder === owner;
        assert.deepEqual(events, owns ? ['open', 'change', 'hover', 'lens', 'diagnostics'] : []);
        assert.deepEqual(symbols, owns ? [symbol] : []);
      }
    }
    await manager.stop();
  });
}

for (const phase of ['start', 'restart'] as const) {
  it('applies the latest folder change during ' + phase + ' and retires all prior clients', async (t) => {
    const { manager, api, starts, clients, watchers, folder, other } = host(t);
    api.workspace.workspaceFolders = [folder];
    if (phase === 'restart') {
      await manager.start();
    }
    const entered = Promise.withResolvers<void>();
    const resume = Promise.withResolvers<void>();
    starts.push(() => { entered.resolve(); return resume.promise; });
    const pending = manager[phase]();
    await entered.promise;
    api.workspace.workspaceFolders = [folder, other];
    const add = manager.restart();
    api.workspace.workspaceFolders = [other];
    const remove = manager.restart();
    resume.resolve();
    await Promise.all([pending, add, remove]);
    assert.deepEqual(clients.at(-2)?.requests, [], 'skip status requests for a superseded startup');
    assert.deepEqual(clients.filter(c => c.state === 2).map(c => c.options.workspaceFolder), [other]);
    assert.equal(manager.getClientForUri(other.uri)?.options.workspaceFolder, other);
    await manager.stop();
    assert.ok(watchers.every(watcher => watcher.disposed));
  });
}

it('stopping during startup cancels the remaining folders and disposes watchers', async (t) => {
  const { manager, starts, clients, watchers } = host(t);
  const entered = Promise.withResolvers<void>();
  const resume = Promise.withResolvers<void>();
  starts.push(() => { entered.resolve(); return resume.promise; });
  const pending = manager.start();
  await entered.promise;
  const stopping = manager.stop();
  resume.resolve();
  await Promise.all([pending, stopping]);
  assert.equal(clients.length, 1);
  assert.equal(clients[0]?.state, 0);
  assert.ok(watchers.every(watcher => watcher.disposed));
});

it('retries the root chosen in the tree even with another editor active', async (t) => {
  const { manager, clients, other } = host(t);
  await manager.start();
  await manager.retryWorkspace(other);
  assert.ok(!clients[0]?.requests.includes('pesto/retryWorkspace'));
  assert.ok(clients[1]?.requests.includes('pesto/retryWorkspace'));
  await manager.stop();
});

for (const failure of ['launch', 'missing'] as const) {
  it('starts other roots without waiting for the ' + failure + ' error to be dismissed', { timeout: 5000 }, async (t) => {
    const h = host(t, failure);
    let updatedBeforeNextStart = false;
    h.manager.setOnWorkspaceChanged(() => {
      if (!h.clients.some(client => client.options.workspaceFolder === h.other)) {
        updatedBeforeNextStart = true;
      }
    });
    await h.manager.start();
    assert.ok(updatedBeforeNextStart, 'The tree should refresh immediately on startup failure');
    const other = h.clients.find(client => client.options.workspaceFolder === h.other);
    assert.ok(other?.requests.includes('pesto/workspaceStatus'));
    await h.manager.stop();
  });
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

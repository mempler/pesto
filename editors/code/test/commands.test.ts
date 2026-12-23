import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import { createRequire } from 'node:module';
import * as os from 'node:os';
import * as path from 'node:path';
import { after, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { compileFunction } from 'node:vm';
import { buildSync } from 'esbuild';

// Exercise production handlers in a mocked VS Code host that records task
// launches without starting Bazel, Pesto or a debugger.
const bundle = buildSync({
  stdin: {
    contents: [
      'export { registerCommands } from "./commands.ts";',
      'export { provideCodeLenses, BazelTaskProvider } from "./tasks.ts";',
      'export { BazelTargetsProvider } from "./targetsView.ts";',
      'export { StarlarkDebugConfigurationProvider, createDebugAdapterDescriptorFactory } from "./debug.ts";',
    ].join('\n'),
    resolveDir: path.resolve(__dirname, '../../src'),
  },
  external: ['vscode'],
  bundle: true,
  write: false,
  platform: 'node',
});
const loadCommands = compileFunction(bundle.outputFiles[0]?.text ?? '', ['module', 'require']);
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'pesto-host-'));
after(() => fs.rmSync(temp, { recursive: true, force: true }));

class Uri {
  readonly scheme = 'file';
  constructor(readonly fsPath: string) {}
  static file(value: string) { return new Uri(value); }
  toString() { return pathToFileURL(this.fsPath).href; }
  static parse(value: string) { return new Uri(fileURLToPath(value)); }
  static joinPath(base: Uri, ...parts: string[]) {
    return new Uri(path.join(base.fsPath, ...parts));
  }
}

class Position {
  constructor(readonly line: number, readonly character: number) {}
}
class Range {
  constructor(readonly start: Position, readonly end: Position) {}
}

function workspace(name: string, subfolder = '') {
  const root = path.join(temp, name);
  const directory = path.join(root, subfolder);
  fs.mkdirSync(directory, { recursive: true });
  fs.writeFileSync(path.join(root, 'MODULE.bazel'), '');
  const build = new Uri(path.join(directory, 'BUILD.bazel'));
  fs.writeFileSync(build.fsPath, 'cc_binary(name = "bundle")');
  return { root, folder: { uri: new Uri(directory), name }, build };
}

const a = workspace('a');
const b = workspace('b');
const sub = workspace('sub', 'editors/code');
type Folder = typeof a.folder;
type Invocation = { command: string; args: string[]; cwd: string };

function host(active?: Uri, folders: Folder[] = [a.folder, b.folder]) {
  const calls: Invocation[] = [];
  const labels: string[] = [];
  const launches: { folder: Folder; cwd: string; targets: string[] }[] = [];
  const commands = new Map<string, (arg?: unknown) => Promise<void>>();
  const document = (uri: Uri) => ({ uri, version: 1, getText: () => fs.readFileSync(uri.fsPath, 'utf8') });
  const requests: { method: string; uri: string; params: Record<string, unknown> }[] = [];
  const messages: string[] = [];
  const revealed: Uri[] = [];
  const scans: string[] = [];
  const refreshes: number[] = [];
  const retries: (Folder | undefined)[] = [];
  const executed: { id: string; args: unknown[] }[] = [];
  const settings = { serverPath: process.execPath, startupArgs: [] as string[], input: undefined as string | undefined };
  const capabilities = { pestoWorkspaceIndex: true };
  const status = {
    rootUri: new Uri(folders[0] === sub.folder ? sub.root : (folders[0] ?? a.folder).uri.fsPath).toString(),
    repositories: [''], revision: 1, index: 'partial', bazel: 'waiting', message: '',
  };
  const target = {
    rootUri: new Uri(sub.root).toString(), repository: '', package: 'editors/code',
    name: 'bundle', label: '//editors/code:bundle', ruleKind: 'cc_binary', confirmed: false,
  };
  const responses: Record<string, unknown> = {
    'pesto/targetAtCursor': active === sub.build ? target : null,
    'pesto/targets': { packages: [], targets: [target], revision: 1, total: 1, partial: false },
  };
  const clientManager = {
    bazelFolders: folders,
    retryWorkspace: (folder?: Folder) => retries.push(folder),
    statusFor: (folder: Folder) => folder === sub.folder && folders[0] !== sub.folder
      ? { ...status, rootUri: new Uri(sub.root).toString() } : status,
    getClientForUri: (uri: Uri) => ({
      initializeResult: { capabilities: { experimental: capabilities } },
      sendRequest: async (method: string, params: Record<string, unknown>) => {
        requests.push({ uri: uri.toString(), method, params });
        return responses[method];
      },
    }),
  };
  const api = {
    DebugAdapterExecutable: class {
      constructor(readonly command: string, readonly args: string[]) {}
    },
    ThemeIcon: class {},
    QuickPickItemKind: { Separator: -1 },
    RelativePattern: class {},
    EventEmitter: class { fire() { refreshes.push(1); } dispose() {} },
    TreeItemCollapsibleState: { Collapsed: 1, None: 0 },
    commands: {
      registerCommand: commands.set.bind(commands),
      executeCommand: (id: string, ...args: unknown[]) => {
        executed.push({ id, args });
        if (args[0] instanceof Uri) {
          revealed.push(args[0]);
        }
      },
    },
    Uri, Position, Range,
    TreeItem: class { constructor(readonly label: string) {} },
    TaskGroup: { Build: 1, Test: 2 },
    Task: class {
      constructor(_def: unknown, _scope: unknown, _name: string, _source: string,
        readonly execution: Invocation) {}
    },
    ProcessExecution: class {
      readonly cwd: string;
      constructor(readonly command: string, readonly args: string[], options: { cwd: string }) {
        this.cwd = options.cwd;
      }
    },
    debug: {
      startDebugging(folder: Folder, config: { cwd: string; targets: string[] }) {
        launches.push({ folder, cwd: config.cwd, targets: config.targets });
      },
    },
    env: { clipboard: { writeText: (label: string) => labels.push(label) } },
    window: {
      activeTextEditor: active && { document: document(active), selection: { active: { line: 0, character: 4 } } },
      setStatusBarMessage() {},
      showQuickPick() {},
      showWorkspaceFolderPick(): Folder | undefined { return undefined; },
      showInputBox: () => settings.input,
      showWarningMessage: (msg: string) => messages.push(msg),
      showInformationMessage: (msg: string) => messages.push(msg),
      showErrorMessage: (msg: string) => messages.push(msg),
    },
    workspace: {
      isTrusted: true,
      workspaceFolders: folders,
      createFileSystemWatcher: () => ({ onDidCreate() {}, onDidChange() {}, onDidDelete() {} }),
      findFiles: () => { scans.push('findFiles'); return []; },
      fs: { readFile: (uri: Uri) => fs.readFileSync(uri.fsPath) },
      openTextDocument: document,
      getWorkspaceFolder: (uri: Uri) => folders.filter(({ uri: base }) =>
        uri.fsPath === base.fsPath || uri.fsPath.startsWith(base.fsPath + path.sep))
        .sort((left, right) => right.uri.fsPath.length - left.uri.fsPath.length)[0],
      getConfiguration: () => ({
        get: (key: string, fallback: unknown) => {
          if (key === 'bazel.startupArgs') {
            return settings.startupArgs;
          }
          if (key === 'serverPath') {
            return settings.serverPath;
          }
          return key === 'bazelPath' ? '${workspaceFolder}/bazelw' : fallback;
        },
      }),
    },
    tasks: { executeTask: (task: { execution: Invocation }) => calls.push({ ...task.execution }) },
  };
  type Lens = { command: { command: string; arguments: unknown[] } };
  type Item = { description?: string; command?: { command: string; arguments?: unknown[] }; id?: string; label: string; packageLabel?: string; targetLabel?: string };
  interface Commands {
    registerCommands(deps: unknown): void;
    provideCodeLenses(doc: { uri: Uri }, token: unknown, next: () => Lens[]): Promise<Lens[]>;
    BazelTaskProvider: new () => { provideTasks(): { execution: Invocation }[] };
    BazelTargetsProvider: new (manager: unknown) => {
      getChildren(item?: Item): Promise<Item[]>;
      refresh(): void;
      scheduleRefresh(): void;
      dispose(): void;
    };
    createDebugAdapterDescriptorFactory(extension: string, log: unknown, status: unknown): {
      createDebugAdapterDescriptor(session: unknown): Promise<{ command: string; args: string[] }>;
    };
    StarlarkDebugConfigurationProvider: new () => {
      resolveDebugConfiguration(folder: Folder, config: unknown): Promise<Record<string, unknown>>;
      provideDebugConfigurations(folder: Folder): { targets?: string[]; cwd?: string }[];
    };
  }
  const entry = { exports: {} as Commands };
  const nodeRequire = createRequire(__filename);
  loadCommands(entry, (id: string) => id === 'vscode' ? api : nodeRequire(id));
  const tree = new entry.exports.BazelTargetsProvider(clientManager);
  entry.exports.registerCommands({
    clientManager, targetsProvider: tree,
    extensionContext: { extensionPath: temp },
    log: { info() {}, warn() {}, error() {} },
  });
  return {
    api, calls, labels, launches, tree, requests, messages, revealed, scans, refreshes, clientManager,
    capabilities, status, responses, target, settings, retries, executed, ...entry.exports,
    async run(name: string, arg?: unknown) {
      const command = commands.get('pesto.' + name);
      assert.ok(command);
      return command(arg);
    },
  };
}

it('routes Explorer Tidy and Fetch to the clicked module even with A active', async () => {
  const h = host(a.build);
  const moduleUri = new Uri(path.join(b.root, 'MODULE.bazel'));
  await h.run('bazelModTidy', moduleUri);
  await h.run('bazelFetch', moduleUri);
  const command = b.root + '/bazelw';
  assert.deepEqual(h.calls, [
    { command, args: ['mod', 'tidy'], cwd: b.root },
    { command, args: ['fetch', '//...'], cwd: b.root },
  ]);
});

it('builds the whole root package from the tree without an extra slash', async () => {
  const h = host(a.build);
  await h.run('bazelBuild', { packageLabel: '//', workspaceFolder: b.folder, buildFileUri: b.build });
  assert.deepEqual(h.calls, [
    { command: b.root + '/bazelw', args: ['build', '//...'], cwd: b.root },
  ]);
});

it('uses the Bazel root for labels and cwd and the editor folder for settings', async () => {
  const h = host(sub.build, [sub.folder]);
  await h.run('copyLabel', sub.build);
  await h.run('bazelRun');
  await h.run('bazelDebug');
  assert.deepEqual(h.labels, ['//editors/code:bundle']);
  assert.deepEqual(h.calls, [{
    command: sub.folder.uri.fsPath + '/bazelw', args: ['run', '//editors/code:bundle'], cwd: sub.root,
  }]);
  assert.deepEqual(h.launches, [
    { folder: sub.folder, cwd: sub.root, targets: ['//editors/code:bundle'] },
  ]);
});

it('does not retarget a lens when focus has moved', async () => {
  const h = host(a.build);
  const lenses = await h.provideCodeLenses({ uri: b.build }, {}, () => [
    { command: { command: 'pesto.bazelTest', arguments: ['//pkg:test'] } },
    { command: { command: '', arguments: [] } },
  ]);
  assert.deepEqual(lenses[1]?.command.arguments, []);
  await h.run('bazelTest', lenses[0]?.command.arguments[0]);
  assert.deepEqual(h.calls, [
    { command: b.root + '/bazelw', args: ['test', '//pkg:test'], cwd: b.root },
  ]);
});

it('routes sibling package lenses, check and debug through the owning subfolder after focus moves', async () => {
  const sibling = new Uri(path.join(sub.root, 'crates/pesto/BUILD.bazel'));
  const h = host(a.build, [a.folder, sub.folder]);
  const targetLabel = '//crates/pesto:pesto';
  const lenses = await h.provideCodeLenses({ uri: sibling }, {}, () => [
    { command: { command: 'pesto.bazelBuild', arguments: [targetLabel] } },
  ]);
  const origin = lenses[0]?.command.arguments[0];
  await h.run('bazelBuild', origin);
  await h.run('runCheck', sibling);
  await h.run('bazelDebug', origin);
  const binary = sub.folder.uri.fsPath + '/bazelw';
  assert.deepEqual(h.calls, [
    { command: binary, args: ['build', targetLabel], cwd: sub.root },
    { command: process.execPath, args: ['check', '--bazel_path', binary, '.'], cwd: sub.root },
  ]);
  assert.deepEqual(h.launches, [{ folder: sub.folder, cwd: sub.root, targets: [targetLabel] }]);
});

it('uses the active sibling package for label, workspace menu and generated debug configurations', async () => {
  const sibling = new Uri(path.join(sub.root, 'crates/pesto/BUILD.bazel'));
  const h = host(sibling, [a.folder, sub.folder]);
  h.responses['pesto/targetAtCursor'] = { ...h.target, package: 'crates/pesto', name: 'pesto',
    label: '//crates/pesto:pesto' };
  await h.run('copyLabel');
  assert.deepEqual(h.labels, ['//crates/pesto:pesto']);
  Object.assign(h.api.window, {
    showQuickPick: (items: { command?: string }[]) => items.find(item => item.command === 'pesto.runCheck'),
  });
  await h.run('workspaceActions');
  assert.equal(h.executed.find(item => item.id === 'pesto.runCheck')?.args[0], sibling);
  const debug = new h.StarlarkDebugConfigurationProvider();
  assert.deepEqual(debug.provideDebugConfigurations(sub.folder)[0]?.targets, []);
  assert.deepEqual(debug.provideDebugConfigurations(a.folder)[0]?.targets, ['//...']);
});

it('ignores ambiguous siblings, closed tree folders and unopened independent nested repositories', async () => {
  const second = { name: 'tools', uri: new Uri(path.join(sub.root, 'tools')) };
  fs.mkdirSync(second.uri.fsPath);
  const folders = [a.folder, sub.folder];
  const stale = host(a.build, folders);
  const rendered = await stale.provideCodeLenses({ uri: sub.build }, {}, () => [
    { command: { command: 'pesto.bazelBuild', arguments: ['//editors/code:bundle'] } },
  ]);
  folders[1] = second;
  await stale.run('bazelBuild', rendered[0]?.command.arguments[0]);
  assert.deepEqual(stale.calls, []);
  const ambiguous = host(a.build, [a.folder, sub.folder, second]);
  await ambiguous.run('bazelBuild', { targetLabel: '//:pesto', buildFileUri: new Uri(path.join(sub.root, 'BUILD')) });
  assert.deepEqual(ambiguous.calls, []);
  const nested = workspace('sub/vendor');
  const h = host(a.build, [a.folder, sub.folder]);
  await h.run('bazelBuild', { targetLabel: '//:pesto', workspaceFolder: second });
  await h.run('bazelBuild', { targetLabel: '//:pesto', buildFileUri: nested.build });
  await h.run('bazelBuild', { targetLabel: '//:pesto', buildFileUri: new Uri(path.join(temp, 'outside/BUILD')) });
  assert.deepEqual(h.calls, []);
});

it('omits automatic Bazel tasks for unrelated non-Bazel folders in a mixed workspace', () => {
  const notes = { name: 'notes', uri: new Uri(path.join(temp, 'notes')) };
  fs.mkdirSync(notes.uri.fsPath);
  const h = host(a.build, [notes, a.folder]);
  const tasks = new h.BazelTaskProvider().provideTasks();
  assert.equal(tasks.length, 4);
  assert.ok(tasks.every(task => task.execution.cwd === a.root));
});

it('does nothing on cancelled workspace selection or an unrelated explicit URI', async () => {
  const h = host();
  await h.run('bazelModTidy');
  assert.deepEqual(h.calls, []);
  const focused = host(a.build);
  await focused.run('bazelModTidy', sub.build);
  assert.deepEqual(focused.calls, []);
});

it('honors workspace trust for explicit commands', async () => {
  const h = host(a.build);
  h.api.workspace.isTrusted = false;
  await h.run('bazelModTidy', b.build);
  await h.run('bazelDebug', b.build);
  assert.deepEqual(h.calls, []);
  assert.deepEqual(h.launches, []);
});

it('uses the selected folder when the palette is ambiguous', async () => {
  const h = host();
  h.api.window.showWorkspaceFolderPick = () => b.folder;
  await h.run('bazelModTidy');
  assert.deepEqual(h.calls, [
    { command: b.root + '/bazelw', args: ['mod', 'tidy'], cwd: b.root },
  ]);
});

it('routes Check to the explicit subfolder with its configured tools', async () => {
  const h = host(a.build, [a.folder, sub.folder]);
  await h.run('runCheck', sub.build);
  assert.deepEqual(h.calls, [{
    command: process.execPath,
    args: ['check', '--bazel_path', sub.folder.uri.fsPath + '/bazelw', '.'],
    cwd: sub.root,
  }]);
});

it('resolves a non-active BUILD from its own content and scope', async () => {
  const h = host(a.build, [a.folder, sub.folder]);
  await h.run('bazelBuild', sub.build);
  assert.deepEqual(h.calls, [{
    command: sub.folder.uri.fsPath + '/bazelw',
    args: ['build', '//editors/code:bundle'],
    cwd: sub.root,
  }]);
});

it('does not use a different workspace to seed debug configurations', () => {
  const h = host(a.build, [a.folder, sub.folder]);
  const provider = new h.StarlarkDebugConfigurationProvider();
  const launch = provider.provideDebugConfigurations(sub.folder)[0];
  assert.deepEqual(launch?.targets, ['//...']);
  assert.equal(launch?.cwd, '${workspaceFolder}/../..');
});

it('resolves both subfolder and nested workspaces in the targets tree', async () => {
  const nested = workspace('sub/editors/code/inner', 'pkg');
  const h = host(sub.build, [sub.folder]);
  h.status.repositories.push(new Uri(nested.root).toString());
  const repos = await h.tree.getChildren();
  assert.equal(repos.length, 2);
  h.responses['pesto/targets'] = { packages: ['pkg'], targets: [], revision: 1, total: 1 };
  const packages = await h.tree.getChildren(repos[1]);
  assert.equal(h.requests[0]?.params.repository, new Uri(nested.root).toString());
  assert.equal(packages[0]?.packageLabel, '//pkg');
  await h.run('bazelBuild', packages[0]);
  assert.deepEqual(h.calls, [{
    command: sub.folder.uri.fsPath + '/bazelw', args: ['build', '//pkg/...'], cwd: nested.root,
  }]);
});

it('provides tasks at the Bazel root using the subfolder settings', () => {
  const h = host(sub.build, [sub.folder]);
  const tasks = new h.BazelTaskProvider().provideTasks();
  assert.equal(tasks.length, 4);
  for (const { execution } of tasks) {
    assert.equal(execution.cwd, sub.root);
    assert.equal(execution.command, sub.folder.uri.fsPath + '/bazelw');
  }
});

it('does not silently build an unrelated rule when the cursor is on a computed name', async () => {
  const computed = workspace('computed');
  fs.writeFileSync(computed.build.fsPath, [
    'cc_binary(name = "abc" + suffix)',
    'cc_binary(name = "other")',
  ].join('\n'));
  const h = host(computed.build, [computed.folder]);
  h.responses['pesto/targets'] = {
    packages: [], total: 1, revision: 1, partial: false,
    targets: [{
      ...h.target, rootUri: h.status.rootUri, package: '', name: 'other', label: '//:other',
    }],
  };
  await h.run('bazelBuild');
  assert.deepEqual(h.calls, []);
});

it('pages packages lazily and searches server targets without scanning BUILD files', async () => {
  const h = host(sub.build, [sub.folder]);
  assert.equal(h.requests.length, 0);
  h.responses['pesto/targets'] = {
    packages: ['editors/code'], targets: [], total: 2, revision: 1, partial: true,
  };
  const packages = await h.tree.getChildren();
  assert.equal(packages[0]?.packageLabel, '//editors/code');
  assert.equal(packages.length, 2);
  assert.equal(h.requests[0]?.method, 'pesto/targets');
  assert.equal(h.requests[0]?.params.package, undefined);
  await h.tree.getChildren(packages[1]);
  assert.equal(h.requests[1]?.params.offset, 1);
  h.responses['pesto/targets'] = {
    packages: [], targets: [{ ...h.target, confirmed: true }], total: 1, revision: 1,
  };
  const targets = await h.tree.getChildren(packages[0]);
  assert.equal(h.requests[2]?.params.package, 'editors/code');
  assert.equal(targets[0]?.targetLabel, '//editors/code:bundle');
  await h.run('bazelBuild', targets[0]);
  assert.equal(h.calls[0]?.cwd, sub.root);
  h.settings.input = 'bund';
  await h.run('searchTargets');
  await h.tree.getChildren();
  assert.equal(h.requests[3]?.params.package, '*');
  assert.equal(h.requests[3]?.params.search, 'bund');
  assert.deepEqual(h.scans, []);
});

it('discards an old targets response after workspaceChanged invalidates the tree', async () => {
  const h = host(sub.build, [sub.folder]);
  h.responses['pesto/targets'] = { packages: ['old'], targets: [], total: 1, revision: 1 };
  const pending = h.tree.getChildren();
  h.tree.refresh();
  assert.deepEqual(await pending, []);
});

it('keeps explicit labels on older servers without scanning files or guessing targets', async () => {
  const h = host(sub.build, [sub.folder]);
  h.capabilities.pestoWorkspaceIndex = false;
  await h.tree.getChildren();
  await h.run('bazelRun');
  assert.equal(h.calls.length, 0);
  await h.run('bazelBuild', '//:manual');
  assert.equal(h.calls[0]?.args[1], '//:manual');
  assert.deepEqual(h.scans, []);
  assert.equal(h.requests.length, 0);
});

it('uses the editor position and server result for all four cursor commands', async () => {
  const h = host(sub.build, [sub.folder]);
  h.responses['pesto/resolveLabel'] = { message: 'Package is missing', repositoryUri: h.status.rootUri };
  h.responses['pesto/inferredType'] = 'list[Label]';
  await h.run('explainLabel');
  await h.run('openResolvedRepository');
  await h.run('showInferredType');
  await h.run('debugTargetAtCursor');
  assert.ok(h.messages.some((message) => message.includes('Package is missing')));
  assert.ok(h.messages.some((message) => message.includes('list[Label]')));
  assert.equal(h.revealed[0]?.toString(), h.status.rootUri);
  assert.deepEqual(h.launches[0]?.targets, [h.target.label]);
  assert.equal(h.launches[0]?.cwd, sub.root);
  for (const { params } of h.requests) {
    assert.deepEqual(params.position, { line: 0, character: 4 });
    assert.deepEqual(params.textDocument, { uri: sub.build.toString() });
  }
  h.responses['pesto/targetAtCursor'] = null;
  await h.run('debugTargetAtCursor');
  assert.equal(h.launches.length, 1);
});

it('never contacts servers or scans files from the tree or commands in restricted mode', async () => {
  const h = host(sub.build, [sub.folder]);
  h.api.workspace.isTrusted = false;
  await h.tree.getChildren();
  for (const cmd of ['explainLabel', 'openResolvedRepository', 'showInferredType', 'debugTargetAtCursor']) {
    await h.run(cmd);
  }
  assert.equal(h.requests.length, 0);
  assert.deepEqual(h.scans, []);
  assert.deepEqual(h.launches, []);
});

it('forwards startup arguments to check and debug while respecting explicit launch overrides', async () => {
  const h = host(sub.build, [sub.folder]);
  h.settings.startupArgs = ['--output_base=/a b', '--batch'];
  await h.run('runCheck');
  assert.deepEqual(h.calls[0]?.args, [
    'check', '--bazel_path', sub.folder.uri.fsPath + '/bazelw',
    '--bazel_startup_arg=--output_base=/a b', '--bazel_startup_arg=--batch', '.',
  ]);
  const provider = new h.StarlarkDebugConfigurationProvider();
  const config = { request: 'launch', targets: ['//:x'] };
  const resolved = await provider.resolveDebugConfiguration(sub.folder, { ...config });
  assert.deepEqual(resolved.startupArgs, h.settings.startupArgs);
  const explicit = await provider.resolveDebugConfiguration(sub.folder, { ...config, startupArgs: [] });
  assert.deepEqual(explicit.startupArgs, []);
});

it('rejects a foreign root, mismatched package or non-label from the server before debug', async () => {
  const h = host(sub.build, [sub.folder]);
  for (const invalid of [
    { ...h.target, rootUri: new Uri(b.root).toString() },
    { ...h.target, label: '--batch' },
    { ...h.target, label: '//other:bundle' },
    { ...h.target, label: '//editors/code:../outside', name: '../outside' },
  ]) {
    h.responses['pesto/targetAtCursor'] = invalid;
    await h.run('debugTargetAtCursor');
  }
  assert.equal(h.launches.length, 0);
});

it('does not execute a task against an unrelated server-supplied tree root', async () => {
  const h = host(sub.build, [sub.folder]);
  h.status.rootUri = new Uri(b.root).toString();
  h.responses['pesto/targets'] = { packages: ['pkg'], targets: [], total: 1, revision: 1 };
  const pkgs = await h.tree.getChildren();
  await h.run('bazelBuild', pkgs[0]);
  assert.equal(h.calls.length, 0);
});

it('prevents a malformed CodeLens argument from becoming a task option', async () => {
  const h = host(a.build);
  const lenses = await h.provideCodeLenses({ uri: b.build }, {}, () => [
    { command: { command: 'pesto.bazelTest', arguments: ['--batch'] } },
  ]);
  assert.equal(lenses[0]?.command.command, '');
  assert.deepEqual(lenses[0]?.command.arguments, []);
});

it('debug at cursor honors indexed cross-package labels including query-only outputs', async () => {
  const h = host(sub.build, [sub.folder]);
  h.responses['pesto/targetAtCursor'] = {
    ...h.target, label: '//lib:generated', package: 'lib', name: 'generated', confirmed: true,
    ruleKind: undefined,
  };
  await h.run('debugTargetAtCursor');
  assert.deepEqual(h.launches[0]?.targets, ['//lib:generated']);
  assert.equal(h.launches[0]?.cwd, sub.root);
});

it('keeps expansion IDs stable across edits and distinct for identical packages in nested roots', async () => {
  const h = host(sub.build, [sub.folder]);
  h.status.repositories.push(new Uri(path.join(sub.root, 'nested')).toString());
  h.responses['pesto/targets'] = { packages: ['pkg'], targets: [], total: 1, revision: 1 };
  const roots = await h.tree.getChildren();
  const first = (await h.tree.getChildren(roots[0]))[0];
  const second = (await h.tree.getChildren(roots[1]))[0];
  assert.ok(first?.id && second?.id);
  assert.notEqual(first.id, second.id);
  h.status.revision++;
  h.tree.refresh();
  h.responses['pesto/targets'] = { packages: ['pkg'], targets: [], total: 1, revision: 2 };
  const updated = await h.tree.getChildren();
  assert.equal((await h.tree.getChildren(updated[0]))[0]?.id, first.id);
});

it('coalesces index notifications and invalidates outstanding tree requests immediately', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const h = host(sub.build, [sub.folder]);
  h.responses['pesto/targets'] = { packages: ['stale'], targets: [], total: 1, revision: 1 };
  const pending = h.tree.getChildren();
  for (let i = 0; i < 10; i++) {
    h.tree.scheduleRefresh();
  }
  assert.deepEqual(await pending, []);
  assert.equal(h.refreshes.length, 0);
  t.mock.timers.tick(500);
  assert.equal(h.refreshes.length, 1);
  h.tree.scheduleRefresh();
  h.tree.dispose();
  t.mock.timers.tick(500);
  assert.equal(h.refreshes.length, 1);
});

it('shows declaration, constraints and the reason for an unknown type when supported', async () => {
  const h = host(sub.build, [sub.folder]);
  Object.assign(h.capabilities, { pestoTypeExplanation: true });
  const opened: { uri: Uri; selection: Range }[] = [];
  Object.assign(h.api.window, {
    showInformationMessage(message: string, action?: string) {
      h.messages.push(message);
      return action;
    },
    showTextDocument(doc: { uri: Uri }, options: { selection: Range }) {
      opened.push({ uri: doc.uri, selection: options.selection });
    },
  });
  h.responses['pesto/explainType'] = {
    inferredType: 'Unknown',
    declaration: {
      uri: sub.build.toString(),
      range: { start: { line: 6, character: 9 }, end: { line: 6, character: 10 } },
    },
    evidence: ['Parameter value has no default.'],
    unknownReason: 'No constraints on this parameter.',
  };
  await h.run('showInferredType');
  assert.deepEqual(h.requests.map((req) => req.method), ['pesto/explainType']);
  assert.deepEqual(h.requests[0]?.params.position, { line: 0, character: 4 });
  const message = h.messages.join('\n');
  assert.match(message, /Unknown/);
  assert.match(message, /BUILD\.bazel:7:10/);
  assert.match(message, /Parameter value has no default/);
  assert.match(message, /No constraints on this parameter/);
  assert.deepEqual(opened, [{
    uri: sub.build, selection: new Range(new Position(6, 9), new Position(6, 10)),
  }]);
});

it('ignores a type explanation received after a document edit', async () => {
  const h = host(sub.build, [sub.folder]);
  Object.assign(h.capabilities, { pestoTypeExplanation: true });
  h.responses['pesto/explainType'] = { inferredType: 'int', evidence: [] };
  const pending = h.run('showInferredType');
  assert.ok(h.api.window.activeTextEditor);
  h.api.window.activeTextEditor.document.version++;
  await pending;
  assert.equal(h.requests.length, 1);
  assert.deepEqual(h.messages, []);
});

it('honors the opt-in preview setting for check in the selected folder', async () => {
  const h = host(sub.build, [sub.folder]);
  const base = h.api.workspace.getConfiguration();
  h.api.workspace.getConfiguration = () => ({
    get: (key: string, fallback: unknown) =>
      key === 'previewDiagnostics.enable' ? true : base.get(key, fallback),
  });
  await h.run('runCheck', sub.build);
  assert.ok(h.calls[0]?.args.includes('--preview_diagnostics'));
});

it('activates debug providers in folders without an open file or workspace marker', () => {
  const pkg = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../../package.json'), 'utf8'));
  assert.ok(pkg.activationEvents.includes('onDebugResolve:starlark'));
  assert.ok(pkg.activationEvents.includes('onDebugInitialConfigurations'));
});

it('blocks launch and attach before reading untrusted settings, then accepts a trust grant', async () => {
  const h = host(sub.build, [sub.folder]);
  const provider = new h.StarlarkDebugConfigurationProvider();
  const launch = { request: 'launch', targets: ['//:x'] };
  const attach = { request: 'attach', host: '127.0.0.1', port: 7300 };
  h.api.workspace.isTrusted = false;
  for (const config of [attach, launch]) {
    assert.equal(await provider.resolveDebugConfiguration(sub.folder, { ...config }), undefined);
  }
  await h.run('bazelDebug');
  assert.equal(h.launches.length, 0);
  h.api.workspace.isTrusted = true;
  assert.deepEqual(await provider.resolveDebugConfiguration(sub.folder, { ...attach }), attach);
  assert.equal((await provider.resolveDebugConfiguration(sub.folder, { ...launch })).cwd, sub.root);
});

it('resolves a relative debugger path against the selected folder and rechecks trust at spawn', async () => {
  const h = host(a.build, [a.folder, sub.folder]);
  const binary = path.join(sub.folder.uri.fsPath, 'bin with spaces', 'pesto.exe');
  fs.mkdirSync(path.dirname(binary), { recursive: true });
  fs.writeFileSync(binary, '', { mode: 0o755 });
  h.settings.serverPath = 'bin with spaces/pesto.exe';
  const factory = h.createDebugAdapterDescriptorFactory(temp, { info() {}, warn() {}, error() {} },
    { setMissingBinary() {} });
  const session = { workspaceFolder: sub.folder, configuration: { request: 'attach' } };
  h.api.workspace.isTrusted = false;
  await assert.rejects(factory.createDebugAdapterDescriptor(session), /trusting the workspace/);
  h.api.workspace.isTrusted = true;
  const adapter = await factory.createDebugAdapterDescriptor(session);
  assert.equal(adapter.command, binary);
  assert.equal(adapter.args[0], 'dap');
});

it('rejects unsupported launch hosts while allowing local launch and remote attach', async () => {
  const h = host(sub.build, [sub.folder]);
  const factory = h.createDebugAdapterDescriptorFactory(temp, { info() {}, warn() {}, error() {} },
    { setMissingBinary() {} });
  const create = (request: string, host?: string) =>
    factory.createDebugAdapterDescriptor({ workspaceFolder: sub.folder, configuration: { request, host } });
  await assert.rejects(create('launch', 'debug.example'), /127\.0\.0\.1.*attach/);
  for (const local of [undefined, '127.0.0.1', 'localhost']) {
    assert.equal((await create('launch', local)).args[0], 'dap');
  }
  assert.equal((await create('attach', 'debug.example')).args[0], 'dap');
});

it('limits the launch host in the debugger schema and keeps attach configurable', () => {
  const pkg = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../../package.json'), 'utf8'));
  const attributes = pkg.contributes.debuggers[0].configurationAttributes;
  assert.deepEqual(attributes.launch.properties.host.enum, ['127.0.0.1', 'localhost']);
  assert.match(attributes.launch.properties.host.description, /attach/);
  assert.equal(attributes.attach.properties.host.enum, undefined);
});

it('offers explicit source path mappings for both launch and attach', () => {
  const pkg = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../../package.json'), 'utf8'));
  const attributes = pkg.contributes.debuggers[0].configurationAttributes;
  for (const request of ['launch', 'attach']) {
    const mappings = attributes[request].properties.pathMappings;
    assert.equal(mappings?.type, 'array');
    assert.deepEqual(mappings.items.required, ['localRoot', 'remoteRoot']);
    assert.equal(mappings.items.properties.localRoot.type, 'string');
    assert.equal(mappings.items.properties.remoteRoot.type, 'string');
  }
});

it('routes the shared rule lookup by explicit file URI despite editor focus', async () => {
  const h = host(a.build);
  const locations = [{ uri: b.build.toString() }];
  h.responses['workspace/executeCommand'] = locations;
  assert.deepEqual(await h.run('gotoBazelRules', b.build.toString()), locations);
  assert.deepEqual(h.requests, [{
    uri: b.build.toString(), method: 'workspace/executeCommand',
    params: { command: 'pesto.gotoBazelRules', arguments: [b.build.toString()] },
  }]);
  assert.deepEqual(await h.run('gotoBazelRules', 'malformed'), []);
  h.api.workspace.isTrusted = false;
  assert.deepEqual(await h.run('gotoBazelRules', a.build.toString()), []);
  assert.equal(h.requests.length, 1);
});

it('makes the active target filter visible, cancellable and clearable without another prompt', async () => {
  const h = host(sub.build, [sub.folder]);
  h.settings.input = '  missing  ';
  await h.run('searchTargets');
  assert.ok(h.executed.some(({ id, args }) =>
    id === 'setContext' && args[0] === 'pesto.targetsFiltered' && args[1] === true));
  h.settings.input = undefined;
  await h.run('searchTargets');
  h.responses['pesto/targets'] = { packages: [], targets: [], total: 0, revision: 1, partial: false };
  const [empty] = await h.tree.getChildren();
  assert.match(empty?.label ?? '', /missing/);
  assert.equal(empty?.command?.command, 'pesto.clearTargetFilter');
  await h.run('clearTargetFilter');
  h.responses['pesto/targets'] = { packages: [''], targets: [], total: 1, revision: 1, partial: false };
  const [pkg] = await h.tree.getChildren();
  assert.equal(pkg?.packageLabel, '//');
  assert.equal(h.requests.at(-1)?.params.search, undefined);
  assert.ok(h.executed.some(({ id, args }) =>
    id === 'setContext' && args[0] === 'pesto.targetsFiltered' && args[1] === false));
});

it('omits plain folders from the targets tree while keeping disabled and unavailable Bazel roots visible', async () => {
  const docs = { name: 'notes', uri: new Uri(path.join(temp, 'docs')) };
  const h = host(a.build, [a.folder, docs, b.folder]);
  h.clientManager.bazelFolders = [a.folder, b.folder];
  h.clientManager.statusFor = folder => ({ ...h.status, rootUri: folder.uri.toString(), index: 'disabled' });
  const roots = await h.tree.getChildren();
  assert.deepEqual(roots.map(item => item.label), ['a', 'b']);
  const [disabled] = await h.tree.getChildren(roots[1]);
  assert.equal(disabled?.command?.command, 'pesto.openIndexSettings');
  h.capabilities.pestoWorkspaceIndex = false;
  const [unavailable] = await h.tree.getChildren(roots[0]);
  assert.equal(unavailable?.command?.command, 'pesto.showOutputChannel');
  assert.equal(h.requests.length, 0);
});

it('shows a nested repository only under its own folder when also indexed by its parent', async () => {
  const child = workspace('a/vendor/child');
  const h = host(a.build, [a.folder, child.folder]);
  h.clientManager.statusFor = folder => ({
    ...h.status, rootUri: folder.uri.toString(), index: 'ready',
    repositories: folder === a.folder ? ['', child.folder.uri.toString()] : [''],
  });
  h.responses['pesto/targets'] = { packages: ['pkg'], targets: [], total: 1, revision: 1 };
  const roots = await h.tree.getChildren();
  assert.equal(roots.length, 2);
  for (const root of roots) {
    const items = await h.tree.getChildren(root);
    assert.deepEqual(items.map(item => item.packageLabel), ['//pkg']);
  }
  assert.deepEqual(h.requests.map(r => [r.uri, r.params.repository]),
    [[a.folder.uri.toString(), ''], [child.folder.uri.toString(), '']]);
});

it('queries a shared root once while tree actions use the specific package folder settings', async () => {
  const parent = { name: 'Pesto', uri: new Uri(sub.root) };
  const h = host(sub.build, [parent, sub.folder]);
  h.responses['pesto/targets'] = { packages: ['editors/code'], targets: [], total: 1, revision: 1 };
  const packages = await h.tree.getChildren();
  assert.deepEqual(packages.map(item => item.packageLabel), ['//editors/code']);
  await h.run('bazelBuild', packages[0]);
  h.responses['pesto/targets'] = { targets: [h.target], packages: [], total: 1, revision: 1 };
  const targets = await h.tree.getChildren(packages[0]);
  await h.run('bazelBuild', targets[0]);
  assert.deepEqual(h.requests.map(r => r.uri), [parent.uri.toString(), parent.uri.toString()]);
  assert.deepEqual(h.calls.map(call => call.command), [sub.folder.uri.fsPath + '/bazelw', sub.folder.uri.fsPath + '/bazelw']);
});

it('offers useful actions when indexing is disabled, pending or has failed', async () => {
  const h = host(sub.build, [sub.folder]);
  h.status.index = 'disabled';
  const [off] = await h.tree.getChildren();
  assert.equal(off?.command?.command, 'pesto.openIndexSettings');
  assert.equal(h.requests.length, 0);
  h.status.index = 'loading';
  h.responses['pesto/targets'] = { targets: [], packages: [], total: 0, revision: 1, partial: true };
  const [waiting] = await h.tree.getChildren();
  assert.match(waiting?.label ?? '', /indexing/i);
  h.status.index = 'partial';
  h.status.bazel = 'failed';
  const [retry] = await h.tree.getChildren();
  assert.equal(retry?.command?.command, 'pesto.retryWorkspace');
  await h.run('retryWorkspace', retry?.command?.arguments?.[0]);
  assert.deepEqual(h.retries, [sub.folder]);
});

it('identifies nested roots by relative path and keeps the full Bazel root for actions', async () => {
  const h = host(sub.build, [sub.folder]);
  const nested = new Uri(path.join(sub.root, 'editors', 'code', 'vendor', 'lib'));
  h.status.repositories = ['', nested.toString()];
  const items = await h.tree.getChildren();
  assert.equal(items[1]?.label, 'editors/code/vendor/lib');
  assert.doesNotMatch(items[0]?.label ?? '', /file:|tmp|Users/);
  assert.ok(items[0]?.description);
});

it('offers workspace actions without starting a task on dismiss or crossing roots', async () => {
  const h = host(a.build);
  type Action = { label: string; command?: string };
  let actions: Action[] = [];
  let title = '';
  Object.assign(h.api.window, {
    showQuickPick(items: Action[], options: { title: string }) {
      actions = items;
      title = options.title;
    },
  });
  await h.run('workspaceActions');
  assert.match(title, /\ba\b/);
  assert.ok(actions.some(item => item.command === 'pesto.goToTarget'));
  assert.ok(actions.some(item => item.command === 'pesto.openSettings'));
  assert.ok(actions.some(item => item.command === 'pesto.runCheck'));
  assert.deepEqual(h.calls, []);
  Object.assign(h.api.window, {
    showQuickPick() {
      const active = h.api.window.activeTextEditor;
      assert.ok(active);
      active.document.uri = b.build;
      return actions.find(item => item.command === 'pesto.runCheck');
    },
  });
  await h.run('workspaceActions');
  const action = h.executed.find(item => item.id === 'pesto.runCheck');
  assert.equal(action?.args[0], a.build);
});

it('hides workspace tasks when no local Bazel folder is open', async () => {
  const h = host(undefined, []);
  const labels: string[] = [];
  Object.assign(h.api.window, {
    showQuickPick(items: { command?: string }[]) {
      for (const item of items) {
        if (item.command) {
          labels.push(item.command);
        }
      }
    },
  });
  await h.run('workspaceActions');
  assert.ok(labels.includes('workbench.action.files.openFolder'));
  assert.ok(!labels.includes('pesto.goToTarget'));
  assert.ok(!labels.includes('pesto.runCheck'));
  assert.deepEqual(h.calls, []);
});

it('asks for a check folder when the menu opened without an active root', async () => {
  const h = host();
  type Action = { command?: string };
  let choices = 0;
  Object.assign(h.api.window, {
    showQuickPick(items: Action[]) {
      choices++;
      if (choices === 1) {
        h.api.window.activeTextEditor = {
          document: { uri: a.build, version: 1, getText: () => '' },
          selection: { active: { line: 0, character: 0 } },
        };
        return items.find(item => item.command === 'pesto.runCheck');
      }
      return undefined;
    },
  });
  await h.run('workspaceActions');
  assert.equal(choices, 2);
  assert.ok(!h.executed.some(item => item.id === 'pesto.runCheck'));
});

it('keeps a partial index visible even when the current filter has no matches', async () => {
  const h = host(sub.build, [sub.folder]);
  h.settings.input = 'missing';
  await h.run('searchTargets');
  h.responses['pesto/targets'] = { targets: [], packages: [], total: 0, revision: 1, partial: true };
  const [empty] = await h.tree.getChildren();
  assert.match(empty?.label ?? '', /partial/i);
  assert.equal(empty?.command?.command, 'pesto.clearTargetFilter');
});

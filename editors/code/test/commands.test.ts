import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import { createRequire } from 'node:module';
import * as os from 'node:os';
import * as path from 'node:path';
import { after, it } from 'node:test';
import { pathToFileURL } from 'node:url';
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
      'export { StarlarkDebugConfigurationProvider } from "./debug.ts";',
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
  toString() { return pathToFileURL(this.fsPath).href; }
  static joinPath(base: Uri, ...parts: string[]) {
    return new Uri(path.join(base.fsPath, ...parts));
  }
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
  const document = (uri: Uri) => ({ uri, getText: () => fs.readFileSync(uri.fsPath, 'utf8') });
  const files: Uri[] = [];
  const api = {
    ThemeIcon: class {},
    RelativePattern: class {},
    EventEmitter: class {},
    TreeItemCollapsibleState: { Collapsed: 1, None: 0 },
    commands: { registerCommand: commands.set.bind(commands) },
    Uri,
    TreeItem: class {},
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
      activeTextEditor: active && { document: document(active), selection: { active: { line: 0 } } },
      setStatusBarMessage() {},
      showQuickPick() {},
      showWorkspaceFolderPick(): Folder | undefined { return undefined; },
      showInputBox() {},
      showWarningMessage() {},
      showInformationMessage() {},
    },
    workspace: {
      isTrusted: true,
      workspaceFolders: folders,
      createFileSystemWatcher: () => ({ onDidCreate() {}, onDidChange() {}, onDidDelete() {} }),
      findFiles: () => files,
      fs: { readFile: (uri: Uri) => fs.readFileSync(uri.fsPath) },
      openTextDocument: document,
      getWorkspaceFolder: (uri: Uri) => folders.find(({ uri: base }) =>
        uri.fsPath === base.fsPath || uri.fsPath.startsWith(base.fsPath + path.sep)),
      getConfiguration: () => ({
        get: (key: string, fallback: unknown) => {
          if (key === 'serverPath') {
            return process.execPath;
          }
          return key === 'bazelPath' ? '${workspaceFolder}/bazelw' : fallback;
        },
      }),
    },
    tasks: { executeTask: (task: { execution: Invocation }) => calls.push({ ...task.execution }) },
  };
  type Lens = { command: { command: string; arguments: unknown[] } };
  interface Commands {
    registerCommands(deps: unknown): void;
    provideCodeLenses(doc: { uri: Uri }, token: unknown, next: () => Lens[]): Promise<Lens[]>;
    BazelTaskProvider: new () => { provideTasks(): { execution: Invocation }[] };
    BazelTargetsProvider: new () => {
      getChildren(): Promise<{ packageLabel: string; buildFileUri: Uri }[]>;
    };
    StarlarkDebugConfigurationProvider: new () => {
      provideDebugConfigurations(folder: Folder): { targets?: string[]; cwd?: string }[];
    };
  }
  const entry = { exports: {} as Commands };
  const nodeRequire = createRequire(__filename);
  loadCommands(entry, (id: string) => id === 'vscode' ? api : nodeRequire(id));
  entry.exports.registerCommands({
    extensionContext: { extensionPath: temp },
    log: { info() {}, warn() {}, error() {} },
  });
  return {
    api, calls, labels, launches, files, ...entry.exports,
    async run(name: string, arg?: unknown) {
      const command = commands.get('pesto.' + name);
      assert.ok(command);
      await command(arg);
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
  h.files.push(sub.build, nested.build, new Uri(path.join(nested.root, 'MODULE.bazel')));
  const tree = new h.BazelTargetsProvider();
  const packages = await tree.getChildren();
  assert.deepEqual(packages.map((pkg) => pkg.packageLabel), ['//editors/code', '//pkg']);
  await h.run('bazelBuild', packages[1]);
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
  await h.run('bazelBuild');
  assert.deepEqual(h.calls, []);
});

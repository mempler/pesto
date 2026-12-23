import * as assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import { it } from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { compileFunction } from 'node:vm';
import { buildSync } from 'esbuild';

const bundle = buildSync({
  entryPoints: [path.resolve(__dirname, '../../src/targetPicker.ts')],
  external: ['vscode'], bundle: true, write: false, platform: 'node',
});
const load = compileFunction(bundle.outputFiles[0]?.text ?? '', ['module', 'require']);

class Uri {
  readonly scheme = 'file';
  constructor(readonly fsPath: string) {}
  toString() { return pathToFileURL(this.fsPath).href; }
  static parse(value: string) { return new Uri(fileURLToPath(value)); }
}

function folder(name: string) {
  const uri = new Uri(path.resolve(name));
  return { name, uri, status: { rootUri: uri.toString(), revision: 2, repositories: [''], index: 'ready' } };
}

function target(root: string, name: string, repository = '') {
  const position = { line: 0, character: 0 };
  const uri = pathToFileURL(path.join(fileURLToPath(root), 'app', 'BUILD.bazel')).href;
  return {
    rootUri: root, repository, name, label: '//app:' + name, package: 'app',
    ruleKind: 'rust_binary', confirmed: false, location: { uri, range: { start: position, end: position } },
  };
}

function page(...targets: unknown[]) {
  return { revision: 2, partial: false, total: targets.length, targets };
}

class Signal<T = void> {
  listener?: (arg: T) => void;
  on = (cb: (arg: T) => void) => {
    this.listener = cb;
    return { dispose: () => { this.listener = undefined; } };
  };
}

type Item = { label: string; description?: string };
type Request = { package: string; repository: string; search: string; limit: number };
type Folder = ReturnType<typeof folder>;

function host(folders: Folder[], respond: (folder: Folder, request: Request) => unknown, trusted = true) {
  const change = new Signal<string>(), accept = new Signal(), hide = new Signal();
  const picker = {
    onDidChangeValue: change.on, onDidAccept: accept.on, onDidHide: hide.on,
    title: '', prompt: '', value: '', items: [] as Item[], selectedItems: [] as Item[],
    shown: false, disposed: false, busy: false,
    show() { this.shown = true; },
    hide() { hide.listener?.(); },
    dispose() { this.disposed = true; },
  };
  const workspace = { isTrusted: trusted, workspaceFolders: folders };
  const calls: Request[] = [];
  const clients = new Map(folders.map((f) => [f.uri, {
    initializeResult: { capabilities: { experimental: { pestoWorkspaceIndex: true } } },
    sendRequest: async (method: string, request: Request) => {
      assert.equal(method, 'pesto/targets');
      calls.push(request);
      return respond(f, request);
    },
  }]));
  const api = { Uri, workspace, window: { createQuickPick: () => picker, showInformationMessage() {} } };
  const entry = { exports: {} as { pickTarget(manager: unknown): Promise<unknown> } };
  const require = createRequire(__filename);
  load(entry, (id: string) => id === 'vscode' ? api : require(id));
  const result = entry.exports.pickTarget({
    getClientForUri: (uri: Uri) => clients.get(uri),
    statusFor: (f: Folder) => f.status,
  });
  return { picker, workspace, result, calls, change, accept, hide };
}

it('searches indexed folders and nested repositories and offers only source-backed targets in the requested root', async () => {
  const a = folder('Pesto'), b = folder('Bolt');
  const nested = new Uri(path.join(a.uri.fsPath, 'vendor', 'lib')).toString();
  a.status.repositories.push(nested);
  const primary = target(a.status.rootUri, 'run');
  const child = target(nested, 'run', nested);
  const other = target(b.status.rootUri, 'run');
  const h = host([a, b], (f, request) => {
    if (f === b) {
      return page(other);
    }
    return request.repository ? page(child) : page(primary, other, child,
      { ...primary, location: undefined }, { ...primary, label: '//../:run' },
      { ...primary, location: other.location },
      { ...primary, location: { ...primary.location, uri: 'command:bad' } });
  });
  await setImmediate();
  assert.ok(h.picker.shown);
  assert.match(h.picker.title, /Go to Bazel Target/);
  assert.equal(h.calls.length, 3);
  assert.ok(h.calls.every((r) => r.package === '*' && r.limit === 100));
  assert.equal(h.picker.items.length, 3);
  assert.ok(h.picker.items.every((i) => i.label === '//app:run' && i.description?.includes('rust_binary')));
  const nestedRow = h.picker.items.find((i) => i.description?.includes('Pesto/vendor/lib'));
  assert.ok(nestedRow);
  assert.ok(h.picker.items.some((i) => i.description?.includes('Bolt')));
  h.picker.selectedItems = [nestedRow];
  h.accept.listener?.();
  assert.equal(await h.result, child);
  assert.ok(h.picker.disposed);
  assert.equal(h.change.listener, undefined);
});

it('debounces typing, ignores out-of-order results and stops work after dismissal', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const a = folder('Pesto');
  const first = Promise.withResolvers<unknown>();
  const h = host([a], (_, { search }) => search ? page(target(a.status.rootUri, search)) : first.promise);
  h.change.listener?.('r');
  h.change.listener?.('run');
  assert.equal(h.calls.length, 1);
  t.mock.timers.tick(250);
  await setImmediate();
  assert.deepEqual(h.calls.map((r) => r.search), ['', 'run']);
  first.resolve(page(target(a.status.rootUri, 'old')));
  await setImmediate();
  assert.deepEqual(h.picker.items.map((row) => row.label), ['//app:run']);
  assert.equal(h.picker.busy, false);
  h.picker.selectedItems = h.picker.items;
  h.change.listener?.('other');
  h.accept.listener?.();
  h.picker.hide();
  t.mock.timers.tick(250);
  assert.equal(await h.result, undefined);
  assert.equal(h.calls.length, 2);
  assert.ok(h.picker.disposed);
  assert.equal(h.accept.listener, undefined);
  assert.equal(h.hide.listener, undefined);
});

it('shows partial and truncated results from healthy roots even when another request fails', async () => {
  const a = folder('A'), b = folder('B');
  const h = host([a, b], (f) => {
    if (f === b) {
      throw new Error('unavailable');
    }
    return { ...page(target(a.status.rootUri, 'one')), partial: true, total: 130 };
  });
  await setImmediate();
  assert.equal(h.picker.items.length, 1);
  assert.match(h.picker.prompt, /partial/i);
  assert.match(h.picker.prompt, /refine/i);
  assert.equal(h.picker.busy, false);
  h.picker.hide();
  await h.result;
});

it('handles empty, disabled, stale and untrusted indexes without exposing stale definitions', async () => {
  const a = folder('A'), b = folder('B');
  b.status.index = 'disabled';
  const empty = host([a, b], () => page());
  await setImmediate();
  assert.equal(empty.calls.length, 1);
  assert.match(empty.picker.prompt, /no .*targets/i);
  empty.picker.hide();
  await empty.result;
  const h = host([a], () => page(target(a.status.rootUri, 'stale')));
  a.status.revision++;
  await setImmediate();
  assert.equal(h.picker.items.length, 0);
  h.picker.hide();
  await h.result;
  const untrusted = host([a], () => page(), false);
  assert.equal(await untrusted.result, undefined);
  assert.equal(untrusted.calls.length, 0);
});

it('bounds broad results and rechecks the index revision when accepting a selection', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const a = folder('A');
  const h = host([a, folder('B'), folder('C')], (f) =>
    page(...Array.from({ length: 100 }, (_, i) => target(f.status.rootUri, 'run_' + i))));
  await setImmediate();
  assert.equal(h.picker.items.length, 200);
  assert.match(h.picker.prompt, /refine/i);
  const old = h.picker.items.find((row) => row.description?.includes('A'));
  assert.ok(old);
  h.picker.selectedItems = [old];
  a.status.revision++;
  h.accept.listener?.();
  assert.equal(h.picker.items.length, 0);
  h.picker.hide();
  assert.equal(await h.result, undefined);
});

it('does not publish late pages after the picker closes', async () => {
  const a = folder('A');
  const response = Promise.withResolvers<unknown>();
  const h = host([a], () => response.promise);
  h.picker.hide();
  assert.equal(await h.result, undefined);
  response.resolve(page(target(a.status.rootUri, 'late')));
  await setImmediate();
  assert.equal(h.picker.items.length, 0);
});

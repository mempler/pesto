// This module runs in the VS Code extension host spawned by installed.mjs.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const { once } = require('node:events');
const path = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const vscode = require('vscode');

async function until(predicate, goal) {
  for (let attempt = 0; attempt < 150; attempt++) {
    if (await predicate()) {
      return;
    }
    await delay(100);
  }
  throw new Error('Timed out waiting for ' + goal);
}

async function attach(folder) {
  // For an empty session the Bazel protobuf request and reply are identical
  // (sequence number + empty start_debugging, set_breakpoints or continue).
  let started = false;
  const server = net.createServer((socket) => {
    let pending = Buffer.alloc(0);
    socket.on('data', (data) => {
      pending = Buffer.concat([pending, data]);
      while (pending.length && pending.length > pending[0]) {
        const frame = pending.subarray(0, pending[0] + 1);
        pending = pending.subarray(frame.length);
        // No source breakpoints are set. All frames fit a single-byte length
        // and sequence number. Field 105 (StartDebugging) encodes as ca 06.
        assert.equal(frame[0], 5);
        assert.equal(frame[1], 8);
        assert.ok([0xca, 0xaa, 0xb2].includes(frame[3]));
        assert.equal(frame[4], 6);
        assert.equal(frame[5], 0);
        started ||= frame[3] === 0xca;
        socket.write(frame);
      }
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  try {
    assert.ok(await vscode.debug.startDebugging(folder, {
      type: 'starlark', request: 'attach', name: 'Pesto VSIX test',
      host: '127.0.0.1', port: server.address().port, connectTimeoutMs: 5000,
      pathMappings: [{ localRoot: '${workspaceFolder}', remoteRoot: folder.uri.fsPath }],
    }));
    await until(() => started && vscode.debug.activeDebugSession?.type === 'starlark', 'Bazel attach');
    const session = vscode.debug.activeDebugSession;
    assert.deepEqual((await session.customRequest('threads')).threads, []);
    await vscode.debug.stopDebugging(session);
    await until(() => !vscode.debug.activeDebugSession, 'debugger shutdown');
  } finally {
    server.close();
  }
}

async function checkTasks(root, mode) {
  const folders = vscode.workspace.workspaceFolders;
  assert.equal(folders.length, mode === 'overlap' ? 4 : mode === 'multi' ? 2 : 1);
  const roots = mode === 'overlap' ? [folders[0].uri.fsPath, folders[2].uri.fsPath] : mode === 'multi'
    ? [path.resolve(folders[0].uri.fsPath, '../..'), folders[1].uri.fsPath]
    : [path.dirname(folders[0].uri.fsPath)];
  const receipt = path.join(root, 'task.json');
  for (const cwd of roots) {
    const doc = await vscode.workspace.openTextDocument(path.join(cwd, 'pkg/BUILD.bazel'));
    await vscode.window.showTextDocument(doc);
    let builds;
    await until(async () => {
      const lenses = await vscode.commands.executeCommand('vscode.executeCodeLensProvider', doc.uri, 5);
      builds = lenses.filter(lens => lens.command?.command === 'pesto.bazelBuild');
      return builds.length;
    }, 'Build lens from ' + doc.fileName);
    assert.equal(builds.length, 1, 'Only the owning language server should provide lenses');
    const { command, arguments: args } = builds[0].command;
    // An editor change between rendering and invoking a lens must not redirect it.
    const other = roots.find(item => item !== cwd);
    if (other) {
      await vscode.window.showTextDocument(await vscode.workspace.openTextDocument(
        path.join(other, 'pkg/BUILD.bazel')));
    }
    const input = vscode.Uri.file(path.join(cwd, 'pkg/input.txt'));
    const rules = await vscode.commands.executeCommand('pesto.gotoBazelRules', input.toString());
    assert.equal(rules.length, 1);
    assert.equal(path.relative(vscode.Uri.parse(rules[0].uri).fsPath, doc.fileName), '');
    await vscode.commands.executeCommand(command, ...args);
    await until(() => fs.existsSync(receipt), 'mock Bazel task');
    const task = JSON.parse(fs.readFileSync(receipt, 'utf8'));
    fs.unlinkSync(receipt);
    assert.equal(path.relative(cwd, task.cwd), '');
    const child = mode === 'subfolder' || (mode === 'overlap' && cwd === roots[0]);
    assert.deepEqual(task.args, ['build', ...(child ? ['--define=scope=child'] : []), '//pkg:shared']);
  }
}

exports.run = async function () {
  const root = process.env.PESTO_TEST_ROOT;
  const mode = process.env.PESTO_TEST_MODE;
  const ext = vscode.extensions.getExtension('mempler.pesto');
  assert.ok(ext);
  if (mode === 'multi' || mode === 'subfolder' || mode === 'overlap') {
    assert.ok(vscode.workspace.isTrusted);
    await ext.activate();
    await checkTasks(root, mode);
  } else {
    await checkSession(root, mode, ext);
  }
  fs.writeFileSync(path.join(root, mode + '.json'),
    JSON.stringify({ version: vscode.version, mode, extension: ext.extensionPath }));
};

async function checkSession(root, mode, ext) {
  const folder = vscode.workspace.workspaceFolders[0];
  assert.equal(path.relative(folder.uri.fsPath, path.join(root, mode)), '');
  assert.equal(vscode.workspace.isTrusted, mode !== 'restricted');
  if (vscode.workspace.isTrusted) {
    // No Bazel marker or open Starlark file is needed to start the debugger.
    await attach(folder);
    assert.ok(ext.isActive, 'Starting the debugger should activate Pesto');
  }
  const doc = await vscode.workspace.openTextDocument(path.join(folder.uri.fsPath, 'sample.bzl'));
  await vscode.window.showTextDocument(doc);
  assert.equal(doc.languageId, 'starlark');
  await ext.activate();
  const hover = async () => {
    const results = await vscode.commands.executeCommand('vscode.executeHoverProvider',
      doc.uri, new vscode.Position(1, 13));
    return results.some((hover) => hover.contents.some((entry) =>
      (typeof entry === 'string' ? entry : entry.value).includes('value')));
  };
  if (vscode.workspace.isTrusted) {
    await until(hover, 'language server hover');
  } else {
    assert.equal(await hover(), false, 'Restricted mode must leave language analysis inactive');
  }
}

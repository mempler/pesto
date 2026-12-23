import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { it } from 'node:test';

const root = path.resolve(__dirname, '../..');
const { contributes } = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'));
const commands = new Set(contributes.commands.map((item: { command: string }) => item.command));

it('keeps target navigation distinct from filtering and avoids flooding editor context menus', () => {
  const menus = contributes.menus;
  const title = menus['view/title'];
  for (const id of ['pesto.goToTarget', 'pesto.searchTargets', 'pesto.clearTargetFilter', 'pesto.refreshTargets']) {
    assert.ok(commands.has(id), id);
    assert.ok(title.some((item: { command: string }) => item.command === id));
  }
  const clear = title.find((item: { command: string }) => item.command === 'pesto.clearTargetFilter');
  assert.match(clear.when, /pesto\.targetsFiltered/);
  assert.equal(menus['editor/context'].length, 1);
  const menu = menus['editor/context'][0];
  assert.match(menu.when, /isWorkspaceTrusted/);
  assert.ok(contributes.submenus.some((entry: { id: string }) => entry.id === menu.submenu));
  assert.ok(menus[menu.submenu].some((item: { command: string }) => item.command === 'pesto.showInferredType'));
  for (const entries of Object.values(menus) as { command?: string }[][]) {
    for (const { command } of entries) {
      if (command) {
        assert.ok(commands.has(command), command);
      }
    }
  }
});

it('keeps configuration keys unique and existing defaults discoverable by task', () => {
  const groups = contributes.configuration;
  assert.ok(Array.isArray(groups));
  const keys = groups.flatMap(group => Object.keys(group.properties));
  assert.equal(keys.length, new Set(keys).size);
  assert.ok(groups.every(group => group.title && group.order));
  const config = Object.assign({}, ...groups.map(group => group.properties));
  assert.equal(config['pesto.localOnly'].default, false);
  assert.equal(config['pesto.workspaceIndexing.enable'].default, true);
  assert.equal(config['pesto.analysisDebounceInterval'].default, 250);
  assert.equal(config['pesto.serverPath'].scope, 'machine-overridable');
});

it('ships the getting started walkthrough with working step links and example files', () => {
  const [guide] = contributes.walkthroughs;
  assert.ok(guide.steps.length >= 3);
  assert.ok(commands.has('pesto.getStarted'));
  for (const step of guide.steps) {
    const file = path.join(root, step.media.markdown);
    assert.ok(fs.readFileSync(file, 'utf8').trim());
    assert.match(step.description, /\n\[.+\]\(command:/, 'Put each button on its own line');
    for (const [, id] of step.description.matchAll(/\(command:(pesto\.[\w.]+)\)/g)) {
      assert.ok(commands.has(id) || id === 'pesto.bazelTargets.focus', id);
    }
  }
});

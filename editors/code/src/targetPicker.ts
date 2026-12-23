import * as path from 'node:path';
import * as vscode from 'vscode';
import type { PestoClientManager } from './client.js';
import {
  indexClient, IndexedTarget, packageFolder, requestPage, targetInRoot, targetWorkspaces,
} from './workspaceIndex.js';

const MAX_RESULTS = 200;

interface Choice extends vscode.QuickPickItem {
  target: IndexedTarget;
  current(): boolean;
}

function navigable(target: IndexedTarget, repository: string, root: string): boolean {
  try {
    if (!target.location || target.repository !== repository || !targetInRoot(target, root)) {
      return false;
    }
    const source = vscode.Uri.parse(target.location.uri, true);
    const { start, end } = target.location.range;
    return source.scheme === 'file' &&
      path.dirname(source.fsPath) === path.join(root, target.package) &&
      [start.line, start.character, end.line, end.character].every((n) => Number.isInteger(n) && n >= 0);
  } catch {
    return false;
  }
}

export async function pickTarget(manager: PestoClientManager): Promise<IndexedTarget | undefined> {
  if (!vscode.workspace.isTrusted) {
    await vscode.window.showInformationMessage('Trust this workspace to search Bazel targets.');
    return;
  }
  const picker = vscode.window.createQuickPick<Choice>();
  picker.title = 'Go to Bazel Target';
  picker.placeholder = 'Search by label or rule kind, e.g. //app:server or rust_binary';
  picker.matchOnDescription = true;
  let generation = 0;
  let timer: NodeJS.Timeout | undefined;

  async function search(query: string, version: number) {
    const choices: Choice[] = [];
    const seen = new Set<string>();
    const pending: Promise<void>[] = [];
    let partial = false;
    let failed = false;
    let limited = false;
    for (const { folder, client, status, repositories } of targetWorkspaces(manager)) {
      if (!client || !status || status.index === 'disabled') {
        partial = true;
        continue;
      }
      partial ||= status.index !== 'ready';
      for (const repository of repositories) {
        const load = async () => {
          const base = vscode.Uri.parse(status.rootUri, true);
          const root = repository ? vscode.Uri.parse(repository, true) : base;
          const relative = path.relative(base.fsPath, root.fsPath);
          if (root.scheme !== 'file' || path.isAbsolute(relative) ||
              relative === '..' || relative.startsWith('..' + path.sep)) {
            return;
          }
          const page = await requestPage(client, { repository, package: '*', search: query });
          if (version !== generation) {
            return;
          }
          const current = () => {
            const latest = manager.statusFor(folder);
            return indexClient(manager, folder.uri) === client &&
              latest?.rootUri === status.rootUri && latest.index !== 'disabled' &&
              latest.revision <= page.revision && latest.repositories.includes(repository);
          };
          if (!current()) {
            partial = true;
            return;
          }
          partial ||= page.partial;
          limited ||= page.total > page.targets.length;
          for (const target of page.targets) {
            if (!target.location || !navigable(target, repository, root.fsPath)) {
              continue;
            }
            const key = JSON.stringify([target.location.uri, target.name, target.location.range.start]);
            if (seen.has(key)) {
              continue;
            }
            seen.add(key);
            if (choices.length === MAX_RESULTS) {
              limited = true;
              break;
            }
            const origin = relative ? folder.name + '/' + relative.split(path.sep).join('/') :
              packageFolder(manager, folder, root, target.package).name;
            choices.push({
              target, current, label: target.label, alwaysShow: true,
              description: [target.ruleKind, origin].filter(Boolean).join(' · '),
            });
          }
          // Keep the first workspace usable even if another server is slow.
          picker.items = choices.slice();
        };
        pending.push(load().catch(() => { failed = true; }));
      }
    }
    await Promise.all(pending);
    if (version !== generation) {
      return;
    }
    picker.busy = false;
    if (!pending.length) {
      picker.prompt = 'Open a workspace with Pesto indexing enabled to search targets.';
      return;
    }
    picker.prompt = [
      !choices.length && 'No matching targets with definitions.',
      (partial || failed) && 'Partial results.',
      failed && 'Some indexes could not be searched.',
      limited && 'Refine your search to see more targets.',
    ].filter(Boolean).join(' ') || undefined;
  }

  return new Promise((resolve) => {
    function finish(target?: IndexedTarget) {
      generation++;
      clearTimeout(timer);
      for (const subscription of subscriptions) {
        subscription.dispose();
      }
      picker.dispose();
      resolve(target);
    }

    function update(value: string) {
      const version = ++generation;
      clearTimeout(timer);
      picker.items = [];
      picker.prompt = undefined;
      picker.busy = true;
      timer = setTimeout(() => void search(value.trim(), version), 120);
    }

    const subscriptions = [
      picker.onDidChangeValue(update),
      picker.onDidAccept(() => {
        const item = picker.selectedItems[0];
        if (item && picker.items.includes(item)) {
          if (item.current()) {
            finish(item.target);
          } else {
            update(picker.value);
          }
        }
      }),
      picker.onDidHide(() => finish()),
    ];
    picker.busy = true;
    picker.show();
    void search('', generation);
  });
}

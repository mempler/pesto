import * as vscode from 'vscode';
import type { PestoClientManager } from './client.js';
import { findBazelWorkspaceFolders, readPestoConfig, workspaceFolderForUri } from './util.js';

interface Action extends vscode.QuickPickItem {
  command?: string;
  args?: unknown[];
}

function group(label: string): Action {
  return { kind: vscode.QuickPickItemKind.Separator, label };
}

function action(icon: string, label: string, command: string, description?: string, ...args: unknown[]): Action {
  return { iconPath: new vscode.ThemeIcon(icon), label, command, description, args };
}

// Capture the resource before either the folder lookup or picker gives the
// user a chance to switch editors. Global navigation searches all roots.
export async function showWorkspaceActions(manager: PestoClientManager): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    return;
  }
  const uri = vscode.window.activeTextEditor?.document.uri;
  const active = uri && workspaceFolderForUri(uri);
  const folders = await findBazelWorkspaceFolders();
  const folder = folders.find(item => item.uri.toString() === active?.uri.toString())
    ?? (folders.length === 1 ? folders[0] : undefined);
  const status = folder && manager.statusFor(folder);
  const local = folder && readPestoConfig(folder).server.localOnly;
  const items: Action[] = [];

  if (folders.length) {
    items.push(group('Targets'));
    if (folders.every(item => manager.statusFor(item)?.index === 'disabled')) {
      items.push(action('settings-gear', 'Configure Workspace Indexing', 'pesto.openIndexSettings',
        'Enable target search and browsing'));
    } else {
      items.push(
        action('search', 'Go to Bazel Target…', 'pesto.goToTarget', 'Open a definition'),
        action('list-tree', 'Browse Bazel Targets', 'pesto.bazelTargets.focus', 'Explorer'),
      );
    }
    const resource = folder && (active?.uri.toString() === folder.uri.toString() ? uri : folder.uri);
    items.push(group(folder?.name ?? 'Workspace'));
    if (!local && (status?.bazel === 'failed' || status?.bazel === 'partial')) {
      items.push(action('debug-restart', 'Retry Bazel', 'pesto.retryWorkspace', status.message, folder));
    }
    if (resource && resource === uri) {
      items.push(action('copy', 'Copy Bazel Label', 'pesto.copyLabel', undefined, resource));
    }
    items.push(action('checklist', folder ? 'Run Pesto Check' : 'Run Pesto Check in Folder…',
      'pesto.runCheck', local ? 'Local files only' : undefined, resource));
  } else {
    items.push(action('folder-opened', 'Open a Bazel Folder…', 'workbench.action.files.openFolder',
      'Choose a folder with MODULE.bazel or WORKSPACE'));
  }
  items.push(
    group('Language server'),
    action('output', 'Show Output', 'pesto.showOutputChannel'),
    action('refresh', 'Restart Language Server', 'pesto.restartServer',
      folders.length > 1 ? 'All folders' : undefined),
    group('Setup'),
    action('settings-gear', 'Open Pesto Settings', 'pesto.openSettings'),
    action('book', 'Get Started with Pesto', 'pesto.getStarted'),
  );
  const picked = await vscode.window.showQuickPick(items, {
    title: ['Pesto', folder?.name, local && 'Local only'].filter(Boolean).join(' · '),
    placeHolder: 'Choose a workspace action',
    matchOnDescription: true,
  });
  if (!picked?.command || !vscode.workspace.isTrusted) {
    return;
  }
  if (picked.command === 'pesto.runCheck' && !folder) {
    const selection = await vscode.window.showQuickPick(
      folders.map(item => ({ label: item.name, description: item.uri.fsPath, folder: item })),
      { title: 'Run Pesto Check', placeHolder: 'Choose a Bazel workspace' },
    );
    if (selection) {
      await vscode.commands.executeCommand(picked.command, selection.folder.uri);
    }
    return;
  }
  await vscode.commands.executeCommand(picked.command, ...(picked.args ?? []));
}

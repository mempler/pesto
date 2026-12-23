import * as path from 'node:path';
import * as vscode from 'vscode';
import type { LanguageClient } from 'vscode-languageclient/node';
import type { PestoClientManager } from './client.js';

export interface WorkspaceStatus {
  rootUri: string;
  bazel: 'waiting' | 'ready' | 'partial' | 'failed';
  message: string;
  index: 'loading' | 'ready' | 'partial' | 'disabled';
  revision: number;
  repositories: string[];
}

export interface Location {
  uri: string;
  range: {
    start: { line: number; character: number };
    end: { line: number; character: number };
  };
}

export interface IndexedTarget {
  repository: string;
  rootUri: string;
  package: string;
  name: string;
  label: string;
  ruleKind?: string;
  location?: Location;
  confirmed: boolean;
}

export interface TypeExplanation {
  inferredType: string;
  evidence: string[];
  declaration?: Location;
  unknownReason?: string;
}

export interface LabelResolution {
  label?: string;
  message: string;
  repositoryUri?: string;
  location?: Location;
}

export interface TargetsRequest {
  repository: string;
  package?: string;
  search?: string;
  offset?: number;
}

export interface TargetsPage {
  packages: string[];
  targets: IndexedTarget[];
  total: number;
  revision: number;
  partial: boolean;
}

export function supportsWorkspaceIndex(client: LanguageClient): boolean {
  return client.initializeResult?.capabilities.experimental?.pestoWorkspaceIndex === true;
}

export function indexClient(manager: PestoClientManager, uri: vscode.Uri): LanguageClient | undefined {
  if (!vscode.workspace.isTrusted || uri.scheme !== 'file') {
    return undefined;
  }
  const client = manager.getClientForUri(uri);
  return client && supportsWorkspaceIndex(client) ? client : undefined;
}

// A repository may appear as a standalone workspace, through one or more
// open package folders, and as a nested repository in another server's index.
// Query its canonical root once, preferring a complete, direct index.
export function targetWorkspaces(manager: PestoClientManager) {
  const entries = manager.bazelFolders.map(folder => ({
    folder,
    client: indexClient(manager, folder.uri),
    status: manager.statusFor(folder),
    repositories: [] as string[],
  }));
  const owners = new Map<string, { entry: typeof entries[number]; repository: string; rank: number }>();
  for (const entry of entries) {
    const { client, folder, status } = entry;
    if (!client || !status || status.index === 'disabled') {
      continue;
    }
    for (const repository of status.repositories) {
      // Both fields come from the server's canonical URL conversion. Group
      // them before loading any pages so response order cannot pick a winner.
      const root = repository || status.rootUri;
      const key = process.platform === 'win32' ? root.toLowerCase() : root;
      const direct = repository ? 0 : root === folder.uri.toString() ? 2 : 1;
      const rank = (status.index === 'ready' ? 3 : 0) + direct;
      const current = owners.get(key);
      if (!current || rank > current.rank) {
        owners.set(key, { entry, repository, rank });
      }
    }
  }
  for (const { entry, repository } of owners.values()) {
    entry.repositories.push(repository);
  }
  // Keep failed, pending and disabled folders visible so they can be repaired.
  return entries.filter(({ client, status, repositories }) =>
    !client || !status?.repositories.length || status.index === 'disabled' || repositories.length > 0);
}

// Keep the index request on its original server, but use the most specific
// open folder for actions on this package (and its per-folder settings).
export function packageFolder(
  manager: PestoClientManager, source: vscode.WorkspaceFolder, root: vscode.Uri, pkg: string,
): vscode.WorkspaceFolder {
  const owner = vscode.workspace.getWorkspaceFolder(vscode.Uri.file(path.join(root.fsPath, pkg)));
  const uri = owner && owner !== source && manager.statusFor(owner)?.rootUri;
  if (owner && uri && !path.relative(vscode.Uri.parse(uri).fsPath, root.fsPath)) {
    return owner;
  }
  return source;
}

export function cursorParams(editor: vscode.TextEditor) {
  const { line, character } = editor.selection.active;
  return { textDocument: { uri: editor.document.uri.toString() }, position: { line, character } };
}

export function requestPage(client: LanguageClient, params: TargetsRequest): Promise<TargetsPage> {
  return client.sendRequest<TargetsPage>('pesto/targets', { ...params, limit: 100 });
}

export function isTestRule(kind?: string): boolean {
  return kind === 'test_suite' || Boolean(kind?.endsWith('_test'));
}

export function isBinaryRule(kind?: string): boolean {
  return Boolean(kind?.endsWith('_binary'));
}

// A discovered target must be one absolute label, never a flag, target
// pattern, relative path or command. User-entered patterns are independent.
export function validPackage(pkg: string): boolean {
  return pkg === '' || validLabelPath(pkg);
}

function validLabelPath(value: string): boolean {
  return !/[:*\\\s\x00-\x1f]/.test(value) &&
    value.split('/').every((part) => part && part !== '.' && part !== '..' && part !== '...');
}

export function validTargetLabel(label: string): boolean {
  const [pkg, name, ...extra] = label.split(':');
  return !!pkg?.startsWith('//') && validPackage(pkg.slice(2)) && !!name &&
    validLabelPath(name) && extra.length === 0;
}

export function targetInRoot(target: IndexedTarget, root: string): boolean {
  const uri = vscode.Uri.parse(target.rootUri);
  return uri.scheme === 'file' && uri.fsPath === root && validTargetLabel(target.label) &&
    target.label === '//' + target.package + ':' + target.name;
}

import * as path from 'node:path';
import * as vscode from 'vscode';
import type { PestoClientManager } from './client.js';
import { errorMessage } from './util.js';
import {
  indexClient, IndexedTarget, isBinaryRule, isTestRule, requestPage,
  targetInRoot, TargetsRequest, validPackage,
} from './workspaceIndex.js';

class WorkspaceItem extends vscode.TreeItem {
  constructor(readonly workspaceFolder: vscode.WorkspaceFolder, readonly repository?: string) {
    super(repository ? vscode.Uri.parse(repository).fsPath : workspaceFolder.name,
      vscode.TreeItemCollapsibleState.Collapsed);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'workspace', repository]);
    this.contextValue = 'bazelWorkspace';
    this.iconPath = new vscode.ThemeIcon('root-folder');
    this.tooltip = repository ? vscode.Uri.parse(repository).fsPath : workspaceFolder.uri.fsPath;
  }
}

export class BazelPackageItem extends vscode.TreeItem {
  readonly packageLabel: string;

  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly bazelRoot: vscode.Uri,
    readonly repository: string,
    readonly packagePath: string,
  ) {
    const label = '//' + packagePath;
    super(label, vscode.TreeItemCollapsibleState.Collapsed);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'package', bazelRoot.toString(), label]);
    this.packageLabel = label;
    this.contextValue = 'bazelPackage';
    this.iconPath = new vscode.ThemeIcon('package');
    this.tooltip = path.join(bazelRoot.fsPath, packagePath);
  }
}

export class BazelTargetItem extends vscode.TreeItem {
  readonly targetLabel: string;

  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly bazelRoot: vscode.Uri,
    readonly target: IndexedTarget,
    search: boolean,
  ) {
    super(search ? target.label : target.name, vscode.TreeItemCollapsibleState.None);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'target', bazelRoot.toString(), target.label]);
    this.targetLabel = target.label;
    this.description = target.ruleKind;
    this.tooltip = target.label + (target.confirmed ? ' (Bazel)' : ' (source only)');
    const test = isTestRule(target.ruleKind);
    const binary = isBinaryRule(target.ruleKind);
    this.contextValue = test ? 'bazelTestTarget' : binary ? 'bazelBinaryTarget' : 'bazelTarget';
    this.iconPath = new vscode.ThemeIcon(test ? 'beaker' : binary ? 'play' : 'symbol-method');
    if (target.location) {
      this.command = {
        title: 'Open Target Definition', command: 'pesto.openTargetDefinition', arguments: [this],
      };
    }
  }
}

class MoreItem extends vscode.TreeItem {
  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly request: TargetsRequest,
    readonly revision: number,
    remaining: number,
  ) {
    super('More… (' + remaining + ' remaining)', vscode.TreeItemCollapsibleState.Collapsed);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'more', request]);
  }
}

export class BazelTargetsProvider implements vscode.TreeDataProvider<vscode.TreeItem>, vscode.Disposable {
  private readonly emitter = new vscode.EventEmitter<vscode.TreeItem | undefined | void>();
  readonly onDidChangeTreeData = this.emitter.event;
  private generation = 0;
  private timer?: NodeJS.Timeout;
  private search = '';

  constructor(private readonly manager: PestoClientManager) {}

  // Invalidate pending pages now, but let a burst of editor or watcher
  // updates settle before VS Code re-requests the expanded nodes.
  scheduleRefresh(): void {
    this.generation++;
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.refresh(), 150);
  }

  refresh(): void {
    clearTimeout(this.timer);
    this.generation++;
    this.emitter.fire();
  }

  async searchTargets(): Promise<void> {
    const value = await vscode.window.showInputBox({
      prompt: 'Search Bazel targets. Leave empty to show all packages.',
      value: this.search,
    });
    if (value !== undefined) {
      this.search = value.trim();
      this.refresh();
      await vscode.commands.executeCommand('pesto.bazelTargets.focus');
    }
  }

  getTreeItem(element: vscode.TreeItem): vscode.TreeItem {
    return element;
  }

  async getChildren(element?: vscode.TreeItem): Promise<vscode.TreeItem[]> {
    if (!vscode.workspace.isTrusted) {
      return [];
    }
    const folders = (vscode.workspace.workspaceFolders ?? []).filter((folder) => folder.uri.scheme === 'file');
    if (!element && folders.length > 1) {
      return folders.map((folder) => new WorkspaceItem(folder));
    }
    if (element && !(element instanceof WorkspaceItem || element instanceof BazelPackageItem ||
        element instanceof MoreItem)) {
      return [];
    }
    const folder = element?.workspaceFolder ?? folders[0];
    if (!folder) {
      return [];
    }
    const client = indexClient(this.manager, folder.uri);
    if (!client) {
      return [new vscode.TreeItem('Targets require a running Pesto server with workspace index support')];
    }
    const status = this.manager.statusFor(folder);
    if (!status || status.index === 'disabled') {
      return [new vscode.TreeItem(status ? 'Workspace indexing is disabled' : 'Loading workspace…')];
    }
    let request: TargetsRequest;
    if (element instanceof MoreItem) {
      request = element.request;
    } else if (element instanceof BazelPackageItem) {
      request = { repository: element.repository, package: element.packagePath };
    } else {
      if (element?.repository === undefined && status.repositories.length > 1) {
        return status.repositories.map((repo) => new WorkspaceItem(folder, repo));
      }
      const repository = element?.repository ?? '';
      request = this.search ? { repository, package: '*', search: this.search } : { repository };
    }
    const generation = this.generation;
    try {
      const page = await requestPage(client, request);
      if (generation !== this.generation || page.revision < status.revision ||
          (element instanceof MoreItem && page.revision !== element.revision)) {
        return [];
      }
      const root = vscode.Uri.parse(request.repository || status.rootUri);
      const items: vscode.TreeItem[] = request.package === undefined
        ? page.packages.filter(validPackage).map((pkg) =>
          new BazelPackageItem(folder, root, request.repository, pkg))
        : page.targets.filter((target) => target.repository === request.repository &&
          (request.package === '*' || target.package === request.package) &&
          targetInRoot(target, root.fsPath)).map((target) =>
          new BazelTargetItem(folder, root, target, Boolean(this.search)));
      const count = request.package === undefined ? page.packages.length : page.targets.length;
      const offset = (request.offset ?? 0) + count;
      if (count && offset < page.total) {
        items.push(new MoreItem(folder, { ...request, offset }, page.revision, page.total - offset));
      }
      if (!items.length) {
        const message = this.search ? 'No matches for “' + this.search + '”' : 'No targets found';
        items.push(new vscode.TreeItem(message + (page.partial ? ' (partial index)' : '')));
      }
      return items;
    } catch (error) {
      return generation === this.generation ? [new vscode.TreeItem(errorMessage(error))] : [];
    }
  }

  dispose(): void {
    clearTimeout(this.timer);
    this.generation++;
    this.emitter.dispose();
  }
}

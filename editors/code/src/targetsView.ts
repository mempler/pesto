import * as path from 'node:path';
import * as vscode from 'vscode';
import type { PestoClientManager } from './client.js';
import { errorMessage, readPestoConfig } from './util.js';
import {
  IndexedTarget, isBinaryRule, isTestRule, packageFolder, requestPage,
  targetInRoot, TargetsRequest, targetWorkspaces, validPackage, WorkspaceStatus,
} from './workspaceIndex.js';

class WorkspaceItem extends vscode.TreeItem {
  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    status?: WorkspaceStatus,
    readonly repository?: string,
  ) {
    const base = status ? vscode.Uri.parse(status.rootUri).fsPath : workspaceFolder.uri.fsPath;
    const root = repository ? vscode.Uri.parse(repository).fsPath : base;
    const label = repository ? path.relative(base, root).split(path.sep).join('/') : workspaceFolder.name;
    super(label, vscode.TreeItemCollapsibleState.Collapsed);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'workspace', repository]);
    this.contextValue = 'bazelWorkspace';
    this.iconPath = new vscode.ThemeIcon(repository ? 'repo' : 'root-folder');
    this.description = repository === '' ? 'Main repository' : repository ? 'Nested repository' :
      !status ? undefined : {
        disabled: 'Indexing off', loading: 'Indexing…', partial: 'Partial index', ready: undefined,
      }[status.index];
    this.tooltip = root;
  }
}

// Keep guidance in the affected branch. Errors in a second workspace
// should never replace usable targets in the first one.
function hint(label: string, icon: string, command?: vscode.Command, tooltip?: string): vscode.TreeItem {
  const item = new vscode.TreeItem(label);
  item.iconPath = new vscode.ThemeIcon(icon);
  item.command = command;
  item.description = command?.title;
  item.tooltip = tooltip ?? command?.title ?? label;
  return item;
}

export class BazelPackageItem extends vscode.TreeItem {
  readonly packageLabel: string;

  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly bazelRoot: vscode.Uri,
    readonly repository: string,
    readonly packagePath: string,
    readonly indexFolder: vscode.WorkspaceFolder,
  ) {
    const label = '//' + packagePath;
    super(label, vscode.TreeItemCollapsibleState.Collapsed);
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'package', bazelRoot.toString(), label]);
    this.packageLabel = label;
    this.contextValue = 'bazelPackage';
    this.iconPath = new vscode.ThemeIcon('package');
    if (!packagePath) {
      this.description = 'Root package';
    }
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
    this.description = [target.ruleKind, !target.location && 'No definition'].filter(Boolean).join(' · ');
    this.tooltip = [
      target.label,
      target.confirmed ? 'Confirmed by Bazel' : 'Found in source',
      target.location ? 'Open definition' : 'No source location available',
    ].join('\n');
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
    this.iconPath = new vscode.ThemeIcon('ellipsis');
    this.id = JSON.stringify([workspaceFolder.uri.toString(), 'more', request]);
  }
}

export class BazelTargetsProvider implements vscode.TreeDataProvider<vscode.TreeItem>, vscode.Disposable {
  private readonly emitter = new vscode.EventEmitter<vscode.TreeItem | undefined | void>();
  readonly onDidChangeTreeData = this.emitter.event;
  private generation = 0;
  private timer?: NodeJS.Timeout;
  private search = '';

  constructor(
    private readonly manager: PestoClientManager,
    private readonly onFilterChanged?: (value: string) => void,
  ) {}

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
      title: 'Filter Bazel Targets',
      placeHolder: 'Label or rule kind, such as //app or rust_test',
      prompt: 'Filter the Explorer tree. Leave empty to show all packages.',
      value: this.search,
    });
    if (value !== undefined) {
      await this.setFilter(value.trim());
      await vscode.commands.executeCommand('pesto.bazelTargets.focus');
    }
  }

  clearFilter(): Promise<void> {
    return this.setFilter('');
  }

  private async setFilter(value: string): Promise<void> {
    this.search = value;
    this.onFilterChanged?.(value);
    this.refresh();
    await vscode.commands.executeCommand('setContext', 'pesto.targetsFiltered', Boolean(value));
  }

  getTreeItem(element: vscode.TreeItem): vscode.TreeItem {
    return element;
  }

  async getChildren(element?: vscode.TreeItem): Promise<vscode.TreeItem[]> {
    if (!vscode.workspace.isTrusted) {
      return [];
    }
    const workspaces = targetWorkspaces(this.manager);
    if (!element && workspaces.length > 1) {
      return workspaces.map(({ folder, status }) => new WorkspaceItem(folder, status));
    }
    if (element && !(element instanceof WorkspaceItem || element instanceof BazelPackageItem ||
        element instanceof MoreItem)) {
      return [];
    }
    const source = element instanceof BazelPackageItem ? element.indexFolder : element?.workspaceFolder;
    const workspace = source ? workspaces.find(({ folder }) => folder.uri.toString() === source.uri.toString()) :
      workspaces[0];
    if (!workspace) {
      return [];
    }
    const { folder, client, status, repositories } = workspace;
    if (!client) {
      return [hint('Target index unavailable', 'warning',
        { title: 'Show Output', command: 'pesto.showOutputChannel' },
        'Check the Pesto server connection and workspace index support.')];
    }
    if (!status) {
      return [hint('Loading workspace…', 'loading~spin')];
    }
    if (status.index === 'disabled') {
      return [hint('Indexing is off', 'settings-gear',
        { title: 'Open Settings', command: 'pesto.openIndexSettings' })];
    }
    let request: TargetsRequest;
    if (element instanceof MoreItem) {
      request = element.request;
    } else if (element instanceof BazelPackageItem) {
      request = { repository: element.repository, package: element.packagePath };
    } else {
      if (element?.repository === undefined && (repositories.length > 1 || Boolean(repositories[0]))) {
        return repositories.map((repo) => new WorkspaceItem(folder, status, repo));
      }
      const repository = element?.repository ?? '';
      request = this.search ? { repository, package: '*', search: this.search } : { repository };
    }
    if (repositories.length && !repositories.includes(request.repository)) {
      return [];
    }
    const generation = this.generation;
    try {
      const page = await requestPage(client, request);
      if (generation !== this.generation || page.revision < status.revision ||
          (element instanceof MoreItem && page.revision !== element.revision)) {
        return [];
      }
      const root = vscode.Uri.parse(request.repository || status.rootUri);
      const owner = (pkg: string) => packageFolder(this.manager, folder, root, pkg);
      const items: vscode.TreeItem[] = request.package === undefined
        ? page.packages.filter(validPackage).map((pkg) =>
          new BazelPackageItem(owner(pkg), root, request.repository, pkg, folder))
        : page.targets.filter((target) => target.repository === request.repository &&
          (request.package === '*' || target.package === request.package) &&
          targetInRoot(target, root.fsPath)).map((target) =>
          new BazelTargetItem(owner(target.package), root, target, Boolean(this.search)));
      const count = request.package === undefined ? page.packages.length : page.targets.length;
      const offset = (request.offset ?? 0) + count;
      if (count && offset < page.total) {
        items.push(new MoreItem(folder, { ...request, offset }, page.revision, page.total - offset));
      }
      if (!items.length) {
        if (status.index === 'loading') {
          return [hint('Indexing targets…', 'loading~spin')];
        }
        if (this.search) {
          const prefix = page.partial ? 'No matches in partial index for ' : 'No matches for ';
          return [hint(prefix + '“' + this.search + '”', 'clear-all',
            { title: 'Clear Filter', command: 'pesto.clearTargetFilter' })];
        }
        if ((status.bazel === 'failed' || status.bazel === 'partial') &&
            !readPestoConfig(folder).server.localOnly) {
          return [hint('Bazel unavailable', 'warning',
            { title: 'Retry Bazel', command: 'pesto.retryWorkspace', arguments: [folder] }, status.message)];
        }
        return [hint(page.partial ? 'No targets in the partial index' : 'No targets found', 'info',
          { title: 'Get Started', command: 'pesto.getStarted' })];
      }
      return items;
    } catch (error) {
      return generation === this.generation ? [hint('Could not load targets', 'warning',
        { title: 'Try Again', command: 'pesto.refreshTargets' }, errorMessage(error))] : [];
    }
  }

  dispose(): void {
    clearTimeout(this.timer);
    this.generation++;
    this.emitter.dispose();
  }
}

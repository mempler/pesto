import * as path from 'node:path';
import * as vscode from 'vscode';
import {
  BAZEL_WORKSPACE_MARKERS,
  computePackagePath,
  findNearestBazelRoot,
  formatTargetLabel,
  isBuildFileName,
  parseBuildFileTargets,
  ParsedBuildTarget,
} from './bazel.js';
import { findBazelWorkspaceFolders } from './util.js';

const TARGET_FILES_GLOB =
  `**/{BUILD,BUILD.bazel,BUILD.*,*.BUILD,*.BUILD.bazel,${BAZEL_WORKSPACE_MARKERS.join(',')}}`;
const EXCLUDE_GLOB = '**/{node_modules,bazel-*,target,.git}/**';
const REFRESH_DEBOUNCE_MS = 250;

export class BazelWorkspaceItem extends vscode.TreeItem {
  constructor(readonly workspaceFolder: vscode.WorkspaceFolder) {
    super(workspaceFolder.name, vscode.TreeItemCollapsibleState.Expanded);
    this.contextValue = 'bazelWorkspace';
    this.iconPath = new vscode.ThemeIcon('root-folder');
    this.tooltip = workspaceFolder.uri.fsPath;
  }
}

export class BazelPackageItem extends vscode.TreeItem {
  readonly packageLabel: string;

  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly packagePath: string,
    readonly buildFileUri: vscode.Uri,
    readonly targets: readonly ParsedBuildTarget[],
  ) {
    const label = packagePath ? `//${packagePath}` : '//';
    super(label, vscode.TreeItemCollapsibleState.Collapsed);
    this.packageLabel = label;
    this.contextValue = 'bazelPackage';
    this.iconPath = new vscode.ThemeIcon('package');
    this.description = `${targets.length} ${targets.length === 1 ? 'target' : 'targets'}`;
    this.resourceUri = buildFileUri;
    this.tooltip = buildFileUri.fsPath;
  }
}

export class BazelTargetItem extends vscode.TreeItem {
  readonly targetLabel: string;

  constructor(
    readonly workspaceFolder: vscode.WorkspaceFolder,
    readonly packagePath: string,
    readonly buildFileUri: vscode.Uri,
    readonly target: ParsedBuildTarget,
  ) {
    super(target.name, vscode.TreeItemCollapsibleState.None);
    this.targetLabel = formatTargetLabel(packagePath, target.name);
    this.description = target.ruleKind;
    this.tooltip = `${this.targetLabel} (${target.ruleKind})`;
    this.contextValue = target.isTest
      ? 'bazelTestTarget'
      : target.isBinary
        ? 'bazelBinaryTarget'
        : 'bazelTarget';
    this.iconPath = new vscode.ThemeIcon(
      target.isTest ? 'beaker' : target.isBinary ? 'play' : 'symbol-method',
    );
    this.command = {
      title: 'Open Target Definition',
      command: 'pesto.openTargetDefinition',
      arguments: [this],
    };
  }
}

export type BazelTreeItem = BazelWorkspaceItem | BazelPackageItem | BazelTargetItem;

export class BazelTargetsProvider
  implements vscode.TreeDataProvider<BazelTreeItem>, vscode.Disposable
{
  private readonly emitter = new vscode.EventEmitter<BazelTreeItem | undefined | void>();
  readonly onDidChangeTreeData = this.emitter.event;

  private readonly disposables: vscode.Disposable[] = [];
  private debounceTimer: NodeJS.Timeout | undefined;
  private packagesByWorkspace = new Map<string, BazelPackageItem[]>();
  private bazelFolders: vscode.WorkspaceFolder[] = [];
  private loaded = false;

  constructor() {
    const watcher = vscode.workspace.createFileSystemWatcher(TARGET_FILES_GLOB);
    this.disposables.push(
      this.emitter,
      watcher,
      watcher.onDidCreate(() => this.scheduleRefresh()),
      watcher.onDidChange(() => this.scheduleRefresh()),
      watcher.onDidDelete(() => this.scheduleRefresh()),
    );
  }

  refresh(): void {
    this.loaded = false;
    this.packagesByWorkspace.clear();
    this.emitter.fire();
  }

  private scheduleRefresh(): void {
    if (this.debounceTimer) {
      clearTimeout(this.debounceTimer);
    }
    this.debounceTimer = setTimeout(() => {
      this.debounceTimer = undefined;
      this.refresh();
    }, REFRESH_DEBOUNCE_MS);
  }

  getTreeItem(element: BazelTreeItem): vscode.TreeItem {
    return element;
  }

  async getChildren(element?: BazelTreeItem): Promise<BazelTreeItem[]> {
    if (!this.loaded) {
      await this.scanWorkspaces();
    }

    if (!element) {
      if (this.bazelFolders.length === 0) {
        return [];
      }
      if (this.bazelFolders.length === 1 && this.bazelFolders[0]) {
        return this.packagesByWorkspace.get(this.bazelFolders[0].uri.toString()) ?? [];
      }
      return this.bazelFolders.map((folder) => new BazelWorkspaceItem(folder));
    }

    if (element instanceof BazelWorkspaceItem) {
      return this.packagesByWorkspace.get(element.workspaceFolder.uri.toString()) ?? [];
    }

    if (element instanceof BazelPackageItem) {
      return element.targets.map(
        (target) =>
          new BazelTargetItem(
            element.workspaceFolder,
            element.packagePath,
            element.buildFileUri,
            target,
          ),
      );
    }

    return [];
  }

  private async scanWorkspaces(): Promise<void> {
    this.loaded = true;
    this.bazelFolders = await findBazelWorkspaceFolders();
    this.packagesByWorkspace.clear();

    const decoder = new TextDecoder('utf-8');
    for (const folder of this.bazelFolders) {
      const outerRoot = await findNearestBazelRoot(folder.uri.fsPath);
      if (!outerRoot) {
        continue;
      }
      const pattern = new vscode.RelativePattern(folder, TARGET_FILES_GLOB);
      const uris = await vscode.workspace.findFiles(pattern, EXCLUDE_GLOB);
      // Include workspace markers in the same scan to avoid walking the
      // filesystem back to the root once per BUILD file.
      const roots = new Set(uris.filter((uri) => !isBuildFileName(path.basename(uri.fsPath)))
        .map((uri) => path.dirname(uri.fsPath)));
      roots.add(outerRoot);
      const packages: BazelPackageItem[] = [];

      for (const uri of uris) {
        const fileName = path.basename(uri.fsPath);
        if (!isBuildFileName(fileName)) {
          continue;
        }
        try {
          const bytes = await vscode.workspace.fs.readFile(uri);
          const content = decoder.decode(bytes);
          const targets = parseBuildFileTargets(content);
          if (targets.length === 0) {
            continue;
          }
          const directory = path.dirname(uri.fsPath);
          let root = directory;
          while (!roots.has(root) && path.dirname(root) !== root) {
            root = path.dirname(root);
          }
          const pkgPath = computePackagePath(root, directory);
          packages.push(new BazelPackageItem(folder, pkgPath, uri, targets));
        } catch {
          // Ignore unreadable BUILD files.
        }
      }

      packages.sort((a, b) => a.packagePath.localeCompare(b.packagePath));
      this.packagesByWorkspace.set(folder.uri.toString(), packages);
    }
  }

  dispose(): void {
    if (this.debounceTimer) {
      clearTimeout(this.debounceTimer);
      this.debounceTimer = undefined;
    }
    for (const disposable of this.disposables) {
      disposable.dispose();
    }
  }
}

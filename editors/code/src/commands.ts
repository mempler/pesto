import * as path from 'node:path';
import * as vscode from 'vscode';
import {
  computeLabelForFile,
  findNearestBuildDir,
  isBuildFileName,
} from './bazel.js';
import { queryBinaryVersion } from './binary.js';
import { PestoClientManager } from './client.js';
import { pickTarget } from './targetPicker.js';
import { BazelPackageItem, BazelTargetItem, BazelTargetsProvider } from './targetsView.js';
import {
  executeBazelSubcommand,
  executeBazelWorkspaceCommand,
  executePestoCheck,
  resolveTargetForCommand,
} from './tasks.js';
import { errorMessage, resolveCommandOrigin, showNotification } from './util.js';
import { PestoInspectionProvider } from './virtualDocs.js';
import { showWorkspaceActions } from './workspaceActions.js';
import {
  cursorParams, indexClient, IndexedTarget, LabelResolution, Location, targetInRoot, TypeExplanation,
} from './workspaceIndex.js';

export interface CommandDependencies {
  extensionContext: vscode.ExtensionContext;
  log: vscode.LogOutputChannel;
  clientManager: PestoClientManager;
  inspectionProvider: PestoInspectionProvider;
  targetsProvider: BazelTargetsProvider;
}

async function openLocation(location: Location): Promise<void> {
  const uri = vscode.Uri.parse(location.uri);
  const document = await vscode.workspace.openTextDocument(uri);
  const position = new vscode.Position(location.range.start.line, location.range.start.character);
  const range = new vscode.Range(
    position,
    new vscode.Position(location.range.end.line, location.range.end.character),
  );
  await vscode.window.showTextDocument(document, { selection: range });
}

async function showExplanation(result: TypeExplanation, log: vscode.LogOutputChannel): Promise<void> {
  const lines = [result.inferredType];
  if (result.unknownReason) {
    lines.push(result.unknownReason);
  }
  lines.push(...result.evidence);
  const location = result.declaration;
  if (!location || vscode.Uri.parse(location.uri).scheme !== 'file') {
    await showNotification('info', lines.join('\n'), log);
    return;
  }
  const { line, character } = location.range.start;
  const file = path.basename(vscode.Uri.parse(location.uri).fsPath);
  lines.push('Declared in ' + file + ':' + (line + 1) + ':' + (character + 1));
  const action = 'Go to Declaration';
  if (await showNotification('info', lines.join('\n'), log, action) === action) {
    await openLocation(location);
  }
}

export function registerCommands(deps: CommandDependencies): vscode.Disposable[] {
  const { extensionContext, log, clientManager, inspectionProvider, targetsProvider } = deps;

  // One extension command serves all language clients. The originating URI
  // is mandatory here because editor focus can change during a request.
  async function rulesForFile(value: unknown): Promise<Location[]> {
    if (!vscode.workspace.isTrusted || typeof value !== 'string') {
      return [];
    }
    let uri: vscode.Uri;
    try {
      uri = vscode.Uri.parse(value, true);
    } catch {
      return [];
    }
    const client = uri.scheme === 'file' && clientManager.getClientForUri(uri);
    if (!client) {
      return [];
    }
    const result = await client.sendRequest<Location[] | null>('workspace/executeCommand', {
      command: 'pesto.gotoBazelRules', arguments: [uri.toString()],
    });
    return Array.isArray(result) ? result : [];
  }

  async function inspectCursor(action: 'explain' | 'open' | 'type'): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    const client = editor && indexClient(clientManager, editor.document.uri);
    if (!editor || !client) {
      await showNotification('info', 'Open a file in a trusted workspace with a current Pesto server.', log);
      return;
    }
    const params = cursorParams(editor);
    try {
      if (action === 'type') {
        if (client.initializeResult?.capabilities.experimental?.pestoTypeExplanation === true) {
          const version = editor.document.version;
          const result = await client.sendRequest<TypeExplanation | null>('pesto/explainType', params);
          if (editor.document.version !== version || editor !== vscode.window.activeTextEditor) {
            return;
          }
          if (result) {
            await showExplanation(result, log);
          } else {
            await showNotification('info', 'No type inferred at the cursor.', log);
          }
          return;
        }
        const type = await client.sendRequest<string | null>('pesto/inferredType', params);
        await showNotification('info', type ?? 'No type inferred at the cursor.', log);
        return;
      }
      const result = await client.sendRequest<LabelResolution>('pesto/resolveLabel', params);
      if (action === 'open' && result.repositoryUri) {
        const uri = vscode.Uri.parse(result.repositoryUri);
        if (uri.scheme === 'file') {
          await vscode.commands.executeCommand('revealFileInOS', uri);
          return;
        }
      }
      await showNotification('info', result.message, log);
    } catch (error) {
      await showNotification('error', errorMessage(error), log);
    }
  }

  async function debugTarget(arg?: unknown, cursorOnly = false): Promise<void> {
    if (!vscode.workspace.isTrusted) {
      await showNotification('warn', 'Debugging Starlark requires trusting the workspace.', log);
      return;
    }
    if (cursorOnly && !vscode.window.activeTextEditor) {
      await showNotification('info', 'Place the cursor on a Bazel target in a BUILD file.', log);
      return;
    }
    const resolved = await resolveTargetForCommand(
      clientManager, arg, 'all', 'Enter the Bazel target to debug (e.g. //pkg:target)', cursorOnly,
    );
    if (!resolved) {
      if (cursorOnly) {
        await showNotification('info', 'No indexed Bazel target found at the cursor.', log);
      }
      return;
    }
    await vscode.debug.startDebugging(resolved.folder, {
      type: 'starlark',
      name: 'Debug Starlark: ' + resolved.target,
      request: 'launch',
      targets: [resolved.target],
      cwd: resolved.root,
      nobuild: true,
      resetAnalysis: true,
    });
  }

  return [
    vscode.commands.registerCommand('pesto.gotoBazelRules', rulesForFile),
    vscode.commands.registerCommand('pesto.retryWorkspace', (folder?: vscode.WorkspaceFolder) =>
      clientManager.retryWorkspace(folder)),
    vscode.commands.registerCommand('pesto.workspaceActions', () => showWorkspaceActions(clientManager)),
    vscode.commands.registerCommand('pesto.openSettings', () =>
      vscode.commands.executeCommand('workbench.action.openSettings', '@ext:mempler.pesto')),
    vscode.commands.registerCommand('pesto.openIndexSettings', () =>
      vscode.commands.executeCommand('workbench.action.openSettings', '@id:pesto.workspaceIndexing.enable')),
    vscode.commands.registerCommand('pesto.getStarted', () =>
      vscode.commands.executeCommand('workbench.action.openWalkthrough', 'mempler.pesto#pesto.start', false)),
    vscode.commands.registerCommand('pesto.goToTarget', async () => {
      const target = await pickTarget(clientManager);
      if (target?.location && vscode.workspace.isTrusted) {
        await openLocation(target.location);
      }
    }),
    vscode.commands.registerCommand('pesto.clearTargetFilter', () => targetsProvider.clearFilter()),
    vscode.commands.registerCommand('pesto.searchTargets', () => targetsProvider.searchTargets()),
    vscode.commands.registerCommand('pesto.explainLabel', () => inspectCursor('explain')),
    vscode.commands.registerCommand('pesto.openResolvedRepository', () => inspectCursor('open')),
    vscode.commands.registerCommand('pesto.showInferredType', () => inspectCursor('type')),
    vscode.commands.registerCommand('pesto.debugTargetAtCursor', () => debugTarget(undefined, true)),

    vscode.commands.registerCommand('pesto.restartServer', async () => {
      await clientManager.restart();
    }),

    vscode.commands.registerCommand('pesto.showOutputChannel', () => {
      log.show(true);
    }),

    vscode.commands.registerCommand('pesto.showVersion', async () => {
      const info = clientManager.activeBinaryInfo;
      if (info) {
        const version = info.version ?? (await queryBinaryVersion(info.path)) ?? 'unknown';
        await showNotification(
          'info',
          `Pesto extension v${extensionContext.extension.packageJSON.version} — server: ${version} (${info.path})`,
          log,
        );
      } else {
        await showNotification(
          'info',
          `Pesto extension v${extensionContext.extension.packageJSON.version} (language server not running)`,
          log,
        );
      }
    }),

    vscode.commands.registerCommand('pesto.showHir', async () => {
      await inspectionProvider.openHir();
    }),

    vscode.commands.registerCommand('pesto.showSyntaxTree', async () => {
      await inspectionProvider.openSyntaxTree();
    }),

    vscode.commands.registerCommand('pesto.openBazelRules', async (resourceArg?: unknown) => {
      const uri =
        resourceArg instanceof vscode.Uri
          ? resourceArg
          : vscode.window.activeTextEditor?.document.uri;
      if (!uri || uri.scheme !== 'file') {
        await showNotification('info', 'Open a local file to find referencing Bazel rules.', log);
        return;
      }

      const client = clientManager.getClientForUri(uri);
      if (!client) {
        await showNotification('warn', 'Pesto language server is not running.', log);
        return;
      }

      try {
        const locations = await rulesForFile(uri.toString());
        if (locations.length === 0) {
          await showNotification(
            'info',
            `No Bazel rules found referencing ${path.basename(uri.fsPath)}.`,
            log,
          );
          return;
        }
        if (locations.length === 1 && locations[0]) {
          await openLocation(locations[0]);
          return;
        }
        const picked = await vscode.window.showQuickPick(
          locations.map((loc) => {
            const locUri = vscode.Uri.parse(loc.uri);
            const rel = vscode.workspace.asRelativePath(locUri, false);
            return {
              label: `${rel}:${loc.range.start.line + 1}`,
              description: `col ${loc.range.start.character + 1}`,
              location: loc,
            };
          }),
          { placeHolder: 'Select a Bazel rule referencing this file' },
        );
        if (picked) {
          await openLocation(picked.location);
        }
      } catch (err) {
        await showNotification(
          'error',
          `Failed to look up Bazel rules: ${errorMessage(err)}`,
          log,
        );
      }
    }),

    vscode.commands.registerCommand('pesto.bazelBuild', async (arg?: unknown) => {
      await executeBazelSubcommand(clientManager, 'build', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelTest', async (arg?: unknown) => {
      await executeBazelSubcommand(clientManager, 'test', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelRun', async (arg?: unknown) => {
      await executeBazelSubcommand(clientManager, 'run', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelModTidy', async (arg?: unknown) => {
      await executeBazelWorkspaceCommand('mod', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelFetch', async (arg?: unknown) => {
      await executeBazelWorkspaceCommand('fetch', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelDebug', (arg?: unknown) => debugTarget(arg)),

    vscode.commands.registerCommand('pesto.copyLabel', async (arg?: unknown) => {
      let label: string | undefined;

      if (arg instanceof BazelTargetItem) {
        label = arg.targetLabel;
      } else if (arg instanceof BazelPackageItem) {
        label = `${arg.packageLabel}:all`;
      } else if (typeof arg === 'string' && arg.trim().length > 0) {
        label = arg.trim();
      } else {
        const uri =
          arg instanceof vscode.Uri ? arg : vscode.window.activeTextEditor?.document.uri;
        if (uri && uri.scheme === 'file') {
          const origin = await resolveCommandOrigin(uri);
          if (origin) {
            const fileName = path.basename(uri.fsPath);
            const editor = vscode.window.activeTextEditor;
            const client = indexClient(clientManager, uri);
            if (client && isBuildFileName(fileName) && editor?.document.uri.toString() === uri.toString()) {
              const target = await client.sendRequest<IndexedTarget | null>(
                'pesto/targetAtCursor', cursorParams(editor),
              );
              if (target && targetInRoot(target, origin.root)) {
                label = target.label;
              }
            }
            if (!label) {
              const buildDir = await findNearestBuildDir(uri.fsPath, origin.root);
              if (buildDir) {
                label = computeLabelForFile(origin.root, uri.fsPath, buildDir);
              }
            }
          }
        }
      }

      if (!label) {
        await showNotification('info', 'Could not determine a Bazel label for this selection.', log);
        return;
      }
      await vscode.env.clipboard.writeText(label);
      vscode.window.setStatusBarMessage(`Copied Bazel label: ${label}`, 3000);
    }),

    vscode.commands.registerCommand('pesto.refreshTargets', () => {
      targetsProvider.refresh();
    }),

    vscode.commands.registerCommand('pesto.openTargetDefinition', async (item?: unknown) => {
      if (!(item instanceof BazelTargetItem)) {
        return;
      }
      if (item.target.location) {
        await openLocation(item.target.location);
      }
    }),

    vscode.commands.registerCommand('pesto.runCheck', async (arg?: unknown) => {
      await executePestoCheck(extensionContext.extensionPath, arg, log);
    }),
  ];
}

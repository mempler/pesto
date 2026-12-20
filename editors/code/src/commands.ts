import * as path from 'node:path';
import * as vscode from 'vscode';
import {
  computeLabelForFile,
  computePackagePath,
  findNearestBuildDir,
  findTargetAtLine,
  formatTargetLabel,
  isBuildFileName,
  parseBuildFileTargets,
} from './bazel.js';
import { queryBinaryVersion } from './binary.js';
import { PestoClientManager } from './client.js';
import { BazelPackageItem, BazelTargetItem, BazelTargetsProvider } from './targetsView.js';
import {
  executeBazelFetch,
  executeBazelModTidy,
  executeBazelSubcommand,
  executePestoCheck,
  resolveTargetForCommand,
} from './tasks.js';
import { errorMessage, getWorkspaceFolderForUri, showNotification } from './util.js';
import { PestoInspectionProvider } from './virtualDocs.js';

interface LspLocation {
  uri: string;
  range: {
    start: { line: number; character: number };
    end: { line: number; character: number };
  };
}

export interface CommandDependencies {
  extensionContext: vscode.ExtensionContext;
  log: vscode.LogOutputChannel;
  clientManager: PestoClientManager;
  inspectionProvider: PestoInspectionProvider;
  targetsProvider: BazelTargetsProvider;
}

async function openLocation(location: LspLocation): Promise<void> {
  const uri = vscode.Uri.parse(location.uri);
  const document = await vscode.workspace.openTextDocument(uri);
  const position = new vscode.Position(location.range.start.line, location.range.start.character);
  const range = new vscode.Range(
    position,
    new vscode.Position(location.range.end.line, location.range.end.character),
  );
  await vscode.window.showTextDocument(document, { selection: range });
}

export function registerCommands(deps: CommandDependencies): vscode.Disposable[] {
  const { extensionContext, log, clientManager, inspectionProvider, targetsProvider } = deps;

  return [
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
        const result = await client.sendRequest<LspLocation[] | null>('workspace/executeCommand', {
          command: 'pesto.gotoBazelRules',
          arguments: [uri.toString()],
        });
        const locations = Array.isArray(result) ? result : [];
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
      await executeBazelSubcommand('build', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelTest', async (arg?: unknown) => {
      await executeBazelSubcommand('test', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelRun', async (arg?: unknown) => {
      await executeBazelSubcommand('run', arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelModTidy', async () => {
      await executeBazelModTidy(log);
    }),

    vscode.commands.registerCommand('pesto.bazelFetch', async (arg?: unknown) => {
      await executeBazelFetch(arg, log);
    }),

    vscode.commands.registerCommand('pesto.bazelDebug', async (arg?: unknown) => {
      if (!vscode.workspace.isTrusted) {
        await showNotification('warn', 'Debugging Starlark requires trusting the workspace.', log);
        return;
      }
      const resolved = await resolveTargetForCommand(
        arg,
        'all',
        'Enter the Bazel target to debug (e.g. //pkg:target)',
      );
      if (!resolved) {
        return;
      }
      const folder = resolved.folder ?? getWorkspaceFolderForUri();
      await vscode.debug.startDebugging(folder, {
        type: 'starlark',
        name: `Debug Starlark: ${resolved.target}`,
        request: 'launch',
        targets: [resolved.target],
        cwd: folder?.uri.fsPath,
        nobuild: true,
        resetAnalysis: true,
      });
    }),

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
          const folder = getWorkspaceFolderForUri(uri);
          if (folder) {
            const fileName = path.basename(uri.fsPath);
            if (isBuildFileName(fileName) && vscode.window.activeTextEditor?.document.uri.toString() === uri.toString()) {
              const editor = vscode.window.activeTextEditor;
              const targets = parseBuildFileTargets(editor.document.getText());
              const target = findTargetAtLine(targets, editor.selection.active.line);
              if (target) {
                const pkg = computePackagePath(folder.uri.fsPath, path.dirname(uri.fsPath));
                label = formatTargetLabel(pkg, target.name);
              }
            }
            if (!label) {
              const buildDir = await findNearestBuildDir(uri.fsPath, folder.uri.fsPath);
              if (buildDir) {
                label = computeLabelForFile(folder.uri.fsPath, uri.fsPath, buildDir);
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
      const doc = await vscode.workspace.openTextDocument(item.buildFileUri);
      const pos = new vscode.Position(item.target.line, 0);
      await vscode.window.showTextDocument(doc, {
        selection: new vscode.Range(pos, pos),
      });
    }),

    vscode.commands.registerCommand('pesto.runCheck', async () => {
      await executePestoCheck(extensionContext.extensionPath, log);
    }),
  ];
}

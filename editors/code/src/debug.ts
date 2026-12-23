import * as path from 'node:path';
import * as vscode from 'vscode';
import {
  computePackagePath,
  findNearestBazelRootSync,
  findTargetAtLine,
  formatTargetLabel,
  isBuildFileName,
  parseBuildFileTargets,
} from './bazel.js';
import { resolveServerBinary } from './binary.js';
import { buildDapArgs, expandPathVariables } from './config.js';
import { StatusController } from './status.js';
import { resolveTargetForCommand } from './tasks.js';
import { readPestoConfig, resolveCommandOrigin, showNotification } from './util.js';

export const STARLARK_DEBUG_TYPE = 'starlark';

function activeEditorIn(folder: vscode.WorkspaceFolder): vscode.TextEditor | undefined {
  const active = vscode.window.activeTextEditor;
  if (!active || active.document.uri.scheme !== 'file') {
    return undefined;
  }
  const owner = vscode.workspace.getWorkspaceFolder(active.document.uri);
  return owner?.uri.toString() === folder.uri.toString() ? active : undefined;
}

export class StarlarkDebugConfigurationProvider implements vscode.DebugConfigurationProvider {
  provideDebugConfigurations(folder: vscode.WorkspaceFolder | undefined): vscode.DebugConfiguration[] {
    let defaultTargets = ['//...'];
    let cwd = '${workspaceFolder}';
    if (folder) {
      const editor = activeEditorIn(folder);
      const file = editor?.document.uri.fsPath;
      const root = findNearestBazelRootSync(file ?? folder.uri.fsPath) ?? folder.uri.fsPath;
      const relativeRoot = path.relative(folder.uri.fsPath, root);
      if (relativeRoot) {
        cwd += '/' + relativeRoot.split(path.sep).join('/');
      }
      if (editor && file && isBuildFileName(path.basename(file))) {
        const targets = parseBuildFileTargets(editor.document.getText());
        const target = findTargetAtLine(targets, editor.selection.active.line);
        if (target) {
          const pkg = computePackagePath(root, path.dirname(file));
          defaultTargets = [formatTargetLabel(pkg, target.name)];
        } else {
          defaultTargets = [];
        }
      }
    }

    return [
      {
        type: STARLARK_DEBUG_TYPE,
        request: 'launch',
        name: 'Debug Bazel Starlark',
        targets: defaultTargets,
        cwd,
        nobuild: true,
        resetAnalysis: true,
      },
      {
        type: STARLARK_DEBUG_TYPE,
        request: 'attach',
        name: 'Attach to Bazel Starlark Debug Server',
        host: '127.0.0.1',
        port: 7300,
      },
    ];
  }

  async resolveDebugConfiguration(
    folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
  ): Promise<vscode.DebugConfiguration | undefined> {
    if (!config.type && !config.request && !config.name) {
      config.type = STARLARK_DEBUG_TYPE;
      config.name = 'Debug Bazel Starlark';
      config.request = 'launch';
    }

    if (config.request === 'launch') {
      const hasTargets =
        (Array.isArray(config.targets) && config.targets.length > 0) ||
        (typeof config.target === 'string' && config.target.trim().length > 0);
      const scope = folder ? { workspaceFolder: folder } : undefined;
      const resource = folder ? activeEditorIn(folder)?.document.uri ?? scope : undefined;
      const origin = hasTargets
        ? await resolveCommandOrigin(scope)
        : await resolveTargetForCommand(
            resource, 'all', 'Enter the Bazel target to debug (e.g. //pkg:target)',
          );
      if (!origin) {
        return undefined;
      }
      if ('target' in origin) {
        config.targets = [origin.target];
      }
      if (!folder) {
        // Keep a palette selection stable through adapter creation.
        config.__pestoFolder = origin.folder.uri.toString();
      }
      config.cwd ??= origin.root;
      const pestoConfig = readPestoConfig(origin.folder);
      if (!config.bazelPath && pestoConfig.server.bazelPath) {
        config.bazelPath = expandPathVariables(
          pestoConfig.server.bazelPath,
          origin.folder.uri.fsPath,
        );
      }
      if (config.nobuild === undefined) {
        config.nobuild = true;
      }
      if (config.resetAnalysis === undefined) {
        config.resetAnalysis = true;
      }
    }

    return config;
  }
}

export function createDebugAdapterDescriptorFactory(
  extensionPath: string,
  log: vscode.LogOutputChannel,
  status: StatusController,
): vscode.DebugAdapterDescriptorFactory {
  return {
    createDebugAdapterDescriptor: async (session) => {
      if (!vscode.workspace.isTrusted) {
        const msg = 'Starlark debugging requires trusting the workspace.';
        await showNotification('warn', msg, log);
        throw new Error(msg);
      }

      const folder = session.workspaceFolder ?? vscode.workspace.workspaceFolders?.find(
        (candidate) => candidate.uri.toString() === session.configuration.__pestoFolder,
      );
      if (!folder && session.configuration.__pestoFolder) {
        throw new Error('The selected workspace folder is no longer open.');
      }
      const config = readPestoConfig(folder);
      const binary = resolveServerBinary({
        extensionPath,
        configuredPath: config.server.serverPath,
        debugEnvPath: process.env.__PESTO_SERVER_DEBUG,
        workspaceFolder: folder?.uri.fsPath,
        isTrusted: vscode.workspace.isTrusted,
      });

      if (!binary.found) {
        status.setMissingBinary(binary.reason);
        await showNotification('error', binary.reason, log);
        throw new Error(binary.reason);
      }

      const bazelPath =
        typeof session.configuration.bazelPath === 'string' &&
        session.configuration.bazelPath.trim().length > 0
          ? session.configuration.bazelPath
          : config.server.bazelPath;
      const args = buildDapArgs(bazelPath, folder?.uri.fsPath);
      log.info(`Starting Pesto DAP: ${binary.path} ${args.join(' ')}`);
      return new vscode.DebugAdapterExecutable(binary.path, args);
    },
  };
}

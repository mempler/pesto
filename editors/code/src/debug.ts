import * as vscode from 'vscode';
import { computePackagePath, formatTargetLabel, isBuildFileName, parseBuildFileTargets } from './bazel.js';
import { resolveServerBinary } from './binary.js';
import { buildDapArgs, expandPathVariables } from './config.js';
import { StatusController } from './status.js';
import { resolveTargetForCommand } from './tasks.js';
import { getWorkspaceFolderForUri, readPestoConfig, showNotification } from './util.js';

export const STARLARK_DEBUG_TYPE = 'starlark';

export class StarlarkDebugConfigurationProvider implements vscode.DebugConfigurationProvider {
  provideDebugConfigurations(folder: vscode.WorkspaceFolder | undefined): vscode.DebugConfiguration[] {
    let defaultTargets = ['//...'];
    const editor = vscode.window.activeTextEditor;
    if (editor && folder && editor.document.uri.scheme === 'file') {
      const fileName = editor.document.uri.fsPath.split(/[\\/]/).pop() ?? '';
      if (isBuildFileName(fileName)) {
        const targets = parseBuildFileTargets(editor.document.getText());
        if (targets[0]) {
          const pkg = computePackagePath(
            folder.uri.fsPath,
            vscode.Uri.joinPath(editor.document.uri, '..').fsPath,
          );
          defaultTargets = [formatTargetLabel(pkg, targets[0].name)];
        }
      }
    }

    return [
      {
        type: STARLARK_DEBUG_TYPE,
        request: 'launch',
        name: 'Debug Bazel Starlark',
        targets: defaultTargets,
        cwd: '${workspaceFolder}',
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
    const resolvedFolder = folder ?? getWorkspaceFolderForUri();
    const pestoConfig = readPestoConfig(resolvedFolder);

    if (!config.type && !config.request && !config.name) {
      config.type = STARLARK_DEBUG_TYPE;
      config.name = 'Debug Bazel Starlark';
      config.request = 'launch';
    }

    if (config.request === 'launch') {
      const hasTargets =
        (Array.isArray(config.targets) && config.targets.length > 0) ||
        (typeof config.target === 'string' && config.target.trim().length > 0);
      if (!hasTargets) {
        const picked = await resolveTargetForCommand(
          undefined,
          'all',
          'Enter the Bazel target to debug (e.g. //pkg:target)',
        );
        if (!picked) {
          return undefined;
        }
        config.targets = [picked.target];
      }
      if (!config.cwd && resolvedFolder) {
        config.cwd = resolvedFolder.uri.fsPath;
      }
      if (!config.bazelPath && pestoConfig.server.bazelPath) {
        config.bazelPath = expandPathVariables(
          pestoConfig.server.bazelPath,
          resolvedFolder?.uri.fsPath,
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

      const folder = session.workspaceFolder ?? getWorkspaceFolderForUri();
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

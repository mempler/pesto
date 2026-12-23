import * as vscode from 'vscode';
import { PestoClientManager } from './client.js';
import { registerCommands } from './commands.js';
import {
  createDebugAdapterDescriptorFactory,
  STARLARK_DEBUG_TYPE,
  StarlarkDebugConfigurationProvider,
} from './debug.js';
import { StatusController } from './status.js';
import { BazelTargetsProvider } from './targetsView.js';
import { BAZEL_TASK_TYPE, BazelTaskProvider } from './tasks.js';
import { errorMessage } from './util.js';
import { PestoBuiltinProvider, PestoInspectionProvider } from './virtualDocs.js';

let clientManager: PestoClientManager | undefined;

export async function activate(extensionContext: vscode.ExtensionContext): Promise<void> {
  const log = vscode.window.createOutputChannel('Pesto', { log: true });
  const status = new StatusController();
  extensionContext.subscriptions.push(log, status);
  if (!vscode.workspace.isTrusted) {
    status.setUntrusted();
    extensionContext.subscriptions.push(vscode.workspace.onDidGrantWorkspaceTrust(() => {
      void activateTrusted(extensionContext, log, status);
    }));
    return;
  }
  await activateTrusted(extensionContext, log, status);
}

async function activateTrusted(
  extensionContext: vscode.ExtensionContext, log: vscode.LogOutputChannel, status: StatusController,
): Promise<void> {
  const manager = new PestoClientManager(extensionContext, log, status);
  clientManager = manager;

  const inspectionProvider = new PestoInspectionProvider(manager);
  const builtinProvider = new PestoBuiltinProvider(manager);
  manager.setOnClientRunning(() => {
    builtinProvider.refreshOpenDocuments();
  });
  const targetsProvider = new BazelTargetsProvider(manager, (filter) => {
    targetsView.description = filter ? '“' + filter + '”' : undefined;
  });
  const targetsView = vscode.window.createTreeView('pesto.bazelTargets', {
    treeDataProvider: targetsProvider,
    showCollapseAll: true,
  });
  let hasBazelWorkspace: boolean | undefined;
  manager.setOnWorkspaceChanged(() => {
    // Use the same scan for the view context and the clients. A separate
    // folder scan can finish after a more recent workspace change.
    const available = manager.bazelFolders.length > 0;
    if (available !== hasBazelWorkspace) {
      hasBazelWorkspace = available;
      void vscode.commands.executeCommand('setContext', 'pesto.hasBazelWorkspace', available);
    }
    targetsProvider.scheduleRefresh();
  });
  const taskProvider = new BazelTaskProvider();
  const debugConfigProvider = new StarlarkDebugConfigurationProvider(manager);
  const debugAdapterFactory = createDebugAdapterDescriptorFactory(
    extensionContext.extensionPath,
    log,
    status,
  );

  extensionContext.subscriptions.push(
    manager,
    inspectionProvider,
    builtinProvider,
    targetsProvider,
    targetsView,
    vscode.tasks.registerTaskProvider(BAZEL_TASK_TYPE, taskProvider),
    vscode.debug.registerDebugConfigurationProvider(STARLARK_DEBUG_TYPE, debugConfigProvider),
    vscode.debug.registerDebugAdapterDescriptorFactory(STARLARK_DEBUG_TYPE, debugAdapterFactory),
    ...registerCommands({
      extensionContext,
      log,
      clientManager: manager,
      inspectionProvider,
      targetsProvider,
    }),
    vscode.workspace.onDidChangeConfiguration((event) => {
      void manager.handleConfigChange(event);
    }),
    vscode.window.onDidChangeActiveTextEditor(() => manager.refreshStatus()),
    vscode.workspace.onDidChangeWorkspaceFolders(() => {
      targetsProvider.refresh();
      void manager.restart();
    }),
  );

  try {
    await manager.start();
  } catch (err) {
    const msg = `Pesto failed to start: ${errorMessage(err)}`;
    log.error(msg);
    status.setError(msg);
  }
}

export async function deactivate(): Promise<void> {
  const manager = clientManager;
  clientManager = undefined;
  if (manager) {
    await manager.stop();
  }
}

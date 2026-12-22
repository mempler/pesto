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
import { errorMessage, findBazelWorkspaceFolders } from './util.js';
import { PestoBuiltinProvider, PestoInspectionProvider } from './virtualDocs.js';

let clientManager: PestoClientManager | undefined;

async function updateHasBazelWorkspaceContext(): Promise<void> {
  const folders = await findBazelWorkspaceFolders();
  await vscode.commands.executeCommand('setContext', 'pesto.hasBazelWorkspace', folders.length > 0);
}

export async function activate(extensionContext: vscode.ExtensionContext): Promise<void> {
  const log = vscode.window.createOutputChannel('Pesto', { log: true });
  const status = new StatusController();
  const manager = new PestoClientManager(extensionContext, log, status);
  clientManager = manager;

  const inspectionProvider = new PestoInspectionProvider(manager);
  const builtinProvider = new PestoBuiltinProvider(manager);
  manager.setOnClientRunning(() => {
    builtinProvider.refreshOpenDocuments();
  });
  const targetsProvider = new BazelTargetsProvider();
  const taskProvider = new BazelTaskProvider();
  const debugConfigProvider = new StarlarkDebugConfigurationProvider();
  const debugAdapterFactory = createDebugAdapterDescriptorFactory(
    extensionContext.extensionPath,
    log,
    status,
  );

  extensionContext.subscriptions.push(
    log,
    status,
    manager,
    inspectionProvider,
    builtinProvider,
    targetsProvider,
    vscode.window.registerTreeDataProvider('pesto.bazelTargets', targetsProvider),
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
    vscode.workspace.onDidGrantWorkspaceTrust(() => {
      log.info('Workspace trust granted; starting Pesto language server.');
      void manager.restart();
      targetsProvider.refresh();
    }),
    vscode.workspace.onDidChangeWorkspaceFolders(() => {
      void updateHasBazelWorkspaceContext();
      targetsProvider.refresh();
      void manager.restart();
    }),
  );

  await updateHasBazelWorkspaceContext();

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

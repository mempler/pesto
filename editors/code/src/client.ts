import * as path from 'node:path';
import * as vscode from 'vscode';
import {
  CloseAction,
  ErrorAction,
  ErrorHandler,
  Executable,
  LanguageClient,
  LanguageClientOptions,
  Message,
  ServerOptions,
  State,
  Trace,
} from 'vscode-languageclient/node';
import { BazelWorkspaceMode, detectWorkspaceMode, findNearestBazelRoot } from './bazel.js';
import { BinaryResolutionResult, queryBinaryVersion, resolveServerBinary } from './binary.js';
import { buildServerArgs, SERVER_RESTART_SETTINGS, ServerTraceLevel } from './config.js';
import { StatusController } from './status.js';
import { provideCodeLenses } from './tasks.js';
import {
  errorMessage,
  findBazelWorkspaceFolders,
  PESTO_LANGUAGE_IDS,
  readPestoConfig,
  showNotification,
} from './util.js';
import { BUILTIN_SCHEME } from './virtualDocs.js';

const WATCHED_FILES_GLOB =
  '**/{BUILD,BUILD.bazel,BUILD.*,*.BUILD,*.BUILD.bazel,MODULE.bazel,*.MODULE.bazel,MODULE.bazel.lock,REPO.bazel,VENDOR.bazel,WORKSPACE,WORKSPACE.bazel,WORKSPACE.bzlmod,*.bzl,*.scl,*.cquery,prelude_bazel,.bazelrc,*.bazelrc,.bazelrc.*,.bazeliskrc,*.bazeliskrc,.bazelversion}';

const MAX_CRASH_RESTARTS = 3;
const CRASH_WINDOW_MS = 3 * 60 * 1000;

interface ManagedClient {
  key: string;
  folder?: vscode.WorkspaceFolder;
  client: LanguageClient;
  binaryPath: string;
  binarySource: 'debug' | 'config' | 'bundled' | 'path';
  workspaceMode?: BazelWorkspaceMode;
  version?: string;
  disposables: vscode.Disposable[];
}

function toLspTrace(level: ServerTraceLevel): Trace {
  switch (level) {
    case 'messages':
      return Trace.Messages;
    case 'verbose':
      return Trace.Verbose;
    default:
      return Trace.Off;
  }
}

class PestoErrorHandler implements ErrorHandler {
  private readonly crashTimestamps: number[] = [];

  constructor(
    private readonly log: vscode.LogOutputChannel,
    private readonly status: StatusController,
    private readonly label: string,
  ) {}

  error(error: Error, _message: Message | undefined, count: number | undefined) {
    this.log.error(`[${this.label}] LSP error (#${count ?? 1}): ${error.message}`);
    if (count !== undefined && count <= MAX_CRASH_RESTARTS) {
      return { action: ErrorAction.Continue };
    }
    return { action: ErrorAction.Shutdown };
  }

  closed() {
    const now = Date.now();
    this.crashTimestamps.push(now);
    while (this.crashTimestamps.length > 0 && now - (this.crashTimestamps[0] ?? now) > CRASH_WINDOW_MS) {
      this.crashTimestamps.shift();
    }

    if (this.crashTimestamps.length <= MAX_CRASH_RESTARTS) {
      this.log.warn(
        `[${this.label}] Pesto server exited unexpectedly (${this.crashTimestamps.length}/${MAX_CRASH_RESTARTS} in window); restarting.`,
      );
      this.status.setRestarting();
      return { action: CloseAction.Restart };
    }

    const detail = `Pesto server crashed ${MAX_CRASH_RESTARTS + 1} times in 3 minutes. Check output logs.`;
    this.log.error(`[${this.label}] ${detail}`);
    this.status.setError(detail);
    return { action: CloseAction.DoNotRestart, message: detail };
  }
}

export class PestoClientManager implements vscode.Disposable {
  private readonly clients = new Map<string, ManagedClient>();
  private restarting = false;
  private primaryBinary: { path: string; source: 'debug' | 'config' | 'bundled' | 'path'; version?: string } | undefined;
  private onClientRunningCallback: (() => void) | undefined;

  constructor(
    private readonly extensionContext: vscode.ExtensionContext,
    private readonly log: vscode.LogOutputChannel,
    private readonly status: StatusController,
  ) {}

  setOnClientRunning(callback: () => void): void {
    this.onClientRunningCallback = callback;
  }

  get activeBinaryInfo() {
    return this.primaryBinary;
  }

  getClientForUri(uri?: vscode.Uri): LanguageClient | undefined {
    if (this.clients.size === 0) {
      return undefined;
    }
    const defaultClient = this.clients.get('default');
    if (defaultClient) {
      return defaultClient.client;
    }
    if (uri) {
      const folder = vscode.workspace.getWorkspaceFolder(uri);
      if (folder) {
        const match = this.clients.get(folder.uri.toString());
        if (match) {
          return match.client;
        }
      }
    }
    return this.clients.values().next().value?.client;
  }

  async start(): Promise<void> {
    if (!vscode.workspace.isTrusted) {
      this.log.info('Workspace is untrusted; not starting Pesto language server.');
      this.status.setUntrusted();
      return;
    }

    this.status.setStarting();
    const bazelFolders = await findBazelWorkspaceFolders();

    if (bazelFolders.length <= 1) {
      const folder = bazelFolders[0] ?? vscode.workspace.workspaceFolders?.[0];
      await this.startClient('default', folder, false, true);
    } else {
      for (const [index, folder] of bazelFolders.entries()) {
        await this.startClient(folder.uri.toString(), folder, true, index === 0);
      }
    }
  }

  async stop(): Promise<void> {
    const active = Array.from(this.clients.values());
    this.clients.clear();

    await Promise.all(
      active.map(async (managed) => {
        for (const disposable of managed.disposables) {
          disposable.dispose();
        }
        try {
          if (managed.client.state === State.Running || managed.client.state === State.Starting) {
            await managed.client.stop();
          }
        } catch (err) {
          this.log.warn(`Error stopping client "${managed.key}": ${errorMessage(err)}`);
        }
      }),
    );
  }

  async restart(): Promise<void> {
    if (this.restarting) {
      return;
    }
    this.restarting = true;
    try {
      this.status.setRestarting();
      await this.stop();
      await this.start();
    } finally {
      this.restarting = false;
    }
  }

  async handleConfigChange(event: vscode.ConfigurationChangeEvent): Promise<void> {
    if (event.affectsConfiguration('pesto.trace.server')) {
      const config = readPestoConfig();
      const trace = toLspTrace(config.traceServer);
      for (const managed of this.clients.values()) {
        await managed.client.setTrace(trace);
      }
    }

    const requiresRestart = SERVER_RESTART_SETTINGS.some((key) => event.affectsConfiguration(key));
    if (!requiresRestart || !vscode.workspace.isTrusted) {
      return;
    }

    const mode = readPestoConfig().restartOnConfigChange;
    if (mode === 'never') {
      return;
    }
    if (mode === 'auto') {
      await this.restart();
      return;
    }

    const choice = await showNotification(
      'info',
      'Pesto server configuration changed. Restart the language server to apply changes?',
      this.log,
      'Restart',
      'Later',
    );
    if (choice === 'Restart') {
      await this.restart();
    }
  }

  private resolveBinary(folder?: vscode.WorkspaceFolder): BinaryResolutionResult {
    const config = readPestoConfig(folder);
    return resolveServerBinary({
      extensionPath: this.extensionContext.extensionPath,
      configuredPath: config.server.serverPath,
      debugEnvPath: process.env.__PESTO_SERVER_DEBUG,
      workspaceFolder: folder?.uri.fsPath,
      isTrusted: vscode.workspace.isTrusted,
    });
  }

  private async startClient(
    key: string,
    folder: vscode.WorkspaceFolder | undefined,
    scopedSelector: boolean,
    includeVirtualBuiltins: boolean,
  ): Promise<void> {
    const resolution = this.resolveBinary(folder);
    if (!resolution.found) {
      this.status.setMissingBinary(resolution.reason);
      const choice = await showNotification('error', resolution.reason, this.log, 'Open Output');
      if (choice === 'Open Output') {
        this.log.show(true);
      }
      return;
    }

    const config = readPestoConfig(folder);
    const root = folder ? await findNearestBazelRoot(folder.uri.fsPath) ?? folder.uri.fsPath : undefined;
    const args = buildServerArgs(config.server, folder?.uri.fsPath);
    const executable: Executable = {
      command: resolution.path,
      args,
      options: root ? { cwd: root } : undefined,
    };
    const serverOptions: ServerOptions = {
      run: executable,
      debug: executable,
    };

    const watcher = vscode.workspace.createFileSystemWatcher(
      folder ? new vscode.RelativePattern(folder, WATCHED_FILES_GLOB) : WATCHED_FILES_GLOB,
    );
    const documentSelector: LanguageClientOptions['documentSelector'] =
      scopedSelector && folder
        ? PESTO_LANGUAGE_IDS.map((language) => ({
            scheme: 'file',
            language,
            pattern: `${folder.uri.fsPath.split(path.sep).join('/')}/**/*`,
          }))
        : PESTO_LANGUAGE_IDS.map((language) => ({ scheme: 'file', language }));

    if (includeVirtualBuiltins) {
      for (const language of PESTO_LANGUAGE_IDS) {
        documentSelector.push({ scheme: BUILTIN_SCHEME, language });
      }
    }

    const label = folder ? `Pesto (${folder.name})` : 'Pesto';
    const clientOptions: LanguageClientOptions = {
      documentSelector,
      workspaceFolder: folder,
      middleware: { provideCodeLenses },
      outputChannel: this.log,
      traceOutputChannel: this.log,
      errorHandler: new PestoErrorHandler(this.log, this.status, label),
      initializationOptions: {
        builtinVirtualDocs: true,
      },
      synchronize: {
        fileEvents: watcher,
      },
    };

    const client = new LanguageClient(
      `pesto-${key}`,
      `${label} (Bazel Starlark Language Server)`,
      serverOptions,
      clientOptions,
    );

    const workspaceMode = root ? await detectWorkspaceMode(root) : undefined;

    const disposables: vscode.Disposable[] = [watcher];
    disposables.push(
      client.onDidChangeState((event) => {
        if (event.newState === State.Starting) {
          this.status.setStarting();
        } else if (event.newState === State.Running) {
          const info = this.clients.get(key);
          this.status.setRunning(info?.version, info?.binarySource, info?.workspaceMode);
          this.onClientRunningCallback?.();
        } else if (event.newState === State.Stopped && !this.restarting) {
          this.status.setStopped();
        }
      }),
    );

    const managed: ManagedClient = {
      key,
      folder,
      client,
      binaryPath: resolution.path,
      binarySource: resolution.source,
      workspaceMode,
      disposables,
    };
    this.clients.set(key, managed);

    this.log.info(
      `[${label}] Starting ${resolution.path} (${resolution.source}) with args: ${args.join(' ')}`,
    );

    try {
      await client.setTrace(toLspTrace(config.traceServer));
      await client.start();
      const version = await queryBinaryVersion(resolution.path);
      managed.version = version;
      if (!this.primaryBinary || key === 'default') {
        this.primaryBinary = {
          path: resolution.path,
          source: resolution.source,
          version,
        };
      }
      this.status.setRunning(version, resolution.source, workspaceMode);
    } catch (err) {
      const msg = `Failed to start Pesto language server: ${errorMessage(err)}`;
      this.status.setError(msg);
      await showNotification('error', msg, this.log);
    }
  }

  dispose(): void {
    void this.stop();
  }
}

import { stat } from 'node:fs/promises';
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
  Middleware,
  ServerOptions,
  State,
  Trace,
} from 'vscode-languageclient/node';
import { BazelWorkspaceMode, detectWorkspaceMode, findNearestBazelRoot } from './bazel.js';
import { BinaryResolutionResult, queryBinaryVersion, resolveServerBinary } from './binary.js';
import { buildServerArgs, expandedStubPaths, SERVER_RESTART_SETTINGS, ServerTraceLevel } from './config.js';
import { StatusController } from './status.js';
import { provideCodeLenses } from './tasks.js';
import {
  errorMessage,
  findBazelWorkspaceFolders,
  PESTO_LANGUAGE_IDS,
  readPestoConfig,
  showNotification,
  workspaceFolderForUri,
} from './util.js';
import { supportsWorkspaceIndex, WorkspaceStatus } from './workspaceIndex.js';
import { BUILTIN_SCHEME } from './virtualDocs.js';

function workspaceGlob(includeBzl: boolean): string {
  const names = [
    'BUILD', 'BUILD.bazel', 'BUILD.*', '*.BUILD', '*.BUILD.bazel', 'MODULE.bazel', '*.MODULE.bazel',
    'MODULE.bazel.lock', 'REPO.bazel', 'VENDOR.bazel', 'WORKSPACE', 'WORKSPACE.bazel',
    'WORKSPACE.bzlmod', '*.scl', '*.cquery', 'prelude_bazel', '.bazelrc', '*.bazelrc',
    '.bazelrc.*', '.bazeliskrc', '*.bazeliskrc', '.bazelversion', '.bazelignore',
  ];
  if (includeBzl) {
    names.push('*.bzl');
  }
  return '**/{' + names.join(',') + '}';
}

function containsPath(dir: string, file: string): boolean {
  const rel = path.relative(dir, file);
  return !path.isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + path.sep);
}

// Relative stub paths use the server's working directory, which can be a
// parent of the open VS Code folder. Never watch unrelated Python files.
async function watchPatterns(root: string | undefined, stubs: string[]): Promise<vscode.GlobPattern[]> {
  if (!root) {
    return [workspaceGlob(true)];
  }
  const patterns: vscode.GlobPattern[] = [];
  const directories: string[] = [];
  let watchBzl = true;
  const paths = new Set(stubs.map((entry) => path.resolve(root, entry)));
  // Process parents first so a nested path never duplicates a directory watch.
  for (const stub of [...paths].sort((a, b) => a.length - b.length)) {
    const local = containsPath(root, stub);
    const isDir = await stat(stub).then((s) => s.isDirectory(), () => !path.extname(stub));
    if ((isDir || /\.(bzl|pyi|star)$/.test(stub)) && directories.some((d) => containsPath(d, stub))) {
      continue;
    }
    if (isDir) {
      directories.push(stub);
      // A configured ancestor also covers the entire Bazel workspace.
      if (!local && containsPath(stub, root)) {
        watchBzl = false;
      }
      patterns.push(new vscode.RelativePattern(stub, local ? '**/*.{pyi,star}' : '**/*.{bzl,pyi,star}'));
    } else if (!local || !path.matchesGlob(path.relative(root, stub), workspaceGlob(true))) {
      const file = path.basename(stub).replace(/[*?{}[\]]/g, (c) => '[' + c + ']');
      patterns.push(new vscode.RelativePattern(path.dirname(stub), file));
    }
  }
  return [new vscode.RelativePattern(root, workspaceGlob(watchBzl)), ...patterns];
}

const MAX_CRASH_RESTARTS = 3;
const CRASH_WINDOW_MS = 3 * 60 * 1000;

interface ManagedClient {
  key: string;
  folder?: vscode.WorkspaceFolder;
  client: LanguageClient;
  binaryPath: string;
  binarySource: 'debug' | 'config' | 'bundled' | 'path';
  workspaceMode?: BazelWorkspaceMode;
  root?: string;
  localOnly: boolean;
  status?: WorkspaceStatus;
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
    private readonly reportCrash: (error?: string) => void,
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
      this.reportCrash();
      return { action: CloseAction.Restart };
    }

    const detail = `Pesto server crashed ${MAX_CRASH_RESTARTS + 1} times in 3 minutes. Check output logs.`;
    this.log.error(`[${this.label}] ${detail}`);
    this.reportCrash(detail);
    return { action: CloseAction.DoNotRestart, message: detail };
  }
}

// VS Code selectors are inclusive. A document below two open folders matches
// both clients even when each uses a literal base URI. Check ownership before
// syncing the buffer or producing a result, including after a folder change.
function scopedMiddleware(key: string): Middleware {
  const owns = (uri: vscode.Uri) =>
    uri.scheme !== 'file' || workspaceFolderForUri(uri)?.uri.toString() === key;

  // Language client document providers take the document first and the
  // continuation last. Preserve each provider's argument and return types.
  function provide<Args extends unknown[], Result>(
    doc: vscode.TextDocument,
    ...args: [...Args, (doc: vscode.TextDocument, ...args: Args) => Result]
  ): Result | undefined {
    if (!owns(doc.uri)) {
      return;
    }
    const next = args.at(-1) as (doc: vscode.TextDocument, ...args: Args) => Result;
    return next(doc, ...args.slice(0, -1) as Args);
  }

  return {
    didOpen: (doc, next) => owns(doc.uri) ? next(doc) : Promise.resolve(),
    didChange: (event, next) => owns(event.document.uri) ? next(event) : Promise.resolve(),
    didSave: (doc, next) => owns(doc.uri) ? next(doc) : Promise.resolve(),
    didClose: (doc, next) => owns(doc.uri) ? next(doc) : Promise.resolve(),
    handleDiagnostics(uri, diagnostics, next) {
      if (owns(uri)) {
        next(uri, diagnostics);
      }
    },
    provideCodeLenses: (doc, token, next) => owns(doc.uri) ? provideCodeLenses(doc, token, next) : [],
    provideWorkspaceSymbols: async (query, token, next) =>
      (await next(query, token))?.filter(symbol => owns(symbol.location.uri)),
    workspace: {
      async willRenameFiles(event, next) {
        const files = event.files.filter(file => owns(file.oldUri));
        return files.length ? next({ ...event, files }) : undefined;
      },
    },
    prepareCallHierarchy: provide,
    prepareRename: provide,
    provideCodeActions: provide,
    provideCompletionItem: provide,
    provideDeclaration: provide,
    provideDefinition: provide,
    provideDocumentFormattingEdits: provide,
    provideDocumentHighlights: provide,
    provideDocumentLinks: provide,
    provideDocumentRangeSemanticTokens: provide,
    provideDocumentSemanticTokens: provide,
    provideDocumentSymbols: provide,
    provideFoldingRanges: provide,
    provideHover: provide,
    provideInlayHints: provide,
    provideLinkedEditingRange: provide,
    provideReferences: provide,
    provideRenameEdits: provide,
    provideSelectionRanges: provide,
    provideSignatureHelp: provide,
    provideTypeDefinition: provide,
  };
}

export class PestoClientManager implements vscode.Disposable {
  private readonly clients = new Map<string, ManagedClient>();
  private folders: readonly vscode.WorkspaceFolder[] = [];
  private pending?: 'start' | 'stop';
  private transition?: Promise<void>;
  private readonly errors = new Map<string, string>();
  private onWorkspaceChanged?: () => void;
  private onClientRunningCallback: (() => void) | undefined;

  constructor(
    private readonly extensionContext: vscode.ExtensionContext,
    private readonly log: vscode.LogOutputChannel,
    private readonly status: StatusController,
  ) {}

  setOnClientRunning(callback: () => void): void {
    this.onClientRunningCallback = callback;
  }

  setOnWorkspaceChanged(callback: () => void): void {
    this.onWorkspaceChanged = callback;
  }

  private keyFor(uri?: vscode.Uri): string {
    if (uri?.scheme === 'file') {
      const folder = workspaceFolderForUri(uri);
      if (folder) {
        return folder.uri.toString();
      }
      if (vscode.workspace.workspaceFolders?.length) {
        return uri.toString();
      }
    }
    return this.clients.keys().next().value ?? 'default';
  }

  private get selectedKey(): string {
    return this.keyFor(vscode.window.activeTextEditor?.document.uri);
  }

  get activeBinaryInfo() {
    const current = this.clients.get(this.selectedKey);
    return current && { path: current.binaryPath, source: current.binarySource, version: current.version };
  }

  getClientForUri(uri?: vscode.Uri): LanguageClient | undefined {
    const client = this.clients.get(this.keyFor(uri))?.client;
    return client?.state === State.Running ? client : undefined;
  }

  statusFor(folder: vscode.WorkspaceFolder): WorkspaceStatus | undefined {
    return this.clients.get(folder.uri.toString())?.status;
  }

  refreshStatus(): void {
    const key = this.selectedKey;
    const error = this.errors.get(key);
    const current = this.clients.get(key);
    if (error) {
      this.status.setError(error);
    } else if (current?.client.state === State.Running) {
      this.status.setRunning(current.version, current.binarySource, current.workspaceMode,
        current.root, current.status, current.localOnly);
    } else if (current?.client.state === State.Starting) {
      this.status.setStarting();
    } else {
      this.status.setStopped();
    }
  }

  private updateWorkspace(managed: ManagedClient, update: WorkspaceStatus): void {
    if (this.pending || this.clients.get(managed.key) !== managed || managed.client.state !== State.Running ||
        !supportsWorkspaceIndex(managed.client) || update.revision < (managed.status?.revision ?? 0)) {
      return;
    }
    managed.status = update;
    this.refreshStatus();
    this.onWorkspaceChanged?.();
  }

  private async requestStatus(managed: ManagedClient): Promise<void> {
    if (!supportsWorkspaceIndex(managed.client)) {
      return;
    }
    try {
      const status = await managed.client.sendRequest<WorkspaceStatus>('pesto/workspaceStatus', {});
      this.updateWorkspace(managed, status);
    } catch (error) {
      this.log.warn('Unable to request Pesto workspace status: ' + errorMessage(error));
    }
  }

  async retryWorkspace(folder?: vscode.WorkspaceFolder): Promise<void> {
    const managed = this.clients.get(folder ? folder.uri.toString() : this.selectedKey);
    if (!vscode.workspace.isTrusted || !managed || managed.localOnly ||
        managed.client.state !== State.Running ||
        !supportsWorkspaceIndex(managed.client)) {
      return;
    }
    try {
      await managed.client.sendRequest('pesto/retryWorkspace', {});
      await this.requestStatus(managed);
    } catch (error) {
      await showNotification('warn', 'Workspace retry failed: ' + errorMessage(error), this.log);
    }
  }

  get bazelFolders(): readonly vscode.WorkspaceFolder[] {
    return this.folders;
  }

  start(): Promise<void> {
    return this.schedule('start');
  }

  restart(): Promise<void> {
    this.status.setRestarting();
    return this.schedule('start');
  }

  stop(): Promise<void> {
    return this.schedule('stop');
  }

  // Coalesce bursts of configuration and folder changes, including changes
  // during activation. All callers wait for the latest requested state.
  private schedule(action: 'start' | 'stop'): Promise<void> {
    this.pending = action;
    this.transition ??= Promise.resolve().then(() => this.reconcile());
    return this.transition;
  }

  private async reconcile(): Promise<void> {
    try {
      while (this.pending) {
        const action = this.pending;
        this.pending = undefined;
        await this.stopClients();
        if (action === 'start' && !this.pending) {
          await this.startClients();
        }
      }
    } finally {
      this.transition = undefined;
    }
  }

  private async startClients(): Promise<void> {
    if (!vscode.workspace.isTrusted) {
      this.log.info('Workspace is untrusted; not starting Pesto language server.');
      this.status.setUntrusted();
      return;
    }

    this.status.setStarting();
    const bazelFolders = await findBazelWorkspaceFolders();
    if (this.pending) {
      return;
    }
    this.folders = bazelFolders;
    this.onWorkspaceChanged?.();

    if (bazelFolders.length <= 1) {
      const folder = bazelFolders[0] ?? vscode.workspace.workspaceFolders?.[0];
      await this.startClient(folder?.uri.toString() ?? 'default', folder,
        (vscode.workspace.workspaceFolders?.length ?? 0) > 1, true);
    } else {
      for (const [index, folder] of bazelFolders.entries()) {
        if (this.pending) {
          return;
        }
        await this.startClient(folder.uri.toString(), folder, true, index === 0);
      }
    }
  }

  private async stopClients(): Promise<void> {
    const active = Array.from(this.clients.values());
    this.folders = [];
    this.clients.clear();
    this.errors.clear();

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

  private reportStartupError(key: string, message: string): void {
    this.errors.set(key, message);
    this.refreshStatus();
    this.onWorkspaceChanged?.();
    // VS Code keeps the promise pending until the user dismisses the
    // notification. Other workspace folders must still start immediately.
    void showNotification('error', message, this.log, 'Open Output').then((choice) => {
      if (choice === 'Open Output') {
        this.log.show(true);
      }
    });
  }

  private async startClient(
    key: string,
    folder: vscode.WorkspaceFolder | undefined,
    scopedSelector: boolean,
    includeVirtualBuiltins: boolean,
  ): Promise<void> {
    const label = folder ? `Pesto (${folder.name})` : 'Pesto';
    const resolution = this.resolveBinary(folder);
    if (!resolution.found) {
      this.reportStartupError(key, `${label}: ${resolution.reason}`);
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

    const patterns = await watchPatterns(root, expandedStubPaths(config.server, folder?.uri.fsPath));
    const workspaceMode = root ? await detectWorkspaceMode(root) : undefined;
    if (this.pending) {
      return;
    }
    const watchers = patterns.map((pattern) => vscode.workspace.createFileSystemWatcher(pattern));
    // In a multi-root window the selector must include sibling packages
    // from the same repository without claiming another folder's files.
    let selectorRoot = folder?.uri;
    if (scopedSelector && root && root !== folder?.uri.fsPath) {
      const repo = vscode.Uri.file(root);
      if (workspaceFolderForUri(repo)?.uri.toString() === key) {
        selectorRoot = repo;
      }
    }
    const documentSelector: LanguageClientOptions['documentSelector'] =
      scopedSelector && selectorRoot
        ? PESTO_LANGUAGE_IDS.map((language) => ({
            scheme: 'file',
            language,
            // Folder names can contain literal glob characters.
            pattern: { baseUri: selectorRoot.toString(), pattern: '**/*' },
          }))
        : PESTO_LANGUAGE_IDS.map((language) => ({ scheme: 'file', language }));

    if (includeVirtualBuiltins) {
      for (const language of PESTO_LANGUAGE_IDS) {
        documentSelector.push({ scheme: BUILTIN_SCHEME, language });
      }
    }

    const clientOptions: LanguageClientOptions = {
      documentSelector,
      workspaceFolder: folder,
      middleware: scopedSelector ? scopedMiddleware(key) : { provideCodeLenses },
      outputChannel: this.log,
      traceOutputChannel: this.log,
      errorHandler: new PestoErrorHandler(this.log, (error) => {
        if (error) {
          this.errors.set(key, error);
          this.refreshStatus();
        } else if (this.selectedKey === key) {
          this.status.setRestarting();
        }
      }, label),
      initializationOptions: {
        builtinVirtualDocs: true,
        workspaceIndex: true,
      },
      synchronize: {
        fileEvents: watchers,
      },
    };

    const client = new LanguageClient(
      `pesto-${key}`,
      `${label} (Bazel Starlark Language Server)`,
      serverOptions,
      clientOptions,
    );

    // Commands are global in the extension host. commands.ts registers rule
    // lookup once and routes each request to the server owning the given URI.
    // Filter the automatic registration on every initialization and restart.
    client.registerFeature({
      preInitialize(capabilities) {
        const provider = capabilities.executeCommandProvider;
        if (provider) {
          capabilities.executeCommandProvider = {
            ...provider,
            commands: provider.commands.filter(command => command !== 'pesto.gotoBazelRules'),
          };
        }
      },
      fillClientCapabilities() {},
      initialize() {},
      clear() {},
      getState: () => ({ kind: 'static' }),
    });

    const disposables: vscode.Disposable[] = [...watchers];
    const managed: ManagedClient = {
      key,
      folder,
      client,
      binaryPath: resolution.path,
      binarySource: resolution.source,
      workspaceMode,
      root,
      localOnly: config.server.localOnly,
      disposables,
    };
    this.clients.set(key, managed);
    let started = false;
    disposables.push(
      client.onNotification('pesto/workspaceChanged', (status: WorkspaceStatus) => {
        this.updateWorkspace(managed, status);
      }),
      client.onDidChangeState((event) => {
        if (this.pending || this.clients.get(key) !== managed) {
          return;
        }
        if (event.newState === State.Running) {
          managed.version = client.initializeResult?.serverInfo?.version;
          this.onClientRunningCallback?.();
          if (started) {
            // The language client also restarts automatically after a crash.
            queueMicrotask(() => void this.requestStatus(managed));
          }
        } else {
          managed.status = undefined;
        }
        this.refreshStatus();
        this.onWorkspaceChanged?.();
      }),
    );

    this.log.info(
      `[${label}] Starting ${resolution.path} (${resolution.source})`,
    );

    try {
      await client.setTrace(toLspTrace(config.traceServer));
      await client.start();
      if (this.pending) {
        return;
      }
      started = true;
      await this.requestStatus(managed);
      if (this.pending) {
        return;
      }
      managed.version ??= await queryBinaryVersion(resolution.path);
      this.refreshStatus();
    } catch (err) {
      if (this.pending) {
        return;
      }
      const msg = `${label} failed to start: ${errorMessage(err)}`;
      this.reportStartupError(key, msg);
    }
  }

  dispose(): void {
    void this.stop();
  }
}

import * as path from 'node:path';
import * as vscode from 'vscode';
import { findNearestBazelRoot, findNearestBazelRootSync } from './bazel.js';
import {
  DEFAULT_ANALYSIS_DEBOUNCE_INTERVAL,
  PestoConfig,
  RestartOnConfigChange,
  ServerTraceLevel,
} from './config.js';

export const STARLARK_LANGUAGE_ID = 'starlark';
export const BAZELRC_LANGUAGE_ID = 'bazelrc';
export const BAZELISKRC_LANGUAGE_ID = 'bazeliskrc';

export const PESTO_LANGUAGE_IDS = [
  STARLARK_LANGUAGE_ID,
  BAZELRC_LANGUAGE_ID,
  BAZELISKRC_LANGUAGE_ID,
] as const;

export const STARLARK_DOCUMENT_SELECTOR: vscode.DocumentFilter[] = [
  { scheme: 'file', language: STARLARK_LANGUAGE_ID },
];

export const PESTO_DOCUMENT_SELECTOR: vscode.DocumentFilter[] = PESTO_LANGUAGE_IDS.map(
  (language) => ({ scheme: 'file', language }),
);

export type StarlarkDocument = vscode.TextDocument & {
  languageId: typeof STARLARK_LANGUAGE_ID;
};

export type StarlarkTextEditor = vscode.TextEditor & {
  document: StarlarkDocument;
};

export function isStarlarkDocument(document: vscode.TextDocument): document is StarlarkDocument {
  return document.languageId === STARLARK_LANGUAGE_ID && document.uri.scheme === 'file';
}

export function isStarlarkTextEditor(
  textEditor: vscode.TextEditor,
): textEditor is StarlarkTextEditor {
  return isStarlarkDocument(textEditor.document);
}

export function isPestoDocument(document: vscode.TextDocument): boolean {
  return (
    document.uri.scheme === 'file' &&
    (PESTO_LANGUAGE_IDS as readonly string[]).includes(document.languageId)
  );
}

export function isPestoTextEditor(textEditor: vscode.TextEditor): boolean {
  return isPestoDocument(textEditor.document);
}

export function isAgentManaged(): boolean {
  return Boolean(vscode.workspace.isAgentManaged);
}

export function readPestoConfig(scope?: vscode.ConfigurationScope): PestoConfig {
  const cfg = vscode.workspace.getConfiguration('pesto', scope);
  const windowConfig = scope ? vscode.workspace.getConfiguration('pesto') : cfg;
  const restartRaw = windowConfig.get<string>('restartOnConfigChange', 'prompt');
  const restartOnConfigChange: RestartOnConfigChange =
    restartRaw === 'auto' || restartRaw === 'never' ? restartRaw : 'prompt';

  const traceRaw = windowConfig.get<string>('trace.server', 'off');
  const traceServer: ServerTraceLevel =
    traceRaw === 'messages' || traceRaw === 'verbose' ? traceRaw : 'off';

  const startupArgs = cfg.get<string[]>('bazel.startupArgs', []);
  return {
    server: {
      bazelStartupArgs: startupArgs,
      serverPath: cfg.get<string>('serverPath'),
      bazelPath: cfg.get<string>('bazelPath'),
      buildifierPath: cfg.get<string>('buildifierPath'),
      buildifierLintEnable: cfg.get<boolean>('buildifierLint.enable', false),
      inlayHintsEnable: cfg.get<boolean>('inlayHints.enable', true),
      semanticTokensEnable: cfg.get<boolean>('semanticTokens.enable', true),
      codeLensEnable: cfg.get<boolean>('codeLens.enable', true),
      workspaceIndexingEnable: cfg.get<boolean>('workspaceIndexing.enable', true),
      localOnly: cfg.get<boolean>('localOnly', false),
      repositoryFetchEnable: cfg.get<boolean>('repositoryFetch.enable', true),
      bcrNetworkEnable: cfg.get<boolean>('bcrNetwork.enable', true),
      inferCtxAttributesEnable: cfg.get<boolean>('inferCtxAttributes.enable', true),
      previewDiagnosticsEnable: cfg.get<boolean>('previewDiagnostics.enable', false),
      useCodeFlowAnalysisEnable: cfg.get<boolean>('useCodeFlowAnalysis.enable', true),
      enableLabelCompletions: cfg.get<boolean>('enableLabelCompletions', false),
      gotoDefinitionSkipReExports: cfg.get<boolean>('gotoDefinitionSkipReExports', false),
      analysisDebounceInterval: cfg.get<number>(
        'analysisDebounceInterval',
        DEFAULT_ANALYSIS_DEBOUNCE_INTERVAL,
      ),
      stubPaths: cfg.get<string[]>('stubPaths', []),
    },
    bazel: {
      startupArgs,
      buildArgs: cfg.get<string[]>('bazel.buildArgs', []),
      testArgs: cfg.get<string[]>('bazel.testArgs', []),
      runArgs: cfg.get<string[]>('bazel.runArgs', []),
    },
    restartOnConfigChange,
    traceServer,
  };
}

export interface CommandOrigin {
  /** VS Code's settings and task scope, which can be a subdirectory of root. */
  folder: vscode.WorkspaceFolder;
  /** Bazel package labels and process working directories are relative to this root. */
  root: string;
  uri?: vscode.Uri;
}

// Target navigation can open a package outside the VS Code folder. Use that
// folder's settings only if it uniquely represents the file's Bazel root.
// A direct VS Code match takes precedence, including for nested folders.
export function workspaceFolderForUri(uri: vscode.Uri): vscode.WorkspaceFolder | undefined {
  const direct = vscode.workspace.getWorkspaceFolder(uri);
  const folders = vscode.workspace.workspaceFolders;
  if (direct || uri.scheme !== 'file' || !folders?.length) {
    return direct;
  }
  const root = findNearestBazelRootSync(uri.fsPath);
  if (!root) {
    return undefined;
  }
  let owner: vscode.WorkspaceFolder | undefined;
  for (const folder of folders) {
    if (folder.uri.scheme !== 'file') {
      continue;
    }
    const relative = path.relative(root, folder.uri.fsPath);
    if (path.isAbsolute(relative) || relative === '..' || relative.startsWith('..' + path.sep)) {
      continue;
    }
    // A folder beneath the same directory can be a separate Bazel repository.
    const candidate = findNearestBazelRootSync(folder.uri.fsPath);
    if (candidate && !path.relative(root, candidate)) {
      if (owner) {
        return undefined;
      }
      owner = folder;
    }
  }
  return owner;
}

export async function resolveCommandOrigin(arg?: unknown): Promise<CommandOrigin | undefined> {
  let uri: vscode.Uri | undefined;
  let scope: vscode.Uri | undefined;
  let bazelRoot: vscode.Uri | undefined;
  if (arg instanceof vscode.Uri) {
    uri = arg;
  } else if (arg && typeof arg === 'object') {
    if ('bazelRoot' in arg) {
      if (!(arg.bazelRoot instanceof vscode.Uri) || arg.bazelRoot.scheme !== 'file') {
        return undefined;
      }
      bazelRoot = arg.bazelRoot;
    }
    if ('buildFileUri' in arg) {
      if (!(arg.buildFileUri instanceof vscode.Uri)) {
        return undefined;
      }
      uri = arg.buildFileUri;
    }
    if ('workspaceFolder' in arg) {
      const folder = arg.workspaceFolder;
      if (!folder || typeof folder !== 'object' || !('uri' in folder) ||
          !(folder.uri instanceof vscode.Uri)) {
        return undefined;
      }
      scope = folder.uri;
    }
  } else if (arg === undefined) {
    // Capture the active resource only for a palette action, before awaiting
    // a picker or filesystem lookup. A bare label has no reliable origin.
    uri = vscode.window.activeTextEditor?.document.uri;
  }

  const source = uri ?? scope;
  const folders = vscode.workspace.workspaceFolders ?? [];
  let folder = source ? workspaceFolderForUri(source) : undefined;
  if (source && (!folder || source.scheme !== 'file')) {
    if (arg !== undefined) {
      // Never redirect stale tree items or outside resources.
      return undefined;
    }
    uri = undefined;
    folder = undefined;
  }
  if (!folder && folders.length === 1 && !source) {
    folder = folders[0];
  } else if (!folder && folders.length > 0) {
    folder = await vscode.window.showWorkspaceFolderPick({ placeHolder: 'Select a Bazel workspace' });
  }
  if (!folder || folder.uri.scheme !== 'file' ||
      (scope && scope.toString() !== folder.uri.toString())) {
    return undefined;
  }
  const root = await findNearestBazelRoot((uri ?? folder.uri).fsPath) ?? folder.uri.fsPath;
  if (bazelRoot && bazelRoot.fsPath !== root) {
    // A nested repository is executable only if it is still an actual
    // Bazel root inside this folder. Never take cwd directly from the server.
    if (vscode.workspace.getWorkspaceFolder(bazelRoot)?.uri.toString() !== folder.uri.toString() ||
        await findNearestBazelRoot(bazelRoot.fsPath) !== bazelRoot.fsPath) {
      return undefined;
    }
    return { folder, root: bazelRoot.fsPath, uri };
  }
  return { folder, root, uri };
}

export async function findBazelWorkspaceFolders(): Promise<vscode.WorkspaceFolder[]> {
  const folders = vscode.workspace.workspaceFolders;
  if (!folders || folders.length === 0) {
    return [];
  }
  const results: vscode.WorkspaceFolder[] = [];
  for (const folder of folders) {
    if (folder.uri.scheme !== 'file') {
      continue;
    }
    const root = await findNearestBazelRoot(folder.uri.fsPath);
    if (root) {
      results.push(folder);
    }
  }
  return results;
}

export async function showNotification(
  level: 'info' | 'warn' | 'error',
  message: string,
  log: vscode.LogOutputChannel,
  ...actions: string[]
): Promise<string | undefined> {
  if (level === 'error') {
    log.error(message);
  } else if (level === 'warn') {
    log.warn(message);
  } else {
    log.info(message);
  }

  if (isAgentManaged()) {
    return undefined;
  }

  if (level === 'error') {
    return vscode.window.showErrorMessage(message, ...actions);
  }
  if (level === 'warn') {
    return vscode.window.showWarningMessage(message, ...actions);
  }
  return vscode.window.showInformationMessage(message, ...actions);
}

export function errorMessage(err: unknown): string {
  if (err instanceof Error) {
    return err.message;
  }
  return String(err);
}

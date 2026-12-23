import * as os from 'node:os';
import * as path from 'node:path';

export type RestartOnConfigChange = 'prompt' | 'auto' | 'never';
export type ServerTraceLevel = 'off' | 'messages' | 'verbose';

export interface PestoServerConfig {
  serverPath?: string;
  bazelPath?: string;
  bazelStartupArgs?: string[];
  buildifierPath?: string;
  buildifierLintEnable: boolean;
  inlayHintsEnable: boolean;
  semanticTokensEnable: boolean;
  codeLensEnable: boolean;
  workspaceIndexingEnable: boolean;
  localOnly: boolean;
  repositoryFetchEnable: boolean;
  bcrNetworkEnable: boolean;
  inferCtxAttributesEnable: boolean;
  previewDiagnosticsEnable: boolean;
  useCodeFlowAnalysisEnable: boolean;
  enableLabelCompletions: boolean;
  gotoDefinitionSkipReExports: boolean;
  analysisDebounceInterval: number;
  stubPaths: string[];
}

export interface BazelRunConfig {
  startupArgs: string[];
  buildArgs: string[];
  testArgs: string[];
  runArgs: string[];
}

export interface PestoConfig {
  server: PestoServerConfig;
  bazel: BazelRunConfig;
  restartOnConfigChange: RestartOnConfigChange;
  traceServer: ServerTraceLevel;
}

export const DEFAULT_ANALYSIS_DEBOUNCE_INTERVAL = 250;

export const SERVER_RESTART_SETTINGS: readonly string[] = [
  'pesto.serverPath',
  'pesto.bazelPath',
  'pesto.bazel.startupArgs',
  'pesto.buildifierPath',
  'pesto.buildifierLint.enable',
  'pesto.inlayHints.enable',
  'pesto.semanticTokens.enable',
  'pesto.codeLens.enable',
  'pesto.workspaceIndexing.enable',
  'pesto.localOnly',
  'pesto.repositoryFetch.enable',
  'pesto.bcrNetwork.enable',
  'pesto.inferCtxAttributes.enable',
  'pesto.previewDiagnostics.enable',
  'pesto.useCodeFlowAnalysis.enable',
  'pesto.enableLabelCompletions',
  'pesto.gotoDefinitionSkipReExports',
  'pesto.analysisDebounceInterval',
  'pesto.stubPaths',
];

export function expandPathVariables(
  rawPath: string,
  workspaceFolder?: string,
  homeDir: string = os.homedir(),
): string {
  let result = rawPath.trim();
  if (!result) {
    return '';
  }

  if (result === '~') {
    result = homeDir;
  } else if (result.startsWith('~/') || result.startsWith('~\\')) {
    result = path.join(homeDir, result.slice(2));
  }

  if (workspaceFolder) {
    result = result.replaceAll('${workspaceFolder}', workspaceFolder);
  }

  return result;
}

export function normalizeDebounceInterval(value: number): number {
  if (!Number.isFinite(value) || value < 0) {
    return DEFAULT_ANALYSIS_DEBOUNCE_INTERVAL;
  }
  return Math.round(value);
}

function bazelStartupArgs(config: PestoServerConfig): string[] {
  return (config.bazelStartupArgs ?? []).map((arg) => '--bazel_startup_arg=' + arg);
}

function workspaceAccessArgs(config: PestoServerConfig): string[] {
  if (config.localOnly) {
    return ['--local_only'];
  }
  return config.repositoryFetchEnable ? [] : ['--no_fetch'];
}

export function expandedStubPaths(
  config: PestoServerConfig,
  workspaceFolder?: string,
  homeDir: string = os.homedir(),
): string[] {
  return config.stubPaths
    .map((entry) => expandPathVariables(entry, workspaceFolder, homeDir))
    .filter((entry) => entry.length > 0);
}

function inferenceArgs(config: PestoServerConfig): string[] {
  const args: string[] = [];
  if (!config.inferCtxAttributesEnable) {
    args.push('--disable_infer_ctx_attributes');
  }
  if (!config.useCodeFlowAnalysisEnable) {
    args.push('--disable_code_flow_analysis');
  }
  if (config.previewDiagnosticsEnable) {
    args.push('--preview_diagnostics');
  }
  return args;
}

export function buildServerArgs(
  config: PestoServerConfig,
  workspaceFolder?: string,
  homeDir: string = os.homedir(),
): string[] {
  const args = ['server', ...bazelPathArgs(config.bazelPath, workspaceFolder, homeDir),
    ...bazelStartupArgs(config)];

  const buildifierPath = config.buildifierPath
    ? expandPathVariables(config.buildifierPath, workspaceFolder, homeDir)
    : '';
  if (buildifierPath) {
    args.push('--buildifier_path', buildifierPath);
  }

  if (config.buildifierLintEnable) {
    args.push('--enable_buildifier_lint');
  }
  if (!config.inlayHintsEnable) {
    args.push('--disable_inlay_hints');
  }
  if (!config.semanticTokensEnable) {
    args.push('--disable_semantic_tokens');
  }
  if (!config.codeLensEnable) {
    args.push('--disable_code_lens');
  }
  if (!config.workspaceIndexingEnable) {
    args.push('--disable_workspace_indexing');
  }
  args.push(...workspaceAccessArgs(config));
  if (!config.localOnly && !config.bcrNetworkEnable) {
    args.push('--disable_bcr_network');
  }
  args.push(...inferenceArgs(config));
  if (config.enableLabelCompletions) {
    args.push('--experimental_enable_label_completions');
  }
  if (config.gotoDefinitionSkipReExports) {
    args.push('--experimental_goto_definition_skip_re_exports');
  }

  const debounce = normalizeDebounceInterval(config.analysisDebounceInterval);
  if (debounce !== DEFAULT_ANALYSIS_DEBOUNCE_INTERVAL) {
    args.push('--analysis_debounce_interval', String(debounce));
  }

  const expandedStubs = expandedStubPaths(config, workspaceFolder, homeDir);
  if (expandedStubs.length > 0) {
    args.push('--stub_paths', expandedStubs.join(','));
  }

  return args;
}

function bazelPathArgs(
  bazelPath: string | undefined,
  workspaceFolder: string | undefined,
  homeDir: string,
): string[] {
  const executable = expandPathVariables(bazelPath ?? '', workspaceFolder, homeDir);
  return executable ? ['--bazel_path', executable] : [];
}

export function buildDapArgs(
  bazelPath?: string,
  workspaceFolder?: string,
  homeDir: string = os.homedir(),
): string[] {
  return ['dap', ...bazelPathArgs(bazelPath, workspaceFolder, homeDir)];
}

export function buildCheckArgs(
  config: PestoServerConfig,
  paths: string[],
  workspaceFolder?: string,
  homeDir: string = os.homedir(),
): string[] {
  const args = ['check', ...bazelPathArgs(config.bazelPath, workspaceFolder, homeDir),
    ...bazelStartupArgs(config), ...workspaceAccessArgs(config)];

  args.push(...inferenceArgs(config));

  const expandedStubs = expandedStubPaths(config, workspaceFolder, homeDir);
  if (expandedStubs.length > 0) {
    args.push('--stub_paths', expandedStubs.join(','));
  }

  for (const targetPath of paths) {
    const expanded = expandPathVariables(targetPath, workspaceFolder, homeDir);
    if (expanded) {
      args.push(expanded);
    }
  }

  return args;
}

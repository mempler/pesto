import * as vscode from 'vscode';
import {
  computePackagePath,
  findTargetAtLine,
  formatTargetLabel,
  isBuildFileName,
  parseBuildFileTargets,
  ParsedBuildTarget,
} from './bazel.js';
import { resolveServerBinary } from './binary.js';
import { buildCheckArgs, expandPathVariables } from './config.js';
import { getWorkspaceFolderForUri, readPestoConfig, showNotification } from './util.js';

export const BAZEL_TASK_TYPE = 'bazel';

export interface BazelTaskDefinition extends vscode.TaskDefinition {
  type: typeof BAZEL_TASK_TYPE;
  command: string;
  targets?: string[];
  startupArgs?: string[];
  args?: string[];
  cwd?: string;
}

export interface TargetLike {
  label?: string;
  workspaceFolder?: vscode.WorkspaceFolder;
}

export type TargetFilter = 'all' | 'test' | 'binary';

function extractArgLabel(arg: unknown): string | undefined {
  if (typeof arg === 'string' && arg.trim().length > 0) {
    return arg.trim();
  }
  if (arg && typeof arg === 'object' && 'targetLabel' in arg) {
    const value = (arg as { targetLabel?: unknown }).targetLabel;
    if (typeof value === 'string' && value.trim().length > 0) {
      return value.trim();
    }
  }
  if (arg && typeof arg === 'object' && 'packageLabel' in arg) {
    const value = (arg as { packageLabel?: unknown }).packageLabel;
    if (typeof value === 'string' && value.trim().length > 0) {
      return `${value.trim()}/...`;
    }
  }
  return undefined;
}

function extractArgFolder(arg: unknown): vscode.WorkspaceFolder | undefined {
  if (arg && typeof arg === 'object' && 'workspaceFolder' in arg) {
    const value = (arg as { workspaceFolder?: unknown }).workspaceFolder;
    if (value && typeof value === 'object' && 'uri' in value) {
      return value as vscode.WorkspaceFolder;
    }
  }
  return undefined;
}

export function createBazelTask(
  folder: vscode.WorkspaceFolder,
  definition: BazelTaskDefinition,
  bazelPath: string,
): vscode.Task {
  const targets = definition.targets ?? [];
  const args: string[] = [
    ...(definition.startupArgs ?? []),
    definition.command,
    ...(definition.args ?? []),
    ...targets,
  ];
  const cwd = definition.cwd
    ? expandPathVariables(definition.cwd, folder.uri.fsPath)
    : folder.uri.fsPath;
  const execution = new vscode.ProcessExecution(bazelPath, args, { cwd });
  const tail = [...(definition.args ?? []), ...targets].join(' ');
  const taskName = targets.length > 0
    ? `${definition.command} ${targets.join(' ')}`.trim()
    : `${definition.command} ${tail}`.trim();
  const task = new vscode.Task(
    definition,
    folder,
    taskName,
    'bazel',
    execution,
    ['$bazel-starlark', '$bazel-starlark-traceback'],
  );
  if (definition.command === 'build') {
    task.group = vscode.TaskGroup.Build;
  } else if (definition.command === 'test') {
    task.group = vscode.TaskGroup.Test;
  }
  return task;
}

export class BazelTaskProvider implements vscode.TaskProvider {
  provideTasks(): vscode.Task[] {
    const folders = vscode.workspace.workspaceFolders;
    if (!folders || folders.length === 0 || !vscode.workspace.isTrusted) {
      return [];
    }
    const tasks: vscode.Task[] = [];
    for (const folder of folders) {
      const config = readPestoConfig(folder);
      const bazelPath = config.server.bazelPath
        ? expandPathVariables(config.server.bazelPath, folder.uri.fsPath)
        : 'bazel';
      tasks.push(
        createBazelTask(
          folder,
          {
            type: BAZEL_TASK_TYPE,
            command: 'build',
            targets: ['//...'],
            startupArgs: config.bazel.startupArgs,
            args: config.bazel.buildArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          folder,
          {
            type: BAZEL_TASK_TYPE,
            command: 'test',
            targets: ['//...'],
            startupArgs: config.bazel.startupArgs,
            args: config.bazel.testArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          folder,
          {
            type: BAZEL_TASK_TYPE,
            command: 'mod',
            args: ['tidy'],
            startupArgs: config.bazel.startupArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          folder,
          {
            type: BAZEL_TASK_TYPE,
            command: 'fetch',
            targets: ['//...'],
            startupArgs: config.bazel.startupArgs,
          },
          bazelPath,
        ),
      );
    }
    return tasks;
  }

  resolveTask(task: vscode.Task): vscode.Task | undefined {
    const definition = task.definition as Partial<BazelTaskDefinition>;
    if (
      definition.type !== BAZEL_TASK_TYPE ||
      typeof definition.command !== 'string' ||
      (definition.targets !== undefined && !Array.isArray(definition.targets))
    ) {
      return undefined;
    }
    const folder =
      task.scope && typeof task.scope !== 'number'
        ? task.scope
        : getWorkspaceFolderForUri();
    if (!folder) {
      return undefined;
    }
    const config = readPestoConfig(folder);
    const bazelPath = config.server.bazelPath
      ? expandPathVariables(config.server.bazelPath, folder.uri.fsPath)
      : 'bazel';
    return createBazelTask(folder, definition as BazelTaskDefinition, bazelPath);
  }
}

export async function resolveTargetForCommand(
  arg?: unknown,
  filter: TargetFilter = 'all',
  placeHolder = 'Select or enter a Bazel target (e.g. //pkg:target)',
): Promise<{ target: string; folder?: vscode.WorkspaceFolder } | undefined> {
  const explicitLabel = extractArgLabel(arg);
  const explicitFolder = extractArgFolder(arg);
  if (explicitLabel) {
    return { target: explicitLabel, folder: explicitFolder ?? getWorkspaceFolderForUri() };
  }

  const editor = vscode.window.activeTextEditor;
  const folder = getWorkspaceFolderForUri(editor?.document.uri);
  if (editor && editor.document.uri.scheme === 'file' && folder) {
    const fileName = editor.document.uri.fsPath.split(/[\\/]/).pop() ?? '';
    if (isBuildFileName(fileName)) {
      const targets = parseBuildFileTargets(editor.document.getText());
      const matchesFilter = (t: ParsedBuildTarget): boolean => {
        if (filter === 'test') {
          return t.isTest;
        }
        if (filter === 'binary') {
          return t.isBinary;
        }
        return true;
      };
      const filtered = targets.filter(matchesFilter);
      const pkg = computePackagePath(
        folder.uri.fsPath,
        vscode.Uri.joinPath(editor.document.uri, '..').fsPath,
      );
      const atCursor = findTargetAtLine(filtered, editor.selection.active.line);
      if (atCursor) {
        return { target: formatTargetLabel(pkg, atCursor.name), folder };
      }
      if (filtered.length === 1 && filtered[0]) {
        return { target: formatTargetLabel(pkg, filtered[0].name), folder };
      }
      if (filtered.length > 1) {
        const picked = await vscode.window.showQuickPick(
          filtered.map((t) => ({
            label: formatTargetLabel(pkg, t.name),
            description: t.ruleKind,
          })),
          { placeHolder },
        );
        if (picked) {
          return { target: picked.label, folder };
        }
        return undefined;
      }
    }
  }

  const input = await vscode.window.showInputBox({
    prompt: placeHolder,
    placeHolder: '//pkg:target',
    validateInput: (value) => (value.trim().length === 0 ? 'Target label is required' : undefined),
  });
  if (!input) {
    return undefined;
  }
  return { target: input.trim(), folder };
}

export async function executeBazelSubcommand(
  subcommand: 'build' | 'test' | 'run',
  arg: unknown,
  log: vscode.LogOutputChannel,
): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    await showNotification(
      'warn',
      `Running "bazel ${subcommand}" requires trusting the workspace.`,
      log,
    );
    return;
  }

  const filter: TargetFilter = subcommand === 'test' ? 'test' : subcommand === 'run' ? 'binary' : 'all';
  const resolved = await resolveTargetForCommand(
    arg,
    filter,
    `Enter the Bazel target to ${subcommand} (e.g. //pkg:target)`,
  );
  if (!resolved) {
    return;
  }
  const folder = resolved.folder ?? getWorkspaceFolderForUri();
  if (!folder) {
    await showNotification('warn', 'Open a Bazel workspace folder to run Bazel tasks.', log);
    return;
  }

  const config = readPestoConfig(folder);
  const bazelPath = config.server.bazelPath
    ? expandPathVariables(config.server.bazelPath, folder.uri.fsPath)
    : 'bazel';
  const extraArgs =
    subcommand === 'build'
      ? config.bazel.buildArgs
      : subcommand === 'test'
        ? config.bazel.testArgs
        : config.bazel.runArgs;

  const task = createBazelTask(
    folder,
    {
      type: BAZEL_TASK_TYPE,
      command: subcommand,
      targets: [resolved.target],
      startupArgs: config.bazel.startupArgs,
      args: extraArgs,
    },
    bazelPath,
  );
  log.info(`Executing Bazel task: ${bazelPath} ${subcommand} ${resolved.target}`);
  await vscode.tasks.executeTask(task);
}

export async function executeBazelModTidy(log: vscode.LogOutputChannel): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    await showNotification(
      'warn',
      'Running "bazel mod tidy" requires trusting the workspace.',
      log,
    );
    return;
  }
  const folder = getWorkspaceFolderForUri();
  if (!folder) {
    await showNotification('warn', 'Open a Bazel workspace folder to run bazel mod tidy.', log);
    return;
  }
  const config = readPestoConfig(folder);
  const bazelPath = config.server.bazelPath
    ? expandPathVariables(config.server.bazelPath, folder.uri.fsPath)
    : 'bazel';
  const task = createBazelTask(
    folder,
    {
      type: BAZEL_TASK_TYPE,
      command: 'mod',
      args: ['tidy'],
      startupArgs: config.bazel.startupArgs,
    },
    bazelPath,
  );
  log.info(`Executing Bazel task: ${bazelPath} mod tidy`);
  await vscode.tasks.executeTask(task);
}

export async function executeBazelFetch(arg: unknown, log: vscode.LogOutputChannel): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    await showNotification(
      'warn',
      'Running "bazel fetch" requires trusting the workspace.',
      log,
    );
    return;
  }
  const explicitTarget = extractArgLabel(arg);
  const target = explicitTarget ?? '//...';
  const folder = extractArgFolder(arg) ?? getWorkspaceFolderForUri();
  if (!folder) {
    await showNotification('warn', 'Open a Bazel workspace folder to run bazel fetch.', log);
    return;
  }
  const config = readPestoConfig(folder);
  const bazelPath = config.server.bazelPath
    ? expandPathVariables(config.server.bazelPath, folder.uri.fsPath)
    : 'bazel';
  const task = createBazelTask(
    folder,
    {
      type: BAZEL_TASK_TYPE,
      command: 'fetch',
      targets: [target],
      startupArgs: config.bazel.startupArgs,
    },
    bazelPath,
  );
  log.info(`Executing Bazel task: ${bazelPath} fetch ${target}`);
  await vscode.tasks.executeTask(task);
}

export async function executePestoCheck(
  extensionPath: string,
  log: vscode.LogOutputChannel,
): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    await showNotification('warn', 'Running "pesto check" requires trusting the workspace.', log);
    return;
  }
  const folder = getWorkspaceFolderForUri();
  if (!folder) {
    await showNotification('warn', 'Open a workspace folder to run pesto check.', log);
    return;
  }
  const config = readPestoConfig(folder);
  const binary = resolveServerBinary({
    extensionPath,
    configuredPath: config.server.serverPath,
    debugEnvPath: process.env.__PESTO_SERVER_DEBUG,
    workspaceFolder: folder.uri.fsPath,
    isTrusted: vscode.workspace.isTrusted,
  });
  if (!binary.found) {
    await showNotification('error', binary.reason, log);
    return;
  }

  const args = buildCheckArgs(config.server, ['.'], folder.uri.fsPath);
  const execution = new vscode.ProcessExecution(binary.path, args, {
    cwd: folder.uri.fsPath,
  });
  const task = new vscode.Task(
    { type: 'shell' },
    folder,
    'check',
    'pesto',
    execution,
    [],
  );
  log.info(`Executing check task: ${binary.path} ${args.join(' ')}`);
  await vscode.tasks.executeTask(task);
}

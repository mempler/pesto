import * as path from 'node:path';
import * as vscode from 'vscode';
import type { Middleware } from 'vscode-languageclient/node';
import {
  computePackagePath,
  findNearestBazelRootSync,
  findTargetAtLine,
  formatTargetLabel,
  isBuildFileName,
  parseBuildFileTargets,
} from './bazel.js';
import { resolveServerBinary } from './binary.js';
import { buildCheckArgs, expandPathVariables } from './config.js';
import { CommandOrigin, readPestoConfig, resolveCommandOrigin, showNotification } from './util.js';

export const BAZEL_TASK_TYPE = 'bazel';

export interface BazelTaskDefinition extends vscode.TaskDefinition {
  type: typeof BAZEL_TASK_TYPE;
  command: string;
  targets?: string[];
  startupArgs?: string[];
  args?: string[];
  cwd?: string;
}

export type TargetFilter = 'all' | 'test' | 'binary';

// The server supplies a label only. Preserve its originating document when
// VS Code invokes a lens after focus has moved elsewhere.
export const provideCodeLenses: Middleware['provideCodeLenses'] = async (document, token, next) => {
  const lenses = await next(document, token);
  for (const lens of lenses ?? []) {
    const command = lens.command;
    if (command?.command === 'pesto.bazelBuild' || command?.command === 'pesto.bazelTest') {
      const targetLabel = command.arguments?.[0];
      if (typeof targetLabel === 'string') {
        command.arguments = [{ targetLabel, buildFileUri: document.uri }];
      }
    }
  }
  return lenses;
};

function extractArgLabel(arg: unknown): string | undefined {
  if (typeof arg === 'string' && arg.trim().length > 0) {
    return arg.trim();
  }
  if (arg && typeof arg === 'object' && 'targetLabel' in arg) {
    const value = arg.targetLabel;
    if (typeof value === 'string' && value.trim().length > 0) {
      return value.trim();
    }
  }
  if (arg && typeof arg === 'object' && 'packageLabel' in arg) {
    const value = arg.packageLabel;
    if (typeof value === 'string' && value.trim().length > 0) {
      return value.trim() === '//' ? '//...' : `${value.trim()}/...`;
    }
  }
  return undefined;
}

function bazelSettings(folder: vscode.WorkspaceFolder) {
  const { bazel, server } = readPestoConfig(folder);
  const bazelPath = expandPathVariables(server.bazelPath ?? '', folder.uri.fsPath) || 'bazel';
  return { bazel, bazelPath };
}

function taskOrigin(folder: vscode.WorkspaceFolder): CommandOrigin {
  return { folder, root: findNearestBazelRootSync(folder.uri.fsPath) ?? folder.uri.fsPath };
}

function createBazelTask(
  { folder, root }: CommandOrigin,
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
    : root;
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
      if (folder.uri.scheme !== 'file') {
        continue;
      }
      const origin = taskOrigin(folder);
      const { bazel, bazelPath } = bazelSettings(folder);
      tasks.push(
        createBazelTask(
          origin,
          {
            type: BAZEL_TASK_TYPE,
            command: 'build',
            targets: ['//...'],
            startupArgs: bazel.startupArgs,
            args: bazel.buildArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          origin,
          {
            type: BAZEL_TASK_TYPE,
            command: 'test',
            targets: ['//...'],
            startupArgs: bazel.startupArgs,
            args: bazel.testArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          origin,
          {
            type: BAZEL_TASK_TYPE,
            command: 'mod',
            args: ['tidy'],
            startupArgs: bazel.startupArgs,
          },
          bazelPath,
        ),
        createBazelTask(
          origin,
          {
            type: BAZEL_TASK_TYPE,
            command: 'fetch',
            targets: ['//...'],
            startupArgs: bazel.startupArgs,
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
    const folders = vscode.workspace.workspaceFolders ?? [];
    const folder = task.scope && typeof task.scope !== 'number'
      ? task.scope
      : folders.length === 1 ? folders[0] : undefined;
    if (!vscode.workspace.isTrusted || !folder || folder.uri.scheme !== 'file') {
      return undefined;
    }
    const { bazelPath } = bazelSettings(folder);
    return createBazelTask(taskOrigin(folder), definition as BazelTaskDefinition, bazelPath);
  }
}

export async function resolveTargetForCommand(
  arg?: unknown,
  filter: TargetFilter = 'all',
  placeHolder = 'Select or enter a Bazel target (e.g. //pkg:target)',
): Promise<(CommandOrigin & { target: string }) | undefined> {
  const active = vscode.window.activeTextEditor;
  const origin = await resolveCommandOrigin(arg);
  if (!origin) {
    return undefined;
  }
  const explicitLabel = extractArgLabel(arg);
  if (explicitLabel) {
    return { ...origin, target: explicitLabel };
  }

  const { root, uri } = origin;
  if (uri && isBuildFileName(path.basename(uri.fsPath))) {
    const editor = active?.document.uri.toString() === uri.toString() ? active : undefined;
    const document = editor?.document ?? await vscode.workspace.openTextDocument(uri);
    const targets = parseBuildFileTargets(document.getText());
    const filtered = targets.filter((target) =>
      filter === 'test' ? target.isTest : filter === 'binary' ? target.isBinary : true,
    );
    const pkg = computePackagePath(root, path.dirname(uri.fsPath));
    const atCursor = editor && findTargetAtLine(filtered, editor.selection.active.line);
    // If the cursor is outside a recognized target (e.g. on a computed
    // name), ask before running even if only one other target is known.
    const selected = atCursor ?? (!editor && filtered.length === 1 ? filtered[0] : undefined);
    if (selected) {
      return { ...origin, target: formatTargetLabel(pkg, selected.name) };
    }
    if (filtered.length > 0) {
      const picked = await vscode.window.showQuickPick(
        filtered.map((target) => ({
          label: formatTargetLabel(pkg, target.name),
          description: target.ruleKind,
        })),
        { placeHolder },
      );
      return picked && { ...origin, target: picked.label };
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
  return { ...origin, target: input.trim() };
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
  const { bazel, bazelPath } = bazelSettings(resolved.folder);
  const extraArgs =
    subcommand === 'build'
      ? bazel.buildArgs
      : subcommand === 'test'
        ? bazel.testArgs
        : bazel.runArgs;

  const task = createBazelTask(
    resolved,
    {
      type: BAZEL_TASK_TYPE,
      command: subcommand,
      targets: [resolved.target],
      startupArgs: bazel.startupArgs,
      args: extraArgs,
    },
    bazelPath,
  );
  log.info(`Executing Bazel task: ${bazelPath} ${subcommand} ${resolved.target}`);
  await vscode.tasks.executeTask(task);
}

export async function executeBazelWorkspaceCommand(
  command: 'mod' | 'fetch',
  arg: unknown,
  log: vscode.LogOutputChannel,
): Promise<void> {
  const displayName = command === 'mod' ? 'mod tidy' : 'fetch';
  if (!vscode.workspace.isTrusted) {
    await showNotification('warn', `Running "bazel ${displayName}" requires trusting the workspace.`, log);
    return;
  }
  const origin = await resolveCommandOrigin(arg);
  if (!origin) {
    return;
  }
  const { bazel, bazelPath } = bazelSettings(origin.folder);
  const task = createBazelTask(
    origin,
    {
      type: BAZEL_TASK_TYPE,
      command,
      ...(command === 'mod' ? { args: ['tidy'] } : { targets: [extractArgLabel(arg) ?? '//...'] }),
      startupArgs: bazel.startupArgs,
    },
    bazelPath,
  );
  log.info(`Executing Bazel task: ${bazelPath} ${displayName} in ${origin.root}`);
  await vscode.tasks.executeTask(task);
}

export async function executePestoCheck(
  extensionPath: string,
  arg: unknown,
  log: vscode.LogOutputChannel,
): Promise<void> {
  if (!vscode.workspace.isTrusted) {
    await showNotification('warn', 'Running "pesto check" requires trusting the workspace.', log);
    return;
  }
  const origin = await resolveCommandOrigin(arg);
  if (!origin) {
    return;
  }
  const { folder, root } = origin;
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
    cwd: root,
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

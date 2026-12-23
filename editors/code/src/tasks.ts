import * as path from 'node:path';
import * as vscode from 'vscode';
import type { Middleware } from 'vscode-languageclient/node';
import {
  computePackagePath,
  findNearestBazelRootSync,
  isBuildFileName,
} from './bazel.js';
import { resolveServerBinary } from './binary.js';
import { buildCheckArgs, expandPathVariables } from './config.js';
import type { PestoClientManager } from './client.js';
import {
  cursorParams, indexClient, IndexedTarget, isBinaryRule, isTestRule,
  requestPage, targetInRoot, validTargetLabel,
} from './workspaceIndex.js';
import { CommandOrigin, readPestoConfig, resolveCommandOrigin, showNotification, workspaceFolderForUri } from './util.js';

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
export const provideCodeLenses: NonNullable<Middleware['provideCodeLenses']> = async (document, token, next) => {
  const workspaceFolder = workspaceFolderForUri(document.uri);
  if (!workspaceFolder && vscode.workspace.workspaceFolders?.length) {
    return [];
  }
  const lenses = await next(document, token);
  for (const lens of lenses ?? []) {
    const command = lens.command;
    if (command?.command === 'pesto.bazelBuild' || command?.command === 'pesto.bazelTest') {
      const targetLabel = command.arguments?.[0];
      if (typeof targetLabel === 'string' && validTargetLabel(targetLabel)) {
        command.arguments = [{ targetLabel, buildFileUri: document.uri, workspaceFolder }];
      } else {
        command.command = '';
        command.arguments = [];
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
      const root = findNearestBazelRootSync(folder.uri.fsPath);
      if (!root) {
        continue;
      }
      const origin = { folder, root };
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
    const { bazel, bazelPath } = bazelSettings(folder);
    return createBazelTask(taskOrigin(folder), {
      ...definition as BazelTaskDefinition,
      startupArgs: definition.startupArgs ?? bazel.startupArgs,
    }, bazelPath);
  }
}

export async function resolveTargetForCommand(
  manager: PestoClientManager,
  arg?: unknown,
  filter: TargetFilter = 'all',
  placeHolder = 'Select or enter a Bazel target (e.g. //pkg:target)',
  cursorOnly = false,
): Promise<(CommandOrigin & { target: string }) | undefined> {
  const active = vscode.window.activeTextEditor;
  const params = active && cursorParams(active);
  const version = active?.document.version;
  const origin = await resolveCommandOrigin(arg);
  if (!origin) {
    return undefined;
  }
  const explicitLabel = extractArgLabel(arg);
  if (explicitLabel) {
    return { ...origin, target: explicitLabel };
  }

  const { root, uri } = origin;
  if (uri && (cursorOnly || isBuildFileName(path.basename(uri.fsPath)))) {
    const client = indexClient(manager, uri);
    const editor = active?.document.uri.toString() === uri.toString() ? active : undefined;
    const pkg = computePackagePath(root, path.dirname(uri.fsPath));
    const matches = (target: IndexedTarget) => targetInRoot(target, root) &&
      (filter === 'test' ? isTestRule(target.ruleKind) :
        filter === 'binary' ? isBinaryRule(target.ruleKind) : true);
    if (client && editor && params) {
      const target = await client.sendRequest<IndexedTarget | null>('pesto/targetAtCursor', params);
      if (version !== editor.document.version) {
        return undefined;
      }
      if (target && matches(target)) {
        return { ...origin, target: target.label };
      }
    }
    if (client && !cursorOnly) {
      const status = manager.statusFor(origin.folder);
      const repository = status?.repositories.find((repo) =>
        vscode.Uri.parse(repo || status.rootUri).fsPath === root);
      if (repository !== undefined) {
        const page = await requestPage(client, { repository, package: pkg });
        const targets = page.targets.filter((t) => t.package === pkg && matches(t));
        // Never silently run an unrelated target on a computed name or
        // when there may be more candidates on the next page.
        if (!editor && page.total === 1 && targets[0] && !page.partial) {
          return { ...origin, target: targets[0].label };
        }
        if (targets.length) {
          const picked = await vscode.window.showQuickPick([
            ...targets.map((target) => ({ label: target.label, description: target.ruleKind, target })),
            { label: 'Enter target manually…', target: undefined },
          ], { placeHolder });
          if (!picked) {
            return undefined;
          }
          if (picked.target) {
            return { ...origin, target: picked.target.label };
          }
        }
      }
    }
  }
  if (cursorOnly) {
    return undefined;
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
  manager: PestoClientManager,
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
    manager,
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
  log.info(`Executing check task: ${binary.path} check in ${root}`);
  await vscode.tasks.executeTask(task);
}

import { execFile } from 'node:child_process';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { expandPathVariables } from './config.js';

export type BinarySource = 'debug' | 'config' | 'bundled' | 'path';

export type BinaryResolutionResult =
  | { found: true; path: string; source: BinarySource }
  | { found: false; searchedPaths: string[]; reason: string };

export interface ResolveServerBinaryOptions {
  extensionPath: string;
  configuredPath?: string;
  debugEnvPath?: string;
  workspaceFolder?: string;
  isTrusted: boolean;
  platform?: NodeJS.Platform;
  envPath?: string;
  homeDir?: string;
  isExecutable?: (candidate: string) => boolean;
}

function defaultIsExecutable(candidate: string): boolean {
  try {
    const stat = fs.statSync(candidate);
    if (!stat.isFile()) {
      return false;
    }
    if (process.platform !== 'win32') {
      fs.accessSync(candidate, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

export function binaryFileName(platform: NodeJS.Platform = process.platform): string {
  return platform === 'win32' ? 'pesto.exe' : 'pesto';
}

export function resolveServerBinary(options: ResolveServerBinaryOptions): BinaryResolutionResult {
  const platform = options.platform ?? process.platform;
  const homeDir = options.homeDir ?? os.homedir();
  const exeName = binaryFileName(platform);
  const paths = platform === 'win32' ? path.win32 : path.posix;
  const checkExecutable = options.isExecutable ?? defaultIsExecutable;
  const searchedPaths: string[] = [];

  if (options.debugEnvPath) {
    const debugPath = expandPathVariables(options.debugEnvPath, options.workspaceFolder, homeDir);
    searchedPaths.push(debugPath);
    if (checkExecutable(debugPath)) {
      return { found: true, path: debugPath, source: 'debug' };
    }
  }

  if (options.isTrusted && options.configuredPath && options.configuredPath.trim().length > 0) {
    let configured = expandPathVariables(options.configuredPath, options.workspaceFolder, homeDir);
    // LSP, CLI tasks and the debug adapter can start with different working
    // directories. Pin a relative override to the folder that supplied it.
    if (!paths.isAbsolute(configured)) {
      if (!options.workspaceFolder) {
        return {
          found: false,
          searchedPaths,
          reason: 'A relative pesto.serverPath requires an open workspace folder.',
        };
      }
      configured = paths.resolve(options.workspaceFolder, configured);
    }
    searchedPaths.push(configured);
    if (checkExecutable(configured)) {
      return { found: true, path: configured, source: 'config' };
    }
    return {
      found: false,
      searchedPaths,
      reason: `Configured pesto.serverPath does not exist or is not executable: ${configured}`,
    };
  }

  const bundledPath = paths.join(options.extensionPath, 'bin', exeName);
  searchedPaths.push(bundledPath);
  if (checkExecutable(bundledPath)) {
    return { found: true, path: bundledPath, source: 'bundled' };
  }

  const rawEnvPath = options.envPath ?? process.env.PATH ?? '';
  if (rawEnvPath) {
    for (const dir of rawEnvPath.split(paths.delimiter)) {
      const trimmedDir = dir.trim();
      if (!trimmedDir) {
        continue;
      }
      const candidate = paths.join(trimmedDir, exeName);
      searchedPaths.push(candidate);
      if (checkExecutable(candidate)) {
        return { found: true, path: candidate, source: 'path' };
      }
    }
  }

  const trustNote =
    !options.isTrusted && options.configuredPath && options.configuredPath.trim().length > 0
      ? ' (pesto.serverPath is ignored in untrusted workspaces)'
      : '';

  return {
    found: false,
    searchedPaths,
    reason: `Could not locate executable "${exeName}" in bundled bin directory or on PATH${trustNote}.`,
  };
}

export function parseVersionString(raw: string): string {
  const trimmed = raw.trim();
  const match = trimmed.match(/v?\d+\.\d+\.\d+(?:[-+][\w.-]+)?/);
  if (match) {
    return match[0].startsWith('v') ? match[0] : `v${match[0]}`;
  }
  return trimmed;
}

export function queryBinaryVersion(binaryPath: string): Promise<string | undefined> {
  return new Promise((resolve) => {
    execFile(binaryPath, ['version'], { timeout: 5000 }, (error, stdout) => {
      if (error) {
        resolve(undefined);
        return;
      }
      const trimmed = stdout.trim();
      resolve(trimmed.length > 0 ? parseVersionString(trimmed) : undefined);
    });
  });
}

import * as fs from 'node:fs';
import * as fsp from 'node:fs/promises';
import * as path from 'node:path';

export const BAZEL_WORKSPACE_MARKERS = [
  'MODULE.bazel',
  'REPO.bazel',
  'WORKSPACE.bazel',
  'WORKSPACE',
] as const;

export type BazelWorkspaceMode = 'bzlmod' | 'workspace' | 'unknown';

export function isBuildFileName(fileName: string): boolean {
  if (fileName === 'BUILD' || fileName === 'BUILD.bazel') {
    return true;
  }
  if (fileName.startsWith('BUILD.') && fileName.length > 'BUILD.'.length) {
    return true;
  }
  if (fileName.endsWith('.BUILD') && fileName.length > '.BUILD'.length) {
    return true;
  }
  if (fileName.endsWith('.BUILD.bazel') && fileName.length > '.BUILD.bazel'.length) {
    return true;
  }
  return false;
}

export function isBazelrcFileName(fileName: string): boolean {
  return (
    fileName === '.bazelrc' ||
    (fileName.endsWith('.bazelrc') && fileName.length > '.bazelrc'.length) ||
    (fileName.startsWith('.bazelrc.') && fileName.length > '.bazelrc.'.length)
  );
}

export function isBazeliskrcFileName(fileName: string): boolean {
  return (
    fileName === '.bazeliskrc' ||
    (fileName.endsWith('.bazeliskrc') && fileName.length > '.bazeliskrc'.length)
  );
}

function toPosixPath(filePath: string): string {
  return filePath.split(path.sep).join('/');
}

export function computePackagePath(workspaceRoot: string, buildFileDir: string): string {
  const rel = path.relative(workspaceRoot, buildFileDir);
  if (!rel || rel === '.') {
    return '';
  }
  return toPosixPath(rel);
}

export function formatTargetLabel(packagePath: string, targetName: string): string {
  return `//${packagePath}:${targetName}`;
}

export function computeLabelForFile(
  workspaceRoot: string,
  filePath: string,
  nearestBuildDir: string,
): string | undefined {
  const relFromWs = path.relative(workspaceRoot, filePath);
  if (relFromWs.startsWith('..') || path.isAbsolute(relFromWs)) {
    return undefined;
  }
  const pkg = computePackagePath(workspaceRoot, nearestBuildDir);
  const relTarget = path.relative(nearestBuildDir, filePath);
  if (!relTarget || relTarget.startsWith('..') || path.isAbsolute(relTarget)) {
    return undefined;
  }
  return formatTargetLabel(pkg, toPosixPath(relTarget));
}

function hasWorkspaceMarkerSync(dir: string): boolean {
  for (const marker of BAZEL_WORKSPACE_MARKERS) {
    try {
      if (fs.statSync(path.join(dir, marker)).isFile()) {
        return true;
      }
    } catch {
      // Ignore missing files.
    }
  }
  return false;
}

async function hasWorkspaceMarker(dir: string): Promise<boolean> {
  for (const marker of BAZEL_WORKSPACE_MARKERS) {
    try {
      const stat = await fsp.stat(path.join(dir, marker));
      if (stat.isFile()) {
        return true;
      }
    } catch {
      // Ignore missing files.
    }
  }
  return false;
}

export function findNearestBazelRootSync(startPath: string): string | undefined {
  let current = path.resolve(startPath);
  try {
    if (!fs.statSync(current).isDirectory()) {
      current = path.dirname(current);
    }
  } catch {
    current = path.dirname(current);
  }

  while (true) {
    if (hasWorkspaceMarkerSync(current)) {
      return current;
    }
    const parent = path.dirname(current);
    if (parent === current) {
      return undefined;
    }
    current = parent;
  }
}

export async function findNearestBazelRoot(startPath: string): Promise<string | undefined> {
  let current = path.resolve(startPath);
  try {
    const stat = await fsp.stat(current);
    if (!stat.isDirectory()) {
      current = path.dirname(current);
    }
  } catch {
    current = path.dirname(current);
  }

  while (true) {
    if (await hasWorkspaceMarker(current)) {
      return current;
    }
    const parent = path.dirname(current);
    if (parent === current) {
      return undefined;
    }
    current = parent;
  }
}

async function fileExists(filePath: string): Promise<boolean> {
  try {
    return (await fsp.stat(filePath)).isFile();
  } catch {
    return false;
  }
}

export async function detectWorkspaceMode(workspaceRoot: string): Promise<BazelWorkspaceMode> {
  if (await fileExists(path.join(workspaceRoot, 'MODULE.bazel'))) {
    return 'bzlmod';
  }
  if (
    (await fileExists(path.join(workspaceRoot, 'WORKSPACE.bazel'))) ||
    (await fileExists(path.join(workspaceRoot, 'WORKSPACE')))
  ) {
    return 'workspace';
  }
  return 'unknown';
}

export async function findNearestBuildDir(
  filePath: string,
  stopAtDir: string,
): Promise<string | undefined> {
  const stopResolved = path.resolve(stopAtDir);
  let current = path.dirname(path.resolve(filePath));

  while (true) {
    try {
      const entries = await fsp.readdir(current, { withFileTypes: true });
      if (entries.some((entry) => entry.isFile() && isBuildFileName(entry.name))) {
        return current;
      }
    } catch {
      // Ignore unreadable directories.
    }

    if (current === stopResolved) {
      return undefined;
    }
    const parent = path.dirname(current);
    if (parent === current) {
      return undefined;
    }
    current = parent;
  }
}

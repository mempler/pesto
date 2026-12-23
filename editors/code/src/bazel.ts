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

export interface ParsedBuildTarget {
  name: string;
  ruleKind: string;
  line: number;
  endLine: number;
  isTest: boolean;
  isBinary: boolean;
}

const NON_TARGET_CALLS = new Set([
  'load',
  'package',
  'exports_files',
  'licenses',
  'glob',
  'select',
]);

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

function isIdentStart(ch: string): boolean {
  const code = ch.charCodeAt(0);
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || code === 95;
}

function isIdentPart(ch: string): boolean {
  const code = ch.charCodeAt(0);
  return isIdentStart(ch) || (code >= 48 && code <= 57);
}

function isWhitespace(ch: string): boolean {
  return ch === ' ' || ch === '\t' || ch === '\r' || ch === '\n';
}

interface ReadStringResult {
  value: string;
  nextIndex: number;
  newlines: number;
}

function readStringLiteral(content: string, start: number): ReadStringResult {
  const quote = content[start];
  if (!quote) {
    return { value: '', nextIndex: start + 1, newlines: 0 };
  }
  const isTriple = content[start + 1] === quote && content[start + 2] === quote;
  const delimLen = isTriple ? 3 : 1;
  let i = start + delimLen;
  let value = '';
  let newlines = 0;

  while (i < content.length) {
    const ch = content[i] ?? '';
    if (ch === '\\' && i + 1 < content.length) {
      const next = content[i + 1] ?? '';
      value += next;
      if (next === '\n') {
        newlines += 1;
      }
      i += 2;
      continue;
    }
    if (ch === '\n') {
      newlines += 1;
    }
    if (isTriple) {
      if (content[i] === quote && content[i + 1] === quote && content[i + 2] === quote) {
        return { value, nextIndex: i + 3, newlines };
      }
    } else if (ch === quote) {
      return { value, nextIndex: i + 1, newlines };
    }
    value += ch;
    i += 1;
  }

  return { value, nextIndex: i, newlines };
}

function skipComment(content: string, start: number): number {
  let i = start;
  while (i < content.length && content[i] !== '\n') {
    i += 1;
  }
  return i;
}

function skipWhitespaceAndComments(
  content: string,
  start: number,
): { index: number; newlines: number } {
  let i = start;
  let newlines = 0;
  while (i < content.length) {
    const ch = content[i] ?? '';
    if (ch === '#') {
      i = skipComment(content, i);
    } else if (isWhitespace(ch)) {
      if (ch === '\n') {
        newlines += 1;
      }
      i += 1;
    } else {
      break;
    }
  }
  return { index: i, newlines };
}

function extractTopLevelNameArg(content: string, openParenIndex: number): {
  name?: string;
  endIndex: number;
  newlines: number;
} {
  let i = openParenIndex + 1;
  let depth = 1;
  let newlines = 0;
  let name: string | undefined;

  while (i < content.length && depth > 0) {
    const ch = content[i] ?? '';
    if (ch === '#') {
      i = skipComment(content, i);
      continue;
    }
    if (ch === '"' || ch === "'") {
      const str = readStringLiteral(content, i);
      i = str.nextIndex;
      newlines += str.newlines;
      continue;
    }
    if (ch === '\n') {
      newlines += 1;
      i += 1;
      continue;
    }
    if (ch === '(' || ch === '[' || ch === '{') {
      depth += 1;
      i += 1;
      continue;
    }
    if (ch === ')' || ch === ']' || ch === '}') {
      depth -= 1;
      i += 1;
      continue;
    }

    if (depth === 1 && isIdentStart(ch)) {
      const identStart = i;
      i += 1;
      while (i < content.length && isIdentPart(content[i] ?? '')) {
        i += 1;
      }
      const ident = content.slice(identStart, i);
      if (ident === 'name' && name === undefined) {
        const afterIdent = skipWhitespaceAndComments(content, i);
        i = afterIdent.index;
        newlines += afterIdent.newlines;
        if (content[i] === '=' && content[i + 1] !== '=') {
          const afterEq = skipWhitespaceAndComments(content, i + 1);
          i = afterEq.index;
          newlines += afterEq.newlines;
          const quote = content[i];
          if (quote === '"' || quote === "'") {
            const str = readStringLiteral(content, i);
            const next = skipWhitespaceAndComments(content, str.nextIndex).index;
            // Do not turn a prefix of a computed name or an escape sequence
            // we cannot decode into a command for a different target.
            if ((content[next] === ',' || content[next] === ')') &&
                !content.slice(i, str.nextIndex).includes('\\')) {
              name = str.value;
            }
            i = str.nextIndex;
            newlines += str.newlines;
          }
        }
      }
      continue;
    }

    i += 1;
  }

  return { name: depth === 0 ? name : undefined, endIndex: i, newlines };
}

export function parseBuildFileTargets(content: string): ParsedBuildTarget[] {
  const targets: ParsedBuildTarget[] = [];
  let i = 0;
  let line = 0;
  let atLineStart = true;

  while (i < content.length) {
    const ch = content[i] ?? '';

    if (ch === '#') {
      i = skipComment(content, i);
      continue;
    }

    if (ch === '\n') {
      line += 1;
      atLineStart = true;
      i += 1;
      continue;
    }

    if (ch === '\r') {
      i += 1;
      continue;
    }

    if (atLineStart && (ch === ' ' || ch === '\t')) {
      // Indented statement: skip rest of line outside top-level calls.
      i += 1;
      continue;
    }

    if (atLineStart && isIdentStart(ch)) {
      const identStart = i;
      const startLine = line;
      i += 1;
      while (i < content.length && isIdentPart(content[i] ?? '')) {
        i += 1;
      }
      const ruleKind = content.slice(identStart, i);
      const afterIdent = skipWhitespaceAndComments(content, i);
      if (content[afterIdent.index] === '(') {
        const callLine = startLine;
        const call = extractTopLevelNameArg(content, afterIdent.index);
        line += afterIdent.newlines + call.newlines;
        i = call.endIndex;
        atLineStart = false;
        if (!NON_TARGET_CALLS.has(ruleKind) && call.name !== undefined && call.name.length > 0) {
          targets.push({
            name: call.name,
            ruleKind,
            line: callLine,
            endLine: line,
            isTest: ruleKind.endsWith('_test') || ruleKind === 'test_suite',
            isBinary: ruleKind.endsWith('_binary') || ruleKind === 'run_binary',
          });
        }
        continue;
      }
      line += afterIdent.newlines;
      i = afterIdent.index;
      atLineStart = false;
      continue;
    }

    if (ch === '"' || ch === "'") {
      const str = readStringLiteral(content, i);
      i = str.nextIndex;
      line += str.newlines;
      atLineStart = false;
      continue;
    }

    if (ch === '(' || ch === '[' || ch === '{') {
      const match = ch === '(' ? ')' : ch === '[' ? ']' : '}';
      let depth = 1;
      i += 1;
      while (i < content.length && depth > 0) {
        const inner = content[i] ?? '';
        if (inner === '#') {
          i = skipComment(content, i);
        } else if (inner === '"' || inner === "'") {
          const str = readStringLiteral(content, i);
          i = str.nextIndex;
          line += str.newlines;
        } else if (inner === '\n') {
          line += 1;
          i += 1;
        } else if (inner === ch) {
          depth += 1;
          i += 1;
        } else if (inner === match) {
          depth -= 1;
          i += 1;
        } else {
          i += 1;
        }
      }
      atLineStart = false;
      continue;
    }

    atLineStart = false;
    i += 1;
  }

  return targets;
}

export function findTargetAtLine(
  targets: readonly ParsedBuildTarget[],
  line: number,
): ParsedBuildTarget | undefined {
  return targets.find((target) => line >= target.line && line <= target.endLine);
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

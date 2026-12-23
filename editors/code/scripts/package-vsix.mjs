import { execFileSync } from 'node:child_process';
import {
  constants, copyFileSync, mkdirSync, mkdtempSync, readFileSync,
  readdirSync, renameSync, rmSync, writeFileSync,
} from 'node:fs';
import { join, resolve } from 'node:path';
import { parseArgs } from 'node:util';

const root = resolve(import.meta.dirname, '..');
const host = process.platform + '-' + process.arch;

export function executableName(target) {
  return target === 'win32-x64' ? 'pesto.exe' : 'pesto';
}

// Check the actual binary before running it. A native runner can still have
// an old cross-compiled binary in bin/, or run a foreign binary via emulation.
export function binaryTarget(bytes) {
  if (bytes.length >= 32 && bytes.readUInt32LE(0) === 0xfeedfacf) {
    switch (bytes.readUInt32LE(4)) {
      case 0x01000007: return 'darwin-x64';
      case 0x0100000c: return 'darwin-arm64';
    }
  }
  if (bytes.length >= 64 && bytes.toString('latin1', 0, 6) === '\x7fELF\x02\x01') {
    switch (bytes.readUInt16LE(18)) {
      case 62: return 'linux-x64';
      case 183: return 'linux-arm64';
    }
  }
  if (bytes.length >= 64 && bytes.toString('ascii', 0, 2) === 'MZ') {
    const pe = bytes.readUInt32LE(0x3c);
    if (pe + 6 <= bytes.length && bytes.readUInt32LE(pe) === 0x4550 && bytes.readUInt16LE(pe + 4) === 0x8664) {
      return 'win32-x64';
    }
  }
  throw new Error('Unsupported or truncated Pesto executable');
}

export function validateTarget(target, runner, bytes) {
  const actual = binaryTarget(bytes);
  if (target !== runner || target !== actual) {
    throw new Error('VSIX target ' + target + ' requires a matching host and CLI, got ' + runner + ' and ' + actual);
  }
}

async function packageVSIX() {
  const { values } = parseArgs({ options: {
    target: { type: 'string', default: host },
    binary: { type: 'string', default: join(root, 'bin', executableName(host)) },
    out: { type: 'string', default: root },
  } });
  const { target, binary, out } = values;
  const manifest = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
  const name = [manifest.name, target, manifest.version].join('-');
  const output = resolve(out, name + '.vsix');
  mkdirSync(resolve(out), { recursive: true });
  const temp = mkdtempSync(resolve(out, '.pesto-'));
  try {
    const stage = join(temp, 'extension');
    const exe = join(stage, 'bin', executableName(target));
    mkdirSync(join(stage, 'bin'), { recursive: true });
    copyFileSync(binary, exe);
    validateTarget(target, host, readFileSync(exe));
    const version = execFileSync(exe, ['version'], { encoding: 'utf8', timeout: 10000 }).trim();
    if (version !== 'pesto version: v' + manifest.version) {
      throw new Error('Expected Pesto ' + manifest.version + ', got ' + version);
    }

    // Only copy runtime files. Build directly into this empty directory so
    // stale binaries, source maps and local configuration cannot be bundled.
    for (const dir of ['assets', 'syntaxes', 'walkthrough']) {
      mkdirSync(join(stage, dir));
    }
    const guides = manifest.contributes.walkthroughs.flatMap(guide =>
      guide.steps.map(step => step.media.markdown));
    const syntaxes = readdirSync(join(root, 'syntaxes')).filter(file => /\.(json|license)$/.test(file));
    for (const file of ['.vscodeignore', 'README.md', 'CHANGELOG.md', 'LICENSE', manifest.icon, ...new Set(guides), ...syntaxes.map(f => 'syntaxes/' + f)]) {
      copyFileSync(join(root, file), join(stage, file));
    }
    delete manifest.scripts;
    delete manifest.devDependencies;
    writeFileSync(join(stage, 'package.json'), JSON.stringify(manifest, null, 2));
    execFileSync(process.execPath, ['esbuild.mjs', '--production', '--outfile=' + join(stage, 'dist', 'main.js')],
      { cwd: root, stdio: 'inherit' });

    const { createVSIX } = await import('@vscode/vsce');
    const packagePath = join(temp, name + '.vsix');
    await createVSIX({ cwd: stage, target, packagePath, dependencies: false });
    // Preserve the last successful local package when rebuilding the same version.
    try {
      copyFileSync(output, resolve(out, name + '.previous-' + Date.now() + '.vsix'), constants.COPYFILE_EXCL);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
    renameSync(packagePath, output);
    console.log(output);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  await packageVSIX();
}

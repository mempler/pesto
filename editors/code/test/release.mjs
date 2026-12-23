// The release workflow installs the pinned VS Code test downloader in a
// separate directory. Keep downloaded editors out of the source tree.
import { execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { join } from 'node:path';

const tools = join(process.env.RUNNER_TEMP, 'pesto-tools');
const { downloadAndUnzipVSCode } = createRequire(join(tools, 'package.json'))('@vscode/test-electron');
const manifest = createRequire(import.meta.url)('../package.json');
const minimum = manifest.engines.vscode.replace(/^\^/, '');
const vsix = process.argv[2];
if (!vsix) throw new Error('Expected the verified VSIX path');

for (const version of [minimum, 'stable']) {
  const app = await downloadAndUnzipVSCode({ version, cachePath: join(tools, 'vscode-' + version) });
  const command = [process.execPath, join(import.meta.dirname, 'installed.mjs'), vsix, app];
  if (process.platform === 'linux') command.unshift('xvfb-run', '-a');
  execFileSync(command[0], command.slice(1), { stdio: 'inherit' });
}

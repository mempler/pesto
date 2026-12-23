import fs from 'node:fs';
import path from 'node:path';

export function resolveHost(app, platform = process.platform) {
  // test-electron 2.x returns the old executable name for current macOS builds.
  if (platform === 'darwin' && path.basename(app) === 'Electron' && !fs.existsSync(app)) {
    app = path.join(path.dirname(app), 'Code');
  }
  const code = fs.realpathSync(app);
  const dir = path.dirname(code);
  const relative = platform === 'darwin' ? '../Resources/app/out/cli.js' : 'resources/app/out/cli.js';
  let cli = path.resolve(dir, relative);
  if (platform === 'win32' && !fs.existsSync(cli)) {
    // Recent Windows archives store resources under the short commit hash.
    const candidates = fs.readdirSync(dir)
      .filter(name => /^[a-f0-9]{10}$/.test(name))
      .map(name => path.join(dir, name, relative))
      .filter(file => fs.existsSync(file));
    if (candidates.length !== 1) {
      throw new Error('Expected one VS Code CLI under ' + dir + ', found ' + candidates.length);
    }
    cli = candidates[0];
  }
  return { code, cli: fs.realpathSync(cli) };
}

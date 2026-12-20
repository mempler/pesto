import * as esbuild from 'esbuild';
import * as path from 'node:path';

const args = process.argv.slice(2);
const production = args.includes('--production');
const watch = args.includes('--watch');
const outfileArg = args.find((arg) => arg.startsWith('--outfile='));
const outfile = outfileArg ? outfileArg.slice('--outfile='.length) : path.join('dist', 'main.js');

/** @type {import('esbuild').BuildOptions} */
const buildOptions = {
  entryPoints: ['src/main.ts'],
  bundle: true,
  outfile,
  external: ['vscode'],
  format: 'cjs',
  platform: 'node',
  target: 'node22',
  sourcemap: !production,
  minify: production,
  logLevel: 'info',
  mainFields: ['module', 'main'],
};

async function main() {
  if (watch) {
    const ctx = await esbuild.context(buildOptions);
    await ctx.watch();
  } else {
    await esbuild.build(buildOptions);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});

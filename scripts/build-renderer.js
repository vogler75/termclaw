'use strict';
// Bundles the renderer (xterm.js + UI) with esbuild. The Rust app embeds dist/renderer.{js,css}.
const esbuild = require('esbuild');
const path = require('path');

const root = path.join(__dirname, '..');
const watch = process.argv.includes('--watch');

async function main() {
  const renderer = {
    entryPoints: [path.join(root, 'src/renderer/app.js')],
    bundle: true,
    outfile: path.join(root, 'dist/renderer.js'),
    format: 'iife',
    platform: 'browser',
    target: 'chrome130',
    sourcemap: true,
    loader: { '.css': 'css' },
    logLevel: 'info',
  };
  if (watch) {
    const ctx = await esbuild.context(renderer);
    await ctx.watch();
  } else {
    await esbuild.build(renderer);
  }
}
main().catch((e) => { console.error(e); process.exit(1); });

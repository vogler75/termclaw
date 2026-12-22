'use strict';
// Run with node test-e2e/terminal-input.js. Exercise xterm without a live shell or system clipboard.
const assert = require('node:assert/strict');
const { build } = require('esbuild');
const { openBrowser } = require('./launch');

async function run() {
  const bundle = await build({
    entryPoints: ['src/renderer/terms.js'], bundle: true, globalName: 'views',
    write: false, outfile: 'terms.js',
  });
  const browser = await openBrowser();
  try {
    const page = await browser.newPage();
    await page.setContent('<div id="modal-root"></div><div id="toast-root"></div>');
    for (const file of bundle.outputFiles) {
      if (file.path.endsWith('.css')) await page.addStyleTag({ content: file.text });
      else await page.addScriptTag({ content: file.text });
    }
    const url = 'https://example.org/a_(b)?first=1&second=2#end';
    await page.evaluate(async url => {
      window.calls = [];
      window.termclaw = { call: async (...args) => { calls.push(args); } };
      window.view = new views.TermView('test', { isMac: false });
      view.el.style.cssText = 'height:300px;width:300px';
      view.attach(document.body);
      view.doFit();
      view.focus();
      await new Promise(resolve => view.term.write(url + '\r\n\x1b]8;;' + url + '\x07label\x1b]8;;\x07', resolve));
      view.term.select(0, 0, 5);
    }, url);
    await page.keyboard.press('Control+c');
    await page.evaluate(() => view.term.select(0, 0, 5));
    await page.keyboard.press('Control+Shift+c');
    await page.keyboard.press('Control+Shift+v');
    const actions = await page.evaluate(() => calls.filter(c => c[0] !== 'resize'));
    assert.deepEqual(actions, [['write', 'test', '\x03'], ['copy', 'https'], ['paste']]);
    const box = await page.locator('.xterm-screen').boundingBox();
    const [cols, rows] = await page.evaluate(() => [view.term.cols, view.term.rows]);
    const row = Math.ceil(url.length / cols);
    for (const y of [row, row + 1]) {
      const x = box.x + 2 * box.width / cols;
      const top = box.y + (y - 0.5) * box.height / rows;
      await page.mouse.move(x, top);
      await page.mouse.click(x, top);
      if (y > row) await page.getByRole('button', { name: 'Open' }).click({ timeout: 3000 });
    }
    assert.deepEqual(await page.evaluate(() => calls.filter(c => c[0] === 'openExternal')),
      [['openExternal', url], ['openExternal', url]]);
    console.log('Terminal input and links passed');
  } finally {
    await browser.close();
  }
}
run().catch(e => { console.error(e); process.exitCode = 1; });

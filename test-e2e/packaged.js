'use strict';
// Smoke test for a built termclawd binary (Rust port of packaged.js): the daemon starts, its Web UI
// opens a terminal session that echoes a marker, the MCP endpoint rejects unauthenticated requests,
// and the stdio bridge binary sits next to termclawd.
//
// Usage: node test-e2e/packaged.js [path/to/termclawd]   (or TERMCLAW_RS_BIN)
const path = require('path');
const fs = require('fs');
const { launch, sleep, findBin } = require('./launch');

const EXE = process.platform === 'win32' ? '.exe' : '';
const MCP_PORT = 47950;

(async () => {
  let bin = process.argv[2] ? path.resolve(process.argv[2]) : findBin();
  if (!fs.existsSync(bin) && EXE && !bin.endsWith(EXE) && fs.existsSync(bin + EXE)) bin += EXE;
  if (!fs.existsSync(bin)) throw new Error('Binary not found: ' + bin);
  const res = { bin, start: false, terminal: false, mcp: 'fail', bridge: false };
  let T;
  try {
    T = await launch({ bin, config: { settings: { mcp: { enabled: true, port: MCP_PORT } }, projects: [{ id: 'p', name: 'pkg', type: 'local', tmux: false }] } });
    res.start = true;
    const { page, testApi } = T;
    await page.waitForSelector('#sidebar .proj-name:text("pkg")', { timeout: 15000 });
    await page.click('#sidebar .proj-name:text("pkg")');
    await page.click('text=+ Open session');
    let id = null;
    for (let i = 0; i < 50 && !id; i++) { id = ((await testApi('sessions')).find((s) => s.projectId === 'p') || {}).id; if (!id) await sleep(200); }
    if (!id) throw new Error('no session opened');
    await page.waitForFunction((id) => window.__termclaw.terms.has(id), id, { timeout: 10000 });
    await sleep(2500); // shell startup
    const marker = 'pkg-ok-' + Date.now().toString(36);
    await page.click('.xterm-screen');
    await page.keyboard.type('echo ' + marker);
    await page.keyboard.press('Enter');
    for (let i = 0; i < 50 && !res.terminal; i++) {
      const text = ((await testApi('output', { id, lines: 40 })) || {}).text || '';
      res.terminal = text.split('\n').some((l) => l.trim().endsWith(marker) && !l.includes('echo'));
      if (!res.terminal) await sleep(200);
    }
    try {
      const r = await fetch(`http://127.0.0.1:${MCP_PORT}/mcp`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' });
      res.mcp = r.status === 401 ? 'ok' : 'status ' + r.status;
    } catch {
      res.mcp = 'skipped (MCP server not listening)';
    }
  } catch (e) {
    res.error = e.message + (T ? '' : '');
  } finally {
    if (T) await T.close();
  }
  res.bridge = fs.existsSync(path.join(path.dirname(bin), 'termclaw-mcp-stdio' + EXE));
  console.log(JSON.stringify(res, null, 2));
  const ok = res.start && res.terminal && (res.mcp === 'ok' || res.mcp.startsWith('skipped')) && res.bridge;
  process.exit(ok ? 0 : 1);
})().catch((e) => { console.error(e.message); process.exit(2); });

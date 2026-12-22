'use strict';
// Shared helper for the Rust port: starts the headless `termclawd` binary with an isolated data
// directory, enables its Web UI on a random port with a known token, and drives that Web UI
// with Chromium via Playwright. Builds nothing.
//
// Environment:
//   TERMCLAW_RS_BIN=path               termclawd binary (default termclaw-rs/target/debug/termclawd)
//   TERMCLAW_E2E_BROWSER_CHANNEL=name  Playwright channel (default: bundled Chromium, then chrome, msedge)
//   TERMCLAW_E2E_HEADED=1              show the browser window
//   TERMCLAW_E2E_MAIN_LOG=path         append termclawd stdout/stderr there (the web token is redacted)
const { chromium } = require('playwright-core');
const { spawn } = require('child_process');
const crypto = require('crypto');
const path = require('path');
const net = require('net');
const fs = require('fs');
const os = require('os');

const ROOT = path.join(__dirname, '..');
const EXE = process.platform === 'win32' ? '.exe' : '';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function findBin() {
  const bin = process.env.TERMCLAW_RS_BIN || path.join(ROOT, 'termclaw-rs', 'target', 'debug', 'termclawd' + EXE);
  if (!fs.existsSync(bin)) throw new Error(`termclawd binary not found at ${bin} (build it with "cargo build -p termclawd" in termclaw-rs, or set TERMCLAW_RS_BIN)`);
  return bin;
}

function freePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.unref();
    s.on('error', reject);
    s.listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => resolve(port)); });
  });
}

function portOpen(port) {
  return new Promise((resolve) => {
    const s = net.connect({ port, host: '127.0.0.1' });
    s.once('connect', () => { s.destroy(); resolve(true); });
    s.once('error', () => resolve(false));
  });
}

async function openBrowser() {
  const headless = process.env.TERMCLAW_E2E_HEADED !== '1';
  const wanted = process.env.TERMCLAW_E2E_BROWSER_CHANNEL;
  const tries = wanted ? [wanted] : [undefined, 'chrome', 'msedge'];
  let last;
  for (const channel of tries) {
    try { return await chromium.launch({ headless, ...(channel ? { channel } : {}) }); } catch (e) { last = e; }
  }
  throw new Error('Could not start a Chromium browser (install one with "npx playwright-core install chromium" or set TERMCLAW_E2E_BROWSER_CHANNEL): ' + (last && last.message));
}

/**
 * Starts termclawd + a browser logged in to its Web UI.
 * @param {object} o
 * @param {object} [o.config]  config.json content (settings/projects/hosts); web settings and webToken are filled in
 * @param {string} [o.dataDir] reuse an existing data dir (config is merged into what is there)
 * @param {object} [o.env]     extra environment for termclawd
 */
async function launch({ config, env = {}, dataDir, bin } = {}) {
  bin = bin || findBin();
  const dir = dataDir || fs.mkdtempSync(path.join(os.tmpdir(), 'termclaw-rs-e2e-'));
  const cfgPath = path.join(dir, 'config.json');
  let cfg = {};
  if (fs.existsSync(cfgPath)) { try { cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8')); } catch { cfg = {}; } }
  if (config) cfg = { ...cfg, ...config, settings: { ...(cfg.settings || {}), ...(config.settings || {}) } };
  cfg.settings = cfg.settings || {};
  const prevWeb = cfg.settings.web || {};
  const port = (dataDir && prevWeb.port) || await freePort();
  cfg.settings.web = { ...prevWeb, enabled: true, port, bind: '127.0.0.1' };
  cfg.webToken = cfg.webToken || crypto.randomBytes(24).toString('hex');
  const token = cfg.webToken;
  fs.writeFileSync(cfgPath, JSON.stringify(cfg, null, 2));
  const mcpPort = (cfg.settings.mcp && cfg.settings.mcp.port) || 47900;

  const proc = spawn(bin, [], {
    cwd: ROOT, // the web server looks for src/renderer + dist next to the exe or the cwd
    env: { ...process.env, TERMCLAW_USER_DATA: dir, TERMCLAW_TEST_MODE: '1', TERMCLAW_NO_DESKTOP_NOTIFICATIONS: '1', TERMCLAW_NO_RESTORE: '1', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const redact = (s) => s.split(token).join('<token>');
  const log = process.env.TERMCLAW_E2E_MAIN_LOG ? fs.createWriteStream(process.env.TERMCLAW_E2E_MAIN_LOG, { flags: 'a' }) : null;
  let output = '';
  let listening = false;
  let exited = null;
  const onData = (d) => {
    const s = redact(d.toString());
    output = (output + s).slice(-20000);
    if (/Web UI listening/.test(s)) listening = true;
    if (log) log.write(s);
  };
  proc.stdout.on('data', onData);
  proc.stderr.on('data', onData);
  proc.on('exit', (code, sig) => { exited = { code, sig }; if (log) log.write(`\n[termclawd exited: code=${code} signal=${sig}]\n`); });

  const end = Date.now() + 30000;
  while (!listening && Date.now() < end) {
    if (exited) throw new Error(`termclawd exited early (code=${exited.code} signal=${exited.sig}):\n${output.slice(-3000)}`);
    if (await portOpen(port)) break;
    await sleep(100);
  }
  if (!listening && !(await portOpen(port))) { proc.kill('SIGKILL'); throw new Error(`termclawd Web UI did not come up on port ${port}:\n${output.slice(-3000)}`); }

  const base = `http://127.0.0.1:${port}`;
  const post = async (p, body) => {
    const r = await fetch(base + p, { method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer ' + token }, body: JSON.stringify(body) });
    const text = await r.text();
    let j;
    try { j = JSON.parse(text); } catch { throw new Error(`${p} ${r.status}: ${text.slice(0, 300)}`); }
    if (j && j.error !== undefined && j.error !== null) throw new Error(typeof j.error === 'string' ? j.error : JSON.stringify(j.error));
    if (!r.ok) throw new Error(`${p} ${r.status}: ${text.slice(0, 300)}`);
    return j.result;
  };
  const testApi = (op, args = {}) => post('/test-api', { op, ...args });
  const api = (method, ...args) => post('/api', { method, args });

  const browser = await openBrowser();
  const context = await browser.newContext({ viewport: { width: 1400, height: 900 } });
  await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: base }).catch(() => {});
  const page = await context.newPage();
  const errors = [];
  page.on('console', (m) => {
    if (m.type() !== 'error') return;
    const u = m.location() && m.location().url;
    // The browser asks for /favicon.ico on its own (the Electron window never did); termclawd answers 404.
    if (u && /\/favicon\.ico$/.test(u)) return;
    errors.push(m.text());
    if (u && /Failed to load resource/.test(m.text())) (errors.failedAt || (errors.failedAt = [])).push(u.replace(/([?&]token=)[^&]+/, '$1…'));
  });
  page.on('pageerror', (e) => errors.push(String(e)));
  // Console "Failed to load resource" lines carry no URL; keep the failed URLs (token removed) next to them.
  const failed = [];
  page.on('response', (r) => { if (r.status() >= 400) failed.push(`${r.status()} ${r.request().method()} ${r.url().replace(/([?&]token=)[^&]+/, '$1…')}`); });
  errors.failed = failed;
  await page.goto(`${base}/?token=${token}`);
  await page.waitForFunction(() => window.__termclaw && window.__termclaw.S, null, { timeout: 30000 });

  let closed = false;
  const close = async () => {
    if (closed) return;
    closed = true;
    await browser.close().catch(() => {});
    if (!exited) {
      proc.kill('SIGTERM');
      const t = Date.now() + 8000;
      while (!exited && Date.now() < t) await sleep(100);
      if (!exited) proc.kill('SIGKILL');
      const t2 = Date.now() + 3000;
      while (!exited && Date.now() < t2) await sleep(50);
    }
    if (log) log.end();
  };

  return { page, context, browser, testApi, api, close, dir, port, base, mcpPort, errors, proc, bin, output: () => output, exited: () => exited, token: () => token };
}

module.exports = { launch, openBrowser, sleep, findBin, freePort, portOpen, ROOT };

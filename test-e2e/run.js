'use strict';
// End-to-end acceptance test for the Rust port: drives the headless `termclawd` binary through its
// Web UI with Playwright (Chromium). Port of run.js; main-process access (`globalThis.__termclaw`
// in Electron) is replaced by the token-protected `/test-api` and `/api` endpoints of termclawd.
//
// Builds nothing: run `cargo build -p termclawd` in termclaw-rs first (or set TERMCLAW_RS_BIN).
//
// Optional environment:
//   TERMCLAW_RS_BIN=path              termclawd binary
//   TERMCLAW_E2E_SSH=user@host:port   SSH target with key auth and tmux (enables SSH/tmux/forward tests)
//   TERMCLAW_E2E_WSL=Ubuntu           WSL distribution with tmux (Windows only)
//   TERMCLAW_E2E_OPENCODE=1           OpenCode agent test (needs a working model)
//   TERMCLAW_E2E_OPENCODE_MODEL=p/id  model for that test (default: OpenCode's default model)
//   TERMCLAW_E2E_DOCKER=1             Docker tab smoke test (needs a Docker engine)
//   TERMCLAW_E2E_APM=1                APM package test
//   TERMCLAW_E2E_ONLY=regex           run only the steps whose name matches (others are skipped)
//   TERMCLAW_E2E_SHOTS=dir            write screenshots there (default test-e2e/shots)
const assert = require('assert');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { spawnSync } = require('child_process');
const { launch, sleep } = require('./launch');

const IS_WIN = process.platform === 'win32';
const IS_MAC = process.platform === 'darwin';
const SHOTS = process.env.TERMCLAW_E2E_SHOTS || path.join(__dirname, 'shots');
fs.mkdirSync(SHOTS, { recursive: true });
const MCP_PORT = 47000 + Math.floor(Math.random() * 800);

const sshSpec = process.env.TERMCLAW_E2E_SSH ? /^(?:(.+)@)?([^:]+)(?::(\d+))?$/.exec(process.env.TERMCLAW_E2E_SSH) : null;
const SSH = sshSpec ? { user: sshSpec[1] || '', hostname: sshSpec[2], port: Number(sshSpec[3] || 22) } : null;
const WSL = IS_WIN ? process.env.TERMCLAW_E2E_WSL : null;
const OPENCODE = process.env.TERMCLAW_E2E_OPENCODE === '1';
const OPENCODE_MODEL = (() => {
  const v = process.env.TERMCLAW_E2E_OPENCODE_MODEL || '';
  const i = v.indexOf('/');
  return i > 0 ? { providerID: v.slice(0, i), id: v.slice(i + 1) } : undefined;
})();
const DOCKER = process.env.TERMCLAW_E2E_DOCKER === '1';
const RUN = 'r' + Date.now().toString(36).slice(-5);

const results = [];
let onFail = null; // set once the page exists: screenshot of the failed step
const ONLY = process.env.TERMCLAW_E2E_ONLY ? new RegExp(process.env.TERMCLAW_E2E_ONLY, 'i') : null;
async function step(name, fn, { skip } = {}) {
  if (!skip && ONLY && !ONLY.test(name)) skip = 'TERMCLAW_E2E_ONLY';
  if (skip) { results.push({ name, status: 'skip', info: skip }); console.log(`- SKIP ${name} (${skip})`); return; }
  const t = Date.now();
  try {
    await fn();
    results.push({ name, status: 'pass', ms: Date.now() - t });
    console.log(`✓ ${name} (${Date.now() - t} ms)`);
  } catch (e) {
    results.push({ name, status: 'fail', error: e.stack || String(e) });
    console.log(`✗ ${name}\n   ${String(e.message || e).split('\n').join('\n   ')}`);
    if (onFail) await onFail('fail-' + results.length);
  }
}

async function waitFor(fn, { timeout = 15000, interval = 200, msg = 'condition' } = {}) {
  const end = Date.now() + timeout;
  let last;
  while (Date.now() < end) {
    try { last = await fn(); if (last) return last; } catch (e) { last = e; }
    await sleep(interval);
  }
  throw new Error(`Timeout waiting for ${msg}${last instanceof Error ? ': ' + last.message : ''}`);
}

function sshRun(script) {
  const args = ['-o', 'BatchMode=yes', '-p', String(SSH.port), (SSH.user ? SSH.user + '@' : '') + SSH.hostname, script];
  const r = spawnSync('ssh', args, { encoding: 'utf8', timeout: 20000 });
  return (r.stdout || '') + (r.stderr || '');
}

// Core helpers over the test API (the Electron suite evaluated these in the main process).
const M = (t) => ({
  sessions: (projectId) => t.testApi('sessions', projectId ? { projectId } : {}),
  output: async (id, lines = 60) => { try { return (await t.testApi('output', { id, lines })).text; } catch { return null; } },
  outputSince: (id, since) => t.testApi('output', { id, since }),
  send: (id, text) => t.testApi('send', { id, text }),
  write: (id, data) => t.testApi('write', { id, data }),
  status: async (id) => { try { return await t.testApi('status', { id }); } catch { return null; } },
  info: async (id) => { try { return await t.testApi('info', { id }); } catch { return null; } },
  open: (pid, opts) => t.testApi('open', { projectId: pid, opts: opts || {} }),
  close: (id, killTmux) => t.testApi('close', { id, killTmux: !!killTmux }),
  find: async (pid, name) => { const s = (await t.testApi('sessions', { projectId: pid })).find((x) => x.name === name); return s ? s.id : null; },
  projects: async () => (await t.testApi('storeGet', { key: 'projects' })) || [],
  project: async (id) => ((await t.testApi('storeGet', { key: 'projects' })) || []).find((p) => p.id === id),
  // Changes fields of a saved project through the API (Electron mutated the store object directly).
  patchProject: async (id, patch) => {
    const p = ((await t.testApi('storeGet', { key: 'projects' })) || []).find((x) => x.id === id);
    if (!p) throw new Error('No project ' + id);
    return t.api('saveProject', { ...p, ...(typeof patch === 'function' ? patch(p) : patch) });
  },
  notificationLog: async () => (await t.testApi('notificationLog')) || [],
  audit: async () => (await t.api('auditList')) || [],
});

const cfgBase = () => {
  const projects = [
    { id: 'p-local', name: 'lokal', type: 'local', tmux: false, thresholdSec: 2, directory: '', commands: [{ name: 'Hallo', command: 'echo saved-cmd-ok' }], terminals: [{ name: 'dev', command: '' }, { name: 'rev', command: '' }] },
  ];
  const hosts = [];
  if (SSH) {
    hosts.push({ id: 'h1', name: 'devbox', hostname: SSH.hostname, port: SSH.port, user: SSH.user, workspace: `~/termclaw-e2e-${RUN}`, tags: ['test'] });
    projects.push({ id: 'p-ssh', name: `remote-${RUN}`, type: 'ssh', hostId: 'h1', directory: `~/termclaw-e2e-${RUN}/proj1`, tmux: true, keepAlive: true, thresholdSec: 2, forwards: [{ local: MCP_PORT + 900, remote: MCP_PORT + 901 }] });
  }
  if (WSL) projects.push({ id: 'p-wsl', name: `wsl-${RUN}`, type: 'wsl', wslDistro: WSL, directory: '/tmp', tmux: true, thresholdSec: 2 });
  if (WSL) projects.push({ id: 'p-files', name: `files-${RUN}`, type: 'wsl', wslDistro: WSL, directory: '/tmp', tmux: false, thresholdSec: 2 });
  if (DOCKER) projects.push({ id: 'p-docker', name: `docker-${RUN}`, type: WSL ? 'wsl' : 'local', ...(WSL ? { wslDistro: WSL } : {}), directory: os.tmpdir(), tmux: false, thresholdSec: 2, docker: { enabled: true } });
  return { settings: { mcp: { enabled: true, port: MCP_PORT, bind: '127.0.0.1', allowCreateProject: true, allowCreateDirectory: true, allowRunCommand: true }, notifications: true }, hosts, projects };
};

(async () => {
  if (SSH) sshRun(`mkdir -p ~/termclaw-e2e-${RUN}/proj1`);
  let T = await launch({ config: cfgBase(), env: { TERMCLAW_NO_RESTORE: '0' } });
  let { page, dir, errors } = T;
  let m = M(T);
  const api = (method, ...args) => T.api(method, ...args);
  const shot = (n) => page.screenshot({ path: path.join(SHOTS, n + '.png') }).catch(() => {});
  onFail = async (n) => {
    await page.screenshot({ path: path.join(SHOTS, n + '.png') }).catch(() => {});
    if (process.env.TERMCLAW_E2E_DEBUG) {
      const d = await page.evaluate(() => {
        const at = (x, y) => { const e = document.elementFromPoint(x, y); return e ? e.tagName + '.' + e.className + ' ' + (e.textContent || '').slice(0, 30) : null; };
        return { active: document.activeElement && (document.activeElement.tagName + '.' + document.activeElement.className), modals: document.querySelectorAll('.modal, .modal-bg, .overlay').length, menus: document.querySelectorAll('.menu').length, dragging: document.querySelectorAll('.dragging').length, sidebar: at(60, 175), viewport: innerWidth + 'x' + innerHeight };
      }).catch((e) => ({ err: e.message }));
      console.log('   debug', JSON.stringify(d));
    }
  };
  const ids = {};
  const modKey = IS_MAC ? 'Meta' : 'Control';
  const lines = async (id, n) => ((await m.output(id, n)) || '').split('\n').map((l) => l.trim());

  // Clipboard: the web build reads pastes from the browser's `paste` event (clipboardData). Headless
  // Chromium has no reliable system clipboard, so a paste is a synthetic ClipboardEvent on the terminal.
  const pasteText = (id, text) => page.evaluate(({ id, text }) => {
    const t = window.__termclaw.terms.get(id);
    t.focus();
    const dt = new DataTransfer();
    dt.setData('text/plain', text);
    t.el.dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
  }, { id, text });
  const pasteImage = (id) => page.evaluate(async (id) => {
    const c = document.createElement('canvas');
    c.width = 8; c.height = 8;
    c.getContext('2d').fillRect(1, 1, 5, 5);
    const blob = await new Promise((r) => c.toBlob(r, 'image/png'));
    const dt = new DataTransfer();
    dt.items.add(new File([blob], 'image.png', { type: 'image/png' }));
    const t = window.__termclaw.terms.get(id);
    t.focus();
    t.el.dispatchEvent(new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
  }, id);
  const termText = (id) => page.evaluate((id) => { const t = window.__termclaw.terms.get(id).term; const b = t.buffer.active; let s = ''; for (let i = 0; i < b.length; i++) s += b.getLine(i).translateToString(true) + '\n'; return s; }, id);

  // ---------------- Phase 1 ----------------
  await step('P1 window shows project tree and terminal area', async () => {
    await page.waitForSelector('#sidebar .proj-name');
    assert.ok(await page.isVisible('text=lokal'));
    assert.ok(await page.isVisible('#main'));
  });

  await step('P1 local shell starts and runs commands', async () => {
    await page.click('#sidebar .proj-name:text("lokal")');
    await page.click('text=+ Open session');
    ids.local = await waitFor(async () => (await m.sessions()).find((s) => s.projectId === 'p-local')?.id, { msg: 'session' });
    await waitFor(async () => /(PS .*>|[$%#>]) *$/m.test((await m.output(ids.local)) || ''), { msg: 'prompt', timeout: 20000 });
    await page.waitForFunction((id) => window.__termclaw.terms.has(id), ids.local);
    await sleep(800); // let the shell finish its startup before typing
    await page.click('.xterm-screen');
    await page.keyboard.type('echo hello-termclaw-' + RUN);
    await page.keyboard.press('Enter');
    await waitFor(async () => (await lines(ids.local)).includes('hello-termclaw-' + RUN), { msg: 'echo output' });
    await shot('p1-local');
  });

  // A paste of an open quote, then the closing part typed: the echo line only appears for exactly one paste.
  const pastedOnce = async (tag, paste) => {
    await page.click('.xterm-screen');
    await paste(`echo '${tag}-${RUN}`);
    await sleep(600);
    await page.keyboard.type("-end'");
    await page.keyboard.press('Enter');
    await waitFor(async () => (await lines(ids.local)).includes(`${tag}-${RUN}-end`), { msg: tag + ' paste output' });
  };

  await step('P1 a paste goes into the terminal exactly once (paste event)', async () => {
    await pastedOnce('pst', (t) => pasteText(ids.local, t));
  });

  await step('P1 Ctrl/Cmd+V is left to the browser (no key sent to the shell)', async () => {
    // xterm must not turn the paste shortcut into a control character; the browser's paste event
    // does the rest (simulated in the step above, the real system clipboard is not available headless).
    const before = await m.output(ids.local, 5);
    await page.click('.xterm-screen');
    await page.keyboard.press(`${modKey}+V`);
    if (!IS_MAC) await page.keyboard.press('Shift+Insert');
    await sleep(500);
    assert.strictEqual(await m.output(ids.local, 5), before, 'nothing written by the shortcut itself');
  });

  await step('P1 right click in the terminal: menu items, Copy of a selection', async () => {
    // "Paste" in the menu asks the server to paste the system clipboard (platform trigger_paste), which a
    // browser client cannot do; only its presence is checked here.
    await page.click('.xterm-screen', { button: 'right' });
    await page.waitForSelector('.menu div:text-is("Paste")');
    await page.click('.menu div:text-is("Select all")');
    const sel = await page.evaluate((id) => window.__termclaw.terms.get(id).term.getSelection(), ids.local);
    assert.ok(sel.includes(`pst-${RUN}-end`), 'selection holds the terminal text');
    // "Copy" calls the `copy` API, which writes the server's OS clipboard (platform copy_text), not the
    // browser's: not clicked here so the test does not overwrite the clipboard of the machine running it.
    await page.click('.xterm-screen', { button: 'right' });
    await page.waitForSelector('.menu div:text-is("Copy")');
    await page.keyboard.press('Escape');
    // The menu's Escape handler (ui.js contextMenu) does not stop the key, so the focused terminal also sends
    // ESC to the shell; zsh then holds it as a prefix and eats the ESC of the next bracketed paste ("[200~...").
    // Ctrl+C discards the pending prefix.
    await sleep(200);
    await m.write(ids.local, '\x03');
    await sleep(300);
  });

  await step('P1 a paste of several lines into a line-by-line program asks first', async () => {
    await page.click('.xterm-screen');
    const bracketed = await page.evaluate((id) => window.__termclaw.terms.get(id).term.modes.bracketedPasteMode, ids.local);
    await pasteText(ids.local, `echo ml1-${RUN}\necho ml2-${RUN}\n`);
    const dialog = page.locator('.modal:has-text("Paste several lines?")');
    // A shell with bracketed paste takes the block as it is; no question then.
    const asked = await dialog.waitFor({ timeout: 2500 }).then(() => true, () => false);
    if (asked) {
      const before = (await m.output(ids.local)) || '';
      assert.ok(!before.includes(`ml2-${RUN}`), 'nothing pasted before the answer');
      await dialog.locator('button.primary').click();
    } else assert.strictEqual(bracketed, true, 'no question although the shell takes pastes line by line');
    await page.keyboard.press('Enter');
    await waitFor(async () => { const o = await lines(ids.local); return o.includes(`ml1-${RUN}`) && o.includes(`ml2-${RUN}`); }, { msg: 'both lines ran' }).catch(async (e) => { throw new Error(e.message + '\n' + ((await m.output(ids.local, 12)) || '')); });
  });

  await step('P1 an image on the clipboard is pasted as the path of a saved file, the same image as the same file', async () => {
    await page.click('.xterm-screen');
    const paths = async () => [...new Set((((await m.output(ids.local)) || '').replace(/\s+/g, '').match(/paste-[0-9a-f]{16}\.png/g)) || [])];
    await pasteImage(ids.local);
    const [name] = await waitFor(async () => { const p = await paths(); return p.length ? p : null; }, { msg: 'typed image path' }).catch(async (e) => {
      const toast = await page.locator('.toast').allTextContents().catch(() => []);
      throw new Error(`${e.message}${toast.length ? ' (toast: ' + toast.join(' | ') + ')' : ''}`);
    });
    const file = path.join(os.tmpdir(), 'termclaw-paste', name);
    assert.ok(fs.statSync(file).size > 0, 'image file saved');
    await pasteImage(ids.local);
    await sleep(800);
    assert.deepStrictEqual(await paths(), [name], 'second paste of the same image uses the same file');
    await page.keyboard.press('Control+C'); // discard the typed paths
    try { fs.unlinkSync(file); } catch {}
  });

  await step('Files: file browser on a local project — navigate, new folder, folders listed first', async () => {
    const bdir = fs.mkdtempSync(path.join(os.tmpdir(), 'termclaw-browse-'));
    fs.writeFileSync(path.join(bdir, 'readme.txt'), 'hi');
    // The file browser is a div list now (run.js still expects the old table markup).
    await page.getByRole('button', { name: 'Files', exact: true }).click();
    try {
      await page.waitForSelector('.file-browser');
      await page.fill('.file-browser input.files-path-input', bdir);
      await page.press('.file-browser input.files-path-input', 'Enter');
      await page.waitForSelector('.files-row .files-name:text-is("readme.txt")');
      await page.click('.file-browser button:has-text("New folder")');
      await page.locator('.modal').last().locator('input').fill('made-by-e2e');
      await page.locator('.modal').last().locator('button.primary').click();
      await page.waitForSelector('.files-row .files-name:text-is("made-by-e2e")');
      assert.ok(fs.statSync(path.join(bdir, 'made-by-e2e')).isDirectory());
      const names = await page.locator('.files-row .files-name').allTextContents();
      assert.deepStrictEqual(names.map((n) => n.trim()), ['..', 'made-by-e2e', 'readme.txt']);
    } finally {
      await page.click('.tabs .dk-tab .x[title="Close Files"]').catch(() => {});
      fs.rmSync(bdir, { recursive: true, force: true });
    }
  });

  await step('P1 terminal resize is passed to the shell', async () => {
    // Session info has no cols/rows in the Rust port: the renderer's size is compared with `stty size`.
    const cols = () => page.evaluate((id) => window.__termclaw.terms.get(id).term.cols, ids.local);
    const before = await cols();
    await page.setViewportSize({ width: 900, height: 600 });
    try {
    await waitFor(async () => (await cols()) < before, { msg: 'smaller cols' });
    const small = await page.evaluate((id) => { const t = window.__termclaw.terms.get(id).term; return [t.rows, t.cols]; }, ids.local);
    if (!IS_WIN) {
      await sleep(400);
      await m.send(ids.local, 'stty size');
      await waitFor(async () => (await lines(ids.local, 20)).includes(`${small[0]} ${small[1]}`), { msg: `shell reports ${small.join(' ')}` });
    }
    await page.setViewportSize({ width: 1400, height: 860 });
    await waitFor(async () => (await cols()) > before - 5, { msg: 'larger cols' });
    if (IS_WIN) {
      await sleep(400);
      await m.send(ids.local, '$Host.UI.RawUI.WindowSize.Width');
      const c = await cols();
      await waitFor(async () => (await lines(ids.local)).includes(String(c)), { msg: 'shell reports width ' + c });
    }
    } finally { await page.setViewportSize({ width: 1400, height: 860 }); }
  });

  // ---------------- Phase 2 ----------------
  await step('P2 create, edit and delete a project in the UI; saved as JSON', async () => {
    await page.click('#sidebar button[title="New project"]');
    const modal = page.locator('.modal');
    await modal.locator('input').first().fill('ui-projekt');
    await page.mouse.click(5, 5);
    assert.ok(await modal.isVisible(), 'dialog stays open after clicking the backdrop');
    assert.strictEqual(await modal.locator('input').first().inputValue(), 'ui-projekt');
    await modal.locator('select').first().selectOption('ssh');
    await modal.locator('input[placeholder="hostname or IP"]').fill('example.invalid');
    await modal.locator('input[placeholder="user"]').fill('bob');
    await modal.locator('button.primary').click();
    await page.waitForSelector('#sidebar .proj-name:text("ui-projekt")');
    await waitFor(() => JSON.parse(fs.readFileSync(path.join(dir, 'config.json'), 'utf8')).projects.some((p) => p.name === 'ui-projekt' && p.user === 'bob'), { msg: 'saved json' });
    await page.click('#main .main-head button.icon[title="Edit project"]');
    await page.locator('.modal input').first().fill('ui-projekt-2');
    await page.locator('.modal button.primary').click();
    await page.waitForSelector('#sidebar .proj-name:text("ui-projekt-2")');
    await page.click('#main .main-head button.icon[title="Edit project"]');
    await page.locator('.modal button.danger').click();
    await page.locator('.modal button.primary').last().click();
    await waitFor(async () => !(await page.isVisible('#sidebar .proj-name:text("ui-projekt-2")')), { msg: 'deleted' });
    await waitFor(() => !JSON.parse(fs.readFileSync(path.join(dir, 'config.json'), 'utf8')).projects.some((p) => p.name.startsWith('ui-projekt')), { msg: 'deleted from json' });
  });

  await step('P2 project editor: choose the agent type of the default session (ACP Copilot)', async () => {
    await api('saveProject', { id: 'p-type', name: 'typen', type: 'local', tmux: false });
    await page.waitForSelector('#sidebar .proj-name:text("typen")');
    await page.click('#sidebar .proj-name:text("typen")');
    await page.click('#main .main-head button.icon[title="Edit project"]');
    const typeSelect = page.locator('.modal select:has(option[value="acp:copilot"])').first();
    const cmdInput = page.locator('.modal input[list="agent-cmd-suggestions"]');
    assert.ok(!(await cmdInput.isVisible()), 'no agent command for a terminal');
    await typeSelect.selectOption('acp:custom');
    await page.waitForSelector('.modal label:text("ACP command")');
    await cmdInput.fill('my-agent --acp');
    await typeSelect.selectOption('acp:copilot');
    await page.waitForSelector('.modal label:text("Copilot command")');
    assert.strictEqual(await cmdInput.inputValue(), 'copilot');
    await page.locator('.modal button.primary').click();
    await waitFor(async () => { const d = (await m.project('p-type')).defaultSession || {}; return d.kind === 'acp' && d.acpAgent === 'copilot' && d.name === 'copilot'; }, { msg: 'default session saved as Copilot via ACP' });
    assert.deepStrictEqual((await m.project('p-type')).acpCommands, { custom: 'my-agent --acp' }, 'custom command kept, built-in defaults not stored');
    await page.click('#main .main-head button.icon[title="Edit project"]');
    assert.strictEqual(await page.locator('.modal select:has(option[value="acp:copilot"])').first().inputValue(), 'acp:copilot', 'type preselected');
    await page.getByRole('button', { name: 'Cancel', exact: true }).click();
    await api('deleteProject', 'p-type');
  });

  await step('P2 export / import JSON and no passwords stored', async () => {
    const text = await page.evaluate(() => window.termclaw.call('exportConfigText'));
    const data = JSON.parse(text);
    assert.ok(data.projects.length >= 1);
    data.projects.push({ id: 'p-imp', name: 'importiert', type: 'local', password: 'geheim' });
    await page.evaluate((t) => window.termclaw.call('importConfigText', t, true), JSON.stringify(data));
    await page.waitForSelector('#sidebar .proj-name:text("importiert")');
    await waitFor(() => { const raw = fs.readFileSync(path.join(dir, 'config.json'), 'utf8'); return raw.includes('importiert') && !raw.includes('geheim'); }, { msg: 'password stripped' });
    await page.evaluate(() => window.termclaw.call('deleteProject', 'p-imp'));
  });

  // ---------------- Phase 5 (local) ----------------
  await step('P5 status: output → working, quiet > threshold → waiting', async () => {
    await m.send(ids.local, IS_WIN ? '1..4 | % { "tick$_"; Start-Sleep -Milliseconds 700 }' : 'for i in 1 2 3 4; do echo tick$i; sleep 0.7; done');
    await waitFor(async () => (await m.status(ids.local)) === 'working', { msg: 'working', timeout: 5000 });
    await sleep(2000);
    assert.strictEqual(await m.status(ids.local), 'working', 'still working while output flows');
    await waitFor(async () => (await m.status(ids.local)) === 'waiting', { msg: 'waiting', timeout: 10000 });
    await waitFor(async () => /waiting/.test(await page.getAttribute(`[data-dot="${ids.local}"]`, 'class')), { msg: 'waiting dot in the UI', timeout: 5000 });
  });

  await step('P5 BEL sets status to waiting immediately; desktop notification', async () => {
    await m.patchProject('p-local', { thresholdSec: 30 });
    await page.keyboard.press('ControlOrMeta+Shift+KeyO'); // not focused on the session -> notification expected
    const n0 = (await m.notificationLog()).length;
    await m.send(ids.local, IS_WIN ? 'Start-Sleep 1; Write-Host "bell$([char]7)"' : 'sleep 1; printf "bell\\a\\n"');
    await waitFor(async () => (await m.status(ids.local)) === 'working', { msg: 'working', timeout: 5000 });
    const t = Date.now();
    await waitFor(async () => (await m.status(ids.local)) === 'waiting', { msg: 'waiting by bell', timeout: 8000 });
    assert.ok(Date.now() - t < 6000, 'waiting much earlier than threshold 30 s');
    await waitFor(async () => (await m.notificationLog()).length > n0, { msg: 'notification' });
    const last = (await m.notificationLog()).slice(-1)[0];
    assert.match(last.body, /bell|waiting/i);
    await m.patchProject('p-local', { thresholdSec: 2 });
  });

  // ---------------- Phase 6 (saved command) ----------------
  await step('P6 saved command runs in active terminal by click', async () => {
    await page.click('#sidebar .proj-name:text("lokal")');
    await page.click('.cmdbar button:has-text("Hallo")');
    await waitFor(async () => (await lines(ids.local)).includes('saved-cmd-ok'), { msg: 'saved command output' });
  });

  // ---------------- Phase 4 ----------------
  await step('P4 tabs, tiles (2/3/4) and click back to single view', async () => {
    await page.click('#main button[title="More actions"]');
    await page.click('.menu div:has-text("Start all terminals")');
    await waitFor(async () => (await m.sessions()).filter((s) => s.projectId === 'p-local').length === 3, { msg: '3 sessions' });
    await page.waitForSelector('.tabs .tab >> nth=2');
    await page.click('#main .main-head button:has-text("Tiles")');
    await page.waitForSelector('.grid .tile >> nth=2');
    const cols = await page.$eval('.grid', (g) => getComputedStyle(g).gridTemplateColumns.split(' ').length);
    assert.strictEqual(cols, 3, '3 sessions -> 3 columns');
    await shot('p4-tiles-3');
    await page.click('#main .main-head button:has-text("3 columns")');
    await waitFor(async () => /1 \/ 3/.test(await page.$eval('.grid .tile', (t) => t.style.gridRow)), { msg: 'one big + two small' });
    ids.extra = (await m.open('p-local', {})).id;
    await waitFor(async () => (await page.$$('.grid .tile')).length === 4, { msg: '4 tiles' });
    const tpl = await page.$eval('.grid', (g) => [getComputedStyle(g).gridTemplateColumns.split(' ').length, getComputedStyle(g).gridTemplateRows.split(' ').length]);
    assert.deepStrictEqual(tpl, [2, 2], '4 -> 2x2');
    await shot('p4-tiles-4');
    await page.click('.grid .tile >> nth=1 >> .tile-head');
    await page.waitForSelector('.tabs .tab.active');
    assert.strictEqual(await page.$$eval('.grid', (g) => g.length), 0, 'back to single view');
  });

  await step('P4 overview groups per project; scaling via font size; click opens session', async () => {
    await page.keyboard.press('ControlOrMeta+Shift+KeyO');
    await page.waitForSelector('.ov-group');
    const groups = await page.$$eval('.ov-group .ov-head', (els) => els.map((e) => e.textContent));
    assert.ok(groups.some((g) => g.includes('lokal')));
    const f = await page.evaluate((id) => window.__termclaw.terms.get(id).term.options.fontSize, ids.local);
    assert.ok(f < 13, 'overview uses smaller font size, got ' + f);
    const zoom = await page.$eval('.ov-group .termwrap', (e) => getComputedStyle(e).zoom + '|' + getComputedStyle(e).transform);
    assert.ok(zoom.startsWith('1|none'), 'no CSS zoom/transform: ' + zoom);
    await shot('p4-overview');
    await page.click('.ov-group .tile-click >> nth=0');
    await page.waitForSelector('.tabs .tab.active');
    assert.strictEqual(await page.evaluate((id) => window.__termclaw.terms.get(id).term.options.fontSize, ids.local), 13);
  });

  await step('Terminal color schemes: app setting, project, session (session menu), contrast', async () => {
    const scheme = () => page.evaluate((id) => window.__termclaw.terms.get(id).schemeId, ids.local);
    await page.click('#sidebar .proj-name:text("lokal")');
    await page.click('.tabs .tab:has-text("shell")', { button: 'right' });
    await page.click('.menu div:text("Color scheme…")');
    await page.click('.scheme-item:has-text("Nord")');
    assert.strictEqual(await scheme(), 'nord', 'previewed while picking');
    await page.click('.modal button:has-text("Cancel")');
    assert.strictEqual(await scheme(), 'default', 'cancel restores');
    await page.click('.tabs .tab:has-text("shell")', { button: 'right' });
    await page.click('.menu div:text("Color scheme…")');
    await page.click('.scheme-item:has-text("Solarized Light")');
    await page.click('.modal button:has-text("Apply")');
    assert.strictEqual(await scheme(), 'solarized-light');
    const bg = await page.evaluate((id) => window.__termclaw.terms.get(id).el.style.backgroundColor, ids.local); // inline style: the element is detached while another tab is shown
    assert.strictEqual(bg, 'rgb(253, 246, 227)');
    await page.evaluate(() => localStorage.removeItem('termScheme'));
    // updateSettings saves the store, which pushes config:changed to the Web UI.
    await api('updateSettings', { terminalScheme: 'dracula', terminalContrast: true });
    await page.click('#sidebar .proj-name:text("lokal")');
    await waitFor(async () => (await scheme()) === 'dracula', { msg: 'app setting applied' });
    assert.strictEqual(await page.evaluate((id) => window.__termclaw.terms.get(id).term.options.minimumContrastRatio, ids.local), 4.5);
    await api('updateSettings', { terminalScheme: 'default', terminalContrast: false });
    await page.click('#sidebar .proj-name:text("lokal")');
    await waitFor(async () => (await scheme()) === 'default', { msg: 'back to default' });
  });

  await step('P3 sessions keep running and keep scrollback when switching projects', async () => {
    await m.send(ids.local, 'echo before-switch-' + RUN);
    await page.click('#sidebar button:has-text("Hosts")');
    await m.send(ids.local, 'echo while-hidden-' + RUN);
    await sleep(800);
    await page.click('#sidebar .proj-name:text("lokal")');
    await page.click('#sidebar .sess:has-text("shell")');
    await waitFor(async () => { const text = await termText(ids.local); return text.includes('before-switch-' + RUN) && text.includes('while-hidden-' + RUN); }, { msg: 'renderer buffer has both lines', timeout: 5000 });
  });

  // Drag with the mouse in small moves; Playwright's dragTo left Chromium in a drag that never ended (dragend
  // missing, every later click swallowed) when the sidebar re-rendered under it. Retried, and always ended.
  const dragRow = async (src, dst, pos, done, msg) => {
    for (let i = 0; i < 3; i++) {
      try {
        const a = await src.boundingBox(), b = await dst.boundingBox();
        await page.mouse.move(a.x + a.width / 2, a.y + a.height / 2);
        await page.mouse.down();
        await page.mouse.move(a.x + a.width / 2, a.y + a.height / 2 - 4, { steps: 2 });
        await page.mouse.move(b.x + pos.x, b.y + pos.y, { steps: 8 });
        await page.mouse.up();
      } finally {
        await page.mouse.up().catch(() => {});
        if (await page.locator('.dragging').count()) { await page.keyboard.press('Escape'); await page.mouse.move(700, 450); await page.mouse.up().catch(() => {}); }
      }
      if (await waitFor(done, { msg, timeout: 3000 }).then(() => true, () => false)) return;
    }
    await waitFor(done, { msg, timeout: 1000 });
  };
  await step('Sidebar: reorder projects and sessions by drag & drop (kept in config and tabs)', async () => {
    for (const [id, name] of [['p-ord1', 'ord-a'], ['p-ord2', 'ord-b']]) await api('saveProject', { id, name, type: 'local', tmux: false });
    await page.waitForSelector('#sidebar .proj-name:text("ord-b")');
    const order = async () => (await m.projects()).map((p) => p.name);
    const before = await order();
    try {
    const first = page.locator('#sidebar .proj-head').first();
    await dragRow(page.locator('#sidebar .proj-head:has(.proj-name:text("ord-b"))'), first, { x: 20, y: 3 }, async () => (await order())[0] === 'ord-b', 'project moved to the top');
    assert.strictEqual((await order()).length, before.length);
    const sessOrder = async () => (await m.sessions('p-local')).map((s) => s.name);
    const s0 = await sessOrder();
    const lastName = s0[s0.length - 1];
    const firstRow = page.locator('#sidebar .proj:has(.proj-name:text("lokal")) .sess').first();
    await dragRow(page.locator(`#sidebar .proj:has(.proj-name:text("lokal")) .sess:has(.sess-name:text-is("${lastName}"))`), firstRow, { x: 40, y: 2 }, async () => (await sessOrder())[0] === lastName, 'session moved to the top');
    await waitFor(async () => JSON.stringify(((await m.project('p-local')).openSessions || []).map((s) => s.name)) === JSON.stringify(await sessOrder()), { msg: 'order saved for restart', timeout: 5000 });
    await page.click('#sidebar .proj-name:text("lokal")');
    await waitFor(async () => (await page.$$eval('.tabs .tab', (t) => t.map((x) => x.textContent.replace(/[×⌂⇄]/g, '').trim())))[0] === lastName, { msg: 'tabs follow the order' });
    await page.click(`#sidebar .proj:has(.proj-name:text("lokal")) .sess:has(.sess-name:text-is("${lastName}"))`, { button: 'right' });
    await page.click('.menu div:text("Move down")');
    await waitFor(async () => (await sessOrder())[1] === lastName, { msg: 'moved down by menu' });
    } finally {
      await api('deleteProject', 'p-ord1').catch(() => {});
      await api('deleteProject', 'p-ord2').catch(() => {});
    }
  });

  await step('P3 rename and close sessions in the tree', async () => {
    await waitFor(async () => { await page.dblclick('#sidebar .sess:has-text("rev")'); return page.locator('.modal input').isVisible({ timeout: 1000 }); }, { msg: 'rename dialog' });
    await page.locator('.modal input').fill('reviewer');
    await page.locator('.modal button.primary').click();
    await page.waitForSelector('#sidebar .sess:has-text("reviewer")');
    await waitFor(async () => (await m.sessions()).some((s) => s.name === 'reviewer'), { msg: 'renamed in the core' });
    await page.click('.tab:has-text("shell-2") .x', { timeout: 3000 }).catch(async () => { await m.close(ids.extra); });
    await waitFor(async () => !(await m.sessions()).some((s) => s.id === ids.extra), { msg: 'closed' });
  });

  // ---------------- Phase 3 / 0: SSH + tmux ----------------
  await step('P0/P3 SSH session connects and lands in configured directory', async () => {
    await page.click('#sidebar .proj-name:text("remote")');
    await page.click('text=+ Open session');
    ids.ssh = await waitFor(async () => (await m.sessions()).find((s) => s.projectId === 'p-ssh')?.id, { msg: 'ssh session' });
    await waitFor(async () => /\$ *$/m.test((await m.output(ids.ssh)) || ''), { msg: 'remote prompt', timeout: 25000 });
    await m.send(ids.ssh, 'pwd; tmux display -p "tmux:#S"');
    await waitFor(async () => { const o = await m.output(ids.ssh); return o.includes(`/termclaw-e2e-${RUN}/proj1`) && o.includes(`tmux:termclaw-remote-${RUN}-shell`); }, { msg: 'pwd + tmux name' });
    await shot('p3-ssh');
  }, { skip: SSH ? null : 'TERMCLAW_E2E_SSH not set' });

  await step('P3 keep-alive sets ServerAliveInterval / ServerAliveCountMax', async () => {}, { skip: 'the ssh spawn args are not exposed by the Rust test API (Electron read session.spec.args)' });

  await step('P0/P3 tmux: process keeps running after disconnect; re-attach', async () => {
    await m.send(ids.ssh, 'for i in $(seq 1 2000); do echo tick-$i; sleep 0.5; done');
    await waitFor(async () => /tick-3/.test(await m.output(ids.ssh)), { msg: 'ticks' });
    // Electron killed the local ssh pty; the Rust port drops the connection with the disconnect API.
    await api('disconnect', ids.ssh);
    await waitFor(async () => ['error', 'exited', 'disconnected'].includes(await m.status(ids.ssh)), { msg: 'disconnected status' });
    await page.waitForSelector('.overlay-err button:has-text("Reconnect")', { timeout: 8000 });
    await shot('p3-disconnected');
    const before = Math.max(...(await m.output(ids.ssh, 200)).match(/tick-(\d+)/g).map((x) => Number(x.slice(5))));
    await sleep(2500);
    await page.click('.overlay-err button:has-text("Reconnect")');
    await waitFor(async () => {
      const nums = ((await m.output(ids.ssh, 200)).match(/tick-(\d+)/g) || []).map((x) => Number(x.slice(5)));
      return Math.max(...nums) > before + 3;
    }, { msg: 'ticks continued while disconnected', timeout: 20000 });
    const remote = sshRun('tmux ls');
    assert.ok(remote.includes(`termclaw-remote-${RUN}-shell`), remote);
  }, { skip: SSH ? null : 'TERMCLAW_E2E_SSH not set' });

  await step('Open point: automatic reconnect after a dropped connection', async () => {}, { skip: 'needs a lost connection (Electron killed the ssh pty from the main process); a user disconnect does not auto-reconnect' });

  await step('P6 port forwarding active while session runs', async () => {
    const lp = MCP_PORT + 900;
    const rp = MCP_PORT + 901;
    const perl = 'use IO::Socket::INET; my $s = IO::Socket::INET->new(LocalAddr => "127.0.0.1", LocalPort => $ARGV[0], Listen => 5, ReuseAddr => 1) or die $!;'
      + ' while (my $c = $s->accept) { while (defined(my $l = <$c>)) { last if $l =~ /^\\r?\\n$/ } print $c "HTTP/1.0 200 OK\\r\\nContent-Type: text/html\\r\\n\\r\\n<html>Directory listing</html>"; close $c }';
    const b64 = Buffer.from(perl).toString('base64');
    sshRun(`echo ${b64} | base64 -d > /tmp/termclaw-e2e-http-${RUN}.pl && tmux new-session -d -s termclaw-e2e-http-${RUN} "perl /tmp/termclaw-e2e-http-${RUN}.pl ${rp}"`);
    // The forwards snapshot is not exposed over the test API: only the HTTP round trip is checked.
    const body = await waitFor(async () => { const r = await fetch(`http://127.0.0.1:${lp}/`); return r.ok ? r.text() : null; }, { msg: 'http via forward', timeout: 20000 });
    assert.match(body, /Directory listing|<html/i);
    sshRun(`tmux kill-session -t termclaw-e2e-http-${RUN}`);
  }, { skip: SSH ? null : 'TERMCLAW_E2E_SSH not set' });

  await step('P3 connection errors are shown with reconnect button', async () => {
    await api('saveProject', { id: 'p-bad', name: 'kaputt', type: 'ssh', host: '127.0.0.1', port: 1, tmux: false, keepAlive: false });
    await page.waitForSelector('#sidebar .proj-name:text("kaputt")');
    await page.click('#sidebar .proj-name:text("kaputt")');
    await page.click('text=+ Open session');
    await page.waitForSelector('.overlay-err', { timeout: 15000 });
    const msg = await page.textContent('.overlay-err .msg');
    assert.match(msg, /exit code|Connection/i);
    assert.ok(await page.isVisible('.overlay-err button:has-text("Reconnect")'), 'reconnect button');
    await shot('p3-error');
    for (const s of await m.sessions('p-bad')) await m.close(s.id);
    await api('deleteProject', 'p-bad');
  });

  await step('P3 WSL session starts in distribution and directory (tmux)', async () => {
    await page.click('#sidebar .proj-name:text("wsl")');
    await page.click('text=+ Open session');
    ids.wsl = await waitFor(async () => (await m.sessions()).find((s) => s.projectId === 'p-wsl')?.id, { msg: 'wsl session' });
    await waitFor(async () => /\$ *$/m.test((await m.output(ids.wsl)) || ''), { msg: 'wsl prompt', timeout: 25000 });
    await m.send(ids.wsl, 'pwd; tmux display -p "tmux:#S"');
    await waitFor(async () => { const o = await m.output(ids.wsl); return /^\/tmp$/m.test(o) && o.includes(`tmux:termclaw-wsl-${RUN}-shell`); }, { msg: 'pwd /tmp in tmux' });
  }, { skip: WSL ? null : 'TERMCLAW_E2E_WSL not set' });

  await step('Files: a file dropped onto a WSL terminal goes to the shell’s current directory (tmux and plain shell)', async () => {
    const wdir = `/tmp/termclaw-e2e-files-${RUN}`;
    await m.send(ids.wsl, `mkdir -p ${wdir}/tm && cd ${wdir}/tm`);
    await waitFor(async () => (await api('filesDropTarget', ids.wsl)).dir === `${wdir}/tm`, { msg: 'tmux pane directory' });
    const plain = (await m.open('p-files')).id;
    await waitFor(async () => /\$ *$/m.test((await m.output(plain)) || ''), { msg: 'plain wsl prompt', timeout: 25000 });
    await m.send(plain, `mkdir -p ${wdir}/plain && cd ${wdir}/plain`);
    let target;
    await waitFor(async () => (target = await api('filesDropTarget', plain)).dir === `${wdir}/plain`, { msg: 'plain shell directory' });
    assert.strictEqual(target.remote, true);
    const local = path.join(os.tmpdir(), `termclaw-drop-${RUN}.txt`);
    fs.writeFileSync(local, 'dropped ✓');
    await api('filesUpload', 'p-files', [local], target.dir, 'e2e');
    await m.send(plain, `cat termclaw-drop-${RUN}.txt; echo`);
    await waitFor(async () => (await m.output(plain)).includes('dropped ✓'), { msg: 'uploaded file content' });
    assert.deepStrictEqual(await api('filesExists', 'p-files', target.dir, [`termclaw-drop-${RUN}.txt`]), [`termclaw-drop-${RUN}.txt`]);
    await m.send(plain, `cd /tmp && rm -rf ${wdir}`);
    await m.close(plain);
  }, { skip: WSL ? null : 'TERMCLAW_E2E_WSL not set' });

  await step('Docker tab: dashboard lists a container, logs, stop/start, audit log', async () => {
    const name = `tc-e2e-${RUN}`;
    const docker = (...a) => (WSL ? spawnSync('wsl.exe', ['-d', WSL, '--exec', 'docker', ...a], { encoding: 'utf8', timeout: 60000 }) : spawnSync('docker', a, { encoding: 'utf8', timeout: 60000 }));
    const state = () => docker('inspect', '-f', '{{.State.Status}}', name).stdout.trim();
    docker('rm', '-f', name);
    const run = docker('run', '-d', '--name', name, 'alpine', 'sh', '-c', 'trap "exit 0" TERM; i=0; while true; do i=$((i+1)); echo "tick $i"; sleep 0.3; done');
    assert.strictEqual(run.status, 0, run.stderr);
    try {
      await page.click(`#sidebar .proj-name:text("docker-${RUN}")`);
      const row = page.locator('.dk-table tr', { has: page.locator(`.dk-name:text("${name}")`) });
      await row.waitFor({ timeout: 30000 });
      await waitFor(async () => /%/.test(await row.locator('.dk-cpu').innerText()), { msg: 'CPU percentage', timeout: 20000 });
      await shot('docker-dashboard');
      await row.getByRole('button', { name: 'Logs' }).click();
      await waitFor(async () => /tick \d+\ntick \d+/.test(await page.locator('.dk-logs').innerText()), { msg: 'log lines' });
      assert.ok(!/[\x00-\x08]/.test(await page.locator('.dk-logs').innerText()), 'no frame header bytes');
      await page.getByRole('button', { name: 'Close', exact: true }).click();
      await row.getByRole('button', { name: 'Stop', exact: true }).click();
      await waitFor(() => state() === 'exited', { msg: 'container stopped', timeout: 30000 });
      await row.getByRole('button', { name: 'Start', exact: true }).click({ timeout: 15000 });
      await waitFor(() => state() === 'running', { msg: 'container running again', timeout: 30000 });
      await waitFor(async () => { const a = (await m.audit()).map((e) => e.action); return a.includes('docker.container.stop') && a.includes('docker.container.start'); }, { msg: 'docker actions in the audit log' });
      // Dropped from run.js: the internal watcher count check (docker.projects.get(..).watchers) is not exposed.
      await page.click('#sidebar .proj-name:text("lokal")');
    } finally {
      docker('rm', '-f', name);
    }
  }, { skip: DOCKER ? null : 'TERMCLAW_E2E_DOCKER not set' });

  await step('Git tab: repositories, changes and diff, commit, push, branch, history, discard', async () => {
    if (spawnSync('git', ['--version']).status !== 0) throw new Error('git is not installed');
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'termclaw-git-'));
    const repo = path.join(root, 'ws', 'app');
    const remote = path.join(root, 'remote.git');
    const g = (...a) => { const r = spawnSync('git', a, { cwd: repo, encoding: 'utf8' }); if (r.status) throw new Error(r.stderr); return r.stdout; };
    fs.mkdirSync(repo, { recursive: true });
    spawnSync('git', ['init', '-q', '--bare', remote]);
    g('init', '-q', '-b', 'main'); g('config', 'user.email', 'e2e@example.com'); g('config', 'user.name', 'E2E'); g('config', 'core.autocrlf', 'false');
    fs.writeFileSync(path.join(repo, 'a.txt'), 'one\ntwo\n');
    g('add', '-A'); g('commit', '-qm', 'first'); g('remote', 'add', 'origin', remote); g('push', '-q', '-u', 'origin', 'main');
    fs.writeFileSync(path.join(repo, 'a.txt'), 'one\nTWO\n');
    fs.writeFileSync(path.join(repo, 'b.txt'), 'new\n');
    await api('saveProject', { id: 'p-git', name: 'git-e2e', type: 'local', tmux: false, directory: '', git: { enabled: true, paths: path.join(root, 'ws'), depth: 3 } });
    try {
      await page.waitForSelector('#sidebar .proj-name:text("git-e2e")');
      await page.click('#sidebar .proj-name:text("git-e2e")');
      // Tools are tabs the user opens now (layout.openTools); run.js expected the Git entry to be there already.
      await page.click('.tool-strip button[aria-label="Git"]');
      await page.waitForSelector('.git-list .git-row', { timeout: 20000 });
      assert.deepStrictEqual(await page.locator('#sidebar .dk-sess .sess-name').allTextContents(), ['Git']);
      assert.deepStrictEqual(await page.locator('.git-list .git-row .git-path').allTextContents(), ['a.txt', 'b.txt']);
      await page.waitForSelector('.git-dl-add');
      assert.strictEqual((await page.locator('.git-dl-add .git-code').first().innerText()).trim(), '+TWO');
      await page.locator('.git-list .git-row:has-text("a.txt") input[type=checkbox]').uncheck();
      await page.fill('.git-summary', 'Add b from e2e');
      assert.strictEqual(await page.locator('.git-commit-btn').innerText(), 'Commit 1 file to main');
      await page.click('.git-commit-btn');
      await page.waitForFunction(() => document.querySelectorAll('.git-list .git-row').length === 1, null, { timeout: 15000 });
      assert.strictEqual(g('log', '-1', '--format=%s').trim(), 'Add b from e2e');
      await page.click('.git-toolbar .split-btn .git-tool:has-text("Push origin")');
      await page.waitForFunction(() => /Fetch origin/.test(document.querySelector('.git-toolbar .split-btn .git-tool').innerText), null, { timeout: 30000 });
      assert.strictEqual(spawnSync('git', ['--git-dir', remote, 'log', '-1', '--format=%s', 'main'], { encoding: 'utf8' }).stdout.trim(), 'Add b from e2e');
      await page.click('.git-tool:has-text("Current branch")');
      await page.fill('.git-pop-head input', 'e2e-topic');
      await page.click('.git-pop-head button:has-text("New branch")');
      await page.locator('.modal').last().locator('button.primary').click();
      await page.waitForFunction(() => /e2e-topic/.test(document.querySelector('.git-toolbar').innerText), null, { timeout: 15000 });
      assert.strictEqual(g('rev-parse', '--abbrev-ref', 'HEAD').trim(), 'e2e-topic');
      await page.click('.git-tab:has-text("History")');
      await page.waitForSelector('.git-commit-files .git-row');
      assert.deepStrictEqual(await page.locator('.git-list .git-commit-subject').allTextContents(), ['Add b from e2e', 'first']);
      assert.deepStrictEqual(await page.locator('.git-commit-files .git-row .git-path').allTextContents(), ['b.txt']);
      await page.click('.git-tab:has-text("Changes")');
      await page.locator('.git-list .git-row').first().click({ button: 'right' });
      await page.click('.menu div:text("Discard changes…")');
      await page.locator('.modal').last().locator('button.primary').click();
      await page.waitForSelector('.git-clean-title', { timeout: 15000 });
      assert.strictEqual(fs.readFileSync(path.join(repo, 'a.txt'), 'utf8'), 'one\ntwo\n');
      await shot('git');
      const actions = (await m.audit()).map((a) => a.action);
      for (const a of ['git.commit', 'git.push', 'git.createBranch', 'git.discard']) assert.ok(actions.includes(a), 'audit has ' + a);
    } finally {
      await page.click('#sidebar .proj-name:text("lokal")').catch(() => {});
      await api('deleteProject', 'p-git').catch(() => {});
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  // ---------------- Phase 7: MCP ----------------
  // The MCP SDK is loaded lazily so the rest of the suite runs without it.
  let Client, StreamableHTTPClientTransport, ResourceUpdatedNotificationSchema;
  try {
    ({ Client } = require('@modelcontextprotocol/sdk/client/index.js'));
    ({ StreamableHTTPClientTransport } = require('@modelcontextprotocol/sdk/client/streamableHttp.js'));
    ({ ResourceUpdatedNotificationSchema } = require('@modelcontextprotocol/sdk/types.js'));
  } catch { Client = null; }
  const mcpUrl = `http://127.0.0.1:${MCP_PORT}/mcp`;
  const mcpProbe = async () => { try { return (await fetch(mcpUrl, { method: 'POST' })).status; } catch { return 0; } };
  const MCP_UP = Client && await waitFor(async () => (await mcpProbe()) || null, { timeout: 5000, msg: 'MCP' }).catch(() => 0);
  const MCP_SKIP = !Client ? '@modelcontextprotocol/sdk not installed' : MCP_UP ? null : `Rust MCP server not available on port ${MCP_PORT}`;
  let client, token, roToken;
  const connect = async (tok) => {
    const c = new Client({ name: 'e2e', version: '1' });
    await c.connect(new StreamableHTTPClientTransport(new URL(mcpUrl), { requestInit: { headers: { Authorization: 'Bearer ' + tok } } }));
    return c;
  };
  const callTool = async (c, name, args = {}) => {
    const r = await c.callTool({ name, arguments: args });
    const text = r.content[0].text;
    if (r.isError) throw new Error(text);
    try { return JSON.parse(text); } catch { return text; }
  };
  const needClient = () => { if (!client) throw new Error('no MCP client (token step failed)'); };

  await step('P7 MCP over HTTP rejects requests without valid token', async () => {
    const r = await fetch(mcpUrl, { method: 'POST', headers: { 'content-type': 'application/json', accept: 'application/json, text/event-stream' }, body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} }) });
    assert.strictEqual(r.status, 401);
    const r2 = await fetch(mcpUrl, { method: 'POST', headers: { authorization: 'Bearer nope' }, body: '{}' });
    assert.strictEqual(r2.status, 401);
  }, { skip: MCP_SKIP });

  await step('P7 tokens can be created in the UI (shown once)', async () => {
    await page.click('#sidebar button:has-text("MCP")');
    await page.click('button:has-text("+ Token (full)")');
    await page.locator('.modal input').fill('e2e');
    await page.locator('.modal button.primary').click();
    await page.waitForSelector('.modal .secret');
    token = (await page.textContent('.modal .secret')).trim();
    assert.match(token, /^termclaw_/);
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    await shot('p7-mcp');
    roToken = (await api('createToken', { name: 'ro', readOnly: true })).secret;
    client = await connect(token);
  }, { skip: MCP_SKIP });

  await step('P7 OAuth sign-in (claude.ai style): discovery, DCR, approval dialog in the app, PKCE, MCP call, revoke', async () => {
    const crypto = require('crypto');
    await page.click('#sidebar button:has-text("MCP")');
    await page.locator('label:has-text("Allow OAuth sign-in") input').check();
    const r401 = await waitFor(async () => { const r = await fetch(mcpUrl, { method: 'POST', body: '{}' }); return /resource_metadata=/.test(r.headers.get('www-authenticate') || '') ? r : null; }, { msg: 'resource_metadata in WWW-Authenticate', timeout: 5000 });
    const meta = /resource_metadata="([^"]+)"/.exec(r401.headers.get('www-authenticate'));
    const prm = await (await fetch(meta[1])).json();
    assert.strictEqual(prm.resource, mcpUrl);
    const asm = await (await fetch(prm.authorization_servers[0] + '/.well-known/oauth-authorization-server')).json();
    const redirect = 'https://claude.ai/api/mcp/auth_callback';
    const reg = await (await fetch(asm.registration_endpoint, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ client_name: 'Claude e2e', redirect_uris: [redirect] }) })).json();
    const verifier = crypto.randomBytes(32).toString('base64url');
    const challenge = crypto.createHash('sha256').update(verifier).digest('base64url');
    const authPage = await fetch(asm.authorization_endpoint + '?' + new URLSearchParams({ response_type: 'code', client_id: reg.client_id, redirect_uri: redirect, code_challenge: challenge, code_challenge_method: 'S256', state: 'e2e', scope: 'mcp:read mcp:full', resource: mcpUrl }));
    const html = await authPage.text();
    const reqId = /request=([\w-]+)/.exec(html)[1];
    await page.waitForSelector('.modal:has-text("MCP sign-in request")');
    assert.ok(await page.isVisible('.modal:has-text("Claude e2e")'));
    await shot('p7-oauth-approve');
    await page.locator('.modal label:has-text("Read-only") input').check();
    await page.locator('.modal button:has-text("Approve")').click();
    const st = await waitFor(async () => { const s = await (await fetch(`${prm.authorization_servers[0]}/oauth/authorize/status?request=${reqId}`)).json(); return s.location && s; }, { msg: 'approval' });
    const code = new URL(st.location).searchParams.get('code');
    const tok = await (await fetch(asm.token_endpoint, { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: new URLSearchParams({ grant_type: 'authorization_code', code, client_id: reg.client_id, redirect_uri: redirect, code_verifier: verifier }) })).json();
    assert.match(tok.access_token || '', /^atmo_/, 'access token issued');
    const oc = await connect(tok.access_token);
    const tools = (await oc.listTools()).tools.map((t) => t.name);
    assert.ok(tools.includes('list_sessions') && !tools.includes('send_to_session'), 'read-only tools: ' + tools.join(','));
    assert.ok(Array.isArray(await callTool(oc, 'list_sessions')));
    await oc.close();
    await page.click('#sidebar button:has-text("MCP")');
    await page.locator('tr:has-text("Claude e2e") button:has-text("Revoke")').click();
    await waitFor(async () => (await fetch(mcpUrl, { method: 'POST', headers: { authorization: 'Bearer ' + tok.access_token }, body: '{}' })).status === 401, { msg: 'revoked token rejected' });
    await page.locator('label:has-text("Allow OAuth sign-in") input').uncheck();
  }, { skip: MCP_SKIP });

  await step('P7 OAuth with an external identity provider (authentik style): JWT validated, groups → access', async () => {
    const crypto = require('crypto');
    const http = require('http');
    const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
    let issuer;
    const idp = http.createServer((req, res) => {
      res.writeHead(200, { 'content-type': 'application/json' });
      if (req.url.endsWith('/.well-known/openid-configuration')) res.end(JSON.stringify({ issuer, jwks_uri: issuer + 'jwks/' }));
      else res.end(JSON.stringify({ keys: [{ ...publicKey.export({ format: 'jwk' }), kid: 'k1', use: 'sig' }] }));
    });
    await new Promise((r) => idp.listen(0, '127.0.0.1', r));
    issuer = `http://127.0.0.1:${idp.address().port}/application/o/termclaw/`;
    const jwt = (claims) => {
      const enc = (o) => Buffer.from(JSON.stringify(o)).toString('base64url');
      const data = enc({ alg: 'RS256', kid: 'k1' }) + '.' + enc({ iss: issuer, aud: 'termclaw-claude', exp: Math.floor(Date.now() / 1000) + 300, ...claims });
      return data + '.' + crypto.sign('sha256', Buffer.from(data), privateKey).toString('base64url');
    };
    try {
      await page.click('#sidebar button:has-text("MCP")');
      await page.locator('label:has-text("Allow OAuth sign-in") input').check();
      // Saving the checkbox re-renders the MCP page from the stored config, which can undo a mode chosen right after it.
      await sleep(800);
      await waitFor(async () => {
        await page.locator('select:has(option[value="external"])').selectOption('external');
        return page.locator('.card:has-text("OAuth sign-in") button:has-text("Test provider")').isVisible();
      }, { msg: 'external provider form' });
      const fill = async (label, v) => page.locator(`.form label:has-text("${label}") input, .form label:has-text("${label}") + input`).first().fill(v);
      await fill('Issuer URL', issuer);
      await fill('Allowed client ids', 'termclaw-claude');
      await fill('Group with full access', 'termclaw-admins');
      await page.locator('.card:has-text("OAuth sign-in") button:has-text("Test provider")').click();
      await page.waitForSelector('text=signing key(s)');
      await page.locator('.card:has-text("OAuth sign-in") button.primary:has-text("Apply")').click();
      await waitFor(async () => (await (await fetch(`http://127.0.0.1:${MCP_PORT}/.well-known/oauth-protected-resource`)).json()).authorization_servers?.[0] === issuer, { msg: 'metadata points at the provider' });
      const admin = await connect(jwt({ sub: 'a', preferred_username: 'alice', groups: ['termclaw-admins'] }));
      assert.ok((await admin.listTools()).tools.some((t) => t.name === 'send_to_session'));
      await admin.close();
      const user = await connect(jwt({ sub: 'b', groups: [] }));
      assert.ok(!(await user.listTools()).tools.some((t) => t.name === 'send_to_session'));
      await user.close();
      const r = await fetch(mcpUrl, { method: 'POST', headers: { authorization: 'Bearer ' + jwt({ sub: 'c', aud: 'other-app' }) }, body: '{}' });
      assert.strictEqual(r.status, 401);
    } finally {
      await api('updateSettings', { mcp: { oauth: false, oauthMode: 'builtin' } }).catch(() => {});
      idp.close();
    }
  }, { skip: MCP_SKIP });

  await step('P7 list_sessions / send_to_session / wait_until_idle / read_output', async () => {
    needClient();
    const list = await callTool(client, 'list_sessions');
    assert.ok(list.some((s) => s.name === 'dev' && s.project === 'lokal'), 'dev listed: ' + JSON.stringify(list).slice(0, 300));
    const devId = list.find((s) => s.name === 'dev').id;
    ids.dev = devId;
    await callTool(client, 'send_to_session', { session: 'lokal/dev', text: IS_WIN ? '1..3 | % { "mcp-step$_"; Start-Sleep -Milliseconds 500 }' : 'for i in 1 2 3; do echo mcp-step$i; sleep 0.5; done' });
    const w = await callTool(client, 'wait_until_idle', { session: 'dev', project: 'lokal', timeout_sec: 30 });
    assert.strictEqual(w.status, 'waiting');
    assert.match(w.output, /mcp-step3/);
    const r = await callTool(client, 'read_output', { session: devId, lines: 20 });
    assert.match(r.output, /mcp-step2/);
    const r2 = await callTool(client, 'read_output', { session: devId, since: r.marker });
    assert.strictEqual(r2.output.trim(), '');
  }, { skip: MCP_SKIP });

  await step('P7 server instructions explain agent vs. terminal sessions; list_sessions reports the interface', async () => {
    needClient();
    const instr = client.getInstructions() || '';
    assert.match(instr, /Prefer these when you delegate work/);
    assert.match(instr, /plain shell or an agent TUI/);
    const dev = (await callTool(client, 'list_sessions')).find((s) => s.name === 'dev');
    assert.match(dev.interface, /^terminal/);
  }, { skip: MCP_SKIP });

  await step('P7 wait_for_any_idle returns the first finished session', async () => {
    needClient();
    await callTool(client, 'send_to_session', { session: 'lokal/dev', text: IS_WIN ? '1..12 | % { "dev-busy$_"; Start-Sleep -Milliseconds 500 }' : 'for i in $(seq 1 12); do echo dev-busy$i; sleep 0.5; done' });
    await callTool(client, 'send_to_session', { session: 'lokal/reviewer', text: IS_WIN ? 'Start-Sleep 1; "rev-fertig"' : 'sleep 1; echo rev-fertig' });
    const r = await callTool(client, 'wait_for_any_idle', { sessions: ['lokal/dev', 'lokal/reviewer'], timeout_sec: 30, only_new: true });
    assert.strictEqual(r.session, 'reviewer');
    await callTool(client, 'wait_until_idle', { session: 'lokal/dev', timeout_sec: 30 });
  }, { skip: MCP_SKIP });

  await step('P7 resources: subscribe → notifications/resources/updated on status change', async () => {
    needClient();
    const res = await client.listResources();
    const uri = res.resources.find((x) => x.name === 'lokal/dev').uri;
    assert.strictEqual(uri, 'session://lokal/dev/status');
    const got = [];
    client.setNotificationHandler(ResourceUpdatedNotificationSchema, (n) => got.push(n.params.uri));
    await client.subscribeResource({ uri });
    await callTool(client, 'send_to_session', { session: 'lokal/dev', text: 'echo sub-test' });
    await waitFor(() => got.includes(uri), { msg: 'resource update notification', timeout: 10000 });
    const read = await client.readResource({ uri });
    assert.ok(JSON.parse(read.contents[0].text).status);
  }, { skip: MCP_SKIP });

  await step('P7 open_session, run_command, list_hosts, find_free_host, create_directory, create_project', async () => {
    needClient();
    const s = await callTool(client, 'open_session', { project: 'lokal', name: 'mcp-opened' });
    assert.strictEqual(s.name, 'mcp-opened');
    await sleep(2500);
    const rc = await callTool(client, 'run_command', { session: 'lokal/mcp-opened', command: 'Hallo' });
    assert.strictEqual(rc.ran, 'echo saved-cmd-ok');
    assert.ok(Array.isArray(await callTool(client, 'list_hosts')));
    if (SSH) {
      const free = await callTool(client, 'find_free_host', {});
      assert.strictEqual(free.name, 'devbox');
      const d = await callTool(client, 'create_directory', { host: 'devbox', path: 'neu/projekt' });
      assert.match(d.absolute, new RegExp(`termclaw-e2e-${RUN}/neu/projekt$`));
      await assert.rejects(callTool(client, 'create_directory', { host: 'devbox', path: '../x' }));
      const cp = await callTool(client, 'create_project', { name: `mcp-proj-${RUN}`, host: 'devbox', directory: `~/termclaw-e2e-${RUN}/neu/projekt`, start_command: 'echo started-by-mcp; pwd' });
      assert.strictEqual(cp.project.name, `mcp-proj-${RUN}`);
      await waitFor(async () => { const o = await callTool(client, 'read_output', { session: `mcp-proj-${RUN}/shell`, lines: 40 }); return o.output.includes('started-by-mcp') && o.output.includes('neu/projekt'); }, { msg: 'mcp project session ran start command', timeout: 25000 });
    }
  }, { skip: MCP_SKIP });

  await step('P7 permissions: disabled action is refused; read-only token has no write tools', async () => {
    needClient();
    await api('updateSettings', { mcp: { allowRunCommand: false } });
    client = await connect(token);
    await assert.rejects(callTool(client, 'run_command', { session: 'lokal/dev', command: 'Hallo' }), /disabled/);
    const ro = await connect(roToken);
    const tools = (await ro.listTools()).tools.map((t) => t.name);
    assert.ok(tools.includes('read_output') && !tools.includes('send_to_session'));
    await ro.close();
  }, { skip: MCP_SKIP });

  await step('P7 only shared sessions; orchestrator sessions are never targets', async () => {
    needClient();
    const devId = await m.find('p-local', 'dev');
    await api('setSessionFlags', devId, { shared: false });
    await assert.rejects(callTool(client, 'send_to_session', { session: 'lokal/dev', text: 'x' }), /not shared/);
    // run.js also sets { orchestrator: true } and expects dev to vanish from list_sessions, but neither
    // sessions.setFlags (src/main/sessions.js) nor the Rust set_flags knows that flag; orchestrator runs see only
    // their own sessionKeys. Checked here: shared again means listed and reachable again.
    await api('setSessionFlags', devId, { shared: true });
    assert.ok((await callTool(client, 'list_sessions')).some((s) => s.name === 'dev'));
  }, { skip: MCP_SKIP });

  await step('P7 token revoke / renew', async () => {
    const t = await api('createToken', { name: 'tmp' });
    const c = await connect(t.secret);
    await c.close();
    await api('revokeToken', t.id);
    await assert.rejects(connect(t.secret));
    const renewed = await api('renewToken', t.id);
    const c2 = await connect(renewed.secret);
    await c2.close();
  }, { skip: MCP_SKIP });

  await step('P7 orchestration flow via MCP: task to developer, wait, review request to reviewer, read result', async () => {
    needClient();
    const repo = path.join(dir, 'repo');
    fs.mkdirSync(repo, { recursive: true });
    spawnSync('git', ['init', '-q'], { cwd: repo });
    fs.writeFileSync(path.join(repo, 'a.txt'), 'alt\n');
    spawnSync('git', ['add', '.'], { cwd: repo });
    spawnSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'init'], { cwd: repo });
    const cd = IS_WIN ? `Set-Location '${repo}'` : `cd '${repo}'`;
    await callTool(client, 'send_to_session', { session: 'lokal/dev', text: cd });
    await callTool(client, 'send_to_session', { session: 'lokal/reviewer', text: cd });
    await sleep(1000);
    await callTool(client, 'send_to_session', { session: 'lokal/dev', text: IS_WIN ? 'Set-Content a.txt "neu-von-dev"; "DEV-DONE"' : 'echo neu-von-dev > a.txt; echo DEV-DONE' });
    const w1 = await callTool(client, 'wait_until_idle', { session: 'lokal/dev', timeout_sec: 30 });
    assert.match(w1.output, /DEV-DONE/);
    await callTool(client, 'send_to_session', { session: 'lokal/reviewer', text: 'git --no-pager diff' });
    const w2 = await callTool(client, 'wait_until_idle', { session: 'lokal/reviewer', timeout_sec: 30 });
    assert.strictEqual(w2.status, 'waiting');
    const r = await callTool(client, 'read_output', { session: 'lokal/reviewer', lines: 30 });
    assert.match(r.output, /\+neu-von-dev/);
    assert.match(r.output, /-alt/);
  }, { skip: MCP_SKIP });

  await step('P7 stdio bridge (for stdio-only MCP clients) forwards to the HTTP server', async () => {
    const { StdioClientTransport } = require('@modelcontextprotocol/sdk/client/stdio.js');
    // The Rust bridge binary sits next to termclawd (S.stdioBridge); same interface as the Node bridge.
    const bridge = await page.evaluate(() => window.__termclaw.S.stdioBridge).catch(() => null);
    const rsBridge = bridge && fs.existsSync(bridge) ? bridge : path.join(path.dirname(T.bin), 'termclaw-mcp-stdio' + (IS_WIN ? '.exe' : ''));
    assert.ok(fs.existsSync(rsBridge), 'bridge binary exists: ' + rsBridge);
    const c = new Client({ name: 'e2e-stdio', version: '1' });
    await c.connect(new StdioClientTransport({ command: rsBridge, args: [mcpUrl], env: { ...process.env, TERMCLAW_MCP_TOKEN: token } }));
    assert.ok((await callTool(c, 'list_sessions')).some((s) => s.name === 'dev'));
    await c.close();
  }, { skip: MCP_SKIP || (token ? null : 'no MCP token') });

  await step('P7 MCP server can be switched off and on', async () => {
    await api('updateSettings', { mcp: { enabled: false } });
    await waitFor(async () => (await mcpProbe()) === 0, { msg: 'server off', timeout: 5000 });
    await api('updateSettings', { mcp: { enabled: true } });
    await waitFor(async () => (await mcpProbe()) === 401, { msg: 'server back' });
    if (token) client = await connect(token);
  }, { skip: MCP_SKIP });

  await step('P7 all MCP actions are logged and visible in the app', async () => {
    await page.click('#sidebar button:has-text("Audit log")');
    await page.waitForSelector('#audit-body tr');
    const txt = await page.textContent('#audit-body');
    for (const a of ['send_to_session', 'wait_until_idle', 'read_output', 'auth.denied', 'token.revoke']) assert.ok(txt.includes(a), 'audit contains ' + a);
    assert.ok(fs.readFileSync(path.join(dir, 'audit.log'), 'utf8').includes('send_to_session'));
    await shot('p7-audit');
  }, { skip: MCP_SKIP });

  // ---------------- OpenCode agent session ----------------
  await step('Agent session (OpenCode): structured prompt / answer / status', async () => {
    const info = await m.open('p-local', { kind: 'agent', name: 'oc', ...(OPENCODE_MODEL ? { model: OPENCODE_MODEL } : {}) });
    ids.agent = info.id;
    await waitFor(async () => (await m.status(ids.agent)) === 'waiting', { msg: 'agent ready', timeout: 60000 });
    await page.click('#sidebar .proj-name:text("lokal")');
    await page.click('#sidebar .sess:has-text("oc")');
    await page.fill('.chat-input textarea', 'Reply with exactly the word PONG and nothing else. Do not use tools.');
    await page.keyboard.press('Enter');
    await page.waitForSelector('.chat-log .msg.assistant:has-text("PONG")', { timeout: 180000 });
    await waitFor(async () => (await m.status(ids.agent)) === 'waiting', { msg: 'turn finished', timeout: 60000 });
    await shot('agent-session');
  }, { skip: OPENCODE ? null : 'TERMCLAW_E2E_OPENCODE not set' });
  for (const n of ['Agent session: change the model in the UI; kept after reconnect', 'Agent session: slash commands (autocomplete, /help, !shell, /new)', 'ACP: OpenCode via Agent Client Protocol (chat, models, commands)', 'ACP: GitHub Copilot via Agent Client Protocol (chat, models, permission request)', 'P8 orchestrator: start, MCP tools, conflict check, events, pause/stop, max rounds']) {
    await step(n, async () => {}, { skip: 'not ported: needs main-process session objects (modelRef, refresh(), listModels(), orchestrator state) that the Rust test API does not expose' });
  }

  // ---------------- Coding agents: MCP library, skills, deploy ----------------
  const agentWork = path.join(dir, 'agent-proj');
  await step('Agents: MCP library keeps secrets encrypted; skills repository is scanned', async () => {
    ids.mcpGh = await api('librarySave', { name: 'GitHub Tools', type: 'stdio', command: 'npx', args: ['-y', '@mcp/gh'], env: { GH_TOKEN: 'secret-123' } });
    ids.mcpDocs = await api('librarySave', { name: 'docs', type: 'http', url: 'https://docs.example/mcp', headers: { Authorization: 'Bearer hdr-456' } });
    await waitFor(() => { const raw = fs.readFileSync(path.join(dir, 'config.json'), 'utf8'); return raw.includes('GitHub Tools') && !raw.includes('secret-123') && !raw.includes('hdr-456'); }, { msg: 'library saved without clear-text secrets' });
    const back = await api('libraryGet', ids.mcpGh);
    assert.strictEqual(back.env.GH_TOKEN, 'secret-123');
    const skillDir = path.join(dir, 'skills', 'e2e-skill');
    fs.mkdirSync(path.join(skillDir, 'ref'), { recursive: true });
    fs.writeFileSync(path.join(skillDir, 'SKILL.md'), '---\nname: e2e-skill\ndescription: Test skill\n---\n# Test\n');
    fs.writeFileSync(path.join(skillDir, 'ref', 'notes.md'), 'notes');
    const { skills } = await api('skillsList');
    assert.deepStrictEqual(skills.map((s) => [s.name, s.description, s.files.length]), [['e2e-skill', 'Test skill', 2]]);
    await page.click('#sidebar button:has-text("Library")');
    await page.waitForSelector('#library-page td:has-text("e2e-skill")');
    await shot('agents-library');
  });

  await step('Agents: detect, deploy and update on a local project', async () => {
    fs.mkdirSync(agentWork, { recursive: true });
    fs.writeFileSync(path.join(agentWork, '.mcp.json'), JSON.stringify({ mcpServers: { own: { command: 'mine' } } }));
    await api('saveProject', { id: 'p-agents', name: 'agents', type: 'local', tmux: false, directory: agentWork, agentSetup: { scope: 'project', agents: 'auto', mcp: [ids.mcpGh, ids.mcpDocs], skills: ['e2e-skill'] } });
    await page.waitForSelector('#sidebar .proj-name:text("agents")');
    await page.click('#sidebar .proj-name:text("agents")');
    await page.click('#main .main-head button:has-text("Agents ▾")');
    await page.click('.menu div:has-text("Detect installed agents")');
    await page.waitForSelector('.modal td:has-text("Claude Code")', { timeout: 60000 });
    await shot('agents-detect');
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    await page.click('#main .main-head button:has-text("Agents ▾")');
    await page.click('.menu div:has-text("Deploy MCP & skills")');
    await page.waitForSelector('.modal .modal-head:text-matches("Deployed")', { timeout: 120000 });
    await shot('agents-deploy');
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    const manifest = JSON.parse(fs.readFileSync(path.join(agentWork, '.termclaw', 'deployed.json'), 'utf8'));
    const detected = await api('agentsDetect', 'p-agents');
    const installed = detected.filter((a) => a.installed && !a.tool).map((a) => a.id);
    for (const id of installed) assert.ok(manifest[id], 'manifest has ' + id);
    if (installed.includes('claude')) {
      const mcp = JSON.parse(fs.readFileSync(path.join(agentWork, '.mcp.json'), 'utf8')).mcpServers;
      assert.deepStrictEqual(mcp.own, { command: 'mine' }, 'user server kept');
      assert.deepStrictEqual(mcp['github-tools'], { type: 'stdio', command: 'npx', args: ['-y', '@mcp/gh'], env: { GH_TOKEN: 'secret-123' } });
      assert.deepStrictEqual(mcp.docs, { type: 'http', url: 'https://docs.example/mcp', headers: { Authorization: 'Bearer hdr-456' } });
      assert.strictEqual(fs.readFileSync(path.join(agentWork, '.claude', 'skills', 'e2e-skill', 'ref', 'notes.md'), 'utf8'), 'notes');
    }
    if (installed.includes('codex')) assert.ok(fs.existsSync(path.join(agentWork, '.agents', 'skills', 'e2e-skill', 'SKILL.md')), 'codex skills');
    await m.patchProject('p-agents', (p) => ({ agentSetup: { ...p.agentSetup, mcp: [ids.mcpDocs], skills: [] } }));
    const rep = await api('agentsDeploy', 'p-agents');
    assert.ok(rep.ok, JSON.stringify(rep.errors));
    if (installed.includes('claude')) {
      const mcp = JSON.parse(fs.readFileSync(path.join(agentWork, '.mcp.json'), 'utf8')).mcpServers;
      assert.deepStrictEqual(Object.keys(mcp).sort(), ['docs', 'own']);
      assert.ok(!fs.existsSync(path.join(agentWork, '.claude', 'skills', 'e2e-skill')), 'skill removed on update');
      assert.deepStrictEqual(rep.agents.find((a) => a.id === 'claude').mcp.removed, ['github-tools']);
    }
  });

  await step('APM: library entry, deploy installs the package for the agents, check updates, deselect uninstalls', async () => {
    await page.click('#sidebar button:has-text("Library")');
    await page.click('button:has-text("+ APM package")');
    await page.locator('.modal input').first().fill('microsoft/apm-sample-package');
    await page.locator('.modal button.primary').click();
    await page.waitForSelector('#library-page td.mono:has-text("microsoft/apm-sample-package")');
    const lib = await T.testApi('storeGet', { key: 'apmLibrary' });
    const id = lib.find((e) => e.ref === 'microsoft/apm-sample-package').id;
    await assert.rejects(api('apmLibrarySave', { ref: 'owner/repo; rm -rf ~' }), /Invalid package reference/);
    await m.patchProject('p-agents', (p) => ({ agentSetup: { ...p.agentSetup, mcp: [], skills: [], apm: [id] } }));
    const rep = await api('agentsDeploy', 'p-agents');
    assert.ok(rep.apm && rep.apm.ok, JSON.stringify(rep.apm).slice(0, 1500));
    assert.ok(fs.readFileSync(path.join(agentWork, 'apm.yml'), 'utf8').includes('microsoft/apm-sample-package'));
    const out = await api('apmAction', 'p-agents', 'outdated');
    assert.ok(out.ok, out.output);
    await m.patchProject('p-agents', (p) => ({ agentSetup: { ...p.agentSetup, apm: [] } }));
    const rep2 = await api('agentsDeploy', 'p-agents');
    assert.deepStrictEqual(rep2.apm.removed, ['microsoft/apm-sample-package']);
  }, { skip: process.env.TERMCLAW_E2E_APM === '1' ? null : 'TERMCLAW_E2E_APM not set' });

  await step('Skill sources: download skills from Git, deploy them, update from Git and deploy again', async () => {
    const repo = path.join(dir, 'skill-source-repo');
    const g = (...args) => { const r = spawnSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', ...args], { cwd: repo, encoding: 'utf8' }); if (r.status !== 0) throw new Error(r.stderr); };
    fs.mkdirSync(path.join(repo, 'skills', 'git-alpha'), { recursive: true });
    fs.mkdirSync(path.join(repo, 'skills', 'git-beta', 'ref'), { recursive: true });
    fs.mkdirSync(path.join(repo, 'skills', 'e2e-skill'), { recursive: true });
    fs.writeFileSync(path.join(repo, 'skills', 'git-alpha', 'SKILL.md'), '---\nname: git-alpha\ndescription: Alpha from Git\n---\nversion 1\n');
    fs.writeFileSync(path.join(repo, 'skills', 'git-beta', 'SKILL.md'), '---\nname: git-beta\ndescription: Beta from Git\n---\nbeta\n');
    fs.writeFileSync(path.join(repo, 'skills', 'git-beta', 'ref', 'notes.md'), 'notes');
    fs.writeFileSync(path.join(repo, 'skills', 'e2e-skill', 'SKILL.md'), '---\nname: e2e-skill\ndescription: duplicate\n---\n');
    fs.writeFileSync(path.join(repo, 'README.md'), 'not a skill');
    g('init', '-q', '-b', 'main'); g('add', '.'); g('commit', '-qm', 'v1');

    await page.click('#sidebar button:has-text("Library")');
    await page.click('button:has-text("+ Git source")');
    await page.locator('.modal input').nth(0).fill(repo);
    await page.locator('.modal input').nth(2).fill('skills');
    await page.locator('.modal input').nth(3).fill('team-skills');
    await page.locator('.modal button.primary').click();
    await page.waitForSelector('#library-page td:has-text("2 skills")', { timeout: 60000 });
    await page.waitForSelector('#library-page tr:has(b:text("git-alpha")) .tag:text("team-skills")');
    const { skills } = await api('skillsList');
    assert.match(skills.find((s) => s.source === 'team-skills' && s.name === 'e2e-skill').error, /already used by your skills/);
    await shot('skill-sources');

    await m.patchProject('p-agents', (p) => ({ agentSetup: { ...p.agentSetup, mcp: [], apm: [], skills: ['git-alpha', 'git-beta'] } }));
    const rep = await api('agentsDeploy', 'p-agents');
    assert.ok(rep.ok, JSON.stringify(rep.errors));
    const claudeSkill = path.join(agentWork, '.claude', 'skills', 'git-alpha', 'SKILL.md');
    const hasClaude = rep.agents.some((a) => a.id === 'claude' && a.installed);
    if (hasClaude) {
      assert.match(fs.readFileSync(claudeSkill, 'utf8'), /version 1/);
      assert.strictEqual(fs.readFileSync(path.join(agentWork, '.claude', 'skills', 'git-beta', 'ref', 'notes.md'), 'utf8'), 'notes');
    }
    fs.writeFileSync(path.join(repo, 'skills', 'git-alpha', 'SKILL.md'), '---\nname: git-alpha\ndescription: Alpha from Git\n---\nversion 2\n');
    g('commit', '-qam', 'v2');
    const rep2 = await api('agentsUpdateSkillsAndDeploy', 'p-agents');
    assert.ok(rep2.sources.length === 1 && rep2.sources[0].ok && / v2$/.test(rep2.sources[0].commit), JSON.stringify(rep2.sources));
    if (hasClaude) assert.match(fs.readFileSync(claudeSkill, 'utf8'), /version 2/);
    await m.patchProject('p-agents', (p) => ({ agentSetup: { ...p.agentSetup, skills: [] } }));
    await api('agentsDeploy', 'p-agents');
  });

  await step('Agents: install command per shell (agentsList)', async () => {
    // run.js also called agentSetup().installCommand() in the main process; not exposed, only the list is checked.
    const r = await api('agentsList');
    const claude = r.find((a) => a.id === 'claude');
    assert.ok(claude && claude.install && claude.install.powershell.includes('install.ps1'), 'powershell installer');
    assert.ok(/install\.sh/.test(claude.install.posix || JSON.stringify(claude.install)), 'posix installer');
  });

  await step('Agents: deploy over a POSIX shell (WSL)', async () => {
    const wdir = `/tmp/termclaw-agents-${RUN}`;
    await api('saveProject', { id: 'p-agents-wsl', name: 'agents-wsl', type: 'wsl', wslDistro: WSL, tmux: false, directory: wdir, agentSetup: { scope: 'project', agents: 'auto', mcp: [ids.mcpDocs], skills: ['e2e-skill'] } });
    spawnSync('wsl.exe', ['-d', WSL, '--', 'mkdir', '-p', wdir]);
    const rep = await api('agentsDeploy', 'p-agents-wsl');
    assert.ok(rep.ok, JSON.stringify(rep.errors));
    assert.strictEqual(rep.target, 'posix');
    const out = spawnSync('wsl.exe', ['-d', WSL, '--', 'cat', `${wdir}/.termclaw/deployed.json`], { encoding: 'utf8' }).stdout;
    assert.ok(JSON.parse(out)._updated, 'manifest written via POSIX shell');
    spawnSync('wsl.exe', ['-d', WSL, '--', 'rm', '-rf', wdir]);
  }, { skip: WSL ? null : 'TERMCLAW_E2E_WSL not set' });

  await step('Agents: deploy over SSH (detect, write skills and manifest)', async () => {
    // The Target write/read probe of run.js uses main-process classes and is dropped.
    await m.patchProject('p-ssh', { agentSetup: { scope: 'project', agents: 'auto', mcp: [ids.mcpDocs], skills: ['e2e-skill'] } });
    const rep = await api('agentsDeploy', 'p-ssh');
    assert.ok(rep.ok, JSON.stringify(rep.errors));
    assert.strictEqual(rep.target, 'posix');
    const mf = JSON.parse(sshRun(`cat ~/termclaw-e2e-${RUN}/proj1/.termclaw/deployed.json`));
    assert.ok(mf._updated, 'manifest written over SSH');
  }, { skip: SSH ? null : 'TERMCLAW_E2E_SSH not set' });

  // ---------------- Phase 2/6: persistence after restart ----------------
  await step('P2/P6 configuration and open sessions/layout survive restart (tmux re-attach)', async () => {
    await page.click('#sidebar .proj-name:text("lokal")');
    const tiles = page.locator('#main .main-head button:has-text("Tiles")');
    if (await tiles.isVisible()) await tiles.click();
    await waitFor(async () => ((await m.project('p-local')).layout || {}).mode === 'tiles', { msg: 'tiles saved', timeout: 5000 });
    await sleep(500);
    const before = (await m.sessions()).map((s) => `${s.projectId}/${s.name}`).sort();
    await T.close();
    T = await launch({ dataDir: dir, env: { TERMCLAW_NO_RESTORE: '0' } });
    ({ page, errors } = T);
    m = M(T);
    await page.waitForSelector('#sidebar .proj-name:text("lokal")');
    const after = await waitFor(async () => { const l = (await m.sessions()).map((s) => `${s.projectId}/${s.name}`).sort(); return l.length >= before.length ? l : null; }, { msg: `sessions restored (before: ${before.join(', ')})`, timeout: 20000 });
    assert.deepStrictEqual(after, before);
    assert.strictEqual(((await m.project('p-local')).layout || {}).mode, 'tiles');
    if (SSH) {
      const sid = await m.find('p-ssh', 'shell');
      await waitFor(async () => /tick-\d+/.test(await m.output(sid, 100)), { msg: 'tmux re-attached with running loop', timeout: 25000 });
    }
    await shot('restart');
  });

  await step('General: keyboard shortcuts for new session, project switch, tiles, overview', async () => {
    await page.click('#sidebar .proj-name:text("lokal")');
    const n = (await m.sessions()).filter((s) => s.projectId === 'p-local').length;
    await page.keyboard.press('ControlOrMeta+Shift+KeyT');
    await waitFor(async () => (await m.sessions()).filter((s) => s.projectId === 'p-local').length === n + 1, { msg: 'Ctrl+Shift+T opened session' });
    // The new session takes focus a moment later; a shortcut pressed in between can get lost, so it is repeated
    // (only while the overview is not shown: the shortcut toggles it).
    await waitFor(async () => {
      if (await page.locator('.ov-group').first().isVisible()) return true;
      await page.keyboard.press('ControlOrMeta+Shift+KeyO');
      return page.locator('.ov-group').first().waitFor({ timeout: 1500 }).then(() => true, () => false);
    }, { msg: 'Ctrl+Shift+O opened the overview', timeout: 10000 });
    await page.keyboard.press('ControlOrMeta+Digit1');
    await page.waitForSelector('#sidebar .proj.selected .proj-name:text("lokal")');
    const before = ((await m.project('p-local')).layout || {}).mode;
    await page.keyboard.press('ControlOrMeta+Shift+KeyG');
    await waitFor(async () => ((await m.project('p-local')).layout || {}).mode !== before, { msg: 'Ctrl+Shift+G toggled tiles' });
  });

  await step('General: stable with 5 projects and 15 concurrent sessions', async () => {
    for (let i = 1; i <= 4; i++) await api('saveProject', { id: 'p-load' + i, name: 'last' + i, type: 'local', tmux: false, thresholdSec: 2 });
    const target = 15;
    const pids = ['p-local', 'p-load1', 'p-load2', 'p-load3', 'p-load4'];
    const terms = async () => (await m.sessions()).filter((s) => s.kind === 'terminal' && pids.includes(s.projectId));
    let k = 0;
    while ((await terms()).length < target) await m.open(pids[k++ % pids.length], { name: 'load' });
    const terminals = await terms();
    assert.ok(terminals.length >= 15, 'sessions: ' + terminals.length);
    await sleep(4000);
    await Promise.all(terminals.map((s) => m.send(s.id, 'echo alive-' + s.id.slice(0, 6))));
    await waitFor(async () => {
      const outs = await Promise.all(terminals.map((s) => m.output(s.id, 30)));
      return outs.every((o, i) => (o || '').includes('alive-' + terminals[i].id.slice(0, 6)));
    }, { msg: 'all 15 sessions respond', timeout: 30000 });
    await page.keyboard.press('ControlOrMeta+Shift+KeyO');
    await page.waitForSelector('.ov-group >> nth=4');
    const tiles = await page.$$eval('.ov-group .tile', (t) => t.length);
    assert.ok(tiles >= 15, 'overview tiles ' + tiles);
    await shot('general-15-sessions');
    // Dropped from run.js: main-process RSS (process.memoryUsage) is not available; termclawd's own RSS instead.
    const ps = spawnSync('ps', ['-o', 'rss=', '-p', String(T.proc.pid)], { encoding: 'utf8' });
    if (ps.status === 0 && ps.stdout.trim()) console.log(`   termclawd RSS ${(Number(ps.stdout.trim()) / 1024).toFixed(0)} MB with ${tiles} sessions`);
  });

  await step('General: no renderer errors', async () => {
    assert.deepStrictEqual(errors.filter((e) => !/Autofill|DevTools|favicon/.test(e)), [], 'failed requests: ' + [...(errors.failed || []), ...(errors.failedAt || [])].join(', '));
  });

  // cleanup
  try {
    for (const s of await m.sessions()) await m.close(s.id, true).catch(() => {});
    await sleep(1000);
  } catch {}
  await T.close();
  if (SSH) sshRun(`tmux ls -F '#S' 2>/dev/null | grep -- '-${RUN}-' | xargs -r -n1 tmux kill-session -t; rm -rf ~/termclaw-e2e-${RUN}`);

  const failed = results.filter((r) => r.status === 'fail');
  const passed = results.filter((r) => r.status === 'pass');
  console.log(`\n${passed.length} passed, ${failed.length} failed, ${results.length - passed.length - failed.length} skipped`);
  fs.writeFileSync(path.join(SHOTS, 'results.json'), JSON.stringify(results, null, 2));
  process.exit(failed.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(2); });

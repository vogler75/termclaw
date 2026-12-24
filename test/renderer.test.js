'use strict';
// Unit tests for the shared renderer helpers (the backend is tested in termclaw-rs with cargo test).
const test = require('node:test');
const assert = require('node:assert');

test('session menu separates selected and Start all hosts from the full SSH directory', async () => {
  const { sessionHostMenus } = require('../src/renderer/session-hosts.js');
  const hosts = ['a', 'b', 'c'].map((id) => ({ id, name: id, hostname: id + '.test' }));
  const project = { id: 'p', hosts: ['b', 'missing'], terminals: [{ hostId: 'b' }, {}, { hostId: 'a' }] };
  const opened = [];
  const open = (id, opts) => opened.push([id, opts.hostId]);
  const [selected, all] = sessionHostMenus(project, hosts, null, open);
  assert.strictEqual(selected.label, 'Project hosts');
  assert.deepStrictEqual(selected.children.map((x) => x.label || x), ['b (b.test)', 'a (a.test)', '-', 'Open all 2 hosts']);
  assert.deepStrictEqual(all.children.map((x) => x.label), ['a (a.test)', 'b (b.test)', 'c (c.test)']);
  await selected.children.at(-1).action();
  assert.deepStrictEqual(opened, [['p', 'b'], ['p', 'a']]);
  assert.deepStrictEqual(sessionHostMenus({}, hosts, null, open).map((x) => x.label), ['All SSH hosts']);
  const remote = sessionHostMenus(project, [hosts[0]], {}, open);
  assert.strictEqual(remote.length, 1);
  assert.deepStrictEqual(remote[0].children.map((x) => x.label), ['a (a.test)']);
});

test('file viewer helpers: format detection, JSON validation, and syntax tokenization', () => {
  const { detectFormat, validateJson, tokenizeLine } = require('../src/renderer/file-viewer.js');

  assert.deepStrictEqual(detectFormat('README.md'), { id: 'markdown', label: 'Markdown', previewable: true });
  assert.deepStrictEqual(detectFormat('docker-compose.yml'), { id: 'yaml', label: 'YAML', previewable: false });
  assert.deepStrictEqual(detectFormat('package.json'), { id: 'json', label: 'JSON', previewable: false });
  assert.deepStrictEqual(detectFormat('Dockerfile'), { id: 'shell', label: 'Dockerfile', previewable: false });
  assert.deepStrictEqual(detectFormat('logo.svg'), { id: 'xml', label: 'SVG', previewable: true });
  assert.deepStrictEqual(detectFormat('main.rs'), { id: 'code', label: 'Rust', previewable: false });

  const okJson = validateJson('{"a":1,"b":true}');
  assert.strictEqual(okJson.valid, true);
  assert.match(okJson.pretty, /\n  "a": 1,/);
  assert.strictEqual(validateJson('{bad}').valid, false);

  const jsonToks = tokenizeLine('  "name": "termclaw",', 'json');
  assert.ok(jsonToks.some((t) => t.cls === 'tok-key' && t.text.includes('"name"')));
  assert.ok(jsonToks.some((t) => t.cls === 'tok-str' && t.text === '"termclaw"'));

  const ymlToks = tokenizeLine('  port: 8080 # web', 'yaml');
  assert.ok(ymlToks.some((t) => t.cls === 'tok-key' && t.text === 'port'));
  assert.ok(ymlToks.some((t) => t.cls === 'tok-num' && t.text === '8080'));
  assert.ok(ymlToks.some((t) => t.cls === 'tok-cmt' && t.text.includes('# web')));

  const mdToks = tokenizeLine('## Heading', 'markdown');
  assert.deepStrictEqual(mdToks, [{ cls: 'tok-h', text: '## Heading' }]);
});

test('terminal copy: shared indentation is removed, relative indentation kept', () => {
  const { stripGutter, pasteLines } = require('../src/renderer/seltext.js');
  assert.strictEqual(stripGutter('  if x:\n      y()\n\n  z()'), 'if x:\n    y()\n\nz()');
  assert.strictEqual(stripGutter('  one line'), 'one line');
  // a selection that starts mid-line shares no indentation
  assert.strictEqual(stripGutter('tail of line\n  next'), 'tail of line\n  next');
  assert.strictEqual(stripGutter('  a\r\n  b'), 'a\r\nb');
  assert.strictEqual(stripGutter(''), '');
  assert.strictEqual(pasteLines('ls\n'), 1);
  assert.strictEqual(pasteLines('a\r\nb\nc'), 3);
});

test('hosts menu local shells: zsh on macOS, PowerShell / cmd / WSL on Windows, login shell on Linux', () => {
  const { hostLocalShells } = require('../src/renderer/host-shells.js');

  assert.deepStrictEqual(hostLocalShells('darwin', [
    { id: '/bin/bash', label: 'bash', menu: true },
    { id: '/opt/homebrew/bin/zsh', label: 'zsh', menu: false },
  ]), [{ id: '/opt/homebrew/bin/zsh', label: 'zsh', menuLabel: 'Local terminal (zsh)' }]);

  assert.deepStrictEqual(hostLocalShells('darwin', []), [
    { id: '/bin/zsh', label: 'zsh', menuLabel: 'Local terminal (zsh)' },
  ]);

  assert.deepStrictEqual(hostLocalShells('win32', [
    { id: 'powershell', label: 'Windows PowerShell', menu: true },
    { id: 'pwsh', label: 'PowerShell 7', menu: true },
    { id: 'cmd', label: 'Command Prompt', menu: true },
    { id: 'gitbash', label: 'Git Bash', menu: true },
    { id: 'wsl:Ubuntu', label: 'WSL: Ubuntu', menu: true },
    { id: 'wsl:Debian', label: 'WSL: Debian', menu: true },
  ]), [
    { id: 'powershell', label: 'Windows PowerShell', menuLabel: 'Local: Windows PowerShell' },
    { id: 'pwsh', label: 'PowerShell 7', menuLabel: 'Local: PowerShell 7' },
    { id: 'cmd', label: 'Command Prompt', menuLabel: 'Local: Command Prompt' },
    { id: 'wsl:Ubuntu', label: 'WSL: Ubuntu', menuLabel: 'Local: WSL: Ubuntu' },
    { id: 'wsl:Debian', label: 'WSL: Debian', menuLabel: 'Local: WSL: Debian' },
  ]);

  assert.deepStrictEqual(hostLocalShells('win32', []), [
    { id: 'powershell', label: 'Windows PowerShell', menuLabel: 'Local: Windows PowerShell' },
    { id: 'cmd', label: 'Command Prompt', menuLabel: 'Local: Command Prompt' },
  ]);

  assert.deepStrictEqual(hostLocalShells('linux', [
    { id: '/bin/bash', label: 'bash', menu: true },
    { id: '/bin/zsh', label: 'zsh', menu: false },
  ]), [{ id: '/bin/bash', label: 'bash', menuLabel: 'Local terminal (bash)' }]);
});

test('remote connect URL parser extracts base URL, token, and hostname', async () => {
  const { parseConnectInput } = await import('../src/renderer/remotes.js');
  assert.deepStrictEqual(parseConnectInput('http://100.64.0.5:47901/?token=tcr_abc123'), {
    url: 'http://100.64.0.5:47901',
    token: 'tcr_abc123',
    host: '100.64.0.5',
  });
  assert.deepStrictEqual(parseConnectInput('https://dev.example.com/termclaw/'), {
    url: 'https://dev.example.com/termclaw',
    token: '',
    host: 'dev.example.com',
  });
  assert.deepStrictEqual(parseConnectInput(''), { url: '', token: '', host: '' });
});

test('markdown table helpers parse empty cells, Windows paths, escaped pipes, code pipes, and alignments', () => {
  const { splitTableRow, isTableSep, tableAligns } = require('../src/renderer/file-viewer.js');
  assert.deepStrictEqual(
    splitTableRow('| | **OA** `oa-nuc3` (192.168.1.7) | **V8** `v8-srv1` (192.168.1.118) |'),
    ['', '**OA** `oa-nuc3` (192.168.1.7)', '**V8** `v8-srv1` (192.168.1.118)'],
  );
  assert.deepStrictEqual(
    splitTableRow('| Config file | `C:\\WinCC_OA_Proj\\Test321\\config\\ucp.json` | `...\\dist\\ucp.json` |'),
    ['Config file', '`C:\\WinCC_OA_Proj\\Test321\\config\\ucp.json`', '`...\\dist\\ucp.json`'],
  );
  assert.deepStrictEqual(
    splitTableRow('| Expr | `a | b` | foo \\| bar |'),
    ['Expr', '`a | b`', 'foo | bar'],
  );
  assert.strictEqual(isTableSep('|---|---|---|'), true);
  assert.strictEqual(isTableSep('|:---|---:|:---:|'), true);
  assert.strictEqual(isTableSep('|-|-|'), true);
  assert.strictEqual(isTableSep('---'), false);
  assert.strictEqual(isTableSep('| not | a sep |'), false);
  assert.deepStrictEqual(tableAligns('|:---|---:|:---:|'), ['left', 'right', 'center']);
});

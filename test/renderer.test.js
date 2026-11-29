'use strict';
// Unit tests for the shared renderer helpers (the backend is tested in termclaw-rs with cargo test).
const test = require('node:test');
const assert = require('node:assert');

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

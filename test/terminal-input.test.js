'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { Terminal } = require('@xterm/xterm');
const { clipboardShortcut, terminalLinks } = require('../src/renderer/terminal-input.js');

test('terminal clipboard shortcuts leave Ctrl+C to the PTY', () => {
  for (const mac of [true, false]) {
    const mod = mac ? { metaKey: true } : { ctrlKey: true };
    assert.equal(clipboardShortcut({ code: 'KeyC', ctrlKey: true }, mac), undefined);
    assert.equal(clipboardShortcut({ code: 'KeyC', ...mod, shiftKey: true }, mac), 'copy');
    assert.equal(clipboardShortcut({ code: 'KeyV', ...mod, shiftKey: true }, mac), 'paste');
    assert.equal(clipboardShortcut({ code: 'KeyV', ...mod }, mac), 'paste');
  }
  assert.equal(clipboardShortcut({ code: 'KeyC', metaKey: true }, true), 'copy');
  assert.equal(clipboardShortcut({ code: 'Insert', ctrlKey: true }, false), 'copy');
  assert.equal(clipboardShortcut({ code: 'Insert', shiftKey: true }, false), 'paste');
});

test('terminal links preserve long URLs through soft wraps and stop at hard breaks', async t => {
  const term = new Terminal({ cols: 40, rows: 10, allowProposedApi: true });
  t.after(() => term.dispose());
  const url = 'https://example.org/a_(b)!*?q=' + 'x'.repeat(2400) + '&next=%2F#end';
  await new Promise(resolve => term.write('(' + url + ').\r\nHTTP://[::1]:8080/path\r\nother', resolve));
  const last = Math.ceil((url.length + 1) / term.cols);
  for (const y of [1, 25, last]) {
    const [link] = terminalLinks(term, y, () => {});
    assert.equal(link.text, url);
    assert.deepEqual(link.range.start, { x: 2, y: 1 });
    assert.deepEqual(link.range.end, { x: url.length % term.cols + 1, y: last });
  }
  assert.equal(terminalLinks(term, last + 1)[0].text, 'HTTP://[::1]:8080/path');
  assert.deepEqual(terminalLinks(term, last + 2), []);
});

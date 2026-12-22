// Leave plain Ctrl+C to xterm even when text is selected.
export function clipboardShortcut(e, mac) {
  if (e.altKey || (mac ? e.ctrlKey : e.metaKey)) return;
  if (!mac && e.code === 'Insert') {
    if (e.ctrlKey && !e.shiftKey) return 'copy';
    if (e.shiftKey && !e.ctrlKey) return 'paste';
  }
  if (!(mac ? e.metaKey : e.ctrlKey)) return;
  if (e.code === 'KeyC' && (mac || e.shiftKey)) return 'copy';
  if (e.code === 'KeyV') return 'paste';
}

// A URL can span many soft wraps. Never offer a prefix if we hit the scan limit.
export function terminalLinks(term, y, activate) {
  const buffer = term.buffer.active;
  let first = y - 1;
  let last = first;
  const limit = Math.ceil(32768 / term.cols);
  while (first > 0 && buffer.getLine(first)?.isWrapped) {
    if (last - first >= limit) return [];
    first--;
  }
  while (buffer.getLine(last + 1)?.isWrapped) {
    if (last - first >= limit) return [];
    last++;
  }
  let text = '';
  const rows = [];
  for (let i = first; i <= last; i++) {
    const line = buffer.getLine(i);
    if (!line) return [];
    rows.push({ line, offset: text.length });
    text += line.translateToString(true);
  }
  // xterm ranges count cells (1-based, inclusive), regex indices count UTF-16 units.
  function position(index) {
    const row = rows.findLastIndex(r => r.offset <= index);
    const { line, offset } = rows[row];
    let n = offset;
    for (let x = 0; x < term.cols; x++) {
      const cell = line.getCell(x);
      if (!cell.getWidth()) continue;
      n += cell.getChars().length || 1;
      if (n > index) return { x: x + 1, y: first + row + 1 };
    }
  }
  const links = [];
  for (const match of text.matchAll(/https?:\/\/[^\s<>"'`{}|\\]+/gi)) {
    // Keep balanced parentheses and IPv6 brackets, discard enclosing punctuation.
    let url = match[0];
    let depth = 0, brackets = 0;
    for (let i = 0; i < url.length; i++) {
      if (url[i] === '(') depth++;
      if (url[i] === '[') brackets++;
      if ((url[i] === ')' && --depth < 0) || (url[i] === ']' && --brackets < 0)) {
        url = url.slice(0, i);
        break;
      }
    }
    url = url.replace(/[.,:!?]+$/, '');
    try { new URL(url); } catch { continue; }
    const start = position(match.index);
    const end = position(match.index + url.length - 1);
    if (start && end) links.push({ range: { start, end }, text: url, activate });
  }
  return links;
}

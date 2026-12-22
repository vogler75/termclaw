// Tauri replacement for src/main/preload.js: exposes the same window.termclaw = {call, on, pathForFile}
// so the Electron renderer bundle runs unmodified. Native paste and file drops are turned into
// synthetic DOM events whose File objects map back to local paths through pathForFile.
(() => {
  'use strict';
  const { core, event } = window.__TAURI__;
  const listeners = new Map();
  const deliver = (channel, payload) => {
    for (const cb of listeners.get(channel) || []) {
      try { cb(payload); } catch (err) { console.error(err); }
    }
  };
  event.listen('event', (e) => deliver(e.payload.channel, e.payload.payload));

  // session:data either rides on the 'event' stream (default) or on a dedicated Channel.
  core.invoke('data_transport').then((mode) => {
    if (mode !== 'channel') return;
    const ch = new core.Channel();
    ch.onmessage = (m) => deliver('session:data', m);
    return core.invoke('subscribe_data', { channel: ch });
  }).catch((e) => console.error('data transport', e));

  // File -> local path. WeakMap keeps the exact object; the key map survives engines that hand out
  // new File wrappers from DataTransfer.files.
  const byFile = new WeakMap();
  const byKey = new Map();
  let stamp = 1;
  const keyOf = (f) => `${f.name}|${f.size}|${f.lastModified}`;
  function fileFor(path) {
    const f = new File([], path.split(/[\\/]/).pop() || path, { lastModified: stamp++ });
    byFile.set(f, path);
    byKey.set(keyOf(f), path);
    if (byKey.size > 500) byKey.delete(byKey.keys().next().value);
    return f;
  }
  const pathForFile = (f) => (f && (byFile.get(f) || byKey.get(keyOf(f)))) || '';

  const asError = (e) => (e instanceof Error ? e : new Error(typeof e === 'string' ? e : (e && e.message) || String(e)));

  function withData(ev, prop, dt) {
    if (ev[prop] !== dt) Object.defineProperty(ev, prop, { value: dt });
    return ev;
  }

  async function nativePaste() {
    const target = document.activeElement || document.body;
    const clip = await core.invoke('read_clipboard');
    const dt = new DataTransfer();
    if (clip.text) dt.setData('text/plain', clip.text);
    for (const p of clip.files) dt.items.add(fileFor(p));
    if (clip.hasImage) {
      const buf = await core.invoke('read_clipboard_image');
      dt.items.add(new File([buf], 'clipboard.png', { type: 'image/png' }));
    }
    if (target !== document.activeElement) return;
    let ev;
    try { ev = new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }); } catch { ev = new Event('paste', { bubbles: true, cancelable: true }); }
    withData(ev, 'clipboardData', dt);
    const unhandled = target.dispatchEvent(ev);
    const editable = target.isContentEditable || /^(INPUT|TEXTAREA)$/.test(target.tagName);
    if (unhandled && editable && clip.text) document.execCommand('insertText', false, clip.text);
  }
  event.listen('native-copy', () => document.execCommand('copy'));
  event.listen('native-paste', () => nativePaste().catch((e) => console.error('paste', e)));

  // Native drag: Tauri reports paths + logical position; hit-test and replay the HTML5 sequence.
  let dragPaths = [];
  let dragEl = null;
  function dragEvent(type, el, x, y, related) {
    const dt = new DataTransfer();
    for (const p of dragPaths) dt.items.add(fileFor(p));
    const init = { bubbles: true, cancelable: true, clientX: x, clientY: y, relatedTarget: related || null, dataTransfer: dt };
    let ev;
    try { ev = new DragEvent(type, init); } catch { ev = new MouseEvent(type, init); }
    el.dispatchEvent(withData(ev, 'dataTransfer', dt));
  }
  function onNativeDrag(d) {
    if (d.paths) dragPaths = d.paths;
    if (d.kind === 'leave') {
      if (dragEl) dragEvent('dragleave', dragEl, 0, 0, null);
      dragEl = null;
      return;
    }
    const el = document.elementFromPoint(d.x, d.y) || document.body;
    if (el !== dragEl) {
      if (dragEl) dragEvent('dragleave', dragEl, d.x, d.y, el);
      dragEvent('dragenter', el, d.x, d.y, dragEl);
      dragEl = el;
    }
    dragEvent('dragover', el, d.x, d.y, null);
    if (d.kind === 'drop') {
      dragEvent('drop', el, d.x, d.y, null);
      dragEl = null;
    }
  }
  event.listen('native-drag', ({ payload }) => onNativeDrag(payload));

  async function call(method, ...args) {
    try {
      if (method === 'saveImage') {
        const [bytes, mime] = args;
        return await core.invoke('save_image', bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes), { headers: { 'x-mime': String(mime || '') } });
      }
      if (method === 'paste') return await nativePaste();
      return await core.invoke('api_call', { method, args });
    } catch (e) {
      throw asError(e);
    }
  }

  window.termclaw = {
    call,
    pathForFile,
    on: (channel, cb) => {
      if (!listeners.has(channel)) listeners.set(channel, new Set());
      listeners.get(channel).add(cb);
      return () => listeners.get(channel).delete(cb);
    },
  };

  // Renderer errors go to the app log (stderr).
  const log = (line) => core.invoke('renderer_log', { line: String(line) }).catch(() => {});
  window.addEventListener('error', (e) => log(`window error: ${e.message} @ ${e.filename}:${e.lineno}`));
  window.addEventListener('unhandledrejection', (e) => log(`unhandled rejection: ${(e.reason && e.reason.message) || e.reason}`));
})();

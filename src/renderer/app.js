// Renderer entry: state, sidebar (project tree), project views (tabs / tiles), overview and shortcuts.
import { h, clear, toast, contextMenu, prompt, confirmDialog, timeAgo, modal } from './ui.js';
import { TermView } from './terms.js';
import { SCHEMES, schemeById } from './schemes.js';
import { renderChat, renderChatLog, renderPermission, renderQuestion, renderActivity, renderPlan } from './chat.js';
import * as pages from './pages.js';
import * as agents from './agents.js';
import * as files from './files.js';
import * as docker from './docker.js';
import * as monitor from './monitor.js';
import * as git from './git.js';
import * as schedules from './schedules.js';
import * as remotes from './remotes.js';
import { hostLocalShells } from './host-shells.js';

const call = (m, ...a) => window.termclaw.call(m, ...a);

export const S = {
  config: { projects: [], hosts: [], settings: {}, orchestrators: [], remoteShares: [] },
  sessions: new Map(),
  remotes: [],
  hosts: [],
  forwards: {},
  mcp: {},
  web: {},
  tokens: [],
  orchestrators: [],
  schedules: [],
  templates: [],
  audit: [],
  platform: 'win32',
  view: 'project', // project | overview | hosts | orch | sched | mcp | audit | settings
  projectId: null,
  orchId: null,
  active: {}, // projectId -> sessionId
  collapsed: new Set(),
  collapsedRemotes: new Set(),
  agentMessages: new Map(),
  agentLive: new Map(),
  agentLog: new Map(),
  orchMessages: new Map(),
  orchLive: new Map(),
};
const terms = new Map(); // sessionId -> TermView
const isMac = () => S.platform === 'darwin';

// ---------- helpers ----------
export const HOSTS_PROJECT_ID = '__hosts__';
const hostsProject = () => ({ id: HOSTS_PROJECT_ID, name: 'Hosts', type: 'local', layout: S.config.hostLayout || { mode: 'tabs' } });
export const remoteById = (rid) => (S.remotes || []).find((r) => r.id === rid) || null;
export const remoteProjects = () => (S.remotes || []).flatMap((r) => r.projects || []);
export const allProjects = () => [...(S.config.projects || []), ...remoteProjects()];
const isRemoteProject = (p) => !!(p && p._remoteId);
const projectHost = (p) => {
  if (!p || !p.hostId) return null;
  const list = p._remoteId ? (remoteById(p._remoteId)?.hosts || []) : (S.config.hosts || []);
  return list.find((x) => x.id === p.hostId) || null;
};
export const project = (id) => (id === HOSTS_PROJECT_ID ? hostsProject() : S.config.projects.find((p) => p.id === id) || remoteProjects().find((p) => p.id === id));
export const projectSessions = (pid) => [...S.sessions.values()].filter((s) => s.projectId === pid);
const mode = (p) => (p && p.layout && p.layout.mode) || 'tabs';
// Project tool tabs (Files, Git, Docker, Monitor), shown before sessions when open. Each module has mount(ctx, el, projectId) and unmount().
const FILES_SVG = '<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M2 4.5a1.5 1.5 0 0 1 1.5-1.5h3l1.5 1.5h4.5A1.5 1.5 0 0 1 14 6v5.5a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 11.5z"/></svg>';
const GIT_SVG = '<svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><circle cx="4.5" cy="3.2" r="1.7"/><circle cx="4.5" cy="12.8" r="1.7"/><circle cx="11.5" cy="5.2" r="1.7"/><path d="M4.5 4.9v6.2M11.5 6.9c0 3.2-7 2.2-7 4.2"/></svg>';
const EXTRAS = [
  { key: 'files', label: 'Files', glyph: () => h('span', { class: 'tool-glyph', html: FILES_SVG }), title: 'File explorer: browse, preview, upload and download files', on: (p) => !(p.type === 'ssh' && p.remoteOs === 'windows'), mod: files },
  { key: 'git', label: 'Git', glyph: (p) => h('span', { class: gitGlyphClass(p.id), 'data-git-glyph': p.id, title: gitTitle(p.id), html: GIT_SVG }), title: 'Git repositories: changes, commit, push and pull, branches, history', on: (p) => !!(p.git && p.git.enabled), mod: git },
  { key: 'docker', label: 'Docker', glyph: () => '🐳', title: 'Docker containers, images and volumes', on: (p) => !!(p.docker && p.docker.enabled), mod: docker },
  { key: 'monitor', label: 'Monitor', glyph: () => '📈', title: 'CPU, memory, disk and network I/O, mounts and programs of the machine', on: (p) => !!(p.monitor && p.monitor.enabled), mod: monitor },
];
// Git icon: green when every repository is clean, orange-red only when there are uncommitted changes, neutral gray when unknown.
const gitState = new Map(); // projectId -> { clean: true|false|null, dirtyRepos: string[], totalChanges: number }
const gitGlyphClass = (pid) => {
  const st = gitState.get(pid);
  if (!st || st.clean === null) return 'git-glyph';
  return 'git-glyph ' + (st.clean ? 'clean' : 'dirty');
};
const gitTitle = (pid) => {
  const st = gitState.get(pid);
  if (!st || st.clean === null) return 'Git';
  if (st.clean) return 'Git: no local changes';
  const names = (st.dirtyRepos || []).slice(0, 4).join(', ');
  return `Git: ${st.totalChanges || ''} uncommitted change${st.totalChanges === 1 ? '' : 's'}${names ? ' in ' + names : ''}`.replace(/\s+/g, ' ');
};
function setGitSummary(pid, summary) {
  const prev = gitState.get(pid);
  const next = typeof summary === 'boolean' || summary === null ? { clean: summary, dirtyRepos: [], totalChanges: 0 } : summary;
  if (prev && prev.clean === next.clean && prev.totalChanges === next.totalChanges && (prev.dirtyRepos || []).join('\0') === (next.dirtyRepos || []).join('\0')) return;
  gitState.set(pid, next);
  const cls = gitGlyphClass(pid);
  const title = gitTitle(pid);
  document.querySelectorAll(`[data-git-glyph="${CSS.escape(pid)}"]`).forEach((el) => { el.className = cls; el.title = title; });
}
git.onSummary(setGitSummary);
// In the background (the Git tab reports its own updates): one cached repository search per project and minute.
async function pollGitSummaries() {
  for (const p of allProjects()) {
    if (p._remoteId && remoteById(p._remoteId)?.status !== 'connected') continue;
    if (!(p.git && p.git.enabled) || git.mountedProject() === p.id) continue;
    try { const r = await call('gitRepos', p.id, false); setGitSummary(p.id, git.summarizeRepos(r.repos)); } catch { gitState.delete(p.id); }
  }
}
const extrasAvailable = (p) => {
  if (!p) return [];
  if (p.id === HOSTS_PROJECT_ID) return EXTRAS.filter((x) => x.key === 'files');
  return EXTRAS.filter((x) => x.on(p));
};
const openToolKeys = (p) => (p && p.layout && Array.isArray(p.layout.openTools) ? p.layout.openTools : []);
const extrasOn = (p) => {
  const keys = openToolKeys(p);
  return extrasAvailable(p).filter((x) => keys.includes(x.key));
};
// The open tool tab that is shown: the chosen one, or the first open tool when the project has no session.
function activeExtra(p) {
  const on = extrasOn(p);
  return on.find((x) => x.key === S.active[p.id]) || (!projectSessions(p.id).length ? on[0] : null) || null;
}
function saveProjectLayout(pid, patch) {
  if (pid === HOSTS_PROJECT_ID) S.config.hostLayout = { ...(S.config.hostLayout || {}), ...patch };
  else { const p = project(pid); if (p) p.layout = { ...(p.layout || {}), ...patch }; }
  call('setLayout', pid, patch);
}
function showExtra(pid, key) {
  const p = project(pid);
  if (p) {
    const keys = openToolKeys(p);
    const openTools = keys.includes(key) ? keys : [...keys, key];
    saveProjectLayout(pid, { openTools, active: 'tool:' + key });
  }
  S.projectId = pid;
  S.view = 'project';
  S.active[pid] = key;
  render();
}
function closeExtra(pid, key) {
  const p = project(pid);
  if (!p) return;
  const openTools = openToolKeys(p).filter((k) => k !== key);
  const wasActive = S.active[pid] === key;
  let nextActive = p.layout && p.layout.active;
  if (wasActive) {
    delete S.active[pid];
    const nextTool = extrasAvailable(p).find((x) => openTools.includes(x.key));
    const list = projectSessions(pid);
    if (list.length) { S.active[pid] = list[0].id; nextActive = list[0].name; }
    else if (nextTool) { S.active[pid] = nextTool.key; nextActive = 'tool:' + nextTool.key; }
    else nextActive = null;
  }
  saveProjectLayout(pid, { openTools, active: nextActive });
  render();
  focusActive();
}
function showFiles(pid) { showExtra(pid, 'files'); }

function projectStatus(pid) {
  const all = projectSessions(pid);
  if (!all.length) return 'none';
  const list = all.filter((s) => s.status !== 'disconnected');
  if (!list.length) return 'disconnected';
  if (list.some((s) => s.status === 'error')) return 'error';
  if (list.some((s) => s.status === 'working' || s.status === 'starting')) return 'working';
  if (list.some((s) => s.status === 'waiting')) return 'waiting';
  return 'exited';
}

const STATUS_LABEL = { working: 'working', waiting: 'waiting', starting: 'starting', error: 'error', exited: 'exited', disconnected: 'disconnected', none: 'no sessions' };

// Disconnect / reconnect all sessions of a project (tmux sessions and remote agents keep running).
const anyConnected = (pid) => projectSessions(pid).some((s) => s.status !== 'disconnected');
const anyStopped = (pid) => projectSessions(pid).some((s) => ['disconnected', 'error', 'exited'].includes(s.status));
const dot = (status, attrs = {}) => h('span', { class: 'dot ' + status, title: STATUS_LABEL[status] || status, ...attrs });

// Font zoom per session, kept by project and session name so it survives restarts and reopening.
const zoomKey = (id) => { const s = S.sessions.get(id); return s ? s.projectId + '/' + s.name : id; };
function loadZooms() { try { return JSON.parse(localStorage.getItem('termZoom') || '{}'); } catch { return {}; } }
function saveZoom(id, zoom) {
  const all = loadZooms();
  if (zoom) all[zoomKey(id)] = zoom; else delete all[zoomKey(id)];
  try { localStorage.setItem('termZoom', JSON.stringify(all)); } catch {}
}

// The terminal a zoom shortcut applies to: the focused one, else the active session.
function zoomTarget() {
  const el = document.activeElement && document.activeElement.closest && document.activeElement.closest('.termwrap');
  const id = el ? el.dataset.sid : S.view === 'project' ? activeSessionId() : null;
  return id && terms.get(id) && terms.get(id).el.isConnected ? terms.get(id) : null;
}

// Color scheme: the session's own choice (kept like the zoom), else the project's, else the app setting.
function loadSchemes() { try { return JSON.parse(localStorage.getItem('termScheme') || '{}'); } catch { return {}; } }
function saveScheme(id, scheme) {
  const all = loadSchemes();
  if (scheme) all[zoomKey(id)] = scheme; else delete all[zoomKey(id)];
  try { localStorage.setItem('termScheme', JSON.stringify(all)); } catch {}
}
function projectScheme(s) {
  const p = s && project(s.projectId);
  return (p && p.colorScheme) || S.config.settings.terminalScheme || 'default';
}
function schemeFor(id) { return loadSchemes()[zoomKey(id)] || projectScheme(S.sessions.get(id)); }
function applyScheme(id) { const t = terms.get(id); if (t) t.setScheme(schemeFor(id), !!S.config.settings.terminalContrast); }

// Pick a session's color scheme; a click previews it in the terminal.
function schemeDialog(s) {
  const before = loadSchemes()[zoomKey(s.id)] || '';
  let chosen = before;
  const t = termFor(s.id);
  const preview = () => t.setScheme(chosen || projectScheme(s), !!S.config.settings.terminalContrast);
  const swatch = (sc) => h('div', { class: 'scheme-sw', style: { background: sc.theme.background, color: sc.theme.foreground } },
    h('span', null, 'Aa'), ...['red', 'green', 'yellow', 'blue', 'magenta', 'cyan'].map((c) => h('i', { style: { background: sc.theme[c] } })));
  const items = [{ id: '', name: `Project default (${schemeById(projectScheme(s)).name})`, sc: schemeById(projectScheme(s)) }, ...SCHEMES.map((sc) => ({ id: sc.id, name: sc.name, sc }))];
  const list = h('div', { class: 'scheme-list' });
  const draw = () => {
    clear(list);
    for (const it of items) list.appendChild(h('div', { class: 'scheme-item' + (it.id === chosen ? ' active' : ''), onclick: () => { chosen = it.id; preview(); draw(); } }, swatch(it.sc), h('span', null, it.name)));
  };
  draw();
  modal({
    title: `Color scheme · ${s.name}`, body: list, okText: 'Apply', width: '420px',
    onOk: () => { saveScheme(s.id, chosen); applyScheme(s.id); },
    onCancel: () => { chosen = before; preview(); },
  });
}

// Several lines pasted into a program that takes them one by one (a plain shell): each line would run.
function confirmPaste(lines, text) {
  if (S.config.settings.pasteWarning === false) return true;
  const first = text.trim().split(/\r\n|\r|\n/)[0];
  return confirmDialog('Paste several lines?',
    h('div', null,
      h('p', null, `The clipboard holds ${lines} lines. This program takes a paste line by line, so every line runs as if you had pressed Enter after it.`),
      h('p', { class: 'mono muted' }, first.length > 100 ? first.slice(0, 100) + '…' : first, ' …')),
    'Paste');
}

function termFor(id) {
  let t = terms.get(id);
  if (!t) {
    t = new TermView(id, { fontSize: S.config.settings.fontSize || 13, zoom: loadZooms()[zoomKey(id)] || 0, scheme: schemeFor(id), contrast: !!S.config.settings.terminalContrast, onZoom: saveZoom, onKey: handleShortcut, onDropFiles: (sid, paths) => files.dropOnTerminal(ctx, sid, paths), onPasteFiles: (sid, what) => files.pasteFiles(ctx, sid, what), copyOnSelect: () => !!S.config.settings.copyOnSelect, confirmPaste, isMac: isMac(), optionIsMeta: !!S.config.settings.macOptionMeta });
    terms.set(id, t);
  }
  return t;
}

function activeSessionId(pid = S.projectId) {
  const list = projectSessions(pid);
  const a = S.active[pid];
  if (a && S.sessions.has(a) && S.sessions.get(a).projectId === pid) return a;
  return list.length ? list[0].id : null;
}

export function selectSession(id, { tiles = false } = {}) {
  const s = S.sessions.get(id);
  if (!s) return;
  S.projectId = s.projectId;
  S.active[s.projectId] = id;
  S.view = 'project';
  const p = project(s.projectId);
  if (p && !tiles && mode(p) !== 'tabs') setMode(p, 'tabs', false);
  call('setActive', id);
  call('setLayout', s.projectId, { active: s.name });
  render();
  focusActive();
}

function focusActive() {
  const id = activeSessionId();
  if (!id) return;
  setTimeout(() => {
    const t = terms.get(id);
    if (t && S.view === 'project') t.focus();
    const ta = document.querySelector('.chat-input textarea');
    if (ta && S.sessions.get(id) && S.sessions.get(id).kind !== 'terminal') ta.focus();
  }, 30);
}

function setMode(p, m, rerender = true) {
  if (p.id === HOSTS_PROJECT_ID) S.config.hostLayout = { ...(S.config.hostLayout || {}), mode: m };
  else p.layout = { ...(p.layout || {}), mode: m };
  call('setLayout', p.id, { mode: m });
  if (rerender) render();
}

export function showView(view, extra = {}) {
  S.view = view;
  Object.assign(S, extra);
  render();
}

export async function openSession(pid, opts = {}) {
  try {
    const info = await call('openSession', pid, opts);
    S.sessions.set(info.id, info);
    S.projectId = pid;
    S.active[pid] = info.id;
    S.view = 'project';
    render();
    focusActive();
    return info;
  } catch (e) {
    toast(e.message, { error: true });
  }
}

export function openHostSession(hostId, opts = {}) {
  return openSession(HOSTS_PROJECT_ID, { hostId, ...opts });
}

export function openLocalHostSession(shellId, opts = {}) {
  return openSession(HOSTS_PROJECT_ID, { shell: { id: shellId }, ...opts });
}

async function hostConnectMenu(e) {
  const r = e.currentTarget.getBoundingClientRect();
  const x = e.type === 'contextmenu' ? e.clientX : r.left;
  const y = e.type === 'contextmenu' ? e.clientY : r.bottom + 2;
  if (!S.localShells) S.localShells = await call('localShells').catch(() => []);
  const hosts = S.config.hosts || [];
  const locals = hostLocalShells(S.platform, S.localShells);
  contextMenu(x, y, [
    ...locals.map((sh) => ({ label: sh.menuLabel, action: () => openLocalHostSession(sh.id) })),
    '-',
    ...(hosts.length
      ? hosts.map((hx) => ({ label: `${hx.name} (${hx.user ? hx.user + '@' : ''}${hx.hostname})`, action: () => openHostSession(hx.id) }))
      : [{ label: 'No SSH hosts configured yet', action: () => showView('hosts') }]),
    '-',
    { label: 'Manage hosts…', action: () => showView('hosts') },
  ]);
}

async function localTerminalAction(e) {
  const r = e.currentTarget.getBoundingClientRect();
  if (!S.localShells) S.localShells = await call('localShells').catch(() => []);
  const locals = hostLocalShells(S.platform, S.localShells);
  if (locals.length === 1) return openLocalHostSession(locals[0].id);
  contextMenu(r.left, r.bottom + 2, locals.map((sh) => ({ label: sh.label, action: () => openLocalHostSession(sh.id) })));
}

async function closeSession(id, killTmux = false) {
  const s = S.sessions.get(id);
  if (!s) return;
  await call('closeSession', id, killTmux);
}

// ---------- sidebar ----------
const svgIcon = (body) => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">${body}</svg>`;
const ICONS = {
  hosts: svgIcon('<rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><path d="M7 7.5h.01M7 16.5h.01"/>'),
  orch: svgIcon('<rect x="9" y="3" width="6" height="5" rx="1"/><rect x="3" y="16" width="6" height="5" rx="1"/><rect x="15" y="16" width="6" height="5" rx="1"/><path d="M12 8v4M6 16v-2a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v2"/>'),
  mcp: svgIcon('<path d="M9 2v6M15 2v6M6 8h12v4a6 6 0 0 1-12 0zM12 18v4"/>'),
  web: svgIcon('<circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8M3.6 15h16.8M12 3a14 14 0 0 0 0 18M12 3a14 14 0 0 1 0 18"/>'),
  sched: svgIcon('<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>'),
  library: svgIcon('<path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20V3H6.5A2.5 2.5 0 0 0 4 5.5zM4 19.5A2.5 2.5 0 0 0 6.5 22H20v-5"/>'),
  audit: svgIcon('<path d="M9 6h11M9 12h11M9 18h11M4 6h.01M4 12h.01M4 18h.01"/>'),
  settings: svgIcon('<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>'),
  projects: svgIcon('<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>'),
  plus: svgIcon('<path d="M12 5v14M5 12h14"/>'),
  sortAZ: svgIcon('<path d="M3 8l4-4 4 4M7 4v16M14 7h6l-6 10h6"/>'),
  expandAll: svgIcon('<path d="M7 8l5-5 5 5M7 16l5 5 5-5"/>'),
  collapseAll: svgIcon('<path d="M7 4l5 5 5-5M7 20l5-5 5 5"/>'),
  remotes: svgIcon('<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/>'),
};
const icon = (name) => h('span', { class: 'ico', html: ICONS[name] });

function renderSidebar() {
  // The tree is rebuilt on every render: keep its scroll position, or a click far down jumps to the top.
  const oldTree = document.querySelector('#sidebar .tree');
  const scrollTop = oldTree ? oldTree.scrollTop : 0;
  const sb = clear(document.getElementById('sidebar'));
  const orchRunning = S.orchestrators.filter((o) => o.state !== 'stopped').length;
  const navBtn = (view, ico, label, count, countClass) => h('button', { class: S.view === view ? 'active' : '', onclick: () => showView(view) }, icon(ico), label, count !== undefined ? h('span', { class: 'count' + (countClass ? ' ' + countClass : '') }, count) : null);
  const hostProj = hostsProject();
  const hostTools = extrasOn(hostProj);
  const hostAx = S.view === 'project' && S.projectId === HOSTS_PROJECT_ID ? activeExtra(hostProj) : null;
  const hostSessions = projectSessions(HOSTS_PROJECT_ID);
  const hostsRow = h('div', { class: 'sb-nav-row' },
    h('button', {
      class: S.view === 'hosts' ? 'active' : '',
      onclick: () => showView('hosts'),
      oncontextmenu: (e) => { e.preventDefault(); hostConnectMenu(e); },
    }, icon('hosts'), 'Hosts', h('span', { class: 'count' }, S.config.hosts.length)),
    h('button', { class: 'icon sb-nav-add', title: 'Open local or host terminal', onclick: (e) => { e.stopPropagation(); hostConnectMenu(e); } }, icon('plus')));
  sb.appendChild(h('div', { class: 'sb-nav' },
    navBtn('orch', 'orch', 'Orchestrators', orchRunning || undefined),
    navBtn('sched', 'sched', 'Scheduled', S.schedules.filter((x) => x.enabled).length || undefined),
    hostsRow,
    hostTools.length || hostSessions.length ? h('div', { class: 'host-sessions' },
      ...hostTools.map((x) => h('div', {
        class: 'sess dk-sess' + (hostAx === x ? ' active' : ''),
        title: x.title,
        onclick: () => showExtra(HOSTS_PROJECT_ID, x.key),
        onauxclick: (e) => { if (e.button === 1) closeExtra(HOSTS_PROJECT_ID, x.key); },
        oncontextmenu: (e) => { e.preventDefault(); contextMenu(e.clientX, e.clientY, [{ label: `Close ${x.label}`, action: () => closeExtra(HOSTS_PROJECT_ID, x.key) }]); },
      }, h('span', { class: 'dk-sess-icon' }, x.glyph(hostProj)), h('span', { class: 'sess-name' }, x.label))),
      ...hostSessions.map((s) => {
        const isActive = S.view === 'project' && S.projectId === HOSTS_PROJECT_ID && !hostAx && activeSessionId(HOSTS_PROJECT_ID) === s.id;
        return h('div', {
          class: 'sess' + (isActive ? ' active' : ''),
          ...dragProps({ type: 'session', id: s.id, projectId: HOSTS_PROJECT_ID }),
          title: `${s.name} — ${STATUS_LABEL[s.status] || s.status}${s.shell ? ' · ' + s.shell.label : s.host ? ' · ' + s.host.name : ''}${s.tmux ? ' · tmux' : ''}`,
          onclick: () => selectSession(s.id),
          ondblclick: () => renameSession(s.id),
          oncontextmenu: (e) => { e.preventDefault(); sessionMenu(e, s); },
        },
        dot(s.status, { 'data-dot': s.id }),
        h('span', { class: 'sess-name' }, s.name),
        s.shell ? h('span', { class: 'badge', title: 'Local shell: ' + s.shell.label }, 'local') : null,
        s.tmux ? h('span', { class: 'badge', title: 'Running inside tmux' }, 'tmux') : null);
      })) : null));
  const collapsible = S.config.projects.filter((p) => projectSessions(p.id).length || extrasOn(p).length);
  const allCollapsed = collapsible.length > 0 && collapsible.every((p) => S.collapsed.has(p.id));
  const toggleAllProjects = () => {
    if (allCollapsed) S.collapsed.clear();
    else for (const p of S.config.projects) S.collapsed.add(p.id);
    renderSidebar();
  };
  const sortedByName = !!(S.config.settings && S.config.settings.sortProjectsByName);
  const toggleSortProjects = () => call('setSortProjectsByName', !sortedByName);
  sb.appendChild(h('div', {
    class: 'sb-section',
    oncontextmenu: (e) => {
      e.preventDefault();
      contextMenu(e.clientX, e.clientY, [
        { label: sortedByName ? '✓ Sort projects by name' : 'Sort projects by name', action: toggleSortProjects },
        ...(collapsible.length ? [{ label: allCollapsed ? 'Expand all projects' : 'Collapse all projects', action: toggleAllProjects }] : []),
        '-',
        { label: 'New project…', action: () => pages.editProject(ctx, null) },
      ]);
    },
  },
  h('span', { class: 'sb-section-title' }, icon('projects'), 'Projects'),
  h('span', { class: 'sb-section-actions' },
    S.config.projects.length > 1 ? h('button', {
      class: 'icon' + (sortedByName ? ' active' : ''),
      title: sortedByName ? 'Sorted by name (click to switch to manual order)' : 'Sort projects by name',
      'aria-label': 'Sort projects by name',
      onclick: toggleSortProjects,
    }, icon('sortAZ')) : null,
    collapsible.length ? h('button', {
      class: 'icon',
      title: allCollapsed ? 'Expand all projects' : 'Collapse all projects',
      'aria-label': allCollapsed ? 'Expand all projects' : 'Collapse all projects',
      onclick: toggleAllProjects,
    }, icon(allCollapsed ? 'expandAll' : 'collapseAll')) : null,
    h('button', { class: 'icon', title: 'New project', onclick: () => pages.editProject(ctx, null) }, icon('plus')))));

  const tree = h('div', { class: 'tree' });
  const renderProjectNode = (p, shortcutIdx, remote = null) => {
    const list = projectSessions(p.id);
    const collapsed = S.collapsed.has(p.id);
    const selected = S.view === 'project' && S.projectId === p.id;
    const host = projectHost(p);
    const shortcutHint = shortcutIdx >= 0 && shortcutIdx < 9 ? `  (Ctrl+${shortcutIdx + 1})` : '';
    const head = h('div', {
      class: 'proj-head',
      ...(remote ? {} : dragProps({ type: 'project', id: p.id })),
      title: `${remote ? remote.name + ' · ' : ''}${(p.type || 'local').toUpperCase()}${host ? ' · ' + host.name : p.host ? ' · ' + p.host : ''}${p.directory ? ' · ' + p.directory : ''}${shortcutHint}`,
      onclick: () => { S.projectId = p.id; S.view = 'project'; render(); focusActive(); },
      oncontextmenu: (e) => { e.preventDefault(); projectMenu(e, p); },
    },
    dot(projectStatus(p.id), { 'data-pdot': p.id }),
    h('span', { class: 'proj-name' }, p.name),
    p.type !== 'local' && h('span', { class: 'proj-type' }, p.type === 'ssh' ? (host ? host.name : 'ssh') : p.type),
    h('span', { class: 'proj-actions' },
      h('button', { class: 'icon', title: 'New session (default)', onclick: (e) => { e.stopPropagation(); openSession(p.id); } }, '+'),
      h('button', { class: 'icon', title: 'Tile view', onclick: (e) => { e.stopPropagation(); S.projectId = p.id; S.view = 'project'; setMode(p, mode(p) === 'tiles' ? 'tabs' : 'tiles'); } }, '▦'),
      h('button', {
        class: 'icon',
        title: remote ? 'Remote project info' : 'Edit project',
        onclick: (e) => { e.stopPropagation(); if (remote) remotes.editRemoteProject(ctx, p, remote); else pages.editProject(ctx, p); },
      }, '⚙')),
    h('span', { class: 'caret', onclick: (e) => { e.stopPropagation(); collapsed ? S.collapsed.delete(p.id) : S.collapsed.add(p.id); renderSidebar(); } }, list.length || extrasOn(p).length ? (collapsed ? '▸' : '▾') : ''));
    const hasChildren = !!(list.length || extrasOn(p).length);
    const isCollapsed = collapsed || !hasChildren;
    const node = h('div', { class: 'proj' + (selected ? ' selected' : '') + (isCollapsed ? ' collapsed' : '') }, head);
    if (!collapsed) {
      const ax = selected ? activeExtra(p) : null;
      const children = h('div', { class: 'proj-children' });
      if (list.length || extrasOn(p).length) node.appendChild(children);
      for (const x of extrasOn(p)) {
        children.appendChild(h('div', {
          class: 'sess dk-sess' + (ax === x ? ' active' : ''),
          title: x.title,
          onclick: () => showExtra(p.id, x.key),
          onauxclick: (e) => { if (e.button === 1) closeExtra(p.id, x.key); },
          oncontextmenu: (e) => { e.preventDefault(); contextMenu(e.clientX, e.clientY, [{ label: `Close ${x.label}`, action: () => closeExtra(p.id, x.key) }]); },
        }, h('span', { class: 'dk-sess-icon' }, x.glyph(p)), h('span', { class: 'sess-name' }, x.label)));
      }
      for (const s of list) {
        const isActive = selected && activeSessionId(p.id) === s.id;
        children.appendChild(h('div', {
          class: 'sess' + (isActive ? ' active' : ''),
          ...dragProps({ type: 'session', id: s.id, projectId: p.id }),
          title: `${s.name} — ${STATUS_LABEL[s.status] || s.status}${s.command ? ' — ' + s.command : ''}`,
          onclick: () => selectSession(s.id),
          ondblclick: () => renameSession(s.id),
          oncontextmenu: (e) => { e.preventDefault(); sessionMenu(e, s); },
        },
        dot(s.status, { 'data-dot': s.id }),
        h('span', { class: 'sess-name' }, s.name),
        s.shell ? h('span', { class: 'badge', title: 'Local shell: ' + s.shell.label + (s.shell.dir ? ' · ' + s.shell.dir : '') }, 'local') : null,
        s.host ? h('span', { class: 'badge', title: 'SSH session on the host ' + s.host.name }, s.host.name) : null,
        s.kind !== 'terminal' ? h('span', { class: 'badge', title: s.kind === 'acp' ? (s.agentName || '') + ' via ACP' : 'OpenCode server API' }, s.kind === 'acp' ? 'acp' : 'agent') : null,
        !s.shared ? h('span', { class: 'badge', title: 'Not shared with MCP' }, 'private') : null));
      }
    }
    return node;
  };

  let shortcutCounter = 0;
  S.config.projects.forEach((p) => {
    tree.appendChild(renderProjectNode(p, shortcutCounter++, null));
  });
  if (!S.config.projects.length && !(S.remotes || []).length) {
    tree.appendChild(h('div', { style: { padding: '12px', color: 'var(--fg3)' } }, 'No projects yet. Create one with the + above.'));
  }

  // Collapsible Remote TermClaw sections below local projects.
  const remoteDotClass = (r) => {
    if (!r.enabled || r.status === 'disconnected') return 'disconnected';
    if (r.status === 'connected') return 'waiting';
    if (r.status === 'error') return 'error';
    return 'starting';
  };
  const remoteMenu = (e, r) => {
    contextMenu(e.clientX, e.clientY, [
      { label: 'Select projects…', action: () => remotes.pickRemoteProjects(ctx, r) },
      r.enabled && r.status !== 'disconnected'
        ? { label: 'Disconnect', action: () => call('remoteDisconnect', r.id) }
        : { label: 'Connect', action: () => call('remoteReconnect', r.id) },
      { label: 'Reconnect', action: () => call('remoteReconnect', r.id) },
      '-',
      { label: 'Connection settings…', action: () => remotes.editRemote(ctx, r) },
      { label: 'Remove…', action: async () => {
        if (await confirmDialog('Remove remote TermClaw', `Disconnect and remove “${r.name}”? Nothing on the remote server will be deleted.`, 'Remove')) {
          await call('remoteDelete', r.id);
          toast(`Removed remote ${r.name}`);
        }
      } },
    ]);
  };
  tree.appendChild(h('div', {
    class: 'sb-section sb-remotes-header',
    oncontextmenu: (e) => { e.preventDefault(); contextMenu(e.clientX, e.clientY, [{ label: 'Connect remote TermClaw…', action: () => remotes.editRemote(ctx, null) }]); },
  },
  h('span', { class: 'sb-section-title' }, icon('remotes'), 'Remotes'),
  h('span', { class: 'sb-section-actions' },
    h('button', { class: 'icon', title: 'Connect to remote TermClaw', onclick: () => remotes.editRemote(ctx, null) }, icon('plus')))));

  for (const r of S.remotes || []) {
    const rCollapsed = S.collapsedRemotes.has(r.id);
    const shown = r.projects || [];
    const avail = (r.availableProjects || []).length;
    const countLabel = r.status === 'connected' ? (avail > shown.length ? `${shown.length}/${avail}` : String(shown.length)) : '';
    const rHead = h('div', {
      class: 'remote-head',
      title: `${r.name} · ${r.url} — ${r.status}${r.error ? ': ' + r.error : ''}${r.version ? ' · v' + r.version : ''}`,
      onclick: () => { rCollapsed ? S.collapsedRemotes.delete(r.id) : S.collapsedRemotes.add(r.id); renderSidebar(); },
      oncontextmenu: (e) => { e.preventDefault(); remoteMenu(e, r); },
    },
    h('span', { class: 'dot ' + remoteDotClass(r) }),
    h('span', { class: 'remote-name' }, r.name),
    countLabel ? h('span', { class: 'remote-count' }, countLabel) : null,
    h('span', { class: 'proj-actions' },
      h('button', { class: 'icon', title: 'Choose projects to show', onclick: (e) => { e.stopPropagation(); remotes.pickRemoteProjects(ctx, r); } }, '☑'),
      h('button', { class: 'icon', title: 'Remote settings', onclick: (e) => { e.stopPropagation(); remotes.editRemote(ctx, r); } }, '⚙')),
    h('span', { class: 'caret' }, rCollapsed ? '▸' : '▾'));

    const group = h('div', { class: 'remote-group' + (rCollapsed ? ' collapsed' : '') }, rHead);
    if (!rCollapsed) {
      const body = h('div', { class: 'remote-group-body' });
      if (!r.enabled || r.status === 'disconnected') {
        body.appendChild(h('div', { class: 'remote-banner muted' },
          h('span', null, 'Disconnected'),
          h('button', { onclick: () => call('remoteReconnect', r.id) }, 'Connect')));
      } else if (r.status === 'error') {
        body.appendChild(h('div', { class: 'remote-banner err', title: r.error || 'Connection error' },
          h('span', { class: 'remote-err-text' }, r.error || 'Connection failed'),
          h('button', { onclick: () => call('remoteReconnect', r.id) }, 'Retry')));
      } else if (r.status === 'connecting' || r.status === 'reconnecting') {
        body.appendChild(h('div', { class: 'remote-banner muted' },
          h('span', null, r.status === 'reconnecting' ? 'Reconnecting…' : 'Connecting…')));
      }
      if (shown.length) {
        for (const p of shown) {
          body.appendChild(renderProjectNode(p, shortcutCounter++, r));
        }
      } else if (r.status === 'connected') {
        body.appendChild(h('div', { class: 'remote-banner muted' },
          h('span', null, avail ? 'No projects selected' : 'No exposed projects'),
          avail ? h('button', { onclick: () => remotes.pickRemoteProjects(ctx, r) }, 'Select…') : null));
      }
      group.appendChild(body);
    }
    tree.appendChild(group);
  }
  sb.appendChild(tree);

  const bottomBtn = (view, ico, label, title, extra) => h('button', {
    class: 'icon sb-util' + (S.view === view ? ' active' : ''),
    title: title || label,
    'aria-label': label,
    onclick: () => showView(view),
  }, icon(ico), h('span', { class: 'sr-only' }, label), extra || null);
  const libCount = (S.config.mcpLibrary || []).length;
  sb.appendChild(h('div', { class: 'sb-bottom' },
    bottomBtn('settings', 'settings', 'Settings'),
    bottomBtn('mcp', 'mcp', 'MCP', `MCP (${S.mcp.running ? 'running' : 'stopped'})`, S.mcp.running ? h('span', { class: 'sb-util-dot running' }) : null),
    h('button', {
      class: 'icon sb-util',
      title: S.web && S.web.running ? `Web UI (running on ${S.web.bind}:${S.web.port})` : 'Web UI & background mode (stopped)',
      'aria-label': 'Web UI & background mode',
      onclick: () => pages.openWebDialog(ctx),
    }, icon('web'), h('span', { class: 'sr-only' }, 'Web UI'), S.web && S.web.running ? h('span', { class: 'sb-util-dot running' }) : null),
    bottomBtn('library', 'library', 'Library', libCount ? `Library (${libCount})` : 'Library'),
    bottomBtn('audit', 'audit', 'Audit log'),
    h('div', { class: 'sb-version', title: 'Version and data folder: Settings', onclick: () => showView('settings') }, `TermClaw ${S.version ? 'v' + S.version : ''}`)));
  // Only now: the bottom buttons take height from the tree, which limits how far it can scroll.
  tree.scrollTop = scrollTop;
}

// Drag & drop in the sidebar: projects among projects, sessions within their project.
// The drop target shows a line above or below itself; dropping moves the item there.
let drag = null;
function dragProps(item) {
  const accepts = () => drag && drag.type === item.type && drag.id !== item.id && (item.type === 'project' || drag.projectId === item.projectId);
  const clearMarks = () => document.querySelectorAll('.drop-before, .drop-after').forEach((x) => x.classList.remove('drop-before', 'drop-after'));
  const below = (e) => { const r = e.currentTarget.getBoundingClientRect(); return e.clientY > r.top + r.height / 2; };
  return {
    draggable: 'true',
    ondragstart: (e) => { drag = item; e.dataTransfer.effectAllowed = 'move'; e.dataTransfer.setData('text/plain', item.id); e.currentTarget.classList.add('dragging'); e.stopPropagation(); },
    ondragend: (e) => { drag = null; e.currentTarget.classList.remove('dragging'); clearMarks(); },
    ondragover: (e) => {
      if (!accepts()) return;
      e.preventDefault();
      e.stopPropagation();
      e.dataTransfer.dropEffect = 'move';
      clearMarks();
      e.currentTarget.classList.add(below(e) ? 'drop-after' : 'drop-before');
    },
    ondragleave: (e) => e.currentTarget.classList.remove('drop-before', 'drop-after'),
    ondrop: (e) => {
      if (!accepts()) return;
      e.preventDefault();
      e.stopPropagation();
      const after = below(e);
      clearMarks();
      const src = drag;
      drag = null;
      if (src.type === 'project') {
        const ids = S.config.projects.map((x) => x.id).filter((x) => x !== src.id);
        const i = ids.indexOf(item.id);
        call('moveProjectTo', src.id, after ? ids[i + 1] || null : item.id);
      } else {
        const ids = projectSessions(item.projectId).map((x) => x.id).filter((x) => x !== src.id);
        const i = ids.indexOf(item.id);
        call('moveSessionTo', src.id, after ? ids[i + 1] || null : item.id);
      }
    },
  };
}

function canUseTmux(p) {
  if (!p || p.id === HOSTS_PROJECT_ID) return false;
  if (p.type === 'ssh' && p.remoteOs === 'windows') return false;
  if (p.type === 'local' && (p._remotePlatform || S.platform) === 'win32') return false;
  return true;
}

// Modal showing active tmux sessions on a project's machine or a developer host:
// lets the user see detached sessions (e.g. from closed tabs), attach to any of them, or kill stale ones.
async function showTmuxSessions(ref) {
  const isHost = !!(ref && ref.hostId && !ref.projectId);
  const p = ref && ref.projectId ? project(ref.projectId) : null;
  const hostObj = isHost ? (S.config.hosts || []).find((x) => x.id === ref.hostId) : null;
  const titleName = isHost ? (hostObj ? hostObj.name : 'Host') : (p ? p.name : 'Project');
  const body = h('div', { class: 'tmux-modal' });
  const refreshBtn = h('button', { onclick: () => load() }, 'Refresh');
  const killDetachedBtn = h('button', { class: 'danger', style: { display: 'none' } }, 'Kill detached');
  let detachedProject = [];
  let dlg = null;

  killDetachedBtn.onclick = async () => {
    if (!detachedProject.length) return;
    const names = detachedProject.map((x) => x.name).join(', ');
    if (!(await confirmDialog('Kill detached tmux sessions', `Kill ${detachedProject.length} detached tmux session${detachedProject.length === 1 ? '' : 's'} for “${titleName}”? (${names})`, 'Kill all'))) return;
    killDetachedBtn.disabled = true;
    try {
      for (const t of detachedProject) await call('tmuxKill', ref, t.name);
      toast(`Killed ${detachedProject.length} tmux session${detachedProject.length === 1 ? '' : 's'}`);
    } catch (e) {
      toast(e.message || String(e), { error: true, ms: 6000 });
    }
    killDetachedBtn.disabled = false;
    load();
  };

  async function load() {
    clear(body);
    refreshBtn.disabled = true;
    killDetachedBtn.style.display = 'none';
    detachedProject = [];
    body.appendChild(h('div', { class: 'muted', style: { padding: '12px 0' } }, 'Checking active tmux sessions…'));
    let res;
    try {
      res = await call('tmuxList', ref);
    } catch (e) {
      clear(body);
      body.appendChild(h('div', { class: 'bad', style: { padding: '8px 0' } }, e.message || String(e)));
      refreshBtn.disabled = false;
      return;
    }
    refreshBtn.disabled = false;
    clear(body);
    if (!res.supported) {
      body.appendChild(h('div', { class: 'muted', style: { padding: '8px 0' } }, 'tmux is not supported on this target (needs Linux or macOS).'));
      return;
    }
    if (!res.available) {
      body.appendChild(h('div', { class: 'muted', style: { padding: '8px 0' } }, `tmux is not installed on ${res.target || titleName}.`));
      return;
    }
    const list = res.sessions || [];
    detachedProject = list.filter((t) => t.belongsToProject && !t.openSessionId);
    if (detachedProject.length) {
      killDetachedBtn.textContent = `Kill detached (${detachedProject.length})`;
      killDetachedBtn.style.display = '';
    }
    const summary = h('div', { class: 'tmux-summary' },
      h('span', { class: 'muted' }, `${res.target || titleName} · ${list.length} active tmux session${list.length === 1 ? '' : 's'}`),
      detachedProject.length
        ? h('div', { class: 'tmux-hint warn' }, `${detachedProject.length} detached session${detachedProject.length === 1 ? '' : 's'} for this project — opening a new tab with the same name will re-attach to it.`)
        : null);
    body.appendChild(summary);

    if (!list.length) {
      body.appendChild(h('div', { class: 'muted', style: { padding: '14px 0' } }, 'No active tmux sessions on this machine.'));
      return;
    }

    const badgeFor = (t) => {
      if (t.openSessionId) {
        const sameProj = p && t.openSessionProject === p.name;
        const lbl = sameProj ? `Open: ${t.openSessionName}` : `Open: ${t.openSessionProject} / ${t.openSessionName}`;
        return h('span', { class: 'tmux-pill open', title: `Open in TermClaw (${t.openSessionStatus})` }, lbl);
      }
      if (t.belongsToProject) return h('span', { class: 'tmux-pill detached-proj', title: 'Detached tmux session belonging to this project' }, 'Detached · this project');
      if (t.opencode) return h('span', { class: 'tmux-pill muted-pill', title: 'Background OpenCode server managed by TermClaw' }, 'OpenCode server');
      if (t.attached > 0) return h('span', { class: 'tmux-pill muted-pill' }, `Attached (${t.attached})`);
      return h('span', { class: 'tmux-pill' }, 'Detached');
    };

    body.appendChild(h('table', { class: 'list tmux-table' },
      h('tr', null, ['Session', 'Command & Directory', 'Activity', ''].map((x) => h('th', null, x))),
      list.map((t) => {
        const attach = async () => {
          if (dlg) dlg.close();
          if (isHost) {
            await openHostSession(ref.hostId, { name: t.name, tmux: true, tmuxName: t.name });
          } else if (p) {
            const name = t.belongsToProject && t.sessionName ? t.sessionName : t.name;
            await openSession(p.id, { name, tmux: true, tmuxName: t.name });
          }
        };
        const focus = () => {
          if (dlg) dlg.close();
          selectSession(t.openSessionId);
        };
        const kill = async () => {
          if (!(await confirmDialog('Kill tmux session', `Kill tmux session “${t.name}”? Any process running inside it will be terminated.`, 'Kill'))) return;
          try {
            await call('tmuxKill', ref, t.name);
            toast(`Killed tmux session ${t.name}`);
            load();
          } catch (e) {
            toast(e.message || String(e), { error: true, ms: 6000 });
          }
        };
        return h('tr', { class: t.belongsToProject && !t.openSessionId ? 'tmux-row-detached' : null },
          h('td', null,
            h('div', { class: 'mono tmux-name' }, t.name),
            h('div', { style: { marginTop: '3px' } }, badgeFor(t))),
          h('td', null,
            h('div', { class: 'mono' }, t.command || '—'),
            t.path ? h('div', { class: 'mono muted tmux-path', title: t.path }, t.path) : null),
          h('td', { class: 'muted', style: { whiteSpace: 'nowrap' } },
            h('div', null, `${t.windows} win`),
            t.activityAt ? h('div', { style: { fontSize: '11px' } }, `${timeAgo(t.activityAt)} ago`) : null),
          h('td', null, h('div', { class: 'row', style: { justifyContent: 'flex-end' } },
            t.openSessionId
              ? h('button', { class: 'primary', onclick: focus }, 'Focus')
              : (!t.opencode ? h('button', { class: 'primary', onclick: attach }, 'Attach') : null),
            h('button', { class: 'danger', onclick: kill, title: 'Kill tmux session' }, 'Kill'))));
      })));
  }

  dlg = modal({
    title: `Active tmux sessions — ${titleName}`,
    body,
    width: '780px',
    okText: null,
    cancelText: 'Close',
    extraButtons: [refreshBtn, killDetachedBtn],
  });
  load();
}

function projectMenu(e, p) {
  const remote = isRemoteProject(p) ? remoteById(p._remoteId) : null;
  contextMenu(e.clientX, e.clientY, [
    { label: 'New session', action: () => openSession(p.id) },
    { label: 'New agent session (OpenCode server)', action: () => openSession(p.id, { kind: 'agent', name: 'agent', command: '' }) },
    { label: 'New ACP agent: OpenCode', action: () => openSession(p.id, { kind: 'acp', acpAgent: 'opencode', name: 'opencode', command: '' }) },
    { label: 'New ACP agent: GitHub Copilot', action: () => openSession(p.id, { kind: 'acp', acpAgent: 'copilot', name: 'copilot', command: '' }) },
    ...(canUseTmux(p) ? [{ label: 'Active tmux sessions…', action: () => showTmuxSessions({ projectId: p.id }) }] : []),
    { label: 'Start all terminals', action: () => startAll(p.id) },
    ...(anyConnected(p.id) ? [{ label: 'Disconnect all sessions', action: () => call('disconnectProject', p.id) }] : []),
    ...(anyStopped(p.id) ? [{ label: 'Reconnect all sessions', action: () => call('reconnectProject', p.id) }] : []),
    ...extrasAvailable(p).map((x) => ({ label: openToolKeys(p).includes(x.key) ? `✓ ${x.label}` : x.label, action: () => showExtra(p.id, x.key) })),
    '-',
    { label: 'Tile view', action: () => { S.projectId = p.id; S.view = 'project'; setMode(p, 'tiles'); } },
    ...(remote ? [
      { label: p._remoteAllowEdit ? 'Edit on remote…' : 'Remote project info…', action: () => remotes.editRemoteProject(ctx, p, remote) },
      '-',
      { label: 'Hide from sidebar', action: async () => {
        const next = (remote.selectedProjects || []).filter((id) => id !== p._remoteRawId);
        await call('remoteSetProjects', remote.id, next);
        toast(`Hidden “${p.name}” from sidebar`);
      } },
    ] : [
      { label: 'Edit…', action: () => pages.editProject(ctx, p) },
      { label: 'Move up', action: () => call('moveProject', p.id, -1) },
      { label: 'Move down', action: () => call('moveProject', p.id, 1) },
      '-',
      { label: 'Delete…', action: async () => {
        if (await confirmDialog('Delete project', `Delete project “${p.name}”? Running sessions will be closed.`, 'Delete')) call('deleteProject', p.id);
      } },
    ]),
  ]);
}

function sessionMenu(e, s) {
  contextMenu(e.clientX, e.clientY, [
    { label: 'Rename…', action: () => renameSession(s.id) },
    { label: 'Move up', action: () => call('moveSession', s.id, -1) },
    { label: 'Move down', action: () => call('moveSession', s.id, 1) },
    { label: s.shared ? '✓ Shared with MCP' : 'Share with MCP', action: () => call('setSessionFlags', s.id, { shared: !s.shared }) },
    ...(s.status === 'disconnected' ? [] : [{ label: 'Disconnect', action: () => call('disconnect', s.id) }]),
    { label: 'Reconnect', action: () => call('reconnect', s.id) },
    { label: 'Browse files…', action: () => browseFrom(s) },
    ...(s.kind === 'terminal' ? ['-',
      { label: 'Larger font  (Ctrl +)', action: () => termFor(s.id).zoomBy(1) },
      { label: 'Smaller font  (Ctrl −)', action: () => termFor(s.id).zoomBy(-1) },
      { label: 'Reset font size  (Ctrl 0)', action: () => termFor(s.id).zoomBy(0) },
      { label: 'Color scheme…', action: () => schemeDialog(s) }] : []),
    '-',
    ...(s.projectId === HOSTS_PROJECT_ID && !s.tmux
      ? [{ label: 'Close', action: () => closeSession(s.id, false) }]
      : [
        { label: 'Close (tmux keeps running)', action: () => closeSession(s.id, false) },
        { label: 'Close and kill tmux session', action: () => closeSession(s.id, true) },
      ]),
  ]);
}

// File browser in the shell's current directory (terminals) or the project folder.
async function browseFrom(s) {
  let dir = '';
  // A session on another dev host browses that host.
  const ref = s.host ? `${s.projectId}@${s.host.id}` : s.projectId;
  if (s.kind === 'terminal') dir = await call('filesDropTarget', s.id).then((t) => t.dir).catch(() => '');
  files.openBrowser(ctx, ref, dir);
}

// Local shells offered in the Session menu: the user's choice (Settings), else the usual ones of this computer.
function menuShells() {
  const chosen = S.config.settings.menuShells;
  return (S.localShells || []).filter((x) => (Array.isArray(chosen) ? chosen.includes(x.id) : x.menu));
}

// Structured agent sessions: OpenCode server API or any agent via ACP.
// ▾ next to +: the default session, the project's local shell, the local shells chosen for the menu, and the agents.
async function newSessionMenu(e, p) {
  const r = e.currentTarget.getBoundingClientRect();
  const remote = isRemoteProject(p) ? remoteById(p._remoteId) : null;
  if (!remote && !S.localShells) S.localShells = await call('localShells').catch(() => []);
  const ls = p.localShell || {};
  const label = (id) => (S.localShells?.find((x) => x.id === id) || { label: id }).label;
  const allHosts = remote ? (remote.hosts || []) : (S.config.hosts || []);
  const moreHosts = (p.hosts || []).map((id) => allHosts.find((x) => x.id === id)).filter((x) => x && !(p.type === 'ssh' && x.id === p.hostId));
  contextMenu(r.left, r.bottom + 2, [
    { label: `Default session (${p.type === 'local' ? (remote ? 'remote local' : 'local') : p.type.toUpperCase()}${p.directory ? ' · ' + p.directory : ''})`, action: () => openSession(p.id) },
    ...(canUseTmux(p) ? [{ label: 'Active tmux sessions…', action: () => showTmuxSessions({ projectId: p.id }) }] : []),
    ...(!remote && ls.shell ? [{ label: `Local: ${label(ls.shell)}${ls.directory ? ' · ' + ls.directory : ''}`, action: () => openSession(p.id, { shell: { id: ls.shell, dir: ls.directory || '' } }) }] : []),
    // Further dev hosts of the project: a terminal over ssh on that host.
    ...(moreHosts.length ? ['-', ...moreHosts.map((x) => ({ label: `SSH: ${x.name} (${x.user ? x.user + '@' : ''}${x.hostname})`, action: () => openSession(p.id, { hostId: x.id }) }))] : []),
    ...(moreHosts.length > 1 ? [{ label: `SSH: all ${moreHosts.length} hosts`, action: async () => { for (const x of moreHosts) await openSession(p.id, { hostId: x.id }); } }] : []),
    ...(!remote && allHosts.length ? [
      ...(moreHosts.length ? [] : ['-']),
      {
        label: 'SSH host',
        children: allHosts.map((hx) => ({
          label: `${hx.name} (${hx.user ? hx.user + '@' : ''}${hx.hostname})`,
          action: () => openSession(p.id, { hostId: hx.id }),
        })),
      },
    ] : []),
    ...(!remote && menuShells().length ? ['-', ...menuShells().map((x) => ({ label: x.label, action: () => openSession(p.id, { shell: { id: x.id } }) }))] : []),
    '-',
    { label: 'OpenCode (server API)', action: () => openSession(p.id, { kind: 'agent', name: 'agent', command: '' }) },
    { label: 'OpenCode via ACP', action: () => openSession(p.id, { kind: 'acp', acpAgent: 'opencode', name: 'opencode', command: '' }) },
    { label: 'GitHub Copilot via ACP', action: () => openSession(p.id, { kind: 'acp', acpAgent: 'copilot', name: 'copilot', command: '' }) },
    ...(p.acpCommands && p.acpCommands.custom ? [{ label: `Other ACP agent: ${p.acpCommands.custom}`, action: () => openSession(p.id, { kind: 'acp', acpAgent: 'custom', name: 'acp-agent', command: '' }) }] : []),
    '-',
    remote
      ? { label: p._remoteAllowEdit ? 'Edit remote project…' : 'Remote project info…', action: () => remotes.editRemoteProject(ctx, p, remote) }
      : { label: 'Configure shells, hosts and agents…', action: () => pages.editProject(ctx, p) },
  ]);
}

// ⋯ in the project bar: actions on all sessions of the project.
function projectActionsMenu(e, p) {
  const r = e.currentTarget.getBoundingClientRect();
  contextMenu(r.left, r.bottom + 2, [
    ...(canUseTmux(p) ? [{ label: 'Active tmux sessions…', action: () => showTmuxSessions({ projectId: p.id }) }] : []),
    ...((p.terminals || []).length ? [{ label: 'Start all terminals', action: () => startAll(p.id) }] : []),
    ...(anyConnected(p.id) ? [{ label: 'Disconnect all sessions', action: () => call('disconnectProject', p.id) }] : []),
    ...(anyStopped(p.id) ? [{ label: 'Reconnect all sessions', action: () => call('reconnectProject', p.id) }] : []),
  ]);
}

async function renameSession(id) {
  const s = S.sessions.get(id);
  if (!s) return;
  const name = await prompt('Rename session', s.name);
  if (name) call('renameSession', id, name);
}

async function startAll(pid) {
  const list = await call('startAll', pid);
  for (const info of list) S.sessions.set(info.id, info);
  S.projectId = pid;
  S.view = 'project';
  render();
}

// ---------- main area ----------
let extraShown = null;
function renderMain() {
  // Re-rendering moves the terminal element, which drops its focus: give it back.
  const a = document.activeElement;
  const focused = a && a.closest('.xterm') && a.closest('[data-sid]');
  extraShown = null;
  renderMainView();
  for (const x of EXTRAS) if (x.key !== extraShown) x.mod.unmount();
  const t = focused && terms.get(focused.dataset.sid);
  if (t && t.el.isConnected) t.focus();
}

function renderMainView() {
  const main = clear(document.getElementById('main'));
  if (S.view === 'overview') return renderOverview(main);
  if (S.view === 'hosts') return pages.renderHosts(ctx, main);
  if (S.view === 'orch') return pages.renderOrchestrators(ctx, main);
  if (S.view === 'sched') return schedules.renderSchedules(ctx, main);
  if (S.view === 'mcp') return pages.renderMcp(ctx, main);
  if (S.view === 'audit') return pages.renderAudit(ctx, main);
  if (S.view === 'settings') return pages.renderSettings(ctx, main);
  if (S.view === 'library') return agents.renderLibrary(ctx, main);
  renderProject(main);
}

function forwardInfo(p) {
  const f = p._remoteId ? remoteById(p._remoteId)?.forwards?.[p.id] : S.forwards[p.id];
  if (!(p.forwards || []).length) return null;
  const list = p.forwards.map((x) => `${x.local}→${x.remote}`).join(', ');
  if (!f) return h('span', { class: 'muted', title: 'Active while a session is running' }, '⇄ ' + list);
  const cls = f.status === 'active' ? 'ok' : f.status === 'error' ? 'bad' : 'warn';
  return h('span', { class: cls, title: f.error || f.status }, '⇄ ' + list + (f.status === 'error' ? ' (error)' : ''));
}

function renderProject(main) {
  let p = project(S.projectId);
  if (!p && allProjects().length) { p = allProjects()[0]; S.projectId = p.id; }
  if (!p && projectSessions(HOSTS_PROJECT_ID).length) { p = hostsProject(); S.projectId = HOSTS_PROJECT_ID; }
  if (!p) {
    main.appendChild(h('div', { class: 'content' }, h('div', { class: 'empty' },
      h('div', { style: { fontSize: '18px', color: 'var(--fg2)' } }, 'TermClaw'),
      h('div', null, 'Create a project, open a host terminal, or connect to a remote TermClaw.'),
      h('div', { class: 'row' },
        h('button', { class: 'primary', onclick: () => pages.editProject(ctx, null) }, '+ Create project'),
        h('button', { onclick: () => remotes.editRemote(ctx, null) }, '+ Connect remote'),
        h('button', { onclick: (e) => hostConnectMenu(e) }, '+ Open terminal')))));
    return;
  }
  const isHosts = p.id === HOSTS_PROJECT_ID;
  const remote = isRemoteProject(p) ? remoteById(p._remoteId) : null;
  const list = projectSessions(p.id);
  const host = projectHost(p);
  const m = mode(p);
  const openTools = extrasOn(p);
  const availTools = isHosts ? [] : extrasAvailable(p);
  const ax = activeExtra(p);
  // One bar: the tabs on the left, the project's actions on the right. Without tabs (tiles, no sessions) the project name takes their place.
  const showTabs = (list.length || openTools.length) && !(m === 'tiles' && list.length > 1 && !ax);
  const aid = ax ? null : activeSessionId(p.id);
  const hostFilesOpen = isHosts && openTools.some((x) => x.key === 'files');
  const hostFilesActive = isHosts && ax && ax.key === 'files';
  main.appendChild(h('div', { class: 'main-head proj-bar' },
    showTabs ? h('div', { class: 'tabs', onwheel: (e) => { e.currentTarget.scrollLeft += e.deltaY; } },
      openTools.map((x) => h('div', {
        class: 'tab dk-tab' + (ax === x ? ' active' : ''),
        title: x.title,
        onclick: () => showExtra(p.id, x.key),
        onauxclick: (e) => { if (e.button === 1) closeExtra(p.id, x.key); },
        oncontextmenu: (e) => { e.preventDefault(); contextMenu(e.clientX, e.clientY, [{ label: `Close ${x.label}`, action: () => closeExtra(p.id, x.key) }]); },
      }, h('span', { style: { fontSize: '12px' } }, x.glyph(p)), x.label, h('span', { class: 'x', title: `Close ${x.label}`, onclick: (e) => { e.stopPropagation(); closeExtra(p.id, x.key); } }, '×'))),
      list.map((s) => h('div', {
        class: 'tab' + (s.id === aid ? ' active' : ''),
        onclick: () => selectSession(s.id),
        ondblclick: () => renameSession(s.id),
        onauxclick: (e) => { if (e.button === 1) closeSession(s.id); },
        oncontextmenu: (e) => { e.preventDefault(); sessionMenu(e, s); },
        title: s.shell ? `Local shell: ${s.shell.label}${s.shell.dir ? ' · ' + s.shell.dir : ''}` : s.host ? `SSH session on the host ${s.host.name}${s.tmux ? ' (tmux)' : ''}` : null,
      }, dot(s.status, { 'data-dot': s.id }), s.shell ? h('span', { class: 'local-tag', title: 'Local shell on this computer' }, '⌂') : s.host && !isHosts ? h('span', { class: 'local-tag', title: 'SSH session on the host ' + s.host.name }, '⇄') : null, s.name, h('span', { class: 'x', title: 'Close', onclick: (e) => { e.stopPropagation(); closeSession(s.id); } }, '×'))))
      : [
        dot(projectStatus(p.id), { 'data-pdot': p.id }),
        h('span', { class: 'title' }, p.name),
        isHosts ? h('span', { class: 'muted' }, 'Standalone local & SSH terminals')
          : h('span', { class: 'muted' }, [p.type.toUpperCase(), host ? `${p.hostUser || host.user ? (p.hostUser || host.user) + '@' : ''}${host.hostname}` : p.host, p.wslDistro, p.directory, p.tmux ? 'tmux' : null].filter(Boolean).join(' · ')),
      ],
    isHosts
      ? h('button', { class: 'icon tab-add', title: 'Open local or host terminal', onclick: (e) => hostConnectMenu(e) }, '+')
      : [
        h('button', { class: 'icon tab-add', title: 'New session (Ctrl+Shift+T)', onclick: () => openSession(p.id) }, '+'),
        h('button', { class: 'icon', title: 'New session or agent', onclick: (e) => newSessionMenu(e, p) }, '▾'),
      ],
    h('div', { class: 'spacer' }),
    remote ? h('span', { class: 'remote-pill', title: `Remote TermClaw: ${remote.name} (${remote.url})`, onclick: () => remotes.editRemoteProject(ctx, p, remote) }, remote.name) : null,
    isHosts ? null : forwardInfo(p),
    availTools.length ? h('div', { class: 'tool-strip' }, availTools.map((x) => {
      const isOpen = openTools.includes(x);
      const isAct = ax === x;
      return h('button', {
        class: (isAct ? 'active' : '') + (isOpen ? ' open' : ''),
        title: isOpen ? `${x.label} (open)` : `Open ${x.label} — ${x.title}`,
        'aria-label': x.label,
        onclick: () => {
          if (x.key === 'files') {
            if (isOpen) { showExtra(p.id, 'files'); return; }
            const sid = activeSessionId(p.id);
            const s = sid ? S.sessions.get(sid) : null;
            if (s) browseFrom(s); else files.openBrowser(ctx, p.id);
          } else showExtra(p.id, x.key);
        },
      }, x.glyph(p));
    })) : null,
    isHosts ? h('button', {
      class: hostFilesActive ? 'active' : '',
      title: hostFilesOpen ? 'Switch to open Files tab' : 'Browse files for the active terminal',
      disabled: !aid && !hostFilesOpen,
      onclick: () => {
        if (hostFilesOpen) showExtra(p.id, 'files');
        else { const sid = activeSessionId(p.id); const s = sid ? S.sessions.get(sid) : null; if (s) browseFrom(s); }
      },
    }, 'Files') : null,
    h('button', { class: m === 'tabs' ? 'active' : '', onclick: () => setMode(p, 'tabs') }, 'Tabs'),
    h('button', { class: m === 'tiles' ? 'active' : '', onclick: () => setMode(p, 'tiles'), title: 'Tile view (Ctrl+Shift+G)' }, 'Tiles'),
    isHosts || remote ? null : h('button', { title: 'Install coding agents, deploy MCP servers and skills', onclick: (e) => agents.agentsMenu(ctx, e, p, activeSessionId(p.id)) }, 'Agents ▾'),
    (p.terminals || []).length || list.length || canUseTmux(p) ? h('button', { class: 'icon', title: 'More actions', onclick: (e) => projectActionsMenu(e, p) }, '⋯') : null,
    isHosts ? null : h('button', { class: 'icon', title: remote ? 'Remote project info' : 'Edit project', onclick: () => (remote ? remotes.editRemoteProject(ctx, p, remote) : pages.editProject(ctx, p)) }, '⚙')));

  // The bar is rebuilt on every render and its scrollbar is hidden: keep the active tab in view.
  main.querySelector('.proj-bar .tab.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' });

  if (!isHosts && (p.commands || []).length) {
    const aid = activeSessionId(p.id);
    main.appendChild(h('div', { class: 'cmdbar' },
      h('span', { class: 'muted' }, 'Commands:'),
      p.commands.map((c) => h('button', {
        title: `${c.command}\n→ run in the active session`,
        disabled: !aid,
        onclick: () => { const id = activeSessionId(p.id); if (id) { call('runCommand', id, c.command); focusActive(); } },
      }, c.name))));
  }

  if (!list.length && !ax && (isHosts || !extrasOn(p).length)) {
    main.appendChild(h('div', { class: 'content' }, h('div', { class: 'empty' },
      h('div', null, isHosts ? 'No open host or local terminals.' : 'No running sessions in this project.'),
      h('div', { class: 'row' },
        isHosts ? h('button', { class: 'primary', onclick: (e) => hostConnectMenu(e) }, '+ Open terminal')
          : h('button', { class: 'primary', onclick: () => openSession(p.id) }, '+ Open session'),
        isHosts ? h('button', { onclick: () => showView('hosts') }, 'Manage hosts')
          : (p.terminals || []).length ? h('button', { onclick: () => startAll(p.id) }, `▶ Start ${p.terminals.length} terminals`) : null,
        !isHosts && canUseTmux(p) && p.tmux ? h('button', { onclick: () => showTmuxSessions({ projectId: p.id }) }, 'tmux sessions…') : null))));
    return;
  }

  if (m === 'tiles' && list.length > 1 && !ax) return renderTiles(main, p, list);

  const content = h('div', { class: 'content' });
  main.appendChild(content);
  if (ax) { extraShown = ax.key; ax.mod.mount(ctx, content, p.id); return; }
  mountSession(content, S.sessions.get(aid), { fontSize: S.config.settings.fontSize || 13 });
}

// Place a session's view (terminal or agent chat) into a container.
function mountSession(container, s, { fontSize, compact = false } = {}) {
  const box = h('div', { class: 'single' });
  container.appendChild(box);
  if (s.kind !== 'terminal') {
    renderChat(ctx, box, s, { compact });
    return;
  }
  const t = termFor(s.id);
  t.setFontSize(fontSize);
  applyScheme(s.id);
  t.attach(box);
  if (!compact && s.status === 'disconnected') {
    box.appendChild(h('div', { class: 'overlay-err disconnected' },
      h('div', { class: 'msg' }, 'Disconnected'),
      h('div', { class: 'row' },
        h('button', { class: 'primary', onclick: () => call('reconnect', s.id) }, 'Reconnect'),
        projectSessions(s.projectId).filter((x) => x.status === 'disconnected').length > 1 ? h('button', { onclick: () => call('reconnectProject', s.projectId) }, 'Reconnect all') : null)));
  }
  if (!compact && (s.status === 'error') && s.error) {
    box.appendChild(h('div', { class: 'overlay-err' },
      h('div', { class: 'msg' }, s.error),
      h('div', { class: 'row' },
        h('button', { class: 'primary', onclick: () => call('reconnect', s.id) }, 'Reconnect'),
        h('button', { onclick: () => closeSession(s.id) }, 'Close'))));
  }
}

// Grid layout by count: 2 = side by side, 3 = three columns (or one big + two small), 4 = 2×2, more = fitting grid.
function gridStyle(n, three) {
  if (n === 3 && three === 'big') return { cols: '2fr 1fr', rows: '1fr 1fr', big: true };
  if (n <= 3) return { cols: `repeat(${n}, 1fr)`, rows: '1fr' };
  if (n === 4) return { cols: 'repeat(2, 1fr)', rows: 'repeat(2, 1fr)' };
  const cols = Math.ceil(Math.sqrt(n));
  const rows = Math.ceil(n / cols);
  return { cols: `repeat(${cols}, 1fr)`, rows: `repeat(${rows}, 1fr)` };
}

function renderTiles(main, p, list) {
  const g = gridStyle(list.length, p.layout.three);
  const content = h('div', { class: 'content' });
  main.appendChild(content);
  const grid = h('div', { class: 'grid', style: { gridTemplateColumns: g.cols, gridTemplateRows: g.rows } });
  content.appendChild(grid);
  const fs = Math.max(9, (S.config.settings.fontSize || 13) - (list.length > 4 ? 2 : list.length > 2 ? 1 : 0));
  const aid = activeSessionId(p.id);
  list.forEach((s, i) => {
    const body = h('div', { class: 'tile-body' });
    const tile = h('div', { class: 'tile' + (s.id === aid ? ' focused' : ''), style: g.big && i === 0 ? { gridRow: '1 / 3' } : null },
      h('div', { class: 'tile-head', title: 'Click: single view', onclick: () => selectSession(s.id), oncontextmenu: (e) => { e.preventDefault(); sessionMenu(e, s); } },
        dot(s.status, { 'data-dot': s.id }), h('span', null, s.name), s.kind !== 'terminal' ? h('span', { class: 'tag' }, s.kind === 'acp' ? 'acp' : 'agent') : null,
        h('span', { class: 'spacer' }), h('span', { class: 'muted' }, '⤢')),
      body);
    tile.addEventListener('mousedown', () => {
      S.active[p.id] = s.id;
      call('setActive', s.id);
      grid.querySelectorAll('.tile').forEach((t) => t.classList.toggle('focused', t === tile));
    });
    grid.appendChild(tile);
    mountSession(body, s, { fontSize: fs, compact: true });
  });
  if (list.length === 3) {
    const head = main.querySelector('.main-head');
    head.insertBefore(h('button', { title: 'Layout for 3 sessions', onclick: () => {
      const next = p.layout.three === 'big' ? 'cols' : 'big';
      if (p.id === HOSTS_PROJECT_ID) S.config.hostLayout = { ...(S.config.hostLayout || {}), three: next };
      else p.layout.three = next;
      call('setLayout', p.id, { three: next });
      render();
    } }, p.layout.three === 'big' ? '1+2' : '3 columns'), head.querySelector('.spacer').nextSibling);
  }
}

// Overview of all running sessions, grouped per project. Scaling uses smaller xterm font sizes, not CSS zoom.
function renderOverview(main) {
  const groups = [hostsProject(), ...allProjects()].map((p) => ({ p, list: projectSessions(p.id) })).filter((g) => g.list.length);
  const total = groups.reduce((a, g) => a + g.list.length, 0);
  main.appendChild(h('div', { class: 'main-head' },
    h('span', { class: 'title' }, 'Overview'),
    h('span', { class: 'muted' }, `${total} sessions in ${groups.length} projects · click a tile to open it`),
    h('div', { class: 'spacer' }),
    h('span', { class: 'muted', title: 'Small tiles have fewer rows and columns; programs receive the new size and may re-wrap.' }, 'ⓘ Size')));
  const content = h('div', { class: 'content' });
  main.appendChild(content);
  if (!total) {
    content.appendChild(h('div', { class: 'empty' }, 'No running sessions.'));
    return;
  }
  const auto = total <= 2 ? 12 : total <= 4 ? 11 : total <= 9 ? 9 : total <= 16 ? 8 : 7;
  const fs = S.config.settings.overviewFontSize || auto;
  const wrap = h('div', { class: 'overview' });
  content.appendChild(wrap);
  // Pick the column count that gives the largest terminal-shaped cells (wider than tall).
  const W = (content.clientWidth || 1000) - 16;
  const H = (content.clientHeight || 700) - 16;
  let perRow = 1;
  let best = 0;
  for (let c = 1; c <= total; c++) {
    const rowsAll = groups.reduce((acc, g) => acc + Math.ceil(g.list.length / c), 0);
    const r = Math.min(rowsAll, Math.ceil(total / c) + groups.length - 1);
    const score = Math.min(W / c, ((H - groups.length * 34) / r) * 1.8);
    if (score > best) { best = score; perRow = c; }
  }
  const cellW = W / perRow;
  const rowsUsed = Math.min(groups.reduce((acc, g) => acc + Math.ceil(g.list.length / perRow), 0), Math.ceil(total / perRow) + groups.length - 1);
  const groupRowH = Math.max(150, Math.floor((H - groups.length * 38) / Math.max(1, rowsUsed)));
  for (const { p, list } of groups) {
    const cols = Math.min(list.length, perRow);
    const rows = Math.ceil(list.length / cols);
    const grid = h('div', { class: 'ov-grid', style: { gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))`, gridTemplateRows: `repeat(${rows}, ${groupRowH}px)` } });
    const group = h('div', { class: 'ov-group', style: { flex: `${cols} 1 ${cols * cellW - 20}px` } },
      h('div', { class: 'ov-head', onclick: () => { S.projectId = p.id; S.view = 'project'; setMode(p, 'tiles'); } },
        dot(projectStatus(p.id), { 'data-pdot': p.id }), p._remoteName ? `${p._remoteName} / ${p.name}` : p.name, h('span', { class: 'muted', style: { fontWeight: 400 } }, `(${list.length})`)),
      grid);
    wrap.appendChild(group);
    for (const s of list) {
      const body = h('div', { class: 'tile-body' });
      const tile = h('div', { class: 'tile' },
        h('div', { class: 'tile-head' }, dot(s.status, { 'data-dot': s.id }), s.name, h('span', { class: 'spacer' }), h('span', { class: 'muted' }, timeAgo(s.lastOutputAt))),
        body,
        h('div', { class: 'tile-click', title: `Open ${p.name} / ${s.name}`, onclick: () => selectSession(s.id) }));
      grid.appendChild(tile);
      mountSession(body, s, { fontSize: fs, compact: true });
    }
  }
}

// ---------- status updates without full re-render ----------
function updateDots() {
  document.querySelectorAll('[data-dot]').forEach((el) => {
    const s = S.sessions.get(el.dataset.dot);
    if (s) { el.className = 'dot ' + s.status; el.title = STATUS_LABEL[s.status] || s.status; }
  });
  document.querySelectorAll('[data-pdot]').forEach((el) => {
    const st = projectStatus(el.dataset.pdot);
    el.className = 'dot ' + st;
    el.title = STATUS_LABEL[st];
  });
}

export function render() {
  renderSidebar();
  renderMain();
}

let renderTimer = null;
export function renderSoon() {
  clearTimeout(renderTimer);
  renderTimer = setTimeout(render, 30);
}

// ---------- shortcuts ----------
function handleShortcut(e) {
  const mod = isMac() ? e.metaKey : e.ctrlKey;
  if (!mod) return false;
  const p = project(S.projectId);
  // Font size of the terminal: Ctrl + / Ctrl - / Ctrl 0 (main keyboard or numpad, any layout).
  if (!e.altKey) {
    const z = e.key === '+' || e.key === '=' || e.code === 'NumpadAdd' ? 1
      : e.key === '-' || e.code === 'NumpadSubtract' ? -1
      : (e.code === 'Digit0' || e.code === 'Numpad0') && !e.shiftKey ? 0 : null;
    if (z !== null) { const t = zoomTarget(); if (t) { t.zoomBy(z); return true; } }
  }
  if (e.shiftKey && e.code === 'KeyT') {
    if (p) {
      if (p.id === HOSTS_PROJECT_ID) {
        const s = S.sessions.get(activeSessionId(HOSTS_PROJECT_ID));
        if (s && s.shell) openLocalHostSession(s.shell.id);
        else if (s && s.host) openHostSession(s.host.id, s.tmux ? { tmux: true } : {});
      } else openSession(p.id);
    }
    return true;
  }
  if (e.shiftKey && e.code === 'KeyG') { if (p) { S.view = 'project'; setMode(p, mode(p) === 'tiles' ? 'tabs' : 'tiles'); } return true; }
  if (e.shiftKey && e.code === 'KeyO') { showView(S.view === 'overview' ? 'project' : 'overview'); return true; }
  if (e.shiftKey && e.code === 'KeyW') {
    const ax = p ? activeExtra(p) : null;
    if (ax) closeExtra(p.id, ax.key);
    else { const id = activeSessionId(); if (id) closeSession(id); }
    return true;
  }
  if (e.code === 'Tab') {
    const list = p ? projectSessions(p.id) : [];
    if (list.length) {
      const i = list.findIndex((s) => s.id === activeSessionId());
      const next = list[(i + (e.shiftKey ? -1 : 1) + list.length) % list.length];
      selectSession(next.id, { tiles: mode(p) === 'tiles' });
    }
    return true;
  }
  if (!e.shiftKey && !e.altKey && /^Digit[1-9]$/.test(e.code)) {
    const pr = allProjects()[Number(e.code.slice(5)) - 1];
    if (pr) { S.projectId = pr.id; S.view = 'project'; render(); focusActive(); }
    return true;
  }
  return false;
}

document.addEventListener('keydown', (e) => {
  if (document.getElementById('modal-root').children.length) return;
  if (handleShortcut(e)) { e.preventDefault(); e.stopPropagation(); }
}, true);

// Sidebar resize
(() => {
  const sp = document.getElementById('splitter');
  const sb = document.getElementById('sidebar');
  try { const w = localStorage.getItem('sbw'); if (w) sb.style.width = w + 'px'; } catch {}
  sp.addEventListener('mousedown', (e) => {
    e.preventDefault();
    const move = (ev) => { sb.style.width = Math.max(180, Math.min(600, ev.clientX)) + 'px'; };
    const up = () => {
      document.removeEventListener('mousemove', move);
      document.removeEventListener('mouseup', up);
      try { localStorage.setItem('sbw', parseInt(sb.style.width, 10)); } catch {}
      for (const t of terms.values()) t.scheduleFit();
    };
    document.addEventListener('mousemove', move);
    document.addEventListener('mouseup', up);
  });
})();

// ---------- events from main ----------
function hydrateSession(info) {
  if (!info || !info.id) return;
  if (info.kind === 'terminal') {
    call('serialize', info.id).then((data) => { if (data && S.sessions.has(info.id)) termFor(info.id).write(data); }).catch(() => {});
  } else {
    call('agentMessages', info.id).then((m) => { if (S.sessions.has(info.id)) { S.agentMessages.set(info.id, m || []); renderChatLog(ctx, info.id); } }).catch(() => {});
  }
}
const on = window.termclaw.on;
on('session:data', ({ id, data }) => { termFor(id).write(data); });
on('session:opened', (info) => {
  const isNew = !S.sessions.has(info.id);
  S.sessions.set(info.id, info);
  if (info._hydrate && isNew) hydrateSession(info);
  renderSoon();
});
on('remotes:changed', (list) => {
  S.remotes = list || [];
  // Restore saved local layout active tab/tool for newly connected remote projects.
  for (const p of remoteProjects()) {
    if (S.active[p.id]) continue;
    const name = p.layout && p.layout.active;
    if (name && name.startsWith('tool:')) {
      const key = name.slice(5);
      if (openToolKeys(p).includes(key)) { S.active[p.id] = key; continue; }
    }
    const s = name && [...S.sessions.values()].find((x) => x.projectId === p.id && x.name === name);
    if (s) S.active[p.id] = s.id;
  }
  renderSoon();
});
on('sessions:reordered', ({ projectId, ids }) => {
  // Rebuild the local session order: the project's sessions in the new order, others unchanged.
  const all = [...S.sessions.values()];
  const moved = ids.map((id) => S.sessions.get(id)).filter(Boolean);
  let k = 0;
  S.sessions = new Map(all.map((s) => (s.projectId === projectId ? moved[k++] : s)).filter(Boolean).map((s) => [s.id, s]));
  renderSoon();
});
on('session:closed', ({ id }) => {
  S.sessions.delete(id);
  const t = terms.get(id);
  if (t) { t.dispose(); terms.delete(id); }
  renderSoon();
});
// Status changes that change more than the dot: error and disconnected show an overlay and buttons.
const MAJOR = new Set(['error', 'disconnected']);
on('session:updated', (info) => {
  const prev = S.sessions.get(info.id);
  S.sessions.set(info.id, info);
  if (info.kind !== 'terminal') {
    pages.refreshChatStatus(ctx, info.id);
    renderPermission(ctx, info.id);
    renderQuestion(ctx, info.id);
    renderActivity(ctx, info.id);
    renderPlan(ctx, info.id);
  }
  if (!prev || prev.name !== info.name || prev.shared !== info.shared || prev.error !== info.error || (prev.status !== info.status && (MAJOR.has(prev.status) || MAJOR.has(info.status)))) renderSoon();
  else updateDots(); // plain status changes only recolor the dots, so clicks and double-clicks are not lost to a re-render
});
on('session:status', ({ id, status, lastOutputAt }) => {
  const s = S.sessions.get(id);
  if (!s) return;
  const wasError = s.status === 'error';
  if (status !== s.status && (status === 'disconnected' || s.status === 'disconnected')) renderSoon();
  s.status = status;
  s.lastOutputAt = lastOutputAt;
  if (status === 'error' || wasError) { call('getState').then((st) => { for (const i of st.sessions) S.sessions.set(i.id, i); renderSoon(); }); }
  updateDots();
  if (s.kind !== 'terminal') {
    pages.refreshChatStatus(ctx, id);
    renderActivity(ctx, id);
  }
});
on('agent:messages', ({ id, messages }) => {
  S.agentMessages.set(id, messages);
  const s = S.sessions.get(id);
  if (!s || s.status !== 'working') S.agentLive.delete(id);
  renderChatLog(ctx, id);
});
on('agent:live', ({ id, text }) => {
  if (text) S.agentLive.set(id, text); else S.agentLive.delete(id);
  renderChatLog(ctx, id);
});
on('agent:permission', ({ id, permission }) => { const s = S.sessions.get(id); if (s) s.permission = permission; renderPermission(ctx, id); renderActivity(ctx, id); });
on('agent:question', ({ id, question }) => { const s = S.sessions.get(id); if (s) s.question = question; renderQuestion(ctx, id); renderActivity(ctx, id); });
on('agent:log', ({ id, line }) => { const l = S.agentLog.get(id) || []; l.push(line); S.agentLog.set(id, l.slice(-50)); });
on('hosts:status', (snap) => { S.hosts = snap; if (S.view === 'hosts') pages.renderHostsTable(ctx); });
on('forwards:status', (snap) => { S.forwards = snap; if (S.view === 'project') renderSoon(); });
on('audit:entry', (e) => { S.audit.push(e); if (S.audit.length > 1000) S.audit.shift(); if (S.view === 'audit') pages.appendAudit(ctx, e); });
on('mcp:status', (st) => { S.mcp = st; renderSoon(); });
on('web:status', (st) => { S.web = st; renderSidebar(); if (S.view === 'settings') renderSoon(); });
on('oauth:request', (r) => pages.oauthApproval(ctx, r));
on('oauth:decided', ({ id }) => pages.oauthDecided(ctx, id));
on('config:changed', (cfg) => {
  const sharesChanged = JSON.stringify(cfg.remoteShares || []) !== JSON.stringify(S.config.remoteShares || []);
  const structural = JSON.stringify(cfg.projects.map((p) => [p.id, p.name, p.type, p.commands, p.forwards, p.layout, p.terminals, p.hostId, p.directory, p.docker, p.monitor, p.git])) + JSON.stringify(cfg.hosts) + JSON.stringify(cfg.hostLayout) + String(!!(cfg.settings && cfg.settings.sortProjectsByName)) !==
    JSON.stringify(S.config.projects.map((p) => [p.id, p.name, p.type, p.commands, p.forwards, p.layout, p.terminals, p.hostId, p.directory, p.docker, p.monitor, p.git])) + JSON.stringify(S.config.hosts) + JSON.stringify(S.config.hostLayout) + String(!!(S.config.settings && S.config.settings.sortProjectsByName));
  S.config = cfg;
  if (sharesChanged && S.view === 'settings') renderSoon();
  else if (structural && !['settings', 'orch', 'sched', 'mcp'].includes(S.view)) renderSoon();
});
on('orch:list', (list) => { S.orchestrators = list; pages.onOrchestratorsChanged(ctx); renderSidebar(); });
on('orch:messages', ({ id, messages }) => { S.orchMessages.set(id, messages); S.orchLive.delete(id); pages.onOrchMessages(ctx, id); });
on('orch:live', ({ id, text }) => { S.orchLive.set(id, text); pages.onOrchMessages(ctx, id); });
on('focus-session', ({ id }) => selectSession(id));
on('sched:list', (list) => { S.schedules = list; schedules.onSchedulesChanged(ctx); renderSidebar(); });
on('show-view', ({ view }) => showView(view));

// A file dropped anywhere else must not make the window navigate to it.
for (const ev of ['dragover', 'drop']) document.addEventListener(ev, (e) => { if ([...(e.dataTransfer?.types || [])].includes('Files')) e.preventDefault(); });

export const ctx = { S, call, render, renderSoon, showView, showExtra, showFiles, showTmuxSessions, openSession, openHostSession, openLocalHostSession, localTerminalAction, selectSession, project, projectSessions, terms, dot, STATUS_LABEL, closeSession, editProject: (p) => pages.editProject(ctx, p) };

// ---------- boot ----------
(async () => {
  const st = await call('getState');
  S.config = st.config;
  S.platform = st.platform;
  call('localShells').then((l) => { S.localShells = l; }).catch(() => {});
  setTimeout(pollGitSummaries, 2000);
  setInterval(pollGitSummaries, 60000);
  S.hosts = st.hosts;
  S.forwards = st.forwards;
  S.remotes = st.remotes || [];
  S.mcp = st.mcp;
  S.web = st.web || {};
  S.tokens = st.tokens;
  S.orchestrators = st.orchestrators;
  S.templates = st.templates;
  S.schedules = st.schedules || [];
  S.version = st.version;
  document.title = `TermClaw ${st.version}`;
  S.dataDir = st.dataDir;
  S.stdioBridge = st.stdioBridge;
  S.audit = await call('auditList');
  for (const r of await call('oauthPending')) pages.oauthApproval(ctx, r);
  for (const info of st.sessions) {
    S.sessions.set(info.id, info);
    if (info.kind === 'terminal') {
      // After a renderer reload, restore screen content from the main-process mirror.
      const data = await call('serialize', info.id);
      if (data) termFor(info.id).write(data);
    } else {
      call('agentMessages', info.id).then((m) => { S.agentMessages.set(info.id, m || []); renderChatLog(ctx, info.id); });
    }
  }
  // Restore the active session or open tool tab per project (and standalone host sessions) from the saved layout.
  for (const p of [hostsProject(), ...allProjects()]) {
    const name = p.layout && p.layout.active;
    if (name && name.startsWith('tool:')) {
      const key = name.slice(5);
      if (openToolKeys(p).includes(key)) { S.active[p.id] = key; continue; }
    }
    const s = name && [...S.sessions.values()].find((x) => x.projectId === p.id && x.name === name);
    if (s) S.active[p.id] = s.id;
  }
  S.projectId = (allProjects()[0] || {}).id || (projectSessions(HOSTS_PROJECT_ID).length ? HOSTS_PROJECT_ID : null);
  render();
  window.__termclaw = { S, ctx, terms }; // for tests and debugging
})();

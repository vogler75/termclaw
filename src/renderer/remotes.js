// Remote TermClaw connections (client-side) and project-scoped Remote Shares (server-side).
import { h, clear, toast, confirmDialog, modal } from './ui.js';
import { SCHEMES } from './schemes.js';

const field = (label, ctrl, hint) => [
  h('label', null, label),
  h('div', null, ctrl, hint ? h('div', { class: 'hint' }, hint) : null),
];

// Parses a pasted sign-in URL like `http://host:47901/?token=abc...` into `{ url, token, host }`.
export function parseConnectInput(raw) {
  const text = String(raw || '').trim();
  if (!text) return { url: '', token: '', host: '' };
  try {
    const u = new URL(text);
    const token = u.searchParams.get('token') || '';
    const base = `${u.protocol}//${u.host}${u.pathname === '/' ? '' : u.pathname.replace(/\/+$/, '')}`;
    return { url: base, token, host: u.hostname };
  } catch {
    return { url: text.replace(/\/+$/, ''), token: '', host: '' };
  }
}

function remoteStatusLabel(r) {
  if (!r.enabled) return 'disconnected';
  if (r.status === 'connected') return r.version ? `connected · v${r.version}` : 'connected';
  if (r.status === 'error') return r.error ? `error: ${r.error}` : 'connection error';
  return r.status || 'disconnected';
}

// Modal to add a new Remote TermClaw connection or edit an existing one, with inline project selection.
export function editRemote(ctx, existing = null) {
  const { call } = ctx;
  const isNew = !existing;
  const nameIn = h('input', { value: existing?.name || '', placeholder: 'e.g. Home Server' });
  const urlIn = h('input', { value: existing?.url || '', placeholder: 'http://100.64.0.5:47901  (or paste full ?token=… URL)' });
  const tokIn = h('input', {
    type: 'password',
    value: '',
    autocomplete: 'off',
    placeholder: existing?.hasToken ? 'Saved — leave blank to keep current token' : 'Access token or scoped share token',
  });
  const insecureIn = h('input', { type: 'checkbox', checked: !!existing?.insecureTls });

  // Smart paste: pasting a full sign-in URL auto-fills URL, token and default name.
  const applySmartUrl = () => {
    const parsed = parseConnectInput(urlIn.value);
    if (parsed.token) {
      urlIn.value = parsed.url;
      tokIn.value = parsed.token;
      if (!nameIn.value.trim() && parsed.host) nameIn.value = parsed.host;
      toast('Extracted URL and access token');
    } else if (!nameIn.value.trim() && parsed.host) {
      nameIn.value = parsed.host;
    }
  };
  urlIn.addEventListener('blur', applySmartUrl);
  urlIn.addEventListener('paste', () => setTimeout(applySmartUrl, 0));

  let available = (existing?.availableProjects || []).map((p) => ({ ...p }));
  const selected = new Set(existing?.selectedProjects || []);
  let probed = available.length > 0;
  let probeInfo = existing?.status === 'connected'
    ? { ok: true, version: existing.version, platform: existing.platform, scoped: existing.scoped, allowEditProject: existing.allowEditProject }
    : null;

  const statusBox = h('div', { style: { marginTop: '8px' } });
  const projBox = h('div', { class: 'remote-proj-picker' });
  const probeBtn = h('button', { type: 'button' }, isNew ? 'Connect & load projects' : 'Test & refresh projects');

  function renderProbeStatus() {
    clear(statusBox);
    if (!probeInfo) return;
    if (probeInfo.error) {
      statusBox.appendChild(h('div', { class: 'bad', style: { fontSize: '12px' } }, probeInfo.error));
      return;
    }
    statusBox.appendChild(h('div', { class: 'row', style: { flexWrap: 'wrap', gap: '6px' } },
      h('span', { class: 'tag ok' }, `Connected · TermClaw ${probeInfo.version || ''}${probeInfo.platform ? ' (' + probeInfo.platform + ')' : ''}`),
      probeInfo.scoped
        ? h('span', { class: 'tag', title: 'Remote server restricted which projects this token can see' }, probeInfo.allowEditProject ? 'Scoped share' : 'Scoped share · read-only config')
        : h('span', { class: 'tag' }, 'Full access')));
  }

  function renderProjectList() {
    clear(projBox);
    if (!probed) {
      projBox.appendChild(h('div', { class: 'muted', style: { fontSize: '12px', padding: '8px 0' } },
        'Click “Connect & load projects” to fetch the remote project list and choose which ones to show locally.'));
      return;
    }
    if (!available.length) {
      projBox.appendChild(h('div', { class: 'muted', style: { fontSize: '12px', padding: '8px 0' } },
        'No projects are exposed by this remote TermClaw for this token.'));
      return;
    }
    projBox.appendChild(h('div', { class: 'row', style: { marginBottom: '6px' } },
      h('span', { class: 'muted', style: { fontSize: '12px' } }, `${selected.size} of ${available.length} selected`),
      h('span', { class: 'spacer' }),
      h('button', { type: 'button', onclick: () => { for (const p of available) selected.add(p.id); renderProjectList(); } }, 'Select all'),
      h('button', { type: 'button', onclick: () => { selected.clear(); renderProjectList(); } }, 'None')));
    const list = h('div', { class: 'remote-proj-list' });
    for (const p of available) {
      const cb = h('input', {
        type: 'checkbox',
        checked: selected.has(p.id),
        onchange: () => {
          if (cb.checked) selected.add(p.id);
          else selected.delete(p.id);
          renderProjectList();
        },
      });
      list.appendChild(h('label', { class: 'remote-proj-item' },
        cb,
        h('span', { class: 'remote-proj-name' }, p.name || p.id),
        p.type && p.type !== 'local' ? h('span', { class: 'proj-type' }, p.host || p.type) : h('span', { class: 'proj-type' }, 'local'),
        p.directory ? h('span', { class: 'muted mono remote-proj-dir', title: p.directory }, p.directory) : null));
    }
    projBox.appendChild(list);
  }

  async function doProbe() {
    applySmartUrl();
    const url = urlIn.value.trim();
    if (!url) { toast('Enter the remote TermClaw URL first', { error: true }); return false; }
    probeBtn.disabled = true;
    probeBtn.textContent = 'Connecting…';
    probeInfo = null;
    clear(statusBox);
    try {
      const res = await call('remoteProbe', {
        id: existing?.id || '',
        url,
        token: tokIn.value.trim(),
        insecureTls: insecureIn.checked,
      });
      available = res.projects || [];
      probed = true;
      probeInfo = res;
      // Keep only IDs that still exist; when adding a brand new remote, leave unchecked if many, or pre-select if only 1.
      const valid = new Set(available.map((p) => p.id));
      for (const id of [...selected]) if (!valid.has(id)) selected.delete(id);
      if (isNew && selected.size === 0 && available.length === 1) selected.add(available[0].id);
      if (!nameIn.value.trim()) {
        const parsed = parseConnectInput(url);
        if (parsed.host) nameIn.value = parsed.host;
      }
      renderProbeStatus();
      renderProjectList();
      return true;
    } catch (e) {
      probeInfo = { error: e.message || String(e) };
      renderProbeStatus();
      return false;
    } finally {
      probeBtn.disabled = false;
      probeBtn.textContent = isNew ? 'Connect & load projects' : 'Test & refresh projects';
    }
  }

  probeBtn.onclick = doProbe;
  renderProbeStatus();
  renderProjectList();

  const body = h('div', null,
    h('div', { class: 'form' },
      field('Remote URL', urlIn, 'Address of the remote TermClaw Web UI (e.g. http://100.64.0.5:47901). You can paste a full sign-in or share URL with ?token=… directly.'),
      field('Access token', tokIn, 'Use a project-scoped Remote Share token or the remote’s main Web UI token. Stored encrypted locally.'),
      field('Display name', nameIn, 'Section title in the sidebar'),
      field('TLS', h('label', { class: 'row' }, insecureIn, 'Allow self-signed HTTPS certificates')),
      field('Connection', h('div', null, probeBtn, statusBox))),
    h('div', { style: { marginTop: '14px', paddingTop: '10px', borderTop: '1px solid var(--border)' } },
      h('div', { style: { fontWeight: 600, marginBottom: '4px' } }, 'Remote projects to show locally'),
      projBox));

  const extraButtons = [];
  if (existing) {
    extraButtons.push(h('button', {
      class: 'danger',
      onclick: async () => {
        if (!await confirmDialog('Remove remote TermClaw', `Disconnect and remove “${existing.name}” from this TermClaw? Nothing on the remote server will be deleted.`, 'Remove')) return;
        await call('remoteDelete', existing.id);
        dlg.close();
        toast(`Removed remote ${existing.name}`);
      },
    }, 'Remove'));
  }

  const dlg = modal({
    title: existing ? `Remote TermClaw — ${existing.name}` : 'Connect to remote TermClaw',
    width: '600px',
    body,
    okText: existing ? 'Save' : 'Connect',
    extraButtons,
    onOk: async () => {
      applySmartUrl();
      const url = urlIn.value.trim();
      if (!url) { toast('Remote URL is required', { error: true }); return false; }
      const token = tokIn.value.trim();
      if (isNew && !token) { toast('Access token is required', { error: true }); return false; }
      if (!probed) {
        const ok = await doProbe();
        if (!ok) return false;
        if (available.length > 1 && selected.size === 0) {
          toast('Select the projects you want to show locally, then click Connect');
          return false;
        }
      }
      const parsed = parseConnectInput(url);
      await call('remoteSave', {
        ...(existing ? { id: existing.id } : {}),
        name: nameIn.value.trim() || parsed.host || url,
        url,
        ...(token ? { token } : {}),
        enabled: existing ? existing.enabled !== false : true,
        insecureTls: insecureIn.checked,
        selectedProjects: [...selected],
      });
      toast(existing ? 'Remote connection updated' : 'Connected to remote TermClaw');
    },
  });
}

// Quick picker modal to toggle which projects from a connected remote appear in the local sidebar.
export function pickRemoteProjects(ctx, remote) {
  const { call } = ctx;
  const selected = new Set(remote.selectedProjects || []);
  let available = (remote.availableProjects || []).map((p) => ({ ...p }));
  const box = h('div', { class: 'remote-proj-picker' });
  const refreshBtn = h('button', { type: 'button' }, 'Refresh list');

  function draw() {
    clear(box);
    if (!available.length) {
      box.appendChild(h('div', { class: 'muted', style: { padding: '10px 0' } },
        remote.status === 'connected'
          ? 'No projects are exposed by this remote TermClaw for your token.'
          : `Remote is currently ${remoteStatusLabel(remote)}. Click Refresh list to fetch projects.`));
      return;
    }
    box.appendChild(h('div', { class: 'row', style: { marginBottom: '8px', flexWrap: 'wrap' } },
      h('span', { class: 'muted', style: { fontSize: '12px' } }, `Showing ${selected.size} of ${available.length} exposed project${available.length === 1 ? '' : 's'}`),
      remote.scoped ? h('span', { class: 'tag', title: 'Filtered by the remote server’s share token' }, 'Scoped by remote') : null,
      h('span', { class: 'spacer' }),
      h('button', { type: 'button', onclick: () => { for (const p of available) selected.add(p.id); draw(); } }, 'Select all'),
      h('button', { type: 'button', onclick: () => { selected.clear(); draw(); } }, 'None')));
    const list = h('div', { class: 'remote-proj-list' });
    for (const p of available) {
      const cb = h('input', {
        type: 'checkbox',
        checked: selected.has(p.id),
        onchange: () => {
          if (cb.checked) selected.add(p.id);
          else selected.delete(p.id);
          draw();
        },
      });
      list.appendChild(h('label', { class: 'remote-proj-item' },
        cb,
        h('span', { class: 'remote-proj-name' }, p.name || p.id),
        p.type && p.type !== 'local' ? h('span', { class: 'proj-type' }, p.host || p.type) : h('span', { class: 'proj-type' }, 'local'),
        p.directory ? h('span', { class: 'muted mono remote-proj-dir', title: p.directory }, p.directory) : null));
    }
    box.appendChild(list);
  }

  refreshBtn.onclick = async () => {
    refreshBtn.disabled = true;
    refreshBtn.textContent = 'Refreshing…';
    try {
      const res = await call('remoteProbe', { id: remote.id, url: remote.url, insecureTls: !!remote.insecureTls });
      available = res.projects || [];
      draw();
    } catch (e) {
      toast(e.message || String(e), { error: true });
    } finally {
      refreshBtn.disabled = false;
      refreshBtn.textContent = 'Refresh list';
    }
  };

  draw();
  modal({
    title: `Select projects — ${remote.name}`,
    width: '540px',
    body: box,
    okText: 'Apply',
    extraButtons: [refreshBtn],
    onOk: async () => {
      await call('remoteSetProjects', remote.id, [...selected]);
    },
  });
}

// View or safely edit a remote project's settings (read-only when the remote share disallows editing).
export function editRemoteProject(ctx, p, remote) {
  const { call } = ctx;
  const editable = !!p._remoteAllowEdit;
  const nameIn = h('input', { value: p.name || '', disabled: !editable });
  const dirIn = h('input', { value: p.directory || '', disabled: !editable });
  const gitIn = h('input', { type: 'checkbox', checked: !!(p.git && p.git.enabled), disabled: !editable });
  const dockerIn = h('input', { type: 'checkbox', checked: !!(p.docker && p.docker.enabled), disabled: !editable });
  const monIn = h('input', { type: 'checkbox', checked: !!(p.monitor && p.monitor.enabled), disabled: !editable });
  const thrIn = h('input', { type: 'number', value: p.thresholdSec ?? '', placeholder: 'default', min: 1, disabled: !editable });
  const schemeIn = h('select', { disabled: !editable },
    h('option', { value: '', selected: !p.colorScheme }, 'App default'),
    ...SCHEMES.map((sc) => h('option', { value: sc.id, selected: p.colorScheme === sc.id }, sc.name)));

  const host = p.hostId && remote?.hosts ? remote.hosts.find((x) => x.id === p.hostId) : null;
  const targetDesc = [
    (p.type || 'local').toUpperCase(),
    host ? `${p.hostUser || host.user ? (p.hostUser || host.user) + '@' : ''}${host.hostname}` : p.host,
    p.wslDistro,
  ].filter(Boolean).join(' · ');

  const body = h('div', null,
    h('div', { class: 'row', style: { marginBottom: '10px', flexWrap: 'wrap', gap: '6px' } },
      h('span', { class: 'tag' }, `Remote: ${remote ? remote.name : p._remoteName}`),
      h('span', { class: 'tag' }, targetDesc),
      editable ? h('span', { class: 'tag ok' }, 'Editable') : h('span', { class: 'tag warn' }, 'Read-only config')),
    !editable ? h('p', { class: 'muted', style: { marginTop: 0, fontSize: '12px' } },
      'This project is shared with read-only project settings. You can still use terminals, agents, Files, Git, Docker and Monitor.') : null,
    h('div', { class: 'form' },
      field('Name', nameIn),
      field('Directory', dirIn),
      field('Tools', h('div', { class: 'row', style: { gap: '12px', flexWrap: 'wrap' } },
        h('label', { class: 'row' }, gitIn, 'Git'),
        h('label', { class: 'row' }, dockerIn, 'Docker'),
        h('label', { class: 'row' }, monIn, 'Monitor'))),
      field('Terminal colors', schemeIn),
      field('Status threshold (s)', thrIn)));

  const hideBtn = h('button', {
    type: 'button',
    onclick: async () => {
      if (!remote) return;
      const next = (remote.selectedProjects || []).filter((id) => id !== p._remoteRawId);
      await call('remoteSetProjects', remote.id, next);
      dlg.close();
      toast(`Hidden “${p.name}” from sidebar`);
    },
  }, 'Hide from sidebar');

  const dlg = modal({
    title: `${p.name} · ${remote ? remote.name : p._remoteName}`,
    width: '500px',
    body,
    okText: editable ? 'Save on remote' : null,
    cancelText: editable ? 'Cancel' : 'Close',
    extraButtons: [hideBtn],
    onOk: editable ? async () => {
      const updated = {
        ...p,
        name: nameIn.value.trim() || p.name,
        directory: dirIn.value.trim(),
        git: { ...(p.git || {}), enabled: gitIn.checked },
        docker: { ...(p.docker || {}), enabled: dockerIn.checked },
        monitor: { ...(p.monitor || {}), enabled: monIn.checked },
        colorScheme: schemeIn.value,
        thresholdSec: thrIn.value ? Number(thrIn.value) : null,
      };
      await call('saveProject', updated);
      toast('Saved on remote TermClaw');
    } : null,
  });
}

// ---------- Server-side Remote Shares (control which local projects this TermClaw exposes) ----------

function showCreatedShareToken(created, bind) {
  const note = bind === '127.0.0.1'
    ? 'Tip: Web UI is currently bound to 127.0.0.1 (local only). Switch bind address to 0.0.0.0 to connect from another machine.'
    : bind === '0.0.0.0'
      ? 'Replace 127.0.0.1 in the URL with this machine’s LAN / Tailscale IP or hostname when pasting on the other computer.'
      : '';
  modal({
    title: `Share token created — ${created.name}`,
    width: '560px',
    okText: null,
    cancelText: 'Done',
    body: h('div', null,
      h('p', { style: { marginTop: 0 } }, 'Copy this token now — for security it is only shown once. You can change its shared projects or revoke it anytime.'),
      h('div', { class: 'form' },
        field('Share token', h('div', { class: 'row', style: { flexWrap: 'wrap' } },
          h('code', { class: 'mono', style: { padding: '5px 8px', background: 'var(--bg)', border: '1px solid var(--border)', borderRadius: 'var(--radius)', wordBreak: 'break-all' } }, created.token),
          h('button', { class: 'primary', onclick: () => { navigator.clipboard?.writeText(created.token); toast('Share token copied'); } }, 'Copy token'))),
        created.connectUrl ? field('Quick connect URL', h('div', { class: 'row', style: { flexWrap: 'wrap' } },
          h('code', { class: 'mono', style: { padding: '5px 8px', background: 'var(--bg)', border: '1px solid var(--border)', borderRadius: 'var(--radius)', wordBreak: 'break-all', fontSize: '11px' } }, created.connectUrl),
          h('button', { onclick: () => { navigator.clipboard?.writeText(created.connectUrl); toast('Connect URL copied'); } }, 'Copy URL')),
          note) : null)),
  });
}

export function editShareModal(ctx, existing = null) {
  const { S, call } = ctx;
  const projects = S.config.projects || [];
  const nameIn = h('input', { value: existing?.name || '', placeholder: 'e.g. Work Laptop' });
  const allIn = h('input', { type: 'checkbox', checked: !!existing?.allProjects });
  const editIn = h('input', { type: 'checkbox', checked: !!existing?.allowEditProject });
  const chosen = new Set(existing?.projectIds || []);
  const listWrap = h('div', { class: 'remote-proj-picker' });

  function drawList() {
    clear(listWrap);
    if (allIn.checked) {
      listWrap.appendChild(h('div', { class: 'muted', style: { fontSize: '12px', padding: '6px 0' } },
        'All current and future local projects will be exposed to this token.'));
      return;
    }
    if (!projects.length) {
      listWrap.appendChild(h('div', { class: 'muted', style: { fontSize: '12px', padding: '6px 0' } },
        'No local projects yet. You can add projects to this share later.'));
      return;
    }
    listWrap.appendChild(h('div', { class: 'row', style: { marginBottom: '6px' } },
      h('span', { class: 'muted', style: { fontSize: '12px' } }, `${chosen.size} of ${projects.length} local projects shared`),
      h('span', { class: 'spacer' }),
      h('button', { type: 'button', onclick: () => { for (const p of projects) chosen.add(p.id); drawList(); } }, 'Select all'),
      h('button', { type: 'button', onclick: () => { chosen.clear(); drawList(); } }, 'None')));
    const list = h('div', { class: 'remote-proj-list' });
    for (const p of projects) {
      const cb = h('input', {
        type: 'checkbox',
        checked: chosen.has(p.id),
        onchange: () => {
          if (cb.checked) chosen.add(p.id);
          else chosen.delete(p.id);
          drawList();
        },
      });
      list.appendChild(h('label', { class: 'remote-proj-item' },
        cb,
        h('span', { class: 'remote-proj-name' }, p.name),
        h('span', { class: 'proj-type' }, p.type || 'local'),
        p.directory ? h('span', { class: 'muted mono remote-proj-dir', title: p.directory }, p.directory) : null));
    }
    listWrap.appendChild(list);
  }

  allIn.addEventListener('change', drawList);
  drawList();

  modal({
    title: existing ? `Edit remote share — ${existing.name}` : 'Share projects with another TermClaw',
    width: '560px',
    okText: existing ? 'Save' : 'Create share token',
    body: h('div', null,
      h('p', { class: 'muted', style: { marginTop: 0, fontSize: '12px' } },
        'Scoped share tokens only allow another TermClaw to access the selected projects — settings, hosts, orchestrators and unshared projects stay hidden and blocked on the server.'),
      h('div', { class: 'form' },
        field('Label', nameIn),
        field('Scope', h('label', { class: 'row' }, allIn, 'Share all local projects')),
        field('Project settings', h('label', { class: 'row' }, editIn, 'Allow editing project settings remotely (off = read-only config; terminals and tools still work)'))),
      h('div', { style: { marginTop: '12px' } }, listWrap)),
    onOk: async () => {
      const payload = {
        name: nameIn.value.trim() || 'Remote share',
        allProjects: allIn.checked,
        projectIds: allIn.checked ? [] : [...chosen],
        allowEditProject: editIn.checked,
      };
      if (existing) {
        await call('remoteShareUpdate', existing.id, payload);
        toast('Remote share updated');
      } else {
        const created = await call('remoteShareCreate', payload);
        const bind = S.web?.bind || S.config?.settings?.web?.bind || '127.0.0.1';
        setTimeout(() => showCreatedShareToken(created, bind), 20);
      }
    },
  });
}

// Inline section inside Settings (and modal) to manage server-side project-scoped share tokens.
export function renderRemoteSharesSection(ctx) {
  const { S, call } = ctx;
  const shares = S.config.remoteShares || [];
  const projById = new Map((S.config.projects || []).map((p) => [p.id, p.name]));

  const summary = (sh) => {
    if (sh.allProjects) return 'All projects';
    const ids = sh.projectIds || [];
    if (!ids.length) return 'No projects selected';
    const names = ids.map((id) => projById.get(id) || id);
    return names.length <= 3 ? names.join(', ') : `${names.slice(0, 3).join(', ')} +${names.length - 3} more`;
  };

  return h('div', { style: { marginTop: '16px', paddingTop: '14px', borderTop: '1px solid var(--border)' } },
    h('div', { class: 'row', style: { marginBottom: '8px' } },
      h('div', null,
        h('div', { style: { fontWeight: 600 } }, 'Remote TermClaw project shares'),
        h('div', { class: 'muted', style: { fontSize: '12px' } }, 'Issue tokens that expose only selected projects to another TermClaw instance.')),
      h('span', { class: 'spacer' }),
      h('button', { onclick: () => editShareModal(ctx, null) }, '+ Share projects…')),
    shares.length
      ? h('table', { class: 'list' },
        h('thead', null, h('tr', null, ['Label', 'Token', 'Shared projects', 'Config', ''].map((x) => h('th', null, x)))),
        h('tbody', null, shares.map((sh) => h('tr', null,
          h('td', null, sh.name),
          h('td', { class: 'mono muted' }, (sh.prefix || 'tcr_') + '…'),
          h('td', null, summary(sh)),
          h('td', null, sh.allowEditProject ? h('span', { class: 'tag ok' }, 'editable') : h('span', { class: 'tag' }, 'read-only')),
          h('td', null, h('div', { class: 'row', style: { justifyContent: 'flex-end' } },
            h('button', { onclick: () => editShareModal(ctx, sh) }, 'Edit'),
            h('button', {
              class: 'danger',
              onclick: async () => {
                if (!await confirmDialog('Revoke share token', `Revoke “${sh.name}”? Any remote TermClaw using this token will lose access immediately.`, 'Revoke')) return;
                await call('remoteShareDelete', sh.id);
                toast('Share token revoked');
              },
            }, 'Revoke')))))))
      : h('div', { class: 'muted', style: { fontSize: '12px' } }, 'No scoped shares yet. The main Web UI token above always grants full access to all projects.'));
}

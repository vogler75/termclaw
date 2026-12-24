// A host can be selected directly or referenced by several saved terminals.
export function sessionHostMenus(project, hosts, remote, openSession) {
  const byId = new Map(hosts.map((host) => [host.id, host]));
  const ids = new Set(project.hosts || []);
  for (const terminal of project.terminals || []) {
    if (terminal.hostId) ids.add(terminal.hostId);
  }
  const hostItem = (host) => ({
    label: `${host.name} (${host.user ? host.user + '@' : ''}${host.hostname})`,
    action: () => openSession(project.id, { hostId: host.id }),
  });
  const selected = [...ids].map((id) => byId.get(id)).filter(Boolean).map(hostItem);
  const menus = [];
  if (selected.length) {
    const children = [...selected];
    if (selected.length > 1) children.push('-', {
      label: `Open all ${selected.length} hosts`,
      action: async () => { for (const item of selected) await item.action(); },
    });
    menus.push({ label: 'Project hosts', children });
  }
  if (!remote && hosts.length) menus.push({ label: 'All SSH hosts', children: hosts.map(hostItem) });
  return menus;
}

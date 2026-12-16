import { views, escapeHtml as e, number as n, formatNumber as f, bytes, nameOf, idOf, stateOf, shim, parseRoute } from './model.js';
const $ = selector => document.querySelector(selector);
const paths = {
  dashboard: '<path d="M3 13a9 9 0 1 1 18 0v6H3zM12 13l4-5"/><circle cx="12" cy="13" r="1"/>',
  settings: '<path d="M4 7h16M4 17h16"/><circle cx="9" cy="7" r="3"/><circle cx="15" cy="17" r="3"/>',
  applications: '<rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/>',
  sessions: '<rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 8h8M8 12h8M8 16h5"/>',
  volumes: '<ellipse cx="12" cy="5" rx="8" ry="3"/><path d="M4 5v14c0 1.7 3.6 3 8 3s8-1.3 8-3V5M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3"/>',
  nodes: '<rect x="3" y="3" width="18" height="7" rx="2"/><rect x="3" y="14" width="18" height="7" rx="2"/><path d="M7 6.5h.01M7 17.5h.01M12 6.5h5M12 17.5h5"/>',
  executors: '<rect x="6" y="6" width="12" height="12" rx="2"/><path d="M9 2v4M15 2v4M9 18v4M15 18v4M2 9h4M2 15h4M18 9h4M18 15h4"/><path d="m10 10 4 2-4 2z"/>',
};
const icon = kind => `<svg viewBox="0 0 24 24" aria-hidden="true">${paths[kind] || paths.applications}</svg>`;
const state = { view: parseRoute(location.hash), connections: null, connectionId: null, connection: null, join: null, downloading: false, downloadStatus: '', pages: {}, filter: '', page: 0, auto: true, loading: false, errors: {}, lastUpdate: null, drawer: null, action: null };
let catalogController, pollController, actionController, downloadController, revision = 0;
const sessionRequests = {};
function cancelSessionRequests() {
  Object.values(sessionRequests).forEach(controller => controller.abort());
}
const pageSize = 12;
const apiBase = () => `/api/connections/${encodeURIComponent(state.connectionId)}`;
const pageCache = new Map();
function resourceUrl() {
  if (state.view === 'dashboard') return `${apiBase()}/nodes/snapshot`;
  return `${apiBase()}/${state.view}?${new URLSearchParams({ page: state.page + 1, pageSize, state: state.filter })}`;
}
async function dashboardInventory(url, signal) {
  const data = await json(url, signal);
  const names = new Set();
  if (!Array.isArray(data.items) || data.items.length !== data.total || data.hasNext) {
    throw new Error('Node inventory is incomplete. Refresh to retry.');
  }
  for (const node of data.items) {
    const name = node.metadata?.name;
    if (!name || names.has(name)) throw new Error('Node inventory is incomplete. Refresh to retry.');
    names.add(name);
  }
  return data;
}
async function loadConnections() {
  if (catalogController) return;
  const controller = new AbortController();
  catalogController = controller;
  state.loading = true; render();
  let connections;
  try {
    const data = await json('/api/connections', AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]));
    if (!Array.isArray(data.items) || data.items.some(item => !item || typeof item.id !== 'string' || !item.id)
      || new Set(data.items.map(item => item.id)).size !== data.items.length) throw new Error('Invalid Flame connection configuration.');
    if (!data.items.length) throw new Error('No Flame connections are configured.');
    connections = data.items;
    delete state.errors.connections;
  } catch (error) {
    state.errors.connections = error.name === 'TimeoutError' ? 'Loading Flame connections timed out. Refresh to retry.' : error.message;
  } finally {
    catalogController = null;
    state.loading = false;
  }
  if (connections) {
    state.connections = connections;
    selectConnection(connections[0].id);
  } else render();
}
function selectConnection(id) {
  if (id === state.connectionId || !state.connections?.some(connection => connection.id === id)) return;
  revision++; pollController?.abort(); cancelSessionRequests(); actionController?.abort(); downloadController?.abort();
  pageCache.clear();
  Object.assign(state, {connectionId: id, connection: null, join: null, downloading: false, downloadStatus: '', pages: {}, filter: '', page: 0, loading: false, errors: {}, lastUpdate: null, drawer: null, action: null});
  $('#details').close(); $('#detail-content').replaceChildren();
  $('#content').replaceChildren();
  render(); refresh();
}
function restorePage() {
  const cached = pageCache.get(resourceUrl());
  if (cached && Date.now() - cached.receivedAt.getTime() < 300000) {
    state.pages[state.view] = cached.data; state.lastUpdate = cached.receivedAt;
  } else delete state.pages[state.view];
}
const badge = label => {
  const tone = ['Ready', 'Enabled', 'Succeeded', 'Applied'].includes(label) ? 'green' : ['Open', 'Running', 'Bound'].includes(label) ? 'blue' : ['Pending', 'Binding', 'Suspending', 'Releasing', 'Deferred', 'Reconciling', 'Stale', 'Provisioning'].includes(label) ? 'orange' : ['Failed', 'Not ready'].includes(label) ? 'red' : '';
  return `<span class="badge ${tone}">${e(label)}</span>`;
};
const readiness = label => `<span class="readiness" title="${e(label)}" role="img" aria-label="${e(label)}"><span class="ready-circle ${label === 'Ready' ? 'good' : 'bad'}" aria-hidden="true"></span><span>${e(label)}</span></span>`;
const date = (value, seconds = false) => {
  if (!value) return '—';
  const parsed = new Date(Number.isFinite(Number(value)) ? Number(value) : value);
  return Number.isNaN(parsed.getTime()) ? '—' : parsed.toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', ...(seconds ? {second: '2-digit'} : {}) });
};
function taskDuration(status) {
  const created = Number(status?.creation_time);
  const completed = Number(status?.completion_time);
  if (!Number.isSafeInteger(created) || !Number.isSafeInteger(completed) || created <= 0 || completed < created) return '-';
  const ms = completed - created;
  // Flame can store timestamps at whole-second precision.
  if (ms === 0) return created % 1000 === 0 ? '<1 s' : '<1 ms';
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60000) return `${f(ms / 1000)} s`;
  const minutes = Math.floor(ms / 60000);
  const seconds = Math.floor(ms / 1000) % 60;
  return minutes >= 60
    ? `${Math.floor(minutes / 60)} h ${minutes % 60} m`
    : `${minutes} m ${seconds} s`;
}
const workerRuntimes = row => row.spec?.shims?.map(value => ({host:'Host',cri:'CRI'}[value] || value)).join(', ') || '—';
const knownCapacity = value => (typeof value === 'number' || typeof value === 'string' && value.trim() !== '') && Number.isFinite(Number(value)) && Number(value) >= 0;
const formatCapacity = (key, value) => knownCapacity(value) ? (key === 'memory' ? bytes(value) : f(value)) : '-';
function nodeCapacity(row) {
  const boxes = [['gpu', 'GPU'], ['cpu', 'CPU'], ['memory', 'MEM']].map(([key, label]) =>
    `<span class="capacity-box"><span>${label}</span><strong>${e(formatCapacity(key, row.status?.capacity?.[key]))}</strong></span>`
  ).join('');
  return `<span class="node-capacities">${boxes}</span>`;
}
function reportedUsage(row) {
  const age = Date.now() - Date.parse(row.status?.lastHeartbeatTime);
  if (!Number.isFinite(age) || age < 0 || age > 120000) return {};
  const usage = row.status?.usage;
  const validNumber = value => typeof value === 'number' && Number.isFinite(value) && value >= 0;
  const pair = value => value && Number.isSafeInteger(value.usedBytes) && value.usedBytes >= 0 && Number.isSafeInteger(value.totalBytes) && value.totalBytes >= 0 && value.usedBytes <= value.totalBytes ? value : undefined;
  const addresses = new Set();
  const gpuDevices = Array.isArray(usage?.gpuDevices) ? usage.gpuDevices.filter(device => {
    const address = device?.pciAddress;
    if (typeof address !== 'string' || !/^(?:[0-9a-f]{4}|[0-9a-f]{8}):[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/i.test(address)
      || !validNumber(device.utilizationPercent) || device.utilizationPercent > 100 || addresses.has(address.toLowerCase())) return false;
    addresses.add(address.toLowerCase()); return true;
  }) : [];
  return {cpuPercent: validNumber(usage?.cpuPercent) && usage.cpuPercent <= 100 ? usage.cpuPercent : undefined,
    memory: pair(usage?.memory), gpuDevices};
}
const usagePercent = value => value === undefined ? '-' : `${f(Number(value.toFixed(1)))}%`;
const usageBytes = value => value ? `${bytes(value.usedBytes)} / ${bytes(value.totalBytes)}` : '-';
const gpuUsageText = devices => devices?.length ? devices.map(device => `${device.pciAddress} · ${usagePercent(device.utilizationPercent)}`).join('; ') : '-';
function average(values) {
  return values.length ? values.reduce((sum, value) => sum + value, 0) / values.length : undefined;
}

function resourceUsageSummary(nodes) {
  const readings = nodes.map(reportedUsage);
  const cpu = readings.map(usage => usage.cpuPercent).filter(value => value !== undefined);
  const memory = readings.map(usage => usage.memory).filter(Boolean);
  const memoryTotals = memory.reduce((totals, reading) => ({
    usedBytes: totals.usedBytes + reading.usedBytes,
    totalBytes: totals.totalBytes + reading.totalBytes,
  }), {usedBytes: 0, totalBytes: 0});
  const gpu = readings.flatMap(usage => usage.gpuDevices || []);
  const gpuNodes = readings.filter(usage => usage.gpuDevices?.length).length;
  const metrics = [
    ['GPU usage', usagePercent(average(gpu.map(device => device.utilizationPercent))),
      `${gpu.length} reporting ${gpu.length === 1 ? 'GPU' : 'GPUs'}`, gpuNodes],
    ['CPU usage', usagePercent(average(cpu)), 'Average across reporting nodes', cpu.length],
    ['Memory usage', usageBytes(memory.length ? memoryTotals : undefined), 'Used / total', memory.length],
  ];
  const cards = metrics.map(([label, value, description, count]) => `
    <section class="metric usage-metric" aria-label="${label}">
      <h3>${label}</h3>
      <div class="metric-value">${e(value)}</div>
      <p>${description} · Reporting ${count}/${nodes.length} nodes</p>
    </section>`).join('');
  return `<section class="dashboard-usage" aria-label="Current usage"><h2>Current usage</h2><div class="usage-grid">${cards}</div></section>`;
}
function capacityTotals(nodes) {
  const resources = [['gpu', 'Total GPU'], ['cpu', 'Total CPU'], ['memory', 'Total memory']];
  return resources.map(([key, label]) => {
    const readings = nodes.map(node => node.status?.capacity?.[key]).filter(knownCapacity);
    const sum = readings.reduce((total, value) => total + Number(value), 0);
    const value = formatCapacity(key, readings.length ? sum : undefined);
    return `<section class="metric dashboard-capacity" aria-label="${label}"><h2>${label}</h2><div class="metric-value">${e(value)}</div><p>Reporting ${readings.length}/${nodes.length} nodes</p></section>`;
  }).join('');
}
function dashboardContent(nodes) {
  const total = nodes.length, ready = nodes.filter(node => stateOf(node, 'nodes') === 'Ready').length;
  const other = total - ready, percentage = total ? ready * 100 / total : 0;
  return `<div class="dashboard-summary"><section class="metric" aria-label="Node"><h2>Node</h2><div class="readiness-body"><svg class="readiness-chart" viewBox="0 0 112 112" role="img" aria-label="Nodes: ${ready} ready, ${other} not ready, ${total} total"><circle class="donut-track ${total ? 'has-data' : ''}" cx="56" cy="56" r="43"/><circle class="donut-ready" cx="56" cy="56" r="43" pathLength="100" stroke-dasharray="${percentage} ${100 - percentage}" transform="rotate(-90 56 56)"/><text class="donut-total" x="56" y="54">${total}</text><text class="donut-label" x="56" y="73">nodes</text></svg><div class="readiness-legend"><div><span class="ready-circle good"></span>Ready<strong>${ready}</strong></div><div><span class="ready-circle bad"></span>Not ready<strong>${other}</strong></div></div></div></section>${capacityTotals(nodes)}</div>${resourceUsageSummary(nodes)}`;
}
const yesNo = value => value === true ? 'Yes' : value === false ? 'No' : '—';
const volumeCapacity = value => value == null ? '—' : bytes(value);
const volumeAccess = row => row.readOnly === true ? 'Read-only' : row.readOnly === false ? 'Read/write' : '—';
const serviceState = value => typeof value === 'string' && value ? value[0].toUpperCase() + value.slice(1) : value;
const empty = (title, description, kind = state.view) => `<div class="empty">${icon(kind)}<h3>${e(title)}</h3><p>${e(description)}</p></div>`;
function table(headers, rows) { return `<div class="table-wrap"><table><thead><tr>${headers.map(header => `<th scope="col">${e(header)}</th>`).join('')}</tr></thead><tbody>${rows.join('')}</tbody></table></div>`; }
function resourceLink(row, subtitle = '', kind = state.view) {
  return `<button class="row-link" data-row><span class="resource-icon">${icon(kind)}</span><span>${e(nameOf(row))}${subtitle ? `<span class="secondary">${e(subtitle)}</span>` : ''}</span></button>`;
}
function sessionProgress(status, detailed = false) {
  if (!status) return '<span class="dim">Progress unavailable</span>';
  const phases = [
    ['pending', 'Pending', status.pending], ['running', 'Running', status.running],
    ['succeeded', 'Succeeded', status.succeed], ['failed', 'Failed', status.failed],
    ['cancelled', 'Cancelled', status.cancelled],
  ].map(([key, label, value]) => ({key, label, count: Math.max(0, n(value))}));
  const total = phases.reduce((sum, phase) => sum + phase.count, 0);
  const complete = phases.filter(phase => ['succeeded','failed','cancelled'].includes(phase.key)).reduce((sum, phase) => sum + phase.count, 0);
  const percentage = total ? Math.round(complete / total * 100) : 0;
  const description = total ? phases.filter(phase => phase.key !== 'cancelled' || phase.count).map(phase => `${phase.label}: ${f(phase.count)}`).join(' · ') : 'No tasks';
  const segments = phases.filter(phase => phase.count).map(phase => `<span class="session-progress-segment ${phase.key}" style="width:${phase.count / total * 100}%" title="${phase.label}: ${f(phase.count)}" aria-hidden="true"></span>`).join('');
  const legend = detailed ? `<div class="session-progress-legend">${phases.filter(phase => phase.key !== 'cancelled' || phase.count).map(phase => `<span><i class="phase-dot ${phase.key}" aria-hidden="true"></i>${phase.label} <strong>${f(phase.count)}</strong></span>`).join('')}</div>` : '';
  return `<div class="session-progress${detailed ? ' detailed' : ''}"><div class="session-progress-track" role="progressbar" aria-label="Task completion" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${percentage}" aria-valuetext="${e(description)}" title="${e(description)}">${segments}</div><div class="session-progress-caption"><span>${total ? `${f(complete)} / ${f(total)} completed` : 'No tasks'}</span><span>${percentage}%</span></div>${legend}</div>`;
}

const sessionCommands = {suspend:'Suspend',close:'Close',resume:'Resume',delete:'Delete'};
function sessionActions(row) {
  const allowed = {0:['suspend','close'],1:['delete'],3:['resume']}[row.status?.state] || [];
  return `<div class="session-actions"><button class="button small subtle" data-row>View</button>${allowed.map(action => `<button class="button small" data-action="${action}" ${state.action ? 'disabled' : ''}>${sessionCommands[action]}</button>`).join('')}</div>`;
}
async function actOnSession(row, action, connectionId) {
  if (state.action || !connectionId || connectionId !== state.connectionId) return;
  const previousRevision = revision;
  const id = idOf(row);
  if (['close','delete'].includes(action) && !confirm(`${sessionCommands[action]} session “${id}”?${action === 'delete' ? ' Its task history will be removed.' : ' It will no longer accept tasks.'}`)) return;
  if (revision !== previousRevision || state.connectionId !== connectionId || state.action) return;
  revision++; pollController?.abort(); state.loading = false;
  const controller = new AbortController(); actionController = controller;
  // A filter or page change invalidates reads, but the POST still owns cleanup.
  const current = () => actionController === controller && !controller.signal.aborted;
  state.action = action; delete state.errors.action; renderData();
  try {
    const response = await fetch(`/api/connections/${encodeURIComponent(connectionId)}/sessions/${encodeURIComponent(id)}/actions/${action}`, {method:'POST',headers:{'Content-Type':'application/json'},body:'{}',signal:AbortSignal.any([controller.signal,AbortSignal.timeout(15000)])});
    const data = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(data.error || 'Unable to change session. Refresh and retry.');
    if (current()) {
      pageCache.clear();
      // Leave the disabled rows visible until the new session list arrives.
      delete state.pages.sessions;
    }
  } catch (error) {
    if (current()) state.errors.action = error.name === 'TimeoutError' ? 'Action timed out. Refresh before retrying.' : error.message;
  } finally {
    if (current()) {
      actionController = null; state.action = null;
      if (state.errors.action) renderData();
      refresh();
    }
  }
}

async function downloadClientConfig(connectionId) {
  if (state.downloading || state.view !== 'settings' || connectionId !== state.connectionId) return;
  const generation = revision, controller = new AbortController();
  downloadController = controller;
  state.downloading = true; state.downloadStatus = ''; renderData();
  const current = () => generation === revision && state.connectionId === connectionId && state.view === 'settings';
  try {
    const response = await fetch(`/api/connections/${encodeURIComponent(connectionId)}/flame.yaml`, {
      cache: 'no-store', headers: {Accept: 'application/yaml'}, signal: AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]),
    });
    if (!response.ok) throw new Error('Client configuration is unavailable. Refresh and try again.');
    const bundle = await response.blob();
    if (!current() || controller.signal.aborted) return;
    const url = URL.createObjectURL(bundle), link = document.createElement('a');
    link.href = url; link.download = 'flame.yaml'; link.hidden = true;
    document.body.append(link); link.click(); link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    state.downloadStatus = 'Download started.';
  } catch (error) {
    if (current() && !controller.signal.aborted) state.downloadStatus = error.name === 'TimeoutError'
      ? 'Download timed out. Try again.' : 'Unable to download flame.yaml. Refresh and try again.';
  } finally {
    if (current()) {state.downloading = false; renderData();}
  }
}

function renderNavigation() {
  $('#navigation').innerHTML = Object.entries(views).map(([key, view]) => `<a class="nav-item ${state.view === key ? 'active' : ''}" href="#/${key}" ${state.view === key ? 'aria-current="page"' : ''}>${icon(key)}${view.title}</a>`).join('');
  const nav = $('#navigation'), selected = nav.querySelector('[aria-current="page"]');
  if (selected && nav.scrollWidth > nav.clientWidth) {
    const box = selected.getBoundingClientRect(), frame = nav.getBoundingClientRect();
    if (box.right > frame.right) nav.scrollLeft += box.right - frame.right + 8;
    else if (box.left < frame.left) nav.scrollLeft -= frame.left - box.left + 8;
  }
}
function render() {
  renderNavigation();
  const view = views[state.view];
  const selected = state.connections?.find(connection => connection.id === state.connectionId);
  $('#connection-name').innerHTML = state.connections?.length
    ? state.connections.map(connection => `<option value="${e(connection.id)}">${e(connection.namespace || connection.displayName || connection.id)}</option>`).join('')
    : '<option>Loading Flames…</option>';
  if (state.connectionId) $('#connection-name').value = state.connectionId;
  $('#connection-name').disabled = !state.connections?.length;
  $('#connection-name').title = selected?.endpoint || '';
  $('#page-title').textContent = view.title;
  $('#page-description').textContent = view.description;
  $('#breadcrumb-detail').textContent = view.title;
  const settings = state.view === 'settings', dashboard = state.view === 'dashboard';
  $('.data-panel').classList.toggle('settings-panel', settings);
  $('.data-panel').setAttribute('aria-label', settings ? 'Cluster settings' : 'Resource data');
  $('#content').classList.toggle('settings-grid', settings);
  $('#section-title').textContent = settings ? 'Cluster connection' : dashboard ? 'Overview' : `All ${view.title.toLowerCase()}`;
  $('#row-count').hidden = settings || dashboard;
  $('.filters').hidden = !view.states.length;
  $('.table-footer').hidden = settings || dashboard;
  const filter = $('#status-filter');
  filter.innerHTML = '<option value="">All states</option>' + view.states.map(s => `<option>${e(s)}</option>`).join('');
  filter.value = state.filter;
  renderData();
}

function setText(selector, value) {
  const element = $(selector);
  if (element.textContent !== value) element.textContent = value;
}

function renderStatus() {
  setText('#auto-refresh', state.auto ? 'Auto-refresh on' : 'Auto-refresh off');
  $('#auto-refresh').setAttribute('aria-pressed', String(state.auto));
  $('#refresh').setAttribute('aria-disabled', String(state.loading));
  setText('#updated', state.lastUpdate ? `Updated ${state.lastUpdate.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' })}` : 'Connecting…');
  const errors = Object.entries(state.errors), data = state.pages[state.view];
  $('#notice').hidden = !errors.length;
  setText('#notice', errors.length ? `${errors.map(([key, value]) => `${key}: ${value}`).join(' · ')}${data ? ' Displaying the last successful data where available.' : ''}` : '');
  const dot = $('#connection-dot');
  dot.className = `live-dot ${errors.length ? 'bad' : state.lastUpdate ? 'good' : ''}`;
  dot.title = errors.length ? 'Some data is unavailable' : state.lastUpdate ? 'Connected' : 'Connecting';
}

// Patch the live content only. Keeping unchanged descendants mounted preserves
// keyboard focus, text selection, and scroll offsets in tables and settings.
function patchChildren(parent, incoming) {
  const children = [...incoming.childNodes];
  children.forEach((next, index) => {
    const current = parent.childNodes[index];
    if (!current) { parent.append(next); return; }
    if (current.isEqualNode(next)) return;
    if (current.nodeName !== next.nodeName || current.dataset?.action !== next.dataset?.action) {
      current.replaceWith(next);
      return;
    }
    if (next.nodeType === Node.TEXT_NODE) { current.data = next.data; return; }
    for (const name of current.getAttributeNames()) {
      if (!next.hasAttribute(name)) current.removeAttribute(name);
    }
    for (const {name, value} of next.attributes) {
      if (current.getAttribute(name) !== value) current.setAttribute(name, value);
    }
    patchChildren(current, next);
  });
  while (parent.childNodes.length > children.length) parent.lastChild.remove();
}

function updateContent(html, rows) {
  const content = $('#content'), template = document.createElement('template');
  template.innerHTML = html;
  const next = template.content;
  if (rows) {
    const tbody = content.querySelector('tbody');
    const incoming = [...next.querySelector('tbody').rows];
    incoming.forEach((tr, index) => {
      const row = rows[index];
      tr.dataset.key = idOf(row) || row.id || nameOf(row);
    });
    // Match by resource identity before comparing cells. A new first row
    // must not repurpose an existing session's focused action button.
    if (tbody) {
      const existing = new Map([...tbody.rows].map(tr => [tr.dataset.key, tr]));
      const keys = new Set(incoming.map(tr => tr.dataset.key));
      for (const [key, tr] of existing) if (!keys.has(key)) tr.remove();
      incoming.forEach((tr, index) => {
        const current = existing.get(tr.dataset.key), before = tbody.rows[index] || null;
        if (!current) tbody.insertBefore(tr.cloneNode(true), before);
        else if (current !== before) {
          if (tbody.moveBefore) tbody.moveBefore(current, before);
          else tbody.insertBefore(current, before);
        }
      });
    }
  }
  patchChildren(content, next);
}

function renderData() {
  renderStatus();
  const data = state.pages[state.view], errors = Object.keys(state.errors);
  if (!state.connectionId) {
    updateContent(empty(state.errors.connections ? 'Unable to load Flame connections' : 'Loading Flames', state.errors.connections || 'Reading configured Flame connections…'));
    $('#previous').disabled = true; $('#next').disabled = true;
    return;
  }
  if (state.view === 'settings') {
    const selected = state.connections.find(connection => connection.id === state.connectionId);
    const configuration = state.connection?.configuration || window.FLAME_CLUSTER_CONFIGS?.[state.connectionId];
    let cards = state.connection
      ? `<section class="settings-card" aria-label="Cluster configuration"><h3>Cluster configuration</h3><p class="mono">flame-cluster.yaml</p><pre><code id="cluster-config">${e(configuration ? JSON.stringify(configuration, null, 2) : 'Cluster configuration is unavailable.')}</code></pre></section>`
      : empty(errors.length ? 'Unable to load settings' : 'Connecting to Flame', errors.length ? 'Refresh to retry.' : 'Connection settings will appear here shortly.');
    const clientConfigAvailable = state.connection?.clientConfigAvailable ?? selected?.clientConfigAvailable;
    cards += `<section class="settings-card" aria-label="Client configuration"><h3>Client configuration</h3><p>${clientConfigAvailable
      ? `Download the Flame client configuration for ${e(selected?.namespace || selected?.displayName || state.connectionId)}.`
      : 'Client configuration is unavailable for this Flame.'}</p><button class="button" id="download-config" ${!clientConfigAvailable || state.downloading ? 'disabled' : ''}>${state.downloading ? 'Downloading…' : 'Download flame.yaml'}</button><p id="download-status" role="status">${e(state.downloadStatus)}</p></section>`;
    const downloadConnectionId = state.connectionId;
    const join = state.join && Date.parse(state.join.expiresAt) > Date.now() ? state.join : null;
    cards += `<section class="settings-card" aria-label="Join a node"><h3>Join a node</h3><p>Run this command on the worker host. Keep the short-lived token private. The installer verifies the enrollment service automatically.</p>${join
      ? `<pre><code id="join-command">${e(join.command)}</code></pre><p>Expires ${e(new Date(join.expiresAt).toLocaleString())}. Refresh to get the latest command.</p><button class="button" id="copy-join">Copy join command</button><span id="copy-status" role="status"></span>`
      : `<p>${e(state.errors.join || (state.loading ? 'Loading join command…' : 'Join command unavailable. Refresh to retry.'))}</p>`}</section>`;
    updateContent(cards);
    $('#download-config').onclick = () => downloadClientConfig(downloadConnectionId);
    const copy = $('#copy-join');
    if (copy) copy.onclick = async () => {
      if (state.join !== join || state.view !== 'settings') return;
      const status = $('#copy-status');
      if (Date.parse(join.expiresAt) <= Date.now()) { status.textContent = 'Command expired. Refresh to get a new command.'; return; }
      try { await navigator.clipboard.writeText(join.command); status.textContent = 'Copied'; }
      catch { status.textContent = 'Select and copy the command above.'; }
    };
    return;
  }
  if (state.view === 'dashboard') {
    updateContent(data ? dashboardContent(data.items) : empty(errors.length ? 'Unable to load dashboard' : 'Loading dashboard', errors.length ? 'Refresh to retry. No partial node totals are shown.' : 'Reading reported node inventory…'));
    return;
  }
  const rows = data?.items || [], total = data?.total ?? rows.length;
  setText('#row-count', data ? f(total) : '—');
  $('#previous').disabled = state.page === 0 || !data;
  $('#next').disabled = !data?.hasNext;
  setText('#page-number', `Page ${state.page + 1} of ${Math.max(1, Math.ceil(total / pageSize))}`);
  setText('#table-caption', rows.length ? `Showing ${state.page * pageSize + 1}–${Math.min(state.page * pageSize + rows.length, total)} of ${f(total)} ${state.view}` : `0 ${state.view}`);
  if (!data) {
    updateContent(empty(errors.length ? 'Unable to load data' : 'Connecting to Flame', errors.length ? 'Refresh to retry.' : 'Live data will appear here shortly.')); return;
  }
  if (!rows.length) {
    updateContent(empty(state.filter ? 'No matching resources' : `No ${state.view} yet`, state.filter ? 'Try a different state filter.' : state.view === 'nodes' ? 'Nodes appear here when they enroll. Open Settings for the node join command.' : 'Resources will appear here when they are registered with Flame.')); return;
  }
  let html;
  if (state.view === 'applications') {
    html = table(['Application name', 'Status', 'Runtime', 'Created', 'Command', ''], rows.map(row => `<tr><td>${resourceLink(row, row.spec?.description)}</td><td>${badge(stateOf(row, 'applications'))}</td><td><span class="tag">${shim(row.spec?.shim)}</span></td><td>${date(row.status?.creation_time)}</td><td class="command mono" title="${e(row.spec?.command)}">${e(row.spec?.command)}</td><td class="chevron">›</td></tr>`));
  } else if (state.view === 'sessions') {
    html = table(['Session', 'State', 'Application', 'Task progress', 'Created', 'Actions'], rows.map(row => `<tr><td>${resourceLink(row)}</td><td>${badge(stateOf(row, 'sessions'))}</td><td>${e(row.spec?.application)}</td><td>${sessionProgress(row.status)}</td><td>${date(row.status?.creation_time)}</td><td>${sessionActions(row)}</td></tr>`));
  } else if (state.view === 'volumes') {
    html = table(['Volume', 'State', 'Driver', 'Capacity', 'Access'], rows.map(row => `<tr><td>${resourceLink(row)}</td><td>${badge(stateOf(row, 'volumes'))}</td><td>${e(row.driver)}</td><td>${volumeCapacity(row.capacity)}</td><td>${volumeAccess(row)}</td></tr>`));
  } else if (state.view === 'nodes') {
    html = table(['Node', 'Status', 'Capacity', 'Address', 'Runtime', 'Executor limit', 'Heartbeat'], rows.map(row =>
      `<tr><td>${resourceLink(row, row.status?.hostname !== nameOf(row) ? row.status?.hostname : undefined)}</td><td>${readiness(stateOf(row, 'nodes'))}</td><td>${nodeCapacity(row)}</td><td>${e(row.spec?.address)}</td><td>${e(workerRuntimes(row))}</td><td>${e(row.spec?.maxExecutors)}</td><td>${date(row.status?.lastHeartbeatTime)}</td></tr>`
    ));
  } else {
    html = table(['Executor', 'State', 'Node', 'Application', 'Session', 'CPU', 'Memory', ''], rows.map(row => `<tr><td>${resourceLink(row, '', 'executors')}</td><td>${badge(stateOf(row, 'executors'))}</td><td>${e(row.spec?.node)}</td><td>${e(row.spec?.application)}</td><td class="mono">${e(row.status?.session_id)}</td><td>${f(row.spec?.resreq?.cpu)}</td><td>${bytes(row.spec?.resreq?.memory)}</td><td class="chevron">›</td></tr>`));
  }
  updateContent(html, rows);
}

// Retained buttons must use the latest response, even after a reorder.
$('#content').addEventListener('click', event => {
  const button = event.target.closest('button[data-action], button[data-row]');
  if (!button) return;
  const row = state.pages[state.view]?.items[button.closest('tr').sectionRowIndex];
  if (!row) return;
  if (button.dataset.action) actOnSession(row, button.dataset.action, state.connectionId);
  else openDetails(row);
});

async function json(url, signal) {
  const response = await fetch(url, { signal, headers: { Accept: 'application/json' } });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error || `Request failed (${response.status})`);
  return data;
}
async function refresh() {
  if (state.loading || state.action) return;
  if (!state.connectionId) { await loadConnections(); return; }
  const generation = revision, controller = new AbortController();
  pollController = controller;
  const timer = setTimeout(() => controller.abort(), 22000);
  state.loading = true; renderStatus();
  async function load(key, url, apply, read = json) {
    try {
      const data = await read(url, controller.signal);
      if (generation !== revision) return;
      apply(data); delete state.errors[key];
      if (key !== 'connection' && key !== 'join') {
        const receivedAt = new Date(); state.lastUpdate = receivedAt;
        pageCache.delete(url); pageCache.set(url, { data, receivedAt });
        if (pageCache.size > 24) pageCache.delete(pageCache.keys().next().value);
      }
    } catch (error) {
      if (generation !== revision) return;
      if (key === 'join') state.join = null;
      state.errors[key] = error.name === 'AbortError' ? 'Request timed out' : error.message;
    }
    if (key === 'connection' && state.view !== 'settings') renderStatus();
    else renderData();
  }
  const view = state.view;
  await Promise.allSettled([
    load('connection', `${apiBase()}/connection`, data => { state.connection = data; }),
    ...(view === 'settings' ? [load('join', `${apiBase()}/join`, data => { state.join = data; })] : [load(view, resourceUrl(), data => { state.pages[view] = data; }, view === 'dashboard' ? dashboardInventory : json)]),
  ]);
  clearTimeout(timer);
  if (generation !== revision) return;
  state.loading = false;
  const data = state.pages[state.view];
  if (data && state.page && state.page * pageSize >= data.total) {
    state.page = Math.max(0, Math.ceil(data.total / pageSize) - 1); delete state.pages[state.view]; refresh(); return;
  }
  if (state.view === 'settings') renderData();
  else renderStatus();
}
function queryChanged() {
  revision++; pollController?.abort(); state.loading = false;
  restorePage(); renderData(); refresh();
}
const properties = rows => `<dl class="properties">${rows.map(([label, value]) => `<dt>${e(label)}</dt><dd>${e(value)}</dd>`).join('')}</dl>`;
function openDetails(row) {
  cancelSessionRequests();
  state.drawer = row;
  $('#detail-title').textContent = nameOf(row);
  $('#detail-kind').textContent = state.view.slice(0, -1).toUpperCase();
  const status = state.view === 'nodes' ? readiness(stateOf(row, state.view)) : badge(stateOf(row, state.view));
  let detail = status;
  if (state.view === 'applications') {
    detail += properties([['Runtime', shim(row.spec?.shim)], ['Description', row.spec?.description], ['Created', date(row.status?.creation_time)], ['Image', row.spec?.image], ['Package URL', row.spec?.url], ['Working directory', row.spec?.working_directory], ['Maximum instances', row.spec?.max_instances ?? 'Unlimited'], ['Labels', row.spec?.labels?.join(', ') || '—']]);
    detail += '<div class="drawer-section"><h3>Command</h3></div><pre>' + e([row.spec?.command, ...(row.spec?.arguments || [])].filter(Boolean).join(' ')) + '</pre>';
    if (row.spec?.schema) detail += '<div class="drawer-section"><h3>Schema</h3></div><pre>' + e(JSON.stringify(row.spec.schema, null, 2)) + '</pre>';
  } else if (state.view === 'nodes') {
    detail += properties([['Cluster', row.metadata?.namespace], ['Address', row.spec?.address], ['Hostname', row.status?.hostname], ['Runtimes', workerRuntimes(row)], ['Executor limit', row.spec?.maxExecutors], ['Python version', row.spec?.pythonVersion], ['Manage object cache', yesNo(row.spec?.manageObjectCache)], ['Registered with Flame', yesNo(row.status?.registered)], ['Cache ready', yesNo(row.status?.cacheReady)], ['Heartbeat', date(row.status?.lastHeartbeatTime)], ['Installed version', row.status?.installedVersion], ['Config hash', row.status?.configHash]]);
    const capacity = row.status?.capacity;
    detail += '<section aria-label="Capacity"><h3>Capacity</h3>' + properties([
      ['Total GPU', formatCapacity('gpu', capacity?.gpu)],
      ['Total CPU', formatCapacity('cpu', capacity?.cpu)],
      ['Total memory', formatCapacity('memory', capacity?.memory)],
    ]) + '</section>';
    const usage = reportedUsage(row);
    detail += '<section aria-label="Node resource usage"><h3>Resource usage</h3>' + properties([
      ['GPU usage', gpuUsageText(usage.gpuDevices)],
      ['CPU usage', usagePercent(usage.cpuPercent)],
      ['Memory usage', usageBytes(usage.memory)],
    ]) + '</section>';
    detail += '<div class="drawer-section"><h3>Services</h3></div>' + table(['Service', 'State', 'Report'], [['Executor manager', row.status?.fem], ['Object cache', row.status?.objectCache]].map(([label, report]) => `<tr><td>${label}</td><td>${e(serviceState(report?.activeState))}</td><td>${e([report?.subState, report?.message].filter(Boolean).join(' · ') || undefined)}</td></tr>`));
    const devices = row.status?.pciDevices;
    detail += '<div class="drawer-section"><h3>PCI devices</h3></div>';
    if (Array.isArray(devices) && devices.length) {
      const fields = ['address', 'vendor_id', 'device_id', 'class_id', 'driver', 'numa_node'];
      detail += table(['Address', 'Vendor ID', 'Device ID', 'Class ID', 'Driver', 'NUMA node'], devices.map(device =>
        `<tr>${fields.map(field => {
          const value = device?.[field];
          return `<td>${e(value == null || value === '' ? '-' : value)}</td>`;
        }).join('')}</tr>`
      ));
    } else {
      detail += `<p class="detail-note">${Array.isArray(devices) ? 'No PCI devices reported.' : '-'}</p>`;
    }
    if (row.status?.conditions?.length) detail += '<div class="drawer-section"><h3>Conditions</h3></div>' + table(['Condition', 'Status', 'Reason', 'Message'], row.status.conditions.map(condition => `<tr><td>${e(condition.type)}</td><td>${e(condition.status)}</td><td>${e(condition.reason)}</td><td>${e(condition.message)}</td></tr>`));
    if (!row.status || !Object.keys(row.status).length) detail += '<p class="detail-note">Worker status has not been reported yet.</p>';
  } else if (state.view === 'executors') {
    detail += properties([['Node', row.spec?.node], ['Application', row.spec?.application], ['Session', row.status?.session_id], ['Runtime', shim(row.spec?.shim)], ['CPU request', n(row.spec?.resreq?.cpu)], ['Memory request', bytes(row.spec?.resreq?.memory)], ['GPU request', n(row.spec?.resreq?.gpu)]]);
  } else if (state.view === 'volumes') {
    detail += properties([['ID', row.id], ['Driver', row.driver], ['Driver name', row.driverName], ['Capacity', volumeCapacity(row.capacity)], ['Requested capacity', volumeCapacity(row.requestedCapacity)], ['Access', volumeAccess(row)]]);
  } else {
    detail = `<p id="session-note" role="status" hidden></p><div id="session-summary"></div><div class="drawer-section"><h3>Tasks</h3><button class="button small" id="refresh-session">Refresh details</button></div><p id="tasks-note" role="status" hidden></p><div id="tasks"></div><section aria-label="Session events"><div class="drawer-section"><h3>Events</h3></div><div id="events"></div></section>`;
  }
  $('#detail-content').innerHTML = detail;
  if (!$('#details').open) $('#details').showModal();
  if (state.view === 'sessions') {
    const refreshDetails = () => {
      loadSessionInfo(row);
      loadSessionTasks(row);
    };
    $('#refresh-session').addEventListener('click', refreshDetails);
    refreshDetails();
  }
}

function sessionSummary(row) {
  const spec = row.spec;
  const resources = spec?.resreq;
  let detail = badge(stateOf(row, 'sessions')) + properties([['Application', spec?.application], ['Created', date(row.status?.creation_time)], ['Completed', date(row.status?.completion_time)]]);
  detail += '<section aria-label="Scheduling"><div class="drawer-section"><h3>Scheduling</h3></div>' + properties([
    ['Priority', spec ? n(spec.priority) : '-'],
    ['Minimum instances', spec ? n(spec.min_instances) : '-'],
    ['Maximum instances', spec ? spec.max_instances ?? 'Unlimited' : '-'],
    ['Batch size', spec ? n(spec.batch_size) || 1 : '-'],
    ...(resources ? [
      ['GPU request', n(resources.gpu)],
      ['CPU request', n(resources.cpu)],
      ['Memory request', bytes(resources.memory)],
    ] : [['Resource request', spec ? 'Cluster default' : '-']]),
  ]) + '</section>';
  return detail + sessionProgress(row.status, true);
}

async function loadSessionPart(row, part, suffix, render) {
  sessionRequests[part]?.abort();
  const controller = new AbortController();
  sessionRequests[part] = controller;
  const current = () => !controller.signal.aborted && state.drawer === row;
  const note = $(`#${part}-note`);
  note.hidden = false;
  note.textContent = 'Loading…';
  try {
    const data = await json(`${apiBase()}/sessions/${encodeURIComponent(idOf(row))}${suffix}`,
      AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]));
    if (!current()) return;
    render(data);
    note.hidden = true;
  } catch {
    if (current()) note.textContent = `Unable to load ${part}.`;
  }
}

function loadSessionInfo(row) {
  return loadSessionPart(row, 'session', '', session => {
    const events = (session.status?.events || []).sort((a, b) => n(b.creation_time) - n(a.creation_time));
    $('#session-summary').innerHTML = sessionSummary(session);
    $('#events').innerHTML = events.length ? table(['Time', 'Code', 'Message'], events.map(event =>
      `<tr><td>${date(event.creation_time, true)}</td><td>${e(event.code ?? '-')}</td><td>${e(event.message || '-')}</td></tr>`
    )) : '<p class="detail-note">No events yet.</p>';
  });
}

function loadSessionTasks(row, page = 1) {
  return loadSessionPart(row, 'tasks', `/tasks?page=${page}&pageSize=${pageSize}`,
    data => renderTaskPage(row, data));
}

function renderTaskPage(row, data) {
  const {page, items: tasks} = data;
  const target = $('#tasks');
  target.innerHTML = tasks.length ? table(['Task', 'State', 'Created', 'Completed', 'Duration'], tasks.map(task => `
    <tr>
      <td class="mono">${e(idOf(task))}</td>
      <td>${badge(stateOf(task, 'tasks'))}</td>
      <td>${date(task.status?.creation_time)}</td>
      <td>${date(task.status?.completion_time)}</td>
      <td title="Elapsed time from task creation to completion">${e(taskDuration(task.status))}</td>
    </tr>`)) : empty(page === 1 ? 'No tasks yet' : 'No tasks on this page', page === 1 ? 'Tasks submitted to this session will appear here.' : 'Use Previous tasks to return to an earlier page.', 'sessions');
  target.insertAdjacentHTML('beforeend', `<div class="pagination task-pagination"><button class="button small" id="tasks-previous" ${page === 1 ? 'disabled' : ''}>← Previous tasks</button><span>Page ${page}</span><button class="button small" id="tasks-next" ${data.hasNext ? '' : 'disabled'}>Next tasks →</button></div>`);
  $('#tasks-previous').addEventListener('click', () => loadSessionTasks(row, page - 1));
  $('#tasks-next').addEventListener('click', () => loadSessionTasks(row, page + 1));
}
function route() {
  revision++; pollController?.abort(); cancelSessionRequests(); actionController?.abort(); downloadController?.abort();
  state.view = parseRoute(location.hash);
  if (location.hash !== `#/${state.view}`) history.replaceState(null, '', `${location.pathname}${location.search}#/${state.view}`);
  Object.assign(state, {loading: false, filter: '', page: 0, errors: {}, drawer: null, action: null, join: null, downloading: false, downloadStatus: ''});
  restorePage(); $('#details').close();
  document.title = `${views[state.view].title} · Flame Console`;
  render(); refresh();
}
$('#status-filter').addEventListener('change', event => { state.filter = event.target.value; state.page = 0; queryChanged(); });
$('#connection-name').addEventListener('change', event => selectConnection(event.target.value));
$('#refresh').addEventListener('click', refresh);
$('#auto-refresh').addEventListener('click', () => { state.auto = !state.auto; renderStatus(); });
$('#previous').addEventListener('click', () => { state.page--; queryChanged(); });
$('#next').addEventListener('click', () => { state.page++; queryChanged(); });
$('#close-details').addEventListener('click', () => $('#details').close());
$('#details').addEventListener('close', () => { state.drawer = null; cancelSessionRequests(); });
$('#details').addEventListener('click', event => { if (event.target === $('#details') && event.clientX < $('#details').getBoundingClientRect().left) $('#details').close(); });
window.addEventListener('hashchange', route);
window.addEventListener('resize', renderNavigation);
setInterval(() => { if (state.auto && !document.hidden) refresh(); }, 15000);
route();

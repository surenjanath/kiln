'use strict';

// ============ CORE STATE, 8 THEMES, TOASTS, DIALOGS, SYNTAX HIGHLIGHTING & STREAMING ============
const $ = (s) => document.querySelector(s);
const originUrl = location.origin;
const KILN_AUTH_TOKEN = document.querySelector('meta[name="kiln-token"]')?.getAttribute('content') || '';

// Attach Kiln's per-installation auth token automatically to same-origin /kiln/* and /mcp requests.
(function patchKilnFetch() {
  if (!KILN_AUTH_TOKEN) return;
  const origFetch = window.fetch.bind(window);
  window.fetch = (input, init) => {
    try {
      const urlStr = typeof input === 'string' ? input : (input instanceof URL ? input.href : input?.url || '');
      const u = new URL(urlStr, originUrl);
      if (u.origin === originUrl && (u.pathname.startsWith('/kiln/') || u.pathname === '/mcp' || u.pathname.startsWith('/mcp/'))) {
        const nextInit = { ...(init || {}) };
        const headers = new Headers(nextInit.headers || (input instanceof Request ? input.headers : undefined));
        if (!headers.has('X-Kiln-Token') && !headers.has('Authorization')) {
          headers.set('X-Kiln-Token', KILN_AUTH_TOKEN);
        }
        nextInit.headers = headers;
        return origFetch(input, nextInit);
      }
    } catch {}
    return origFetch(input, init);
  };
})();

const BUILTIN_TOOL_DEFS = {
  calculator: { type: 'function', function: { name: 'calculator', description: 'Evaluate an exact arithmetic math expression like (128 * 4096) / 1024', parameters: { type: 'object', properties: { expression: { type: 'string' } }, required: ['expression'] } } },
  datetime: { type: 'function', function: { name: 'datetime', description: 'Return the current UTC timestamp and local date/time.', parameters: { type: 'object', properties: {} } } },
  json_check: { type: 'function', function: { name: 'json_check', description: 'Validate and pretty-format a JSON string.', parameters: { type: 'object', properties: { input: { type: 'string' } }, required: ['input'] } } },
  web_fetch: { type: 'function', function: { name: 'web_fetch', description: 'Fetch readable text from an http:// or https:// URL or JSON API.', parameters: { type: 'object', properties: { url: { type: 'string' } }, required: ['url'] } } },
  web_search: { type: 'function', function: { name: 'web_search', description: 'Search the live web (DuckDuckGo) and return top titles, URLs, and snippets.', parameters: { type: 'object', properties: { query: { type: 'string' }, limit: { type: 'integer' } }, required: ['query'] } } },
  news_search: { type: 'function', function: { name: 'news_search', description: 'Fetch live breaking news headlines, publication dates, summaries, and direct article URLs (BBC, NPR, Google News, Hacker News).', parameters: { type: 'object', properties: { query: { type: 'string' }, limit: { type: 'integer' } } } } },
  kb_search: { type: 'function', function: { name: 'kb_search', description: 'Search local Kiln Knowledge Base collections using BM25 retrieval.', parameters: { type: 'object', properties: { query: { type: 'string' }, collection: { type: 'string' }, top_k: { type: 'integer' } }, required: ['query'] } } },
};
const GEM_EMOJIS = ['🔥', '⚡', '🔬', '✍️', '📊', '💡', '🎓', '🛡️', '🚀', '🧠', '🎨', '🛠️', '🌐', '📈', '🤖'];

let chats = JSON.parse(localStorage.getItem('kiln_studio_chats_v2') || '[]');
let activeChatId = chats[0]?.id || null;
let allModels = [];
let allAgents = [];
let allKbCollections = [];
let editingGem = null;
let previewMsgs = [];
let pendingAttachments = [];
let abortCtrl = null;
let tuningModel = null;
let chatScratchSandboxId = null;
let userDefaultModel = localStorage.getItem('kiln_default_model') || '';
let serverPowerState = { on_battery: false, battery_pct: null };

async function saveDefaultModel(modelName, preloadDefault = true) {
  if (!modelName) return;
  try {
    const r = await fetch(originUrl + '/kiln/config/server', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ default_model: modelName, preload_default: preloadDefault }),
    });
    if (!r.ok) throw new Error(await r.text());
    userDefaultModel = modelName;
    localStorage.setItem('kiln_default_model', modelName);
    localStorage.setItem('kiln_model', modelName);
    for (const selId of ['#model-select', '#swarm-orch-model', '#g-model', '#g-gen-model', '#pref-default-model']) {
      const sel = $(selId);
      if (sel && Array.from(sel.options).some(o => o.value === modelName)) sel.value = modelName;
    }
    if (typeof updateModelMeta === 'function') updateModelMeta();
    if (typeof updateSwarmHint === 'function') updateSwarmHint();
    if (typeof renderSwarmDiagram === 'function') renderSwarmDiagram();
    showToast(`★ Default model saved to kiln.toml: ${modelName}`, 'ok');
  } catch (e) {
    showToast('Failed to save default model: ' + e.message, 'err');
  }
}

let _chatSyncTimer = null;
function saveChats(changedChat = null) {
  const sliced = chats.slice(0, 60);
  const target = changedChat || chats.find(x => x.id === activeChatId) || null;
  localStorage.setItem('kiln_studio_chats_v2', JSON.stringify(sliced));
  // Debounced per-chat optimistic-concurrency sync (`PUT /kiln/chats/{id}`) so two open tabs
  // never overwrite each other's messages!
  clearTimeout(_chatSyncTimer);
  _chatSyncTimer = setTimeout(async () => {
    if (target && target.id) {
      const expected = typeof target.updated_at === 'number' ? target.updated_at : undefined;
      try {
        const r = await fetch(originUrl + '/kiln/chats/' + encodeURIComponent(target.id), {
          method: 'PUT',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ chat: target, expected_updated_at: expected }),
        });
        if (r.status === 409) {
          const conflict = await r.json().catch(() => null);
          if (conflict?.server_chat) {
            const idx = chats.findIndex(c => c.id === target.id);
            if (idx >= 0) {
              // Keep whichever copy has more messages, updating timestamp so user sees latest state.
              const sMsgs = conflict.server_chat.messages || [];
              const lMsgs = chats[idx].messages || [];
              if (sMsgs.length >= lMsgs.length) {
                chats[idx] = conflict.server_chat;
                localStorage.setItem('kiln_studio_chats_v2', JSON.stringify(chats.slice(0, 60)));
                if (typeof renderChatList === 'function') renderChatList();
                if (typeof renderMessages === 'function') renderMessages();
              } else {
                chats[idx].updated_at = conflict.server_updated_at || Date.now();
              }
            }
          }
          return;
        }
        if (r.ok) {
          const saved = await r.json().catch(() => null);
          if (saved?.updated_at) {
            target.updated_at = saved.updated_at;
            localStorage.setItem('kiln_studio_chats_v2', JSON.stringify(chats.slice(0, 60)));
          }
        }
      } catch {}
    } else {
      fetch(originUrl + '/kiln/chats', {
        method: 'PUT',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ chats: sliced }),
      }).catch(() => {});
    }
  }, 500);
}
async function syncChatsFromServer() {
  try {
    const r = await fetch(originUrl + '/kiln/chats');
    if (!r.ok) return;
    const d = await r.json();
    const remote = Array.isArray(d.chats) ? d.chats : [];
    if (!remote.length) {
      if (chats.length) saveChats();
      return;
    }
    const byId = new Map();
    for (const c of remote) byId.set(c.id, c);
    for (const c of chats) {
      const ex = byId.get(c.id);
      if (!ex || (c.messages?.length || 0) >= (ex.messages?.length || 0)) byId.set(c.id, c);
    }
    chats = Array.from(byId.values()).slice(0, 60);
    if (!chats.some(c => c.id === activeChatId)) activeChatId = chats[0]?.id || null;
    localStorage.setItem('kiln_studio_chats_v2', JSON.stringify(chats));
    if (typeof renderChatList === 'function') renderChatList();
    if (typeof renderMessages === 'function') renderMessages();
  } catch {}
}
function currentChat() {
  let c = chats.find(x => x.id === activeChatId);
  if (!c) {
    c = { id: 'c_' + Date.now(), title: 'New Chat', gemId: null, systemPrompt: '', pinned: false, messages: [] };
    chats.unshift(c); activeChatId = c.id; saveChats();
  }
  return c;
}
function activeGemForChat(chat) { return chat.gemId ? allAgents.find(a => a.id === chat.gemId) || null : null; }

// Non-intrusive Toast Notification Stack
function showToast(msg, kind = '') {
  const stack = $('#toast-stack');
  if (!stack) return;
  const el = document.createElement('div');
  el.className = 'toast' + (kind ? ' ' + kind : '');
  el.textContent = msg;
  stack.appendChild(el);
  setTimeout(() => {
    el.style.opacity = '0';
    el.style.transition = 'opacity .18s ease';
    setTimeout(() => el.remove(), 200);
  }, 2400);
}

// Modern Top-Layer Dialog Exit Animation + Light-Dismiss Fallback
let _supportsDisplayTransition;
function canTransitionDisplay() {
  if (_supportsDisplayTransition !== undefined) return _supportsDisplayTransition;
  if (!window.CSS?.supports?.('transition-behavior', 'allow-discrete') || !document.body) return false;
  const probe = document.createElement('div');
  probe.style.cssText = 'transition: display 1s allow-discrete !important; display: block;';
  document.body.appendChild(probe);
  getComputedStyle(probe).display;
  probe.style.display = 'none';
  _supportsDisplayTransition = getComputedStyle(probe).display === 'block';
  probe.remove();
  return _supportsDisplayTransition;
}
function supportsTopLayerExit() {
  return Boolean(window.CSS?.supports?.('overlay', 'auto') && canTransitionDisplay());
}
async function closeTopLayer(dlg) {
  if (!dlg || !dlg.open) return;
  if (!supportsTopLayerExit()) {
    dlg.setAttribute('data-closing', '');
    const anims = dlg.getAnimations ? dlg.getAnimations({ subtree: true }) : [];
    if (anims.length > 0) {
      await Promise.race([
        Promise.allSettled(anims.map(a => a.finished)),
        new Promise(r => setTimeout(r, 320)),
      ]);
    }
    if (!dlg.hasAttribute('data-closing')) return;
    dlg.removeAttribute('data-closing');
  }
  dlg.close();
}

(function initDialogEnhancements() {
  document.querySelectorAll('dialog').forEach(dlg => {
    dlg.addEventListener('cancel', (ev) => {
      ev.preventDefault();
      closeTopLayer(dlg);
    });
    // Fallback for browsers without declarative <dialog closedby="any">
    if (!('closedBy' in HTMLDialogElement.prototype)) {
      dlg.addEventListener('click', (ev) => {
        if (ev.target !== dlg) return;
        const rect = dlg.getBoundingClientRect();
        const inside = rect.top <= ev.clientY && ev.clientY <= rect.top + rect.height
          && rect.left <= ev.clientX && ev.clientX <= rect.left + rect.width;
        if (!inside) closeTopLayer(dlg);
      });
    }
  });
})();

// Tab switcher
function switchTab(name) {
  document.querySelectorAll('.tab').forEach(b => b.setAttribute('aria-selected', String(b.dataset.tab === name)));
  document.querySelectorAll('.view').forEach(v => v.classList.remove('active'));
  const el = $('#view-' + name);
  if (el) el.classList.add('active');
  if (name === 'dash') { refreshDashboard(); refreshDoctor(); if (typeof refreshHfPulls === 'function') refreshHfPulls(); }
  if (name === 'gems') { renderGemsGallery(); if (typeof renderGemKbCheckboxes === 'function') renderGemKbCheckboxes(); }
  if (name === 'kb') { if (typeof loadKbCollections === 'function') loadKbCollections(); }
  if (name === 'swarm') { renderSwarmDiagram(); if (typeof refreshSandboxHistory === 'function') refreshSandboxHistory(); }
  if (name === 'about') refreshAbout();
}
document.querySelectorAll('.tab').forEach(b => b.onclick = () => switchTab(b.dataset.tab));
$('#hdr-ver').onclick = () => switchTab('about');

// 8 Curated Color Themes & Studio Preferences
const THEMES = [
  { id: 'fire', name: 'Obsidian Fire', desc: 'Warm dark & ember', sw: 'linear-gradient(135deg,#ffd166,#ff6b2b,#1c1714)', scheme: 'dark' },
  { id: 'indigo', name: 'Midnight Indigo', desc: 'Deep navy & violet', sw: 'linear-gradient(135deg,#a78bfa,#6366f1,#090b14)', scheme: 'dark' },
  { id: 'slate', name: 'Tokyo Slate', desc: 'Deep slate & electric cyan', sw: 'linear-gradient(135deg,#67e8f9,#06b6d4,#080d14)', scheme: 'dark' },
  { id: 'rose', name: 'Rose Quartz', desc: 'Velvet plum & crimson', sw: 'linear-gradient(135deg,#fda4af,#f43f5e,#12090e)', scheme: 'dark' },
  { id: 'emerald', name: 'Emerald Terminal', desc: 'Carbon & matrix green', sw: 'linear-gradient(135deg,#6ee7b7,#10b981,#060d0a)', scheme: 'dark' },
  { id: 'amber', name: 'Solar Amber', desc: 'Espresso & gold honey', sw: 'linear-gradient(135deg,#fde68a,#f59e0b,#100c07)', scheme: 'dark' },
  { id: 'nord', name: 'Nord Frost', desc: 'Arctic slate & ice', sw: 'linear-gradient(135deg,#88c0d0,#5e81ac,#12161f)', scheme: 'dark' },
  { id: 'light', name: 'Daylight Paper', desc: 'Crisp warm light mode', sw: 'linear-gradient(135deg,#ea580c,#f6f3ee,#ffffff)', scheme: 'light' },
];
let activeTheme = localStorage.getItem('kiln_theme') || 'fire';
let chatFontSize = localStorage.getItem('kiln_chat_fs') || '14px';
let defaultSwarmMax = Math.min(4, Math.max(1, parseInt(localStorage.getItem('kiln_swarm_max') || '4', 10) || 4));

function applyTheme(id) {
  const t = THEMES.find(x => x.id === id) || THEMES[0];
  activeTheme = t.id;
  if (t.id === 'fire') document.documentElement.removeAttribute('data-theme');
  else document.documentElement.setAttribute('data-theme', t.id);
  const meta = document.querySelector('meta[name="color-scheme"]');
  if (meta) meta.setAttribute('content', t.scheme === 'light' ? 'light dark' : 'dark light');
  localStorage.setItem('kiln_theme', t.id);
  renderThemeGrid();
}
function applyPreferences() {
  document.documentElement.style.setProperty('--chat-fs', chatFontSize);
  if ($('#pref-fontsize')) $('#pref-fontsize').value = chatFontSize;
  if ($('#pref-swarm-max')) $('#pref-swarm-max').value = String(defaultSwarmMax);
  if ($('#swarm-max-workers')) $('#swarm-max-workers').value = String(defaultSwarmMax);
}
function renderThemeGrid() {
  const grid = $('#theme-grid'); if (!grid) return;
  grid.replaceChildren();
  for (const t of THEMES) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'theme-card' + (t.id === activeTheme ? ' active' : '');
    const sw = document.createElement('span'); sw.className = 'swatch'; sw.style.background = t.sw;
    const info = document.createElement('div');
    const n = document.createElement('div'); n.style.cssText = 'font-weight:600;font-size:13px'; n.textContent = t.name;
    const d = document.createElement('div'); d.style.cssText = 'font-size:11px;color:var(--text-muted)'; d.textContent = t.desc;
    info.append(n, d); btn.append(sw, info);
    btn.onclick = () => { applyTheme(t.id); showToast(`Theme: ${t.name}`, 'ok'); };
    grid.appendChild(btn);
  }
}
let serverAliases = {};
let serverRemotes = {};
let serverMcpServers = {};
async function loadServerAliases() {
  const list = $('#pref-alias-list');
  const sel = $('#pref-alias-to');
  if (!list || !sel) return;
  try {
    const cfg = await fetch(originUrl + '/kiln/config').then(x => x.json());
    serverAliases = cfg.config?.aliases || {};
    serverRemotes = cfg.config?.remotes || {};
    serverMcpServers = cfg.config?.mcp_servers || {};
  } catch {}
  sel.replaceChildren();
  for (const m of allModels.filter(x => x.servable)) {
    sel.add(new Option(m.name, m.name));
  }
  renderServerAliases();
  renderServerRemotes();
  renderServerMcpServers();
}
function renderServerMcpServers() {
  const list = $('#pref-mcp-list'); if (!list) return;
  list.replaceChildren();
  const entries = Object.entries(serverMcpServers);
  if (!entries.length) {
    const empty = document.createElement('div');
    empty.style.cssText = 'font-size:11.5px;color:var(--text-muted)';
    empty.textContent = 'No external MCP connectors configured. Add a local MCP server + explicit allowed_tools list to grant Swarm workers scoped capabilities.';
    list.appendChild(empty);
    return;
  }
  for (const [name, mc] of entries) {
    const row = document.createElement('div');
    row.className = 'row between';
    row.style.cssText = 'padding:4px 8px;border-radius:7px;background:var(--bg-card);border:1px solid var(--border);font-family:var(--mono);font-size:11.5px;gap:8px';
    const txt = document.createElement('span');
    const allowStr = mc.allowed_tools?.length ? `allow: ${mc.allowed_tools.join(', ')}` : 'allow: (none — blocked)';
    txt.textContent = `${name} · ${mc.url} · ${allowStr}`;
    const del = document.createElement('button');
    del.className = 'btn sm danger';
    del.textContent = '×';
    del.onclick = async () => {
      const next = { ...serverMcpServers };
      delete next[name];
      await saveServerMcpServers(next);
    };
    row.append(txt, del);
    list.appendChild(row);
  }
}
async function saveServerMcpServers(next) {
  try {
    const r = await fetch(originUrl + '/kiln/config/mcp-servers', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ mcp_servers: next }),
    }).then(x => x.json());
    if (r.error) { showToast(r.error.message || 'MCP connector save failed', 'err'); return; }
    serverMcpServers = r.mcp_servers || next;
    renderServerMcpServers();
    showToast('MCP tool connectors saved to kiln.toml', 'ok');
  } catch (e) { showToast('MCP save error: ' + e.message, 'err'); }
}
$('#btn-pref-mcp-add')?.addEventListener('click', async () => {
  const name = ($('#pref-mcp-name')?.value || '').trim();
  const url = ($('#pref-mcp-url')?.value || '').trim();
  const allowed_tools = ($('#pref-mcp-tools')?.value || '').split(',').map(s => s.trim()).filter(Boolean);
  if (!name || !url) { showToast('Enter connector name and MCP URL', 'err'); return; }
  await saveServerMcpServers({
    ...serverMcpServers,
    [name]: { url, api_key: null, allowed_tools, enabled: true },
  });
  if ($('#pref-mcp-name')) $('#pref-mcp-name').value = '';
  if ($('#pref-mcp-url')) $('#pref-mcp-url').value = '';
  if ($('#pref-mcp-tools')) $('#pref-mcp-tools').value = '';
});
function renderServerRemotes() {
  const list = $('#pref-remote-list'); if (!list) return;
  list.replaceChildren();
  const entries = Object.entries(serverRemotes);
  if (!entries.length) {
    const empty = document.createElement('div');
    empty.style.cssText = 'font-size:11.5px;color:var(--text-muted)';
    empty.textContent = 'No remote workers yet. Add another Mac/GPU running Kiln/vLLM on your LAN.';
    list.appendChild(empty);
    return;
  }
  for (const [name, rc] of entries) {
    const row = document.createElement('div');
    row.className = 'row between';
    row.style.cssText = 'padding:4px 8px;border-radius:7px;background:var(--bg-card);border:1px solid var(--border);font-family:var(--mono);font-size:11.5px';
    const txt = document.createElement('span');
    txt.textContent = `${name} · ${rc.url}` + (rc.models?.length ? ` (${rc.models.join(', ')})` : '');
    const del = document.createElement('button');
    del.className = 'btn sm danger';
    del.textContent = '×';
    del.onclick = async () => {
      const next = { ...serverRemotes };
      delete next[name];
      await saveServerRemotes(next);
    };
    row.append(txt, del);
    list.appendChild(row);
  }
}
async function saveServerRemotes(next) {
  try {
    const r = await fetch(originUrl + '/kiln/config/remotes', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ remotes: next }),
    }).then(x => x.json());
    if (r.error) { showToast(r.error.message || 'Remote save failed', 'err'); return; }
    serverRemotes = r.remotes || next;
    renderServerRemotes();
    showToast('Remote workers saved to kiln.toml', 'ok');
  } catch (e) { showToast('Remote save error: ' + e.message, 'err'); }
}
$('#btn-pref-remote-add')?.addEventListener('click', async () => {
  const name = ($('#pref-remote-name')?.value || '').trim();
  const url = ($('#pref-remote-url')?.value || '').trim();
  const models = ($('#pref-remote-models')?.value || '').split(',').map(s => s.trim()).filter(Boolean);
  if (!name || !url) { showToast('Enter worker name and URL', 'err'); return; }
  await saveServerRemotes({ ...serverRemotes, [name]: { url, api_key: null, models } });
  if ($('#pref-remote-name')) $('#pref-remote-name').value = '';
  if ($('#pref-remote-url')) $('#pref-remote-url').value = '';
  if ($('#pref-remote-models')) $('#pref-remote-models').value = '';
});
function renderServerAliases() {
  const list = $('#pref-alias-list'); if (!list) return;
  list.replaceChildren();
  const entries = Object.entries(serverAliases);
  if (!entries.length) {
    const empty = document.createElement('div');
    empty.style.cssText = 'font-size:11.5px;color:var(--text-muted)';
    empty.textContent = 'No custom aliases yet. Map e.g. gpt-4o or claude-sonnet-4 to any local GGUF model.';
    list.appendChild(empty);
    return;
  }
  for (const [from, to] of entries) {
    const row = document.createElement('div');
    row.className = 'row between';
    row.style.cssText = 'padding:4px 8px;border-radius:7px;background:var(--bg-card);border:1px solid var(--border);font-family:var(--mono);font-size:12px';
    const txt = document.createElement('span');
    txt.textContent = `${from} → ${to}`;
    const del = document.createElement('button');
    del.className = 'btn sm danger';
    del.textContent = '×';
    del.onclick = async () => {
      const next = { ...serverAliases };
      delete next[from];
      await saveServerAliases(next);
    };
    row.append(txt, del);
    list.appendChild(row);
  }
}
async function saveServerAliases(next) {
  try {
    const r = await fetch(originUrl + '/kiln/config/aliases', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ aliases: next }),
    }).then(x => x.json());
    if (r.error) { showToast(r.error.message || 'Alias save failed', 'err'); return; }
    serverAliases = r.aliases || next;
    renderServerAliases();
    showToast('Model aliases saved to kiln.toml', 'ok');
  } catch (e) { showToast('Alias save error: ' + e.message, 'err'); }
}
$('#btn-pref-alias-add')?.addEventListener('click', async () => {
  const from = ($('#pref-alias-from')?.value || '').trim();
  const to = ($('#pref-alias-to')?.value || '').trim();
  if (!from || !to) { showToast('Enter an alias name and pick a target model', 'err'); return; }
  await saveServerAliases({ ...serverAliases, [from]: to });
  if ($('#pref-alias-from')) $('#pref-alias-from').value = '';
});

$('#btn-theme').onclick = () => { renderThemeGrid(); applyPreferences(); loadServerAliases(); $('#dlg-theme').showModal(); };
$('#pref-fontsize').onchange = (e) => { chatFontSize = e.target.value; localStorage.setItem('kiln_chat_fs', chatFontSize); applyPreferences(); };
$('#pref-swarm-max').onchange = (e) => {
  defaultSwarmMax = Math.min(4, Math.max(1, parseInt(e.target.value, 10) || 4));
  localStorage.setItem('kiln_swarm_max', String(defaultSwarmMax));
  applyPreferences();
  if (typeof renderSwarmDiagram === 'function') renderSwarmDiagram();
};
applyTheme(activeTheme);
applyPreferences();

// Pure-DOM Lightweight Syntax Highlighter (ZERO innerHTML — 100% XSS-safe!)
const SYN_KW = new Set([
  'function', 'const', 'let', 'var', 'return', 'if', 'else', 'for', 'while', 'async', 'await', 'try', 'catch', 'throw', 'new', 'class', 'import', 'export', 'from', 'default', 'switch', 'case', 'break', 'continue', 'true', 'false', 'null', 'undefined',
  'fn', 'pub', 'struct', 'enum', 'impl', 'match', 'use', 'mod', 'mut', 'ref', 'self', 'Self', 'where', 'trait', 'type', 'loop', 'in', 'as', 'Some', 'None', 'Ok', 'Err',
  'def', 'elif', 'lambda', 'with', 'yield', 'pass', 'raise', 'True', 'False', 'None', 'and', 'or', 'not', 'is',
  'SELECT', 'FROM', 'WHERE', 'JOIN', 'LEFT', 'RIGHT', 'INNER', 'GROUP', 'ORDER', 'BY', 'LIMIT', 'INSERT', 'INTO', 'VALUES', 'UPDATE', 'SET', 'DELETE', 'CREATE', 'TABLE', 'AS', 'AND', 'OR',
]);

function highlightCodeSafe(codeEl, code, lang) {
  codeEl.replaceChildren();
  const src = String(code || '');
  if (!src || src.length > 48000) { codeEl.textContent = src; return; }
  const l = (lang || '').toLowerCase();
  const tokenRe = l === 'html' || l === 'xml' || l === 'svg'
    ? /(<!--[\s\S]*?-->|<\/?[a-zA-Z0-9:-]+|"[^"\n]*"|'[^'\n]*')/g
    : /(\/\/[^\n]*|\/\*[\s\S]*?\*\/|#[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`|\b\d+(?:\.\d+)?\b|\b[A-Za-z_]\w*\b(?=\s*\()|\b[A-Za-z_]\w*\b)/g;

  const frag = document.createDocumentFragment();
  let last = 0;
  let m;
  while ((m = tokenRe.exec(src)) !== null) {
    if (m.index > last) frag.appendChild(document.createTextNode(src.slice(last, m.index)));
    const tok = m[0];
    let cls = '';
    if (tok.startsWith('//') || tok.startsWith('/*') || tok.startsWith('<!--') || (tok.startsWith('#') && !['css', 'html', 'svg'].includes(l))) {
      cls = 'tok-com';
    } else if (tok.startsWith('"') || tok.startsWith("'") || tok.startsWith('`')) {
      cls = 'tok-str';
    } else if (tok.startsWith('<')) {
      cls = 'tok-tag';
    } else if (/^\d/.test(tok)) {
      cls = 'tok-num';
    } else if (SYN_KW.has(tok)) {
      cls = 'tok-kw';
    } else if (src[m.index + tok.length] === '(' && !['html', 'xml', 'svg'].includes(l)) {
      cls = 'tok-fn';
    }
    if (cls) {
      const sp = document.createElement('span');
      sp.className = cls;
      sp.textContent = tok;
      frag.appendChild(sp);
    } else {
      frag.appendChild(document.createTextNode(tok));
    }
    last = m.index + tok.length;
  }
  if (last < src.length) frag.appendChild(document.createTextNode(src.slice(last)));
  codeEl.appendChild(frag);
}

// Execute a code snippet inside an isolated Kiln Sandbox
async function runSnippetInSandbox(lang, code) {
  if (!chatScratchSandboxId) {
    const r = await fetch(originUrl + '/kiln/sandbox', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: 'chat-run' }),
    });
    if (!r.ok) throw new Error(await r.text());
    chatScratchSandboxId = (await r.json()).id;
  }
  const l = (lang || '').toLowerCase();
  let filename = 'snippet.txt';
  let command = '';
  if (['js', 'javascript', 'mjs'].includes(l)) {
    filename = 'snippet.mjs'; command = 'node snippet.mjs';
  } else if (['py', 'python'].includes(l)) {
    filename = 'snippet.py'; command = 'python3 snippet.py';
  } else if (['sh', 'bash', 'zsh', 'shell'].includes(l)) {
    filename = 'snippet.sh'; command = 'sh snippet.sh';
  } else if (['html', 'svg'].includes(l)) {
    filename = l === 'svg' ? 'index.svg' : 'index.html';
    await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(chatScratchSandboxId)}/file`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: filename, content: code }),
    });
    const vr = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(chatScratchSandboxId)}/verify`, { method: 'POST' });
    const rep = await vr.json();
    return {
      ok: Boolean(rep.passed),
      exit_code: rep.passed ? 0 : 1,
      duration_ms: 0,
      stdout: (rep.checks || []).map(c => `${c.ok ? '✓' : '✗'} ${c.name}: ${c.detail}`).join('\n'),
      stderr: '',
    };
  } else {
    throw new Error(`Direct sandbox execution supports js, python, sh, and html/svg (got "${l || 'text'}")`);
  }
  await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(chatScratchSandboxId)}/file`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ path: filename, content: code }),
  });
  const er = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(chatScratchSandboxId)}/exec`, {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ command, timeout_secs: 20 }),
  });
  return await er.json();
}

// XSS-Safe Rich Markdown Renderer with Syntax Highlighting, Live Canvas & Inline Sandbox Run
function renderMarkdownSafe(container, text) {
  container.replaceChildren();
  const root = document.createElement('div');
  root.className = 'md';
  const blocks = String(text || '').split(/(```[\s\S]*?```)/g);
  for (const blk of blocks) {
    if (blk.startsWith('```') && blk.endsWith('```')) {
      const inner = blk.slice(3, -3);
      const nl = inner.indexOf('\n');
      const lang = (nl > -1 ? inner.slice(0, nl).trim() : '').toLowerCase();
      const code = nl > -1 ? inner.slice(nl + 1) : inner;
      const wrap = document.createElement('div'); wrap.className = 'code-wrap';
      const head = document.createElement('div'); head.className = 'code-head';
      const lbl = document.createElement('span'); lbl.textContent = lang || 'code';
      const acts = document.createElement('div'); acts.className = 'row'; acts.style.gap = '4px';

      const isRunnable = ['js', 'javascript', 'mjs', 'py', 'python', 'sh', 'bash', 'shell'].includes(lang);
      const isWeb = lang === 'html' || lang === 'svg';

      if (typeof openArtifactCanvas === 'function' && (isWeb || code.length >= 60)) {
        const cv = document.createElement('button'); cv.className = 'btn sm'; cv.textContent = '✨ Canvas';
        cv.title = 'Open side-by-side in Live Artifact Canvas';
        cv.onclick = () => openArtifactCanvas({ lang: lang || 'txt', code, title: `${lang || 'code'} artifact` });
        acts.appendChild(cv);
      }
      if (isWeb) {
        const pv = document.createElement('button'); pv.className = 'btn sm'; pv.textContent = 'Preview';
        pv.onclick = () => { $('#preview-iframe').srcdoc = code; $('#dlg-preview').showModal(); };
        acts.appendChild(pv);
      }
      if (isRunnable) {
        const rn = document.createElement('button'); rn.className = 'btn sm magic'; rn.textContent = '▶ Run';
        rn.title = 'Execute inside an isolated Kiln Sandbox';
        rn.onclick = async () => {
          rn.disabled = true; rn.textContent = 'Running…';
          let outBox = wrap.querySelector('.code-run-out');
          if (!outBox) { outBox = document.createElement('div'); outBox.className = 'code-run-out scroller'; wrap.appendChild(outBox); }
          outBox.classList.remove('err');
          outBox.textContent = 'Executing in isolated Kiln Sandbox…';
          try {
            const res = await runSnippetInSandbox(lang, code);
            outBox.classList.toggle('err', !res.ok);
            const body = [res.stdout, res.stderr, res.error?.message].filter(Boolean).join('\n').trim() || '(no output)';
            outBox.textContent = `[exit ${res.exit_code ?? (res.ok ? 0 : 1)} · ${res.duration_ms ?? 0}ms]\n${body}`;
          } catch (e) {
            outBox.classList.add('err');
            outBox.textContent = 'Sandbox error: ' + e.message;
          } finally {
            rn.disabled = false; rn.textContent = '▶ Run';
          }
        };
        acts.appendChild(rn);
      }
      const lineCount = code.split('\n').length;
      if (lineCount > 28) {
        wrap.classList.add('collapsed');
        const exp = document.createElement('button'); exp.className = 'btn sm'; exp.textContent = `Expand (${lineCount}L)`;
        exp.onclick = () => {
          const isCol = wrap.classList.toggle('collapsed');
          exp.textContent = isCol ? `Expand (${lineCount}L)` : 'Collapse';
        };
        acts.appendChild(exp);
      }
      const cp = document.createElement('button'); cp.className = 'btn sm'; cp.textContent = 'Copy';
      cp.onclick = () => { navigator.clipboard.writeText(code); cp.textContent = '✓'; showToast('Code copied', 'ok'); setTimeout(() => cp.textContent = 'Copy', 1200); };
      acts.appendChild(cp);
      head.append(lbl, acts);
      const pre = document.createElement('pre');
      const ce = document.createElement('code');
      highlightCodeSafe(ce, code, lang);
      pre.appendChild(ce); wrap.append(head, pre); root.appendChild(wrap);
    } else if (blk.trim()) {
      const lines = blk.split('\n');
      let i = 0;
      while (i < lines.length) {
        const line = lines[i];
        if (!line.trim()) { i++; continue; }
        const hm = line.match(/^(#{1,4})\s+(.*)$/);
        if (hm) {
          const h = document.createElement('h' + hm[1].length);
          appendInlineSafe(h, hm[2]); root.appendChild(h); i++; continue;
        }
        if (line.includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|/.test(lines[i + 1])) {
          const tbl = document.createElement('table');
          const thead = document.createElement('thead');
          const htr = document.createElement('tr');
          line.replace(/^\||\|$/g, '').split('|').forEach(c => { const th = document.createElement('th'); appendInlineSafe(th, c.trim()); htr.appendChild(th); });
          thead.appendChild(htr); tbl.appendChild(thead); i += 2;
          const tbody = document.createElement('tbody');
          while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
            const tr = document.createElement('tr');
            lines[i].replace(/^\||\|$/g, '').split('|').forEach(c => { const td = document.createElement('td'); appendInlineSafe(td, c.trim()); tr.appendChild(td); });
            tbody.appendChild(tr); i++;
          }
          tbl.appendChild(tbody); root.appendChild(tbl); continue;
        }
        if (line.startsWith('> ')) {
          const bq = document.createElement('blockquote');
          appendInlineSafe(bq, line.slice(2)); root.appendChild(bq); i++; continue;
        }
        if (/^\s*[-*]\s+/.test(line)) {
          const ul = document.createElement('ul');
          while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
            const li = document.createElement('li');
            appendInlineSafe(li, lines[i].replace(/^\s*[-*]\s+/, '')); ul.appendChild(li); i++;
          }
          root.appendChild(ul); continue;
        }
        if (/^\s*\d+\.\s+/.test(line)) {
          const ol = document.createElement('ol');
          while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
            const li = document.createElement('li');
            appendInlineSafe(li, lines[i].replace(/^\s*\d+\.\s+/, '')); ol.appendChild(li); i++;
          }
          root.appendChild(ol); continue;
        }
        const p = document.createElement('p');
        const para = [];
        while (i < lines.length && lines[i].trim() && !/^(#{1,4}\s|> |\s*[-*]\s+|\s*\d+\.\s+)/.test(lines[i])) {
          para.push(lines[i]); i++;
        }
        appendInlineSafe(p, para.join('\n'));
        root.appendChild(p);
      }
    }
  }
  container.appendChild(root);
}

function appendInlineSafe(parent, text) {
  const tokens = text.split(/(`[^`]+`|\*\*[^*]+\*\*)/g);
  for (const t of tokens) {
    if (!t) continue;
    if (t.startsWith('`') && t.endsWith('`')) {
      const c = document.createElement('code'); c.textContent = t.slice(1, -1); parent.appendChild(c);
    } else if (t.startsWith('**') && t.endsWith('**')) {
      const s = document.createElement('strong'); s.textContent = t.slice(2, -2); parent.appendChild(s);
    } else {
      parent.appendChild(document.createTextNode(t));
    }
  }
}

// Core streaming helper (throttled ~90ms for 60fps UI; tracks tool-call streaming too!)
async function streamCompletion({ model, messages, tools, temperature, max_tokens, think, responseFormat, signal, onUpdate }) {
  const t0 = performance.now();
  let ttft = null, chunks = 0, content = '', thinking = '', timings = null, lastEmit = 0;
  let toolCallsMap = {};

  const body = { model, messages, stream: true, stream_options: { include_usage: true }, temperature, think };
  if (max_tokens && Number(max_tokens) > 0) body.max_tokens = Number(max_tokens);
  if (tools?.length) body.tools = tools;
  if (responseFormat) body.response_format = responseFormat;

  const resp = await fetch(originUrl + '/v1/chat/completions', {
    method: 'POST', headers: { 'content-type': 'application/json' }, signal, body: JSON.stringify(body)
  });
  if (!resp.ok) throw new Error(await resp.text());
  const reader = resp.body.getReader();
  const dec = new TextDecoder();
  let buf = '';
  while (true) {
    const { value, done } = await reader.read();
    if (done) break;
    buf += dec.decode(value, { stream: true });
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim(); buf = buf.slice(nl + 1);
      if (!line.startsWith('data:')) continue;
      const data = line.slice(5).trim();
      if (data === '[DONE]') continue;
      let ev; try { ev = JSON.parse(data); } catch { continue; }
      const d = ev.choices?.[0]?.delta;
      if (d) {
        if (d.reasoning_content) thinking += d.reasoning_content;
        if (d.content) {
          if (ttft === null) ttft = Math.round(performance.now() - t0);
          content += d.content; chunks++;
        }
        if (d.tool_calls) {
          for (const tc of d.tool_calls) {
            const idx = tc.index ?? 0;
            const cur = toolCallsMap[idx] || { id: tc.id || ('call_' + idx), name: '', arguments: '' };
            if (tc.id) cur.id = tc.id;
            if (tc.function?.name) cur.name += tc.function.name;
            if (tc.function?.arguments) {
              cur.arguments += tc.function.arguments;
              chunks++;
            }
            toolCallsMap[idx] = cur;
          }
        }
        const now = performance.now();
        if (onUpdate && (now - lastEmit >= 90 || chunks <= 2)) {
          lastEmit = now;
          const sec = Math.max(0.05, (now - t0) / 1000);
          const tcs = Object.values(toolCallsMap);
          const activeTc = tcs.length ? tcs[tcs.length - 1] : null;
          onUpdate({
            content,
            thinking,
            liveTps: chunks / sec,
            toolName: activeTc?.name || '',
            toolBytes: activeTc?.arguments?.length || 0,
          });
        }
      }
      if (ev.timings) timings = ev.timings;
    }
  }
  const sec = Math.max(0.05, (performance.now() - t0) / 1000);
  const pt = timings ? (timings.prompt_n || 0) + (timings.cache_n || 0) : 0;
  const hud = {
    tps: timings?.predicted_per_second || (timings?.predicted_ms > 0 ? timings.predicted_n / (timings.predicted_ms / 1000) : chunks / sec),
    ttft,
    eval_n: timings?.predicted_n || chunks,
    cache_pct: pt > 0 ? ((timings.cache_n || 0) / pt) * 100 : null,
  };
  return { content, thinking, toolCalls: Object.values(toolCallsMap), hud };
}

// Cmd+K Quick Switcher & Global Keyboard Shortcuts
function openCmdK() {
  $('#cmdk-input').value = ''; renderCmdK(''); $('#dlg-cmdk').showModal(); $('#cmdk-input').focus();
}
function renderCmdK(q) {
  const list = $('#cmdk-list'); list.replaceChildren();
  const qq = q.toLowerCase();
  const items = [
    ...allAgents.map(g => ({ label: `${g.avatar} Gem: ${g.name}`, sub: g.tagline, run: () => startChatWithGem(g) })),
    ...allModels.filter(m => m.servable).map(m => ({ label: `Model: ${m.name}`, sub: `${(m.size / 1e9).toFixed(1)} GB`, run: () => { $('#model-select').value = m.name; updateModelMeta(); switchTab('chat'); } })),
    { label: '➕ New Chat (⌘N)', sub: 'Start a fresh conversation', run: () => { switchTab('chat'); $('#btn-new-chat').click(); } },
    { label: '📚 Prompt Library & Slash Commands', sub: 'Manage reusable / templates', run: () => { switchTab('chat'); if (typeof openPromptLibrary === 'function') openPromptLibrary(); } },
    { label: '☰ Toggle Chat Sidebar (⌘B)', sub: 'Focus mode vs conversation sidebar', run: () => { switchTab('chat'); $('#btn-toggle-sidebar')?.click(); } },
    { label: '🎨 Appearance & 8 Color Themes', sub: 'Switch between dark & light themes', run: () => { renderThemeGrid(); applyPreferences(); $('#dlg-theme').showModal(); } },
    { label: 'Tab: ✨ Gems / Custom Agents Studio', sub: 'Generate, customize & test agents', run: () => switchTab('gems') },
    { label: 'Tab: 📚 Knowledge Base (Local RAG)', sub: 'Index docs & URLs with BM25 retrieval', run: () => switchTab('kb') },
    { label: 'Tab: ⚡ Sandboxed Swarm & Live Diagram', sub: '1 Orchestrator → 1–4 code-executing workers', run: () => switchTab('swarm') },
    { label: 'Tab: ⚔️ Arena Side-by-Side Compare', sub: 'Compare 2 models or Gems', run: () => switchTab('arena') },
    { label: 'Tab: 📊 Dashboard, Doctor & Auto-Bench', sub: 'Metrics, auto-detect & model tuning', run: () => switchTab('dash') },
    { label: 'Tab: ℹ️ About Kiln & Version Info', sub: 'Build stamp, machine specs & updates', run: () => switchTab('about') },
  ];
  for (const it of items.filter(x => !qq || x.label.toLowerCase().includes(qq) || (x.sub || '').toLowerCase().includes(qq))) {
    const row = document.createElement('div'); row.className = 'cmd-item';
    const a = document.createElement('strong'); a.textContent = it.label;
    const b = document.createElement('span'); b.style.cssText = 'font-size:12px;color:var(--text-muted)'; b.textContent = it.sub || '';
    row.append(a, b);
    row.onclick = () => { closeTopLayer($('#dlg-cmdk')); it.run(); };
    list.appendChild(row);
  }
}
$('#btn-cmdk').onclick = openCmdK;
$('#cmdk-input').oninput = (e) => renderCmdK(e.target.value);
window.addEventListener('keydown', (e) => {
  const mod = e.metaKey || e.ctrlKey;
  if (!mod) return;
  const k = e.key.toLowerCase();
  if (k === 'k') { e.preventDefault(); openCmdK(); }
  else if (k === 'b' && $('#view-chat')?.classList.contains('active')) { e.preventDefault(); $('#btn-toggle-sidebar')?.click(); }
  else if (k === 'n' && $('#view-chat')?.classList.contains('active') && document.activeElement?.tagName !== 'TEXTAREA' && document.activeElement?.tagName !== 'INPUT') { e.preventDefault(); $('#btn-new-chat')?.click(); }
  else if (k === '.') { if (abortCtrl) { e.preventDefault(); abortCtrl.abort(); showToast('Generation stopped'); } }
});

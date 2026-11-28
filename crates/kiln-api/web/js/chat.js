'use strict';

// ============ PRO CHAT STUDIO: CANVAS, SLASH PROMPTS, FORK, TTS, DRAG-DROP & SANDBOX RUN ============

const DEFAULT_PROMPTS = [
  { slash: '/website', title: 'Build Interactive Web App (Canvas)', body: 'Build a sleek, modern single-file HTML/CSS/JS interactive web app that I can preview live in the Canvas for: ' },
  { slash: '/refactor', title: 'Clean Refactor & Optimize', body: 'Refactor the following code for clarity, performance, and idiomatic best practices. Explain key improvements concisely:\n\n' },
  { slash: '/tests', title: 'Write Automated Tests', body: 'Write thorough unit & edge-case tests for the following code, runnable directly in a sandbox:\n\n' },
  { slash: '/debug', title: 'Root-Cause Debugger', body: 'Diagnose the root cause of this bug step-by-step and provide the minimal verified fix:\n\n' },
  { slash: '/explain', title: 'Clear Visual Explanation', body: 'Explain this clearly with a crisp mental model, concrete example, and common pitfalls:\n\n' },
  { slash: '/review', title: 'Senior Code Review', body: 'Do a concise senior engineering review focusing on correctness, security, edge cases, and performance:\n\n' },
  { slash: '/sql', title: 'SQL Query & Schema Designer', body: 'Write an optimized SQL query with index recommendations for:\n\n' },
  { slash: '/summarize', title: 'Executive Bullet Summary', body: 'Summarize the following into key takeaways, action items, and open risks:\n\n' },
  { slash: '/research', title: 'Run 4-Stage Deep Research (News + Web + Full Articles)', body: '/research ', isAction: true },
  { slash: '/swarm', title: 'Launch Sandboxed Swarm Task', body: '/swarm ', isAction: true },
];

let customPrompts = JSON.parse(localStorage.getItem('kiln_custom_prompts_v1') || '[]');
let chatArtifacts = [];
let activeArtifactIdx = -1;
let slashSelIdx = 0;
let activeTtsBtn = null;

function allPromptTemplates() { return [...customPrompts, ...DEFAULT_PROMPTS]; }
function saveCustomPrompts() { localStorage.setItem('kiln_custom_prompts_v1', JSON.stringify(customPrompts.slice(0, 40))); }

// Collapsible Sidebar
let sidebarCollapsed = localStorage.getItem('kiln_sidebar_collapsed') === '1';
function applySidebarState() {
  const lay = $('#chat-layout');
  if (lay) lay.classList.toggle('sidebar-collapsed', sidebarCollapsed);
}
$('#btn-toggle-sidebar').onclick = () => {
  sidebarCollapsed = !sidebarCollapsed;
  localStorage.setItem('kiln_sidebar_collapsed', sidebarCollapsed ? '1' : '0');
  applySidebarState();
};
applySidebarState();

// Per-Chat System Prompt Drawer
function syncSystemPromptUI() {
  const c = currentChat();
  const inp = $('#chat-sys-input');
  if (inp) inp.value = c.systemPrompt || '';
  const btn = $('#btn-toggle-sys');
  if (btn) btn.classList.toggle('active', Boolean((c.systemPrompt || '').trim()));
  const kbSel = $('#chat-kb-select');
  if (kbSel) kbSel.value = c.kbId || '';
}
$('#btn-toggle-sys').onclick = () => {
  const bar = $('#chat-sys-bar');
  const open = bar.style.display === 'none';
  bar.style.display = open ? 'block' : 'none';
  if (open) $('#chat-sys-input').focus();
};
$('#chat-sys-input').oninput = (e) => {
  const c = currentChat();
  c.systemPrompt = e.target.value;
  saveChats();
  syncSystemPromptUI();
  updateContextMeter();
};
$('#btn-sys-clear').onclick = () => {
  const c = currentChat();
  c.systemPrompt = '';
  saveChats();
  syncSystemPromptUI();
  updateContextMeter();
  showToast('Chat system prompt cleared');
};

// ============ LIVE ARTIFACT & CODE CANVAS ============
function extractArtifactsFromChat(chat) {
  const found = [];
  let idx = 0;
  for (const m of chat.messages || []) {
    if (m.role !== 'assistant' || !m.content) continue;
    const re = /```([a-zA-Z0-9_+-]*)\n([\s\S]*?)```/g;
    let match;
    while ((match = re.exec(m.content)) !== null) {
      const lang = (match[1] || 'txt').toLowerCase();
      const code = match[2] || '';
      if (code.trim().length < 40 && lang !== 'html' && lang !== 'svg') continue;
      idx++;
      found.push({ id: idx, lang, code, title: `#${idx} · ${lang.toUpperCase()} (${code.split('\n').length} lines)` });
    }
  }
  return found;
}

function syncArtifactButton() {
  chatArtifacts = extractArtifactsFromChat(currentChat());
  const btn = $('#btn-toggle-canvas');
  const cnt = $('#art-count');
  if (cnt) cnt.textContent = String(chatArtifacts.length);
  if (btn) btn.style.display = chatArtifacts.length > 0 ? 'inline-flex' : 'none';
  const sel = $('#art-select');
  if (sel) {
    sel.replaceChildren();
    chatArtifacts.forEach((a, i) => {
      const opt = document.createElement('option');
      opt.value = String(i);
      opt.textContent = a.title;
      sel.appendChild(opt);
    });
    if (activeArtifactIdx >= chatArtifacts.length) activeArtifactIdx = chatArtifacts.length - 1;
    if (activeArtifactIdx >= 0) sel.value = String(activeArtifactIdx);
  }
}

function setArtifactMode(mode) {
  const isPrev = mode === 'preview';
  $('#btn-art-mode-preview').classList.toggle('active', isPrev);
  $('#btn-art-mode-code').classList.toggle('active', !isPrev);
  $('#art-vp-bar').style.display = isPrev ? 'flex' : 'none';
  $('#art-preview-wrap').style.display = isPrev ? 'flex' : 'none';
  $('#art-code-wrap').style.display = isPrev ? 'none' : 'block';
}

function renderActiveArtifact() {
  const art = chatArtifacts[activeArtifactIdx];
  if (!art) return;
  const isWeb = art.lang === 'html' || art.lang === 'svg';
  $('#btn-art-mode-preview').style.display = isWeb ? 'inline-flex' : 'none';
  if (isWeb) {
    $('#art-iframe').srcdoc = art.code;
    setArtifactMode('preview');
  } else {
    setArtifactMode('code');
  }
  highlightCodeSafe($('#art-code-view'), art.code, art.lang);
  $('#art-run-out').style.display = 'none';
}

function openArtifactCanvas(artObj) {
  syncArtifactButton();
  let idx = -1;
  if (artObj?.code) {
    idx = chatArtifacts.findIndex(a => a.code === artObj.code);
    if (idx < 0) {
      chatArtifacts.push({ id: chatArtifacts.length + 1, lang: artObj.lang || 'txt', code: artObj.code, title: artObj.title || 'Artifact' });
      idx = chatArtifacts.length - 1;
      const sel = $('#art-select');
      if (sel) {
        const opt = document.createElement('option');
        opt.value = String(idx); opt.textContent = chatArtifacts[idx].title;
        sel.appendChild(opt);
      }
    }
  } else {
    idx = chatArtifacts.length - 1;
  }
  if (idx < 0) return;
  activeArtifactIdx = idx;
  if ($('#art-select')) $('#art-select').value = String(idx);
  $('#chat-layout').classList.add('has-canvas');
  $('#btn-toggle-canvas').style.display = 'inline-flex';
  $('#btn-toggle-canvas').classList.add('active');
  renderActiveArtifact();
}

$('#btn-toggle-canvas').onclick = () => {
  const lay = $('#chat-layout');
  if (lay.classList.contains('has-canvas')) {
    lay.classList.remove('has-canvas');
    $('#btn-toggle-canvas').classList.remove('active');
  } else {
    openArtifactCanvas();
  }
};
$('#btn-art-close').onclick = () => {
  $('#chat-layout').classList.remove('has-canvas');
  $('#btn-toggle-canvas').classList.remove('active');
};
$('#art-select').onchange = (e) => {
  activeArtifactIdx = parseInt(e.target.value, 10) || 0;
  renderActiveArtifact();
};
$('#btn-art-mode-preview').onclick = () => setArtifactMode('preview');
$('#btn-art-mode-code').onclick = () => setArtifactMode('code');
$('#btn-art-reload').onclick = () => {
  const art = chatArtifacts[activeArtifactIdx];
  if (art) $('#art-iframe').srcdoc = art.code;
};
document.querySelectorAll('[data-artvp]').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('[data-artvp]').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    $('#art-iframe').style.maxWidth = btn.dataset.artvp === '100%' ? '100%' : btn.dataset.artvp;
  };
});
$('#btn-art-copy').onclick = () => {
  const art = chatArtifacts[activeArtifactIdx];
  if (!art) return;
  navigator.clipboard.writeText(art.code);
  showToast('Artifact copied to clipboard', 'ok');
};
$('#btn-art-download').onclick = () => {
  const art = chatArtifacts[activeArtifactIdx];
  if (!art) return;
  const extMap = { html: 'html', svg: 'svg', css: 'css', javascript: 'js', js: 'js', mjs: 'mjs', python: 'py', py: 'py', rust: 'rs', rs: 'rs', json: 'json', sql: 'sql', sh: 'sh', bash: 'sh' };
  const ext = extMap[art.lang] || 'txt';
  const blob = new Blob([art.code], { type: 'text/plain;charset=utf-8' });
  const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = `kiln-artifact.${ext}`; a.click();
  showToast(`Downloaded kiln-artifact.${ext}`, 'ok');
};
$('#btn-art-run').onclick = async () => {
  const art = chatArtifacts[activeArtifactIdx];
  if (!art) return;
  const out = $('#art-run-out');
  const btn = $('#btn-art-run');
  btn.disabled = true; btn.textContent = 'Running…';
  out.style.display = 'block';
  out.textContent = 'Executing in isolated Kiln Sandbox…';
  try {
    const res = await runSnippetInSandbox(art.lang, art.code);
    const body = [res.stdout, res.stderr, res.error?.message].filter(Boolean).join('\n').trim() || '(no output)';
    out.style.color = res.ok ? '#86efac' : '#fca5a5';
    out.textContent = `[sandbox exit ${res.exit_code ?? (res.ok ? 0 : 1)} · ${res.duration_ms ?? 0}ms]\n${body}`;
  } catch (e) {
    out.style.color = '#fca5a5';
    out.textContent = e.message;
  } finally {
    btn.disabled = false; btn.textContent = '▶ Run';
  }
};

// ============ PROMPT LIBRARY & SLASH COMMANDS ============
function openPromptLibrary() {
  renderPromptLibraryList();
  $('#dlg-prompts').showModal();
}
function renderPromptLibraryList() {
  const list = $('#pl-list'); if (!list) return;
  list.replaceChildren();
  for (const p of allPromptTemplates()) {
    const row = document.createElement('div');
    row.className = 'cmd-item';
    row.style.cssText = 'border:1px solid var(--border);background:var(--bg)';
    const left = document.createElement('div');
    left.style.cssText = 'min-width:0;flex:1';
    const top = document.createElement('div');
    top.style.cssText = 'display:flex;align-items:center;gap:8px';
    const cmd = document.createElement('code'); cmd.style.cssText = 'color:var(--fire-1);font-family:var(--mono);font-size:12px'; cmd.textContent = p.slash;
    const ttl = document.createElement('strong'); ttl.style.fontSize = '13px'; ttl.textContent = p.title;
    top.append(cmd, ttl);
    const sub = document.createElement('div');
    sub.style.cssText = 'font-size:11.5px;color:var(--text-muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;margin-top:2px';
    sub.textContent = p.body;
    left.append(top, sub);

    const acts = document.createElement('div'); acts.className = 'row'; acts.style.gap = '4px';
    const useBtn = document.createElement('button'); useBtn.className = 'btn sm'; useBtn.textContent = 'Insert';
    useBtn.onclick = () => {
      $('#prompt-input').value = p.body;
      closeTopLayer($('#dlg-prompts'));
      $('#prompt-input').focus();
      updateContextMeter();
    };
    acts.appendChild(useBtn);
    if (customPrompts.includes(p)) {
      const del = document.createElement('button'); del.className = 'btn sm danger'; del.textContent = '×';
      del.onclick = () => {
        customPrompts = customPrompts.filter(x => x !== p);
        saveCustomPrompts(); renderPromptLibraryList(); showToast('Template removed');
      };
      acts.appendChild(del);
    }
    row.append(left, acts);
    list.appendChild(row);
  }
}
$('#btn-prompts').onclick = openPromptLibrary;
$('#btn-pl-add').onclick = () => {
  let sl = ($('#pl-slash').value || '').trim();
  const title = ($('#pl-title').value || '').trim();
  const body = ($('#pl-body').value || '').trim();
  if (!sl || !body) { showToast('Enter a /slash trigger and template body', 'err'); return; }
  if (!sl.startsWith('/')) sl = '/' + sl;
  customPrompts.unshift({ slash: sl, title: title || sl, body });
  saveCustomPrompts();
  $('#pl-slash').value = ''; $('#pl-title').value = ''; $('#pl-body').value = '';
  renderPromptLibraryList();
  showToast(`Saved ${sl} template`, 'ok');
};

function updateSlashMenu() {
  const val = $('#prompt-input').value || '';
  const menu = $('#slash-menu');
  if (!val.startsWith('/') || val.includes('\n') || val.includes(' ')) {
    menu.style.display = 'none';
    return;
  }
  const q = val.toLowerCase();
  const matches = allPromptTemplates().filter(p => p.slash.toLowerCase().startsWith(q) || p.title.toLowerCase().includes(q.slice(1)));
  if (!matches.length) { menu.style.display = 'none'; return; }
  slashSelIdx = Math.min(slashSelIdx, matches.length - 1);
  menu.replaceChildren();
  matches.forEach((p, idx) => {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'slash-item' + (idx === slashSelIdx ? ' sel' : '');
    const c = document.createElement('span'); c.className = 'sl-cmd'; c.textContent = p.slash;
    const d = document.createElement('span'); d.className = 'sl-desc'; d.textContent = p.title;
    b.append(c, d);
    b.onclick = () => {
      $('#prompt-input').value = p.body;
      menu.style.display = 'none';
      $('#prompt-input').focus();
      updateContextMeter();
    };
    menu.appendChild(b);
  });
  menu.style.display = 'flex';
}

// ============ SIDEBAR GEMS & CONVERSATIONS (PIN + RENAME + DELETE) ============
function renderSideGems() {
  const rail = $('#side-gem-rail'); rail.replaceChildren();
  const curGemId = currentChat().gemId;
  for (const g of allAgents) {
    const el = document.createElement('div');
    el.className = 'gem-chip' + (curGemId === g.id ? ' active' : '');
    const av = document.createElement('span'); av.className = 'av'; av.textContent = g.avatar || '🔥';
    av.style.background = (g.color || '#ff6b2b') + '26';
    const nm = document.createElement('span'); nm.className = 'nm'; nm.textContent = g.name;
    el.append(av, nm);
    el.onclick = () => startChatWithGem(g);
    rail.appendChild(el);
  }
}

function startChatWithGem(gem) {
  const existingEmpty = chats.find(c => c.gemId === gem.id && c.messages.length === 0);
  if (existingEmpty) {
    activeChatId = existingEmpty.id;
  } else {
    const c = { id: 'c_' + Date.now(), title: `${gem.avatar || '🔥'} ${gem.name}`, gemId: gem.id, systemPrompt: '', pinned: false, messages: [] };
    chats.unshift(c); activeChatId = c.id; saveChats();
  }
  if (gem.model && allModels.some(m => m.name === gem.model && m.servable)) {
    $('#model-select').value = gem.model; updateModelMeta();
  }
  // Auto-enable 4-stage Deep Research mode when switching to the built-in Deep Researcher Gem
  const resCb = $('#opt-research');
  if (resCb) {
    resCb.checked = gem.id === 'deep-researcher';
    if ($('#opt-research-depth')) $('#opt-research-depth').style.display = resCb.checked ? 'inline-block' : 'none';
  }
  $('#opt-temp').value = String(gem.temperature ?? 0.4);
  $('#opt-max').value = gem.max_tokens > 0 ? String(gem.max_tokens) : '';
  $('#opt-think').checked = Boolean(gem.think);
  updateActiveGemBanner();
  syncSystemPromptUI();
  renderSideGems(); renderChatList(); renderMessages();
  switchTab('chat');
}

function updateActiveGemBanner() {
  const gem = activeGemForChat(currentChat());
  const b = $('#active-gem-banner');
  if (gem) {
    b.classList.add('show');
    $('#ag-avatar').textContent = gem.avatar || '🔥';
    $('#ag-name').textContent = gem.name;
  } else {
    b.classList.remove('show');
  }
}
$('#btn-ag-edit').onclick = () => {
  const gem = activeGemForChat(currentChat());
  if (gem) { selectGemForEdit(gem); switchTab('gems'); }
};
$('#btn-ag-clear').onclick = () => {
  const c = currentChat(); c.gemId = null; saveChats();
  updateActiveGemBanner(); renderSideGems(); renderMessages();
};
$('#btn-side-new-gem').onclick = () => { createNewGemDraft(); switchTab('gems'); };

function renderChatList() {
  const q = ($('#chat-search').value || '').toLowerCase();
  const el = $('#chat-list'); el.replaceChildren();
  const cnt = $('#chat-count'); if (cnt) cnt.textContent = String(chats.length);
  const sorted = [...chats].sort((a, b) => (b.pinned ? 1 : 0) - (a.pinned ? 1 : 0));
  for (const c of sorted) {
    if (q) {
      const inTitle = (c.title || '').toLowerCase().includes(q);
      const inBody = (c.messages || []).some(m => String(m.content || '').toLowerCase().includes(q));
      if (!inTitle && !inBody) continue;
    }
    const item = document.createElement('div');
    item.className = 'chat-item' + (c.id === activeChatId ? ' active' : '') + (c.pinned ? ' pinned' : '');
    const t = document.createElement('span'); t.className = 'title';
    t.textContent = (c.pinned ? '📌 ' : '') + (c.title || 'New Chat');
    t.title = `${c.title || 'New Chat'} (${c.messages?.length || 0} msgs)`;

    const acts = document.createElement('span'); acts.className = 'chat-acts';
    const pinBtn = document.createElement('button');
    pinBtn.className = 'ic-act' + (c.pinned ? ' pin-on' : '');
    pinBtn.textContent = '📌'; pinBtn.title = c.pinned ? 'Unpin' : 'Pin to top';
    pinBtn.onclick = (e) => { e.stopPropagation(); c.pinned = !c.pinned; saveChats(); renderChatList(); };

    const renBtn = document.createElement('button');
    renBtn.className = 'ic-act'; renBtn.textContent = '✎'; renBtn.title = 'Rename chat';
    renBtn.onclick = (e) => {
      e.stopPropagation();
      const next = prompt('Rename conversation:', c.title || 'New Chat');
      if (next && next.trim()) { c.title = next.trim().slice(0, 60); saveChats(); renderChatList(); }
    };

    const delBtn = document.createElement('button');
    delBtn.className = 'ic-act del'; delBtn.textContent = '×'; delBtn.title = 'Delete';
    delBtn.onclick = (e) => {
      e.stopPropagation();
      chats = chats.filter(x => x.id !== c.id);
      if (activeChatId === c.id) activeChatId = chats[0]?.id || null;
      saveChats(); renderChatList(); renderMessages(); updateActiveGemBanner(); syncSystemPromptUI(); renderSideGems();
    };
    acts.append(pinBtn, renBtn, delBtn);

    item.onclick = () => {
      activeChatId = c.id;
      $('#chat-layout').classList.remove('has-canvas');
      $('#btn-toggle-canvas').classList.remove('active');
      renderChatList(); renderMessages(); updateActiveGemBanner(); syncSystemPromptUI(); renderSideGems();
    };
    item.append(t, acts); el.appendChild(item);
  }
}
$('#chat-search').oninput = renderChatList;

// Context Token Estimator
function updateContextMeter() {
  const c = currentChat();
  const gem = activeGemForChat(c);
  let chars = (c.systemPrompt || '').length + (gem?.instructions || '').length + ($('#prompt-input')?.value || '').length;
  for (const m of c.messages || []) chars += (m.content || '').length;
  const estTok = Math.round(chars / 3.8);
  const maxCtx = 16384;
  const pct = Math.min(100, (estTok / maxCtx) * 100);
  const txt = $('#ctx-meter-txt');
  const fill = $('#ctx-meter-fill');
  if (txt) txt.textContent = estTok >= 1000 ? `~${(estTok / 1000).toFixed(1)}k tok` : `~${estTok} tok`;
  if (fill) fill.style.width = `${pct.toFixed(1)}%`;
}

// ============ MESSAGES RENDERING, FORK, EDIT & TTS ============
function renderMessages() {
  const box = $('#messages'); const chat = currentChat(); const gem = activeGemForChat(chat);
  box.replaceChildren();
  syncArtifactButton();
  updateContextMeter();
  if (!chat.messages.length) {
    const hero = document.createElement('div'); hero.className = 'empty-hero';
    const av = document.createElement('div'); av.className = 'hero-avatar'; av.textContent = gem ? (gem.avatar || '🔥') : '🔥';
    const h1 = document.createElement('h1'); h1.textContent = gem ? gem.name : 'Kiln Studio';
    const p = document.createElement('p');
    p.textContent = gem
      ? (gem.tagline || 'Custom Kiln Gem') + (gem.knowledge?.length ? ` · ${gem.knowledge.length} knowledge file(s) attached` : '')
      : 'Ultra-fast local AI workbench with Split-Screen Live Canvas, Sandbox Code Execution, Custom Gems, and Multi-Agent Swarms.';
    const grid = document.createElement('div'); grid.className = 'starters';
    const prompts = (gem?.starters?.length ? gem.starters : [
      'Build a sleek single-file interactive HTML/SVG synth visualizer I can open in Canvas.',
      'Write a fast Python script to benchmark sorting algorithms and run it in the sandbox.',
      'Compare Apple Silicon unified memory vs discrete VRAM for MoE LLMs.',
      'Design a resilient Rust async task queue with backpressure and unit tests.'
    ]);
    for (const pr of prompts) {
      const b = document.createElement('button'); b.className = 'starter'; b.textContent = pr;
      b.onclick = () => { $('#prompt-input').value = pr; sendMessage(); };
      grid.appendChild(b);
    }
    hero.append(av, h1, p, grid);
    if (!gem && allAgents.length) {
      const gemBar = document.createElement('div');
      gemBar.className = 'row wrap';
      gemBar.style.cssText = 'justify-content:center;gap:6px;margin-top:18px';
      for (const g of allAgents.slice(0, 6)) {
        const gp = document.createElement('button'); gp.className = 'btn sm';
        gp.textContent = `${g.avatar || '🔥'} ${g.name}`;
        gp.onclick = () => startChatWithGem(g);
        gemBar.appendChild(gp);
      }
      hero.appendChild(gemBar);
    }
    box.appendChild(hero);
    return;
  }
  chat.messages.forEach((m, idx) => box.appendChild(buildMsgEl(m, idx)));
  box.scrollTop = box.scrollHeight;
  $('#btn-scroll-bottom').style.display = 'none';
}

function forkChatAt(idx) {
  const c = currentChat();
  const forked = {
    id: 'c_' + Date.now(),
    title: '⑂ ' + (c.title || 'Chat').replace(/^⑂\s*/, '').slice(0, 34),
    gemId: c.gemId,
    systemPrompt: c.systemPrompt || '',
    pinned: false,
    messages: c.messages.slice(0, idx + 1).map(m => ({ ...m })),
  };
  chats.unshift(forked);
  activeChatId = forked.id;
  saveChats();
  renderChatList(); renderMessages(); updateActiveGemBanner(); syncSystemPromptUI();
  showToast('Conversation forked at this turn', 'ok');
}

function toggleSpeakMessage(text, btn) {
  if (!window.speechSynthesis) { showToast('Speech synthesis not supported in this browser', 'err'); return; }
  if (activeTtsBtn === btn) {
    window.speechSynthesis.cancel();
    btn.textContent = '🔊';
    activeTtsBtn = null;
    return;
  }
  window.speechSynthesis.cancel();
  if (activeTtsBtn) activeTtsBtn.textContent = '🔊';
  const clean = String(text || '').replace(/```[\s\S]*?```/g, ' [code block] ').replace(/[#*_`>]/g, '');
  const utt = new SpeechSynthesisUtterance(clean.slice(0, 4000));
  utt.rate = 1.05;
  utt.onend = utt.onerror = () => { if (activeTtsBtn === btn) { btn.textContent = '🔊'; activeTtsBtn = null; } };
  activeTtsBtn = btn;
  btn.textContent = '⏹';
  window.speechSynthesis.speak(utt);
}

function buildMsgEl(m, idx) {
  const wrap = document.createElement('div'); wrap.className = 'msg ' + m.role;
  const role = document.createElement('div'); role.className = 'msg-role';
  const av = document.createElement('span'); av.className = 'msg-av';
  av.textContent = m.role === 'user' ? '👤' : '🔥';
  const roleLbl = document.createElement('span');
  roleLbl.textContent = m.role === 'user' ? 'You' : (m.sender || m.model || 'Kiln');
  if (m.role === 'user') {
    if (typeof idx === 'number') {
      const ed = document.createElement('button'); ed.className = 'btn sm';
      ed.style.cssText = 'padding:1px 7px;font-size:10.5px;text-transform:none;letter-spacing:0';
      ed.textContent = '✎ Edit';
      ed.onclick = () => {
        const chat = currentChat();
        $('#prompt-input').value = m.content || '';
        chat.messages = chat.messages.slice(0, idx);
        saveChats(); renderMessages(); $('#prompt-input').focus();
      };
      role.append(ed, roleLbl, av);
    } else {
      role.append(roleLbl, av);
    }
  } else {
    role.append(av, roleLbl);
  }
  const bubble = document.createElement('div'); bubble.className = 'bubble';

  if (m.role === 'assistant') {
    if (m.researchTrace) {
      const rt = m.researchTrace;
      const det = document.createElement('details'); det.className = 'tool-box';
      const sum = document.createElement('summary');
      const rCount = (rt.reads || []).filter(r => r.ok).length;
      const sCount = (m.webSources || []).length;
      sum.textContent = `🔬 Deep Research Trace · ${(rt.queries || []).length} queries · ${sCount} sources · ${rCount} full articles read`;
      const body = document.createElement('div'); body.className = 'tool-body';
      const lines = [];
      if (rt.focus) lines.push(`Goal: ${rt.focus}`);
      if (rt.queries?.length) lines.push(`Planned Queries:\n  • ${rt.queries.join('\n  • ')}`);
      if (rt.reads?.length) {
        lines.push('Articles Read:\n' + rt.reads.map(r => `  ${r.ok ? '✓' : '·'} ${r.title} (${r.ok ? (r.chars / 1000).toFixed(1) + 'k chars' : 'headline only'})`).join('\n'));
      }
      body.textContent = lines.join('\n\n');
      det.append(sum, body);
      bubble.appendChild(det);
    }
    if (m.toolRuns?.length) {
      for (const tr of m.toolRuns) {
        const det = document.createElement('details'); det.className = 'tool-box';
        const sum = document.createElement('summary'); sum.textContent = `Tool: ${tr.name}(${JSON.stringify(tr.args)})`;
        const tb = document.createElement('div'); tb.className = 'tool-body'; tb.textContent = tr.output;
        det.append(sum, tb); bubble.appendChild(det);
      }
    }
    if (m.thinking) {
      const det = document.createElement('details'); det.className = 'think-box';
      const sum = document.createElement('summary'); sum.textContent = 'Reasoning trace';
      const tb = document.createElement('div'); tb.className = 'think-body'; tb.textContent = m.thinking;
      det.append(sum, tb); bubble.appendChild(det);
    }
    const cd = document.createElement('div');
    renderMarkdownSafe(cd, m.content || '');
    bubble.appendChild(cd);

    if (m.kbHits?.length || m.webSources?.length) {
      const srcWrap = document.createElement('div');
      srcWrap.style.cssText = 'display:flex;flex-wrap:wrap;gap:6px;margin-top:8px;padding-top:7px;border-top:1px dashed var(--border)';
      for (const h of (m.kbHits || [])) {
        const chip = document.createElement('span');
        chip.className = 'hud-chip hit';
        chip.title = (h.text || '').slice(0, 260);
        chip.textContent = `📚 ${h.doc_name}#${(h.chunk_index || 0) + 1} (${(h.score || 0).toFixed(1)})`;
        srcWrap.appendChild(chip);
      }
      for (const w of (m.webSources || [])) {
        const a = document.createElement('a');
        a.className = 'hud-chip fast';
        a.href = w.url; a.target = '_blank'; a.rel = 'noopener noreferrer';
        a.style.textDecoration = 'none';
        a.title = w.snippet || w.url;
        a.textContent = `🌐 ${(w.title || w.url).slice(0, 42)}`;
        srcWrap.appendChild(a);
      }
      bubble.appendChild(srcWrap);
    }

    if (m.hud) {
      const hud = document.createElement('div'); hud.className = 'msg-hud';
      const chips = [
        [m.hud.tps ? m.hud.tps.toFixed(1) + ' tok/s' : null, 'fast'],
        [m.hud.ttft != null ? 'TTFT ' + m.hud.ttft + 'ms' : null, ''],
        [m.hud.eval_n ? m.hud.eval_n + ' tok' : null, ''],
        [m.hud.cache_pct != null ? 'KV ' + m.hud.cache_pct.toFixed(0) + '%' : null, m.hud.cache_pct >= 50 ? 'hit' : ''],
      ];
      for (const [txt, cls] of chips) {
        if (!txt) continue;
        const c = document.createElement('span'); c.className = 'hud-chip ' + cls; c.textContent = txt; hud.appendChild(c);
      }
      const acts = document.createElement('span'); acts.className = 'hud-act';
      const tts = document.createElement('button'); tts.className = 'btn sm'; tts.textContent = '🔊'; tts.title = 'Read aloud';
      tts.onclick = () => toggleSpeakMessage(m.content || '', tts);
      const cp = document.createElement('button'); cp.className = 'btn sm'; cp.textContent = 'Copy';
      cp.onclick = () => { navigator.clipboard.writeText(m.content || ''); cp.textContent = '✓'; showToast('Reply copied', 'ok'); setTimeout(() => cp.textContent = 'Copy', 1000); };
      acts.append(tts, cp);
      if (typeof idx === 'number') {
        const fk = document.createElement('button'); fk.className = 'btn sm'; fk.textContent = '⑂ Fork'; fk.title = 'Branch a new chat from this point';
        fk.onclick = () => forkChatAt(idx);
        const sw = document.createElement('button'); sw.className = 'btn sm'; sw.textContent = '⚡ Swarm'; sw.title = 'Send this message to Swarm Studio';
        sw.onclick = () => {
          $('#swarm-task').value = (m.content || '').slice(0, 2000);
          switchTab('swarm');
          showToast('Loaded into Swarm Studio — click Enhance or Run!', 'ok');
        };
        acts.append(fk, sw);
        if (m.researchTrace && (m.content || '').length > 120) {
          const saveKb = document.createElement('button'); saveKb.className = 'btn sm'; saveKb.textContent = '📚 Save to KB';
          saveKb.title = 'Save this Deep Research report into your local Knowledge Base';
          saveKb.onclick = async () => {
            saveKb.disabled = true; saveKb.textContent = 'Saving…';
            try {
              let col = allKbCollections.find(c => c.id === 'deep-research-archive');
              if (!col) {
                col = await fetch(originUrl + '/kiln/kb', {
                  method: 'POST', headers: { 'content-type': 'application/json' },
                  body: JSON.stringify({ name: 'Deep Research Archive', description: 'Saved Kiln Deep Research reports' }),
                }).then(r => r.json());
              }
              const fname = ((m.researchTrace?.focus || 'research-report').slice(0, 48).replace(/[^a-zA-Z0-9_-]+/g, '-') + '.md');
              await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(col.id)}/docs`, {
                method: 'POST', headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ name: fname, content: m.content, source: 'deep-research' }),
              });
              if (typeof loadKbCollections === 'function') await loadKbCollections();
              saveKb.textContent = 'Saved ✓';
              showToast(`Saved report to "${col.name}" Knowledge Base!`, 'ok');
            } catch (e) {
              saveKb.textContent = '📚 Save to KB';
              showToast('Could not save to KB: ' + e.message, 'err');
            } finally { saveKb.disabled = false; }
          };
          acts.appendChild(saveKb);
        }
      }
      if (typeof idx === 'number' && idx === currentChat().messages.length - 1) {
        const rg = document.createElement('button'); rg.className = 'btn sm'; rg.textContent = '↻ Regen';
        rg.onclick = () => regenerateLast();
        acts.appendChild(rg);
      }
      hud.appendChild(acts);
      bubble.appendChild(hud);
    }
  } else {
    bubble.textContent = m.content;
  }
  wrap.append(role, bubble);
  return wrap;
}

// Jump to bottom floating pill
$('#messages').addEventListener('scroll', () => {
  const box = $('#messages');
  const away = box.scrollHeight - box.scrollTop - box.clientHeight > 180;
  $('#btn-scroll-bottom').style.display = away ? 'inline-flex' : 'none';
});
$('#btn-scroll-bottom').onclick = () => {
  const box = $('#messages');
  box.scrollTo({ top: box.scrollHeight, behavior: 'smooth' });
};

// Sampling quick-presets, Structured JSON Mode & Knowledge Base binding in Chat
document.querySelectorAll('.preset-pill').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('.preset-pill').forEach(x => x.classList.remove('active'));
    btn.classList.add('active');
    $('#opt-temp').value = btn.dataset.temp;
  };
});
$('#chat-kb-select')?.addEventListener('change', (e) => {
  const c = currentChat();
  c.kbId = e.target.value || '';
  saveChats();
  if (c.kbId) showToast('Knowledge Base attached to this chat', 'ok');
});
$('#opt-json-mode')?.addEventListener('change', (e) => {
  const bar = $('#chat-json-bar');
  if (bar) bar.style.display = e.target.value === 'custom' ? 'block' : 'none';
});
$('#opt-research')?.addEventListener('change', (e) => {
  const depthEl = $('#opt-research-depth');
  if (depthEl) depthEl.style.display = e.target.checked ? 'inline-block' : 'none';
});
function buildStructuredResponseFormat() {
  const mode = $('#opt-json-mode')?.value || '';
  if (!mode) return null;
  if (mode === 'json_object') return { type: 'json_object' };
  if (mode === 'entities') {
    return {
      type: 'json_schema',
      json_schema: {
        name: 'entities_extraction',
        strict: true,
        schema: {
          type: 'object',
          properties: {
            summary: { type: 'string' },
            entities: {
              type: 'array',
              items: {
                type: 'object',
                properties: { name: { type: 'string' }, type: { type: 'string' }, detail: { type: 'string' } },
                required: ['name', 'type'],
              },
            },
          },
          required: ['summary', 'entities'],
        },
      },
    };
  }
  if (mode === 'actions') {
    return {
      type: 'json_schema',
      json_schema: {
        name: 'action_plan',
        strict: true,
        schema: {
          type: 'object',
          properties: {
            goal: { type: 'string' },
            steps: {
              type: 'array',
              items: {
                type: 'object',
                properties: { step: { type: 'integer' }, action: { type: 'string' }, priority: { type: 'string' } },
                required: ['step', 'action'],
              },
            },
          },
          required: ['goal', 'steps'],
        },
      },
    };
  }
  if (mode === 'custom') {
    try {
      const schema = JSON.parse($('#chat-json-schema')?.value || '{}');
      return { type: 'json_schema', json_schema: { name: 'custom_output', strict: true, schema } };
    } catch {
      showToast('Invalid custom JSON schema — using json_object fallback', 'err');
      return { type: 'json_object' };
    }
  }
  return null;
}

async function sendMessage(overrideText) {
  const input = $('#prompt-input');
  let text = overrideText != null ? overrideText : input.value.trim();
  const model = $('#model-select').value;
  if ((!text && !pendingAttachments.length) || !model || abortCtrl) return;

  // Special /swarm <task> slash action launches the Sandboxed Swarm directly!
  if (overrideText == null && text.startsWith('/swarm ')) {
    const swarmTask = text.slice(7).trim();
    if (swarmTask) {
      input.value = '';
      $('#slash-menu').style.display = 'none';
      $('#swarm-task').value = swarmTask;
      if ($('#swarm-sandbox-mode')) $('#swarm-sandbox-mode').checked = true;
      switchTab('swarm');
      showToast('Launching Sandboxed Swarm…', 'ok');
      $('#btn-run-swarm').click();
      return;
    }
  }

  // Special /research <topic> slash command triggers autonomous 4-stage Deep Research!
  let forceResearch = false;
  if (overrideText == null && text.startsWith('/research ')) {
    text = text.slice(10).trim();
    forceResearch = true;
  }

  $('#slash-menu').style.display = 'none';
  const chat = currentChat();
  const gem = activeGemForChat(chat);
  let displayContent = text;
  let apiUserContent = text;

  if (pendingAttachments.length) {
    const imgs = pendingAttachments.filter(a => a.kind === 'image');
    const files = pendingAttachments.filter(a => a.kind === 'text');
    let textBlock = text;
    for (const f of files) {
      textBlock += `\n\n[Attached file: ${f.name}]\n\`\`\`\n${f.content.slice(0, 24000)}\n\`\`\``;
      displayContent += `\n📎 ${f.name}`;
    }
    if (imgs.length) {
      apiUserContent = [{ type: 'text', text: textBlock || 'Describe this image.' }, ...imgs.map(im => ({ type: 'image_url', image_url: { url: im.dataUrl } }))];
      for (const im of imgs) displayContent += `\n🖼️ ${im.name}`;
    } else {
      apiUserContent = textBlock;
    }
    pendingAttachments = []; renderAttachBar();
  }

  if (overrideText == null) {
    input.value = '';
    if (!CSS.supports('field-sizing', 'content')) input.style.height = 'auto';
    if (chat.messages.length === 0) chat.title = (gem ? `${gem.avatar} ` : '') + (text || 'Attachment').slice(0, 40);
    chat.messages.push({ role: 'user', content: displayContent.trim(), apiContent: apiUserContent });
  }

  const assistantMsg = { role: 'assistant', model, sender: gem ? `${gem.avatar} ${gem.name}` : model, content: '', thinking: '', toolRuns: [], kbHits: [], webSources: [], hud: null };
  chat.messages.push(assistantMsg);
  saveChats(); renderChatList(); renderMessages();

  const box = $('#messages');
  const liveWrap = box.lastElementChild;
  const liveBubble = liveWrap.querySelector('.bubble');
  const liveCd = liveBubble.querySelector('div:last-child');

  abortCtrl = new AbortController();
  $('#btn-send').style.display = 'none'; $('#btn-stop-gen').style.display = 'inline-flex';

  const useDeepResearch = forceResearch || Boolean($('#opt-research')?.checked);
  if (useDeepResearch && text) {
    assistantMsg.researchTrace = { focus: text, queries: [], reads: [] };
    const statusBox = document.createElement('div');
    statusBox.style.cssText = 'padding:9px 11px;margin-bottom:10px;border-radius:9px;border:1px solid var(--border-hi);background:var(--bg);font-size:12px;font-family:var(--mono);color:var(--text-dim);white-space:pre-wrap;line-height:1.5';
    statusBox.textContent = '🔬 Starting Autonomous 4-Stage Deep Research…';
    liveBubble.insertBefore(statusBox, liveCd);

    const kbCols = [];
    const chatKb = $('#chat-kb-select')?.value || chat.kbId || '';
    if (chatKb) kbCols.push(chatKb);
    if (gem?.kb_collections?.length) {
      for (const cid of gem.kb_collections) if (!kbCols.includes(cid)) kbCols.push(cid);
    }

    try {
      const tStart = performance.now();
      const resp = await fetch(originUrl + '/kiln/research', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        signal: abortCtrl.signal,
        body: JSON.stringify({
          query: text,
          model,
          gem_id: gem?.id || '',
          kb_collections: kbCols,
          think: $('#opt-think').checked,
          system_prompt: (chat.systemPrompt || '').trim(),
          depth: $('#opt-research-depth')?.value || 'standard',
        }),
      });
      if (!resp.ok) throw new Error(await resp.text());
      const reader = resp.body.getReader();
      const dec = new TextDecoder();
      let buf = '';
      const logLines = ['🔬 Starting Autonomous 4-Stage Deep Research…'];
      let lastRender = 0;

      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        let nl;
        while ((nl = buf.indexOf('\n')) >= 0) {
          const line = buf.slice(0, nl).trim();
          buf = buf.slice(nl + 1);
          if (!line.startsWith('data:')) continue;
          let ev;
          try { ev = JSON.parse(line.slice(5).trim()); } catch { continue; }
          if (ev.type === 'status') {
            logLines.push(`▸ ${ev.message}`);
            statusBox.textContent = logLines.slice(-8).join('\n');
            $('#live-speed').textContent = ev.message.slice(0, 44);
          } else if (ev.type === 'plan') {
            assistantMsg.researchTrace.focus = ev.focus || text;
            assistantMsg.researchTrace.queries = ev.queries || [];
            logLines.push(`🧭 Planned ${(ev.queries || []).length} queries: ${(ev.queries || []).join(' | ')}`);
            statusBox.textContent = logLines.slice(-8).join('\n');
          } else if (ev.type === 'read') {
            assistantMsg.researchTrace.reads.push({ title: ev.title, url: ev.url, chars: ev.chars || 0, ok: Boolean(ev.ok) });
            logLines.push(`  ${ev.ok ? '✓' : '·'} Read: ${(ev.title || ev.url).slice(0, 56)}${ev.ok ? ` (${(ev.chars / 1000).toFixed(1)}k chars)` : ''}`);
            statusBox.textContent = logLines.slice(-8).join('\n');
          } else if (ev.type === 'sources') {
            assistantMsg.webSources = (ev.sources || []).map(s => ({
              title: `[${s.id}] ${s.title}${s.source ? ' — ' + s.source : ''}`,
              url: s.url,
              snippet: s.pub_date ? `${s.pub_date} · ${s.snippet || ''}` : (s.snippet || ''),
            }));
          } else if (ev.type === 'delta') {
            if (ev.thinking) assistantMsg.thinking += ev.thinking;
            if (ev.content) assistantMsg.content += ev.content;
            const now = performance.now();
            if (now - lastRender >= 80) {
              lastRender = now;
              const nearBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 120;
              const elapsed = ((now - tStart) / 1000).toFixed(1);
              renderMarkdownSafe(liveCd, assistantMsg.content || (assistantMsg.thinking ? `Thinking… (${elapsed}s)` : ''));
              const cur = document.createElement('span'); cur.className = 'stream-cursor';
              liveCd.appendChild(cur);
              $('#live-speed').textContent = `🔬 Synthesizing… ${elapsed}s`;
              if (nearBottom) box.scrollTop = box.scrollHeight;
            }
          } else if (ev.type === 'done') {
            assistantMsg.hud = ev.hud || null;
          } else if (ev.type === 'error') {
            throw new Error(ev.message || 'Research error');
          }
        }
      }
    } catch (e) {
      if (e.name !== 'AbortError') assistantMsg.content += `\n\n[Deep Research Error: ${e.message}]`;
    } finally {
      abortCtrl = null;
      $('#btn-send').style.display = 'inline-flex'; $('#btn-stop-gen').style.display = 'none';
      $('#live-speed').textContent = '';
      saveChats(); renderMessages(); refreshStatus();
    }
    return;
  }

  const apiMsgs = [];
  const sysParts = [];
  if (gem) {
    let sys = (gem.instructions || '').trim();
    if (gem.knowledge?.length) {
      sys += '\n\n## Attached Reference Knowledge\nUse the following documents as ground truth:\n';
      for (const doc of gem.knowledge) sys += `\n### File: ${doc.name}\n\`\`\`\n${doc.content}\n\`\`\`\n`;
    }
    if (sys) sysParts.push(sys);
  }
  if ((chat.systemPrompt || '').trim()) sysParts.push(chat.systemPrompt.trim());

  // Local Knowledge Base BM25 RAG retrieval (from Chat selector or Gem's attached collections)
  const kbCols = [];
  const chatKb = $('#chat-kb-select')?.value || chat.kbId || '';
  if (chatKb && chatKb !== '__all__') kbCols.push(chatKb);
  if (gem?.kb_collections?.length) {
    for (const cid of gem.kb_collections) if (!kbCols.includes(cid)) kbCols.push(cid);
  }
  const useKb = chatKb === '__all__' || kbCols.length > 0;
  if (useKb && text) {
    try {
      $('#live-speed').textContent = '📚 Searching KB…';
      const kr = await fetch(originUrl + '/kiln/kb/query', {
        method: 'POST', headers: { 'content-type': 'application/json' }, signal: abortCtrl.signal,
        body: JSON.stringify({ query: text, collections: chatKb === '__all__' ? [] : kbCols, top_k: 5 }),
      }).then(r => r.json());
      if (kr.hits?.length) {
        assistantMsg.kbHits = kr.hits;
        if (kr.context) sysParts.push(kr.context);
      }
    } catch {}
  }

  // Optional 1-click Live Web Search Grounding (DuckDuckGo)
  if ($('#opt-web')?.checked && text) {
    try {
      $('#live-speed').textContent = '🌐 Searching web…';
      const wr = await fetch(originUrl + '/kiln/web/search', {
        method: 'POST', headers: { 'content-type': 'application/json' }, signal: abortCtrl.signal,
        body: JSON.stringify({ query: text, limit: 5 }),
      }).then(r => r.json());
      if (wr.results?.length) {
        assistantMsg.webSources = wr.results;
        if (wr.context) sysParts.push(wr.context);
      }
    } catch {}
  }

  if (sysParts.length) apiMsgs.push({ role: 'system', content: sysParts.join('\n\n') });

  for (const m of chat.messages.slice(0, -1)) {
    apiMsgs.push({ role: m.role, content: m.apiContent ?? m.content });
  }

  const enabledTools = (gem?.tools || []).map(t => BUILTIN_TOOL_DEFS[t]).filter(Boolean);
  const temperature = parseFloat($('#opt-temp').value || '0.4');
  const rawMax = parseInt($('#opt-max').value || '0', 10);
  const max_tokens = Number.isFinite(rawMax) && rawMax > 0 ? rawMax : 0;
  const think = $('#opt-think').checked;
  const responseFormat = buildStructuredResponseFormat();

  try {
    let turn = 0;
    const tGenStart = performance.now();
    while (turn < 8) {
      turn++;
      const res = await streamCompletion({
        model, messages: apiMsgs, tools: enabledTools, temperature, max_tokens, think, responseFormat, signal: abortCtrl.signal,
        onUpdate: ({ content, thinking, liveTps }) => {
          assistantMsg.content = content; assistantMsg.thinking = thinking;
          const nearBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 110;
          const elapsed = ((performance.now() - tGenStart) / 1000).toFixed(1);
          renderMarkdownSafe(liveCd, content || (thinking ? `Thinking… (${elapsed}s)` : ''));
          const cur = document.createElement('span'); cur.className = 'stream-cursor';
          liveCd.appendChild(cur);
          $('#live-speed').textContent = `${liveTps.toFixed(1)} tok/s · ${elapsed}s`;
          if (nearBottom) box.scrollTop = box.scrollHeight;
        }
      });
      assistantMsg.content = res.content; assistantMsg.thinking = res.thinking; assistantMsg.hud = res.hud;

      if (res.toolCalls?.length && enabledTools.length) {
        apiMsgs.push({
          role: 'assistant', content: res.content || '',
          tool_calls: res.toolCalls.map(tc => ({ id: tc.id, type: 'function', function: { name: tc.name, arguments: tc.arguments || '{}' } }))
        });
        for (const tc of res.toolCalls) {
          let parsedArgs = {}; try { parsedArgs = JSON.parse(tc.arguments || '{}'); } catch {}
          $('#live-speed').textContent = `🛠 Running ${tc.name}…`;
          renderMarkdownSafe(liveCd, (assistantMsg.content ? assistantMsg.content + '\n\n' : '') + `*Running tool \`${tc.name}\`…*`);
          const tr = await fetch(originUrl + '/kiln/tools/execute', {
            method: 'POST', headers: { 'content-type': 'application/json' }, signal: abortCtrl.signal,
            body: JSON.stringify({ name: tc.name, arguments: parsedArgs })
          }).then(r => r.json());
          assistantMsg.toolRuns.push({ name: tc.name, args: parsedArgs, output: tr.output });
          apiMsgs.push({ role: 'tool', tool_call_id: tc.id, name: tc.name, content: String(tr.output) });
        }
        continue;
      }
      break;
    }
  } catch (e) {
    if (e.name !== 'AbortError') assistantMsg.content += `\n\n[Error: ${e.message}]`;
  } finally {
    abortCtrl = null;
    $('#btn-send').style.display = 'inline-flex'; $('#btn-stop-gen').style.display = 'none';
    $('#live-speed').textContent = '';
    saveChats(); renderMessages(); refreshStatus();
  }
}

function regenerateLast() {
  const chat = currentChat();
  if (chat.messages.length < 2) return;
  if (chat.messages[chat.messages.length - 1].role === 'assistant') chat.messages.pop();
  const lastUser = chat.messages[chat.messages.length - 1];
  if (lastUser?.role === 'user') sendMessage(lastUser.content);
}

$('#btn-send').onclick = () => sendMessage();
$('#btn-stop-gen').onclick = () => { if (abortCtrl) abortCtrl.abort(); };

// IME-safe Enter-to-submit + Slash menu keyboard navigation
$('#prompt-input').addEventListener('keydown', (e) => {
  const menu = $('#slash-menu');
  const menuOpen = menu && menu.style.display !== 'none';
  if (menuOpen) {
    const items = menu.querySelectorAll('.slash-item');
    if (e.key === 'ArrowDown') { e.preventDefault(); slashSelIdx = (slashSelIdx + 1) % items.length; updateSlashMenu(); return; }
    if (e.key === 'ArrowUp') { e.preventDefault(); slashSelIdx = (slashSelIdx - 1 + items.length) % items.length; updateSlashMenu(); return; }
    if (e.key === 'Escape') { e.preventDefault(); menu.style.display = 'none'; return; }
    if ((e.key === 'Tab' || e.key === 'Enter') && items[slashSelIdx]) {
      if (e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      items[slashSelIdx].click();
      return;
    }
  }
  if (e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault();
    if (e.isComposing || e.keyCode === 229) return;
    sendMessage();
  }
});

// Progressive enhancement: only run JS scrollHeight resize if CSS `field-sizing: content` is unsupported
const supportsFieldSizing = window.CSS?.supports?.('field-sizing', 'content');
$('#prompt-input').addEventListener('input', (e) => {
  if (!supportsFieldSizing) {
    e.target.style.height = 'auto';
    e.target.style.height = Math.min(190, e.target.scrollHeight) + 'px';
  }
  slashSelIdx = 0;
  updateSlashMenu();
  updateContextMeter();
});

$('#btn-new-chat').onclick = () => {
  const curGem = currentChat().gemId;
  const c = { id: 'c_' + Date.now(), title: 'New Chat', gemId: curGem, systemPrompt: '', pinned: false, messages: [] };
  chats.unshift(c); activeChatId = c.id; saveChats();
  $('#chat-layout').classList.remove('has-canvas');
  $('#btn-toggle-canvas').classList.remove('active');
  renderChatList(); renderMessages(); updateActiveGemBanner(); syncSystemPromptUI();
  $('#prompt-input').focus();
};

$('#btn-export-chat').onclick = () => {
  const c = currentChat();
  const md = `# ${c.title}\n\n` + c.messages.map(m => `## ${m.role === 'user' ? 'You' : (m.sender || m.model)}\n\n${m.content}`).join('\n\n---\n\n');
  const blob = new Blob([md], { type: 'text/markdown' });
  const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = 'kiln-chat.md'; a.click();
  showToast('Exported kiln-chat.md', 'ok');
};
$('#btn-import-chat').onclick = (e) => {
  if (e.shiftKey) {
    const blob = new Blob([JSON.stringify({ chats }, null, 2)], { type: 'application/json' });
    const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = 'kiln-chats-backup.json'; a.click();
    showToast(`Exported ${chats.length} chat(s) to kiln-chats-backup.json`, 'ok');
  } else {
    $('#chat-import-input').click();
  }
};
$('#chat-import-input').onchange = async (e) => {
  const f = e.target.files?.[0];
  e.target.value = '';
  if (!f) return;
  try {
    const data = JSON.parse(await f.text());
    const arr = Array.isArray(data) ? data : Array.isArray(data.chats) ? data.chats : [];
    if (!arr.length) { showToast('No chats found in JSON file', 'err'); return; }
    const existing = new Set(chats.map(c => c.id));
    let added = 0;
    for (const c of arr) {
      if (c && c.id && Array.isArray(c.messages) && !existing.has(c.id)) {
        chats.unshift(c); existing.add(c.id); added++;
      }
    }
    saveChats(); renderChatList(); renderMessages();
    showToast(`Imported ${added} conversation(s)`, 'ok');
  } catch (err) { showToast('Import error: ' + err.message, 'err'); }
};

// Attachments: File Picker + Drag-and-Drop + Clipboard Image Paste
async function ingestAttachedFiles(fileList) {
  let added = 0;
  for (const f of fileList) {
    if (f.type.startsWith('image/')) {
      const dataUrl = await new Promise(res => { const r = new FileReader(); r.onload = () => res(r.result); r.readAsDataURL(f); });
      pendingAttachments.push({ kind: 'image', name: f.name || 'pasted-image.png', dataUrl });
      added++;
    } else {
      pendingAttachments.push({ kind: 'text', name: f.name, content: await f.text() });
      added++;
    }
  }
  if (added) { renderAttachBar(); showToast(`Attached ${added} file(s)`, 'ok'); }
}

function renderAttachBar() {
  const bar = $('#attach-bar'); bar.replaceChildren();
  pendingAttachments.forEach((a, i) => {
    const ch = document.createElement('span'); ch.className = 'attach-chip';
    ch.textContent = (a.kind === 'image' ? '🖼️ ' : '📄 ') + a.name + ' ';
    const x = document.createElement('button'); x.textContent = '×';
    x.onclick = () => { pendingAttachments.splice(i, 1); renderAttachBar(); };
    ch.appendChild(x); bar.appendChild(ch);
  });
}
$('#btn-attach').onclick = () => $('#chat-file-input').click();
$('#chat-file-input').onchange = async (e) => {
  await ingestAttachedFiles(e.target.files);
  e.target.value = '';
};
$('#prompt-input').addEventListener('paste', async (e) => {
  const items = Array.from(e.clipboardData?.items || []);
  const imgFiles = items.filter(it => it.type.startsWith('image/')).map(it => it.getAsFile()).filter(Boolean);
  if (imgFiles.length) {
    e.preventDefault();
    await ingestAttachedFiles(imgFiles);
  }
});
(function initChatDragDrop() {
  const dz = $('#chat-drop-zone'), ov = $('#chat-drop-overlay');
  if (!dz || !ov) return;
  let depth = 0;
  dz.addEventListener('dragenter', (e) => { e.preventDefault(); depth++; ov.classList.add('show'); });
  dz.addEventListener('dragover', (e) => { e.preventDefault(); });
  dz.addEventListener('dragleave', (e) => { e.preventDefault(); depth = Math.max(0, depth - 1); if (!depth) ov.classList.remove('show'); });
  dz.addEventListener('drop', async (e) => {
    e.preventDefault(); depth = 0; ov.classList.remove('show');
    if (e.dataTransfer?.files?.length) await ingestAttachedFiles(e.dataTransfer.files);
  });
})();

// Voice input
$('#btn-voice').onclick = () => {
  const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  if (!SR) { showToast('Web Speech recognition is not available in this browser', 'err'); return; }
  const rec = new SR(); rec.lang = 'en-US';
  $('#btn-voice').textContent = '🔴';
  rec.onresult = (ev) => { $('#prompt-input').value += (ev.results[0][0].transcript + ' '); updateContextMeter(); };
  rec.onend = () => { $('#btn-voice').textContent = '🎙'; };
  rec.start();
};

syncSystemPromptUI();
updateContextMeter();

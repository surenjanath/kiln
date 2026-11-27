'use strict';

// ============ CHAT UI, ATTACHMENTS, VOICE & GEM TOOL LOOP ============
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
    const c = { id: 'c_' + Date.now(), title: `${gem.avatar || '🔥'} ${gem.name}`, gemId: gem.id, messages: [] };
    chats.unshift(c); activeChatId = c.id; saveChats();
  }
  if (gem.model && allModels.some(m => m.name === gem.model && m.servable)) {
    $('#model-select').value = gem.model; updateModelMeta();
  }
  $('#opt-temp').value = String(gem.temperature ?? 0.4);
  $('#opt-max').value = gem.max_tokens > 0 ? String(gem.max_tokens) : '';
  $('#opt-think').checked = Boolean(gem.think);
  updateActiveGemBanner();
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
  for (const c of chats) {
    if (q && !(c.title || '').toLowerCase().includes(q)) continue;
    const item = document.createElement('div');
    item.className = 'chat-item' + (c.id === activeChatId ? ' active' : '');
    const t = document.createElement('span'); t.className = 'title'; t.textContent = c.title || 'New Chat';
    const d = document.createElement('button'); d.className = 'del'; d.textContent = '×'; d.title = 'Delete';
    d.onclick = (e) => {
      e.stopPropagation();
      chats = chats.filter(x => x.id !== c.id);
      if (activeChatId === c.id) activeChatId = chats[0]?.id || null;
      saveChats(); renderChatList(); renderMessages(); updateActiveGemBanner(); renderSideGems();
    };
    item.onclick = () => { activeChatId = c.id; renderChatList(); renderMessages(); updateActiveGemBanner(); renderSideGems(); };
    item.append(t, d); el.appendChild(item);
  }
}
$('#chat-search').oninput = renderChatList;

function renderMessages() {
  const box = $('#messages'); const chat = currentChat(); const gem = activeGemForChat(chat);
  box.replaceChildren();
  if (!chat.messages.length) {
    const hero = document.createElement('div'); hero.className = 'empty-hero';
    const av = document.createElement('div'); av.className = 'hero-avatar'; av.textContent = gem ? (gem.avatar || '🔥') : '🔥';
    const h1 = document.createElement('h1'); h1.textContent = gem ? gem.name : 'Kiln Studio';
    const p = document.createElement('p');
    p.textContent = gem
      ? (gem.tagline || 'Custom Kiln Gem') + (gem.knowledge?.length ? ` · ${gem.knowledge.length} knowledge file(s) attached` : '')
      : 'Fast local AI server with Custom Gems, NVMe prefix KV cache, parallel batching, and OpenAI / Ollama / Anthropic APIs.';
    const grid = document.createElement('div'); grid.className = 'starters';
    const prompts = (gem?.starters?.length ? gem.starters : [
      'Write a fast Rust LRU cache with unit tests.',
      'Compare Apple Silicon unified memory vs discrete VRAM for MoE LLMs.',
      'Build a single-file interactive SVG fire animation I can preview.',
      'Create a 5-point plan to optimize an AI coding agent loop.'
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
      gemBar.style.cssText = 'justify-content:center;gap:6px;margin-top:16px';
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
}

function buildMsgEl(m, idx) {
  const wrap = document.createElement('div'); wrap.className = 'msg ' + m.role;
  const role = document.createElement('div'); role.className = 'msg-role';
  const roleLbl = document.createElement('span');
  roleLbl.textContent = m.role === 'user' ? 'You' : (m.sender || m.model || 'Kiln');
  role.appendChild(roleLbl);
  if (m.role === 'user' && typeof idx === 'number') {
    const ed = document.createElement('button'); ed.className = 'btn sm';
    ed.style.cssText = 'padding:1px 7px;font-size:10.5px;text-transform:none;letter-spacing:0';
    ed.textContent = 'Edit';
    ed.onclick = () => {
      const chat = currentChat();
      $('#prompt-input').value = m.content || '';
      chat.messages = chat.messages.slice(0, idx);
      saveChats(); renderMessages(); $('#prompt-input').focus();
    };
    role.appendChild(ed);
  }
  const bubble = document.createElement('div'); bubble.className = 'bubble';

  if (m.role === 'assistant') {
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

    if (m.hud) {
      const hud = document.createElement('div'); hud.className = 'msg-hud';
      const chips = [
        [m.hud.tps ? m.hud.tps.toFixed(1) + ' tok/s' : null, 'fast'],
        [m.hud.ttft != null ? 'TTFT ' + m.hud.ttft + 'ms' : null, ''],
        [m.hud.eval_n ? m.hud.eval_n + ' tok' : null, ''],
        [m.hud.cache_pct != null ? 'KV cache ' + m.hud.cache_pct.toFixed(0) + '%' : null, m.hud.cache_pct >= 50 ? 'hit' : ''],
      ];
      for (const [txt, cls] of chips) {
        if (!txt) continue;
        const c = document.createElement('span'); c.className = 'hud-chip ' + cls; c.textContent = txt; hud.appendChild(c);
      }
      const acts = document.createElement('span'); acts.className = 'hud-act';
      const cp = document.createElement('button'); cp.className = 'btn sm'; cp.textContent = 'Copy';
      cp.onclick = () => { navigator.clipboard.writeText(m.content || ''); cp.textContent = '✓'; setTimeout(() => cp.textContent = 'Copy', 1000); };
      acts.appendChild(cp);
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

// Sampling quick-presets in Chat composer
document.querySelectorAll('.preset-pill').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('.preset-pill').forEach(x => x.classList.remove('active'));
    btn.classList.add('active');
    $('#opt-temp').value = btn.dataset.temp;
  };
});

async function sendMessage(overrideText) {
  const input = $('#prompt-input');
  let text = overrideText != null ? overrideText : input.value.trim();
  const model = $('#model-select').value;
  if ((!text && !pendingAttachments.length) || !model || abortCtrl) return;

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
    input.value = ''; input.style.height = 'auto';
    if (chat.messages.length === 0) chat.title = (gem ? `${gem.avatar} ` : '') + (text || 'Attachment').slice(0, 38);
    chat.messages.push({ role: 'user', content: displayContent.trim(), apiContent: apiUserContent });
  }

  const assistantMsg = { role: 'assistant', model, sender: gem ? `${gem.avatar} ${gem.name}` : model, content: '', thinking: '', toolRuns: [], hud: null };
  chat.messages.push(assistantMsg);
  saveChats(); renderChatList(); renderMessages();

  const box = $('#messages');
  const liveWrap = box.lastElementChild;
  const liveBubble = liveWrap.querySelector('.bubble');
  const liveCd = liveBubble.querySelector('div:last-child');

  abortCtrl = new AbortController();
  $('#btn-send').style.display = 'none'; $('#btn-stop-gen').style.display = 'inline-flex';

  const apiMsgs = [];
  if (gem) {
    let sys = (gem.instructions || '').trim();
    if (gem.knowledge?.length) {
      sys += '\n\n## Attached Reference Knowledge\nUse the following documents as ground truth:\n';
      for (const doc of gem.knowledge) sys += `\n### File: ${doc.name}\n\`\`\`\n${doc.content}\n\`\`\`\n`;
    }
    if (sys) apiMsgs.push({ role: 'system', content: sys });
  }
  for (const m of chat.messages.slice(0, -1)) {
    apiMsgs.push({ role: m.role, content: m.apiContent ?? m.content });
  }

  const enabledTools = (gem?.tools || []).map(t => BUILTIN_TOOL_DEFS[t]).filter(Boolean);
  const temperature = parseFloat($('#opt-temp').value || '0.4');
  const rawMax = parseInt($('#opt-max').value || '0', 10);
  const max_tokens = Number.isFinite(rawMax) && rawMax > 0 ? rawMax : 0;
  const think = $('#opt-think').checked;

  try {
    let turn = 0;
    while (turn < 3) {
      turn++;
      const res = await streamCompletion({
        model, messages: apiMsgs, tools: enabledTools, temperature, max_tokens, think, signal: abortCtrl.signal,
        onUpdate: ({ content, thinking, liveTps }) => {
          assistantMsg.content = content; assistantMsg.thinking = thinking;
          const nearBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 110;
          renderMarkdownSafe(liveCd, content || (thinking ? 'Thinking…' : ''));
          $('#live-speed').textContent = `${liveTps.toFixed(1)} tok/s live`;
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
          const tr = await fetch(originUrl + '/kiln/tools/execute', {
            method: 'POST', headers: { 'content-type': 'application/json' },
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
$('#prompt-input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendMessage(); }
});
$('#prompt-input').addEventListener('input', (e) => {
  e.target.style.height = 'auto'; e.target.style.height = Math.min(180, e.target.scrollHeight) + 'px';
});
$('#btn-new-chat').onclick = () => {
  const curGem = currentChat().gemId;
  const c = { id: 'c_' + Date.now(), title: 'New Chat', gemId: curGem, messages: [] };
  chats.unshift(c); activeChatId = c.id; saveChats();
  renderChatList(); renderMessages(); updateActiveGemBanner();
};
$('#btn-export-chat').onclick = () => {
  const c = currentChat();
  const md = `# ${c.title}\n\n` + c.messages.map(m => `## ${m.role === 'user' ? 'You' : (m.sender || m.model)}\n\n${m.content}`).join('\n\n---\n\n');
  const blob = new Blob([md], { type: 'text/markdown' });
  const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = 'kiln-chat.md'; a.click();
};

// Attachments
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
  for (const f of e.target.files) {
    if (f.type.startsWith('image/')) {
      const dataUrl = await new Promise(res => { const r = new FileReader(); r.onload = () => res(r.result); r.readAsDataURL(f); });
      pendingAttachments.push({ kind: 'image', name: f.name, dataUrl });
    } else {
      pendingAttachments.push({ kind: 'text', name: f.name, content: await f.text() });
    }
  }
  e.target.value = ''; renderAttachBar();
};

// Voice input
$('#btn-voice').onclick = () => {
  const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  if (!SR) { alert('Web Speech recognition is not available in this browser.'); return; }
  const rec = new SR(); rec.lang = 'en-US';
  $('#btn-voice').textContent = '🔴';
  rec.onresult = (ev) => { $('#prompt-input').value += (ev.results[0][0].transcript + ' '); };
  rec.onend = () => { $('#btn-voice').textContent = '🎙'; };
  rec.start();
};

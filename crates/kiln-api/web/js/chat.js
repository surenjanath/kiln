'use strict';

// ============ CHAT STREAMING, TOOL LOOPS, DEEP RESEARCH & ATTACHMENTS ============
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

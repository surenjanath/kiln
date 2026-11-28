'use strict';

// ============ GEMS / CUSTOM AGENTS STUDIO + AI GEM GENERATOR/UPDATER ============
async function loadAgents() {
  const r = await fetch(originUrl + '/kiln/agents').then(x => x.json());
  allAgents = r.agents || [];
  renderSideGems();
  renderGemsGallery();
  populateArenaSelectors();
  if (!editingGem && allAgents.length) selectGemForEdit(allAgents[0]);
}

function renderGemsGallery() {
  const wrap = $('#gems-cards'); wrap.replaceChildren();
  $('#gems-count').textContent = String(allAgents.length);
  for (const g of allAgents) {
    const c = document.createElement('div');
    c.className = 'gem-card' + (editingGem?.id === g.id ? ' active' : '');
    const av = document.createElement('div'); av.className = 'gc-av'; av.textContent = g.avatar || '🔥';
    av.style.background = (g.color || '#ff6b2b') + '26';
    const body = document.createElement('div'); body.style.minWidth = '0';
    const nm = document.createElement('div'); nm.className = 'gc-name'; nm.textContent = g.name;
    const tg = document.createElement('div'); tg.className = 'gc-tag'; tg.textContent = g.tagline || 'Custom agent';
    const mt = document.createElement('div'); mt.className = 'gc-meta';
    mt.textContent = `gem:${g.id}${g.knowledge?.length ? ` · ${g.knowledge.length} doc` : ''}${g.tools?.length ? ` · ${g.tools.length} tools` : ''}`;
    body.append(nm, tg, mt); c.append(av, body);
    c.onclick = () => selectGemForEdit(g);
    wrap.appendChild(c);
  }
}

function renderEmojiRow(selected) {
  const row = $('#g-emoji-row'); row.replaceChildren();
  for (const em of GEM_EMOJIS) {
    const b = document.createElement('button'); b.type = 'button';
    b.className = 'emoji-btn' + (em === selected ? ' sel' : '');
    b.textContent = em;
    b.onclick = () => { editingGem.avatar = em; renderEmojiRow(em); };
    row.appendChild(b);
  }
}

function renderKnowledgeDocs() {
  const list = $('#g-kdoc-list'); list.replaceChildren();
  const docs = editingGem?.knowledge || [];
  const kb = docs.reduce((s, d) => s + (d.content?.length || 0), 0) / 1024;
  $('#g-kstats').textContent = `${docs.length} file(s) · ${kb.toFixed(1)} KB`;
  docs.forEach((d, idx) => {
    const row = document.createElement('div'); row.className = 'kdoc-item';
    const sp = document.createElement('span'); sp.textContent = `📄 ${d.name} (${((d.content?.length || 0) / 1024).toFixed(1)} KB)`;
    const rm = document.createElement('button'); rm.className = 'btn sm danger'; rm.textContent = 'Remove';
    rm.onclick = () => { editingGem.knowledge.splice(idx, 1); renderKnowledgeDocs(); };
    row.append(sp, rm); list.appendChild(row);
  });
}

function updateAiGemModeLabels() {
  const isNew = !editingGem?.id;
  $('#ai-gem-title').textContent = isNew
    ? '✨ Describe a New Gem — Any Local Model Will Build It For You'
    : `✨ Update "${editingGem.name || 'this Gem'}" with Any Local Model`;
  $('#btn-gem-generate').textContent = isNew ? '✨ Generate Gem' : '✨ Update Gem with AI';
}

function renderGemKbCheckboxes() {
  const wrap = $('#g-kb-list');
  if (!wrap) return;
  wrap.replaceChildren();
  if (!allKbCollections.length) {
    const sp = document.createElement('span');
    sp.style.cssText = 'font-size:12px;color:var(--text-muted)';
    sp.textContent = 'No Knowledge Bases created yet — create one in the 📚 Knowledge tab.';
    wrap.appendChild(sp);
    return;
  }
  const selected = new Set(editingGem?.kb_collections || []);
  for (const col of allKbCollections) {
    const lbl = document.createElement('label'); lbl.className = 'toggle';
    const cb = document.createElement('input'); cb.type = 'checkbox'; cb.className = 'g-kb-cb'; cb.value = col.id;
    cb.checked = selected.has(col.id);
    lbl.append(cb, document.createTextNode(` 📚 ${col.name} (${col.doc_count})`));
    wrap.appendChild(lbl);
  }
}

function selectGemForEdit(g) {
  editingGem = JSON.parse(JSON.stringify(g));
  $('#gem-editor-heading').textContent = g.id ? `Edit Gem — ${g.name}` : 'Create New Gem';
  $('#gem-api-id').textContent = `OpenAI / Ollama model ID: gem:${g.id || '(auto-generated on save)'}`;
  $('#g-name').value = g.name || '';
  $('#g-tagline').value = g.tagline || '';
  $('#g-category').value = g.category || 'Custom';
  $('#g-color').value = g.color || '#ff6b2b';
  if (g.model && $('#g-model').querySelector(`option[value="${CSS.escape(g.model)}"]`)) $('#g-model').value = g.model;
  $('#g-instructions').value = g.instructions || '';
  $('#g-temp').value = String(g.temperature ?? 0.3);
  $('#g-max').value = String(g.max_tokens ?? 0);
  $('#g-think').checked = Boolean(g.think);
  $('#g-starters').value = (g.starters || []).join('\n');
  document.querySelectorAll('.g-tool').forEach(cb => cb.checked = (g.tools || []).includes(cb.value));
  renderEmojiRow(g.avatar || '🔥');
  renderKnowledgeDocs();
  renderGemKbCheckboxes();
  renderGemsGallery();
  updateAiGemModeLabels();
  $('#g-gen-status').style.display = 'none';
  previewMsgs = []; renderPreviewMsgs();
}

function createNewGemDraft() {
  selectGemForEdit({
    id: '', name: '', avatar: '🚀', color: '#ff6b2b', tagline: '', category: 'Custom',
    model: $('#model-select').value || 'ornith:35b', instructions: '',
    temperature: 0.3, max_tokens: 0, think: false, tools: ['calculator'], knowledge: [], kb_collections: [], starters: [], builtin: false
  });
  $('#g-gen-prompt').focus();
}
$('#btn-create-gem').onclick = createNewGemDraft;

function collectGemFromForm() {
  return {
    id: editingGem?.id || '',
    name: $('#g-name').value.trim() || 'Untitled Gem',
    avatar: editingGem?.avatar || '🔥',
    color: $('#g-color').value || '#ff6b2b',
    tagline: $('#g-tagline').value.trim(),
    category: $('#g-category').value.trim() || 'Custom',
    model: $('#g-model').value || 'ornith:35b',
    instructions: $('#g-instructions').value.trim(),
    temperature: parseFloat($('#g-temp').value || '0.3'),
    max_tokens: parseInt($('#g-max').value || '0', 10) || 0,
    think: $('#g-think').checked,
    tools: [...document.querySelectorAll('.g-tool:checked')].map(x => x.value),
    knowledge: editingGem?.knowledge || [],
    kb_collections: [...document.querySelectorAll('.g-kb-cb:checked')].map(x => x.value),
    starters: $('#g-starters').value.split('\n').map(s => s.trim()).filter(Boolean),
    builtin: Boolean(editingGem?.builtin),
    updated_at: Math.floor(Date.now() / 1000)
  };
}

// ✨ AI Generate / Update Gem using ANY chosen model!
$('#btn-gem-generate').onclick = async () => {
  const description = $('#g-gen-prompt').value.trim();
  if (!description) { $('#g-gen-prompt').focus(); return; }
  const genModel = $('#g-gen-model').value || $('#g-model').value || 'ornith:35b';
  const btn = $('#btn-gem-generate');
  const stEl = $('#g-gen-status');
  const isUpdating = Boolean((editingGem?.id || $('#g-instructions').value.trim()) && $('#g-name').value.trim());
  btn.disabled = true; btn.textContent = isUpdating ? 'Updating…' : 'Generating…';
  stEl.style.display = 'block'; stEl.style.color = 'var(--text-dim)';
  stEl.textContent = `Asking ${genModel} to ${isUpdating ? 'update' : 'design'} this Gem…`;
  try {
    const payload = { model: genModel, description };
    if (isUpdating) payload.current_gem = collectGemFromForm();
    const res = await fetch(originUrl + '/kiln/agents/generate', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload)
    }).then(r => r.json());
    if (res.error) throw new Error(res.error.message || 'Generation failed');
    const g = res.gem || {};
    if (g.name) $('#g-name').value = g.name;
    if (g.tagline) $('#g-tagline').value = g.tagline;
    if (g.category) $('#g-category').value = g.category;
    if (g.avatar) { editingGem.avatar = g.avatar; renderEmojiRow(g.avatar); }
    if (g.color && /^#[0-9a-fA-F]{6}$/.test(g.color)) $('#g-color').value = g.color;
    if (g.instructions) $('#g-instructions').value = g.instructions;
    if (typeof g.temperature === 'number') $('#g-temp').value = String(g.temperature);
    if (typeof g.max_tokens === 'number') $('#g-max').value = String(g.max_tokens);
    if (typeof g.think === 'boolean') $('#g-think').checked = g.think;
    if (Array.isArray(g.tools)) {
      document.querySelectorAll('.g-tool').forEach(cb => cb.checked = g.tools.includes(cb.value));
    }
    if (Array.isArray(g.starters) && g.starters.length) {
      $('#g-starters').value = g.starters.join('\n');
    }
    // Pin the selected generator model when creating a brand-new Gem
    if (!isUpdating && $('#g-model').querySelector(`option[value="${CSS.escape(genModel)}"]`)) {
      $('#g-model').value = genModel;
    }
    stEl.style.color = 'var(--ok)';
    stEl.textContent = `✓ ${isUpdating ? 'Updated' : 'Generated'} using ${res.model || genModel}. Test it in the Live Sandbox on the right, then click Save Gem!`;
    $('#g-gen-prompt').value = '';
  } catch (e) {
    stEl.style.color = 'var(--err)';
    stEl.textContent = `Error: ${e.message}`;
  } finally {
    btn.disabled = false;
    updateAiGemModeLabels();
  }
};
$('#g-gen-prompt').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); if (e.isComposing || e.keyCode === 229) return; $('#btn-gem-generate').click(); }
});

$('#btn-gem-save').onclick = async () => {
  const payload = collectGemFromForm();
  const r = await fetch(originUrl + '/kiln/agents', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) }).then(x => x.json());
  await loadAgents();
  if (r.agent) selectGemForEdit(r.agent);
  const b = $('#btn-gem-save'); b.textContent = 'Saved ✓'; setTimeout(() => b.textContent = 'Save Gem', 1200);
};
$('#btn-gem-delete').onclick = async () => {
  if (!editingGem?.id) { createNewGemDraft(); return; }
  await fetch(originUrl + '/kiln/agents/' + encodeURIComponent(editingGem.id), { method: 'DELETE' });
  editingGem = null; await loadAgents();
};
$('#btn-gem-chat').onclick = async () => {
  const payload = collectGemFromForm();
  const r = await fetch(originUrl + '/kiln/agents', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) }).then(x => x.json());
  await loadAgents();
  if (r.agent) startChatWithGem(r.agent);
};
$('#btn-gem-copy-id').onclick = () => {
  const id = editingGem?.id || 'custom';
  navigator.clipboard.writeText('gem:' + id);
  const b = $('#btn-gem-copy-id'); b.textContent = 'Copied!'; setTimeout(() => b.textContent = 'Copy API Model', 1200);
};
$('#btn-gem-warm').onclick = async () => {
  if (!editingGem?.id) { showToast('Save your Gem first to pre-warm its NVMe prefix cache.', 'err'); return; }
  const b = $('#btn-gem-warm'); b.disabled = true; b.textContent = 'Warming…';
  try {
    const r = await fetch(originUrl + '/kiln/agents/' + encodeURIComponent(editingGem.id) + '/warm', { method: 'POST' }).then(x => x.json());
    b.textContent = `Cached (${r.warm_ms || 0}ms)`; showToast(`Gem NVMe KV cached (${r.warm_ms || 0}ms)`, 'ok'); setTimeout(() => b.textContent = 'Warm NVMe Cache', 1800);
  } finally { b.disabled = false; }
};

// ✨ Enhance Instructions (standalone prompt polisher)
$('#btn-gem-enhance').onclick = async () => {
  const draft = $('#g-instructions').value.trim() || $('#g-tagline').value.trim();
  if (!draft) { showToast('Write a brief draft sentence first, then click Enhance!', 'err'); return; }
  const b = $('#btn-gem-enhance'); b.disabled = true; b.textContent = 'Enhancing…';
  try {
    const r = await fetch(originUrl + '/kiln/agents/enhance', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: $('#g-name').value.trim() || 'Custom Gem', draft, model: $('#g-gen-model').value || $('#g-model').value })
    }).then(x => x.json());
    if (r.instructions) $('#g-instructions').value = r.instructions;
  } finally { b.disabled = false; b.textContent = '✨ Enhance Instructions'; }
};

// Knowledge file drag & drop
async function addKnowledgeFiles(fileList) {
  if (!editingGem) return;
  editingGem.knowledge = editingGem.knowledge || [];
  for (const f of fileList) {
    if (editingGem.knowledge.length >= 10) break;
    const content = (await f.text()).slice(0, 48000);
    editingGem.knowledge.push({ id: 'k_' + Date.now() + '_' + Math.random().toString(36).slice(2, 6), name: f.name, content, bytes: content.length });
  }
  renderKnowledgeDocs();
}
$('#g-dropzone').onclick = () => $('#g-kfile-input').click();
$('#g-kfile-input').onchange = (e) => { addKnowledgeFiles(e.target.files); e.target.value = ''; };
$('#g-dropzone').ondragover = (e) => { e.preventDefault(); $('#g-dropzone').style.borderColor = 'var(--fire-2)'; };
$('#g-dropzone').ondragleave = () => { $('#g-dropzone').style.borderColor = ''; };
$('#g-dropzone').ondrop = (e) => { e.preventDefault(); $('#g-dropzone').style.borderColor = ''; addKnowledgeFiles(e.dataTransfer.files); };

// Right-hand Live Gem Sandbox
function renderPreviewMsgs() {
  const box = $('#preview-msgs'); box.replaceChildren();
  if (!previewMsgs.length) {
    const d = document.createElement('div');
    d.style.cssText = 'color:var(--text-muted);font-size:12.5px;margin:auto;text-align:center;padding:16px';
    d.textContent = 'Test your Gem live here. Changes in the editor take effect immediately.';
    box.appendChild(d); return;
  }
  for (const m of previewMsgs) {
    const d = document.createElement('div');
    d.style.cssText = m.role === 'user'
      ? 'align-self:flex-end;background:color-mix(in srgb,var(--fire-2) 20%,transparent);border:1px solid color-mix(in srgb,var(--fire-2) 38%,transparent);padding:7px 11px;border-radius:10px;max-width:88%;font-size:13px'
      : 'background:var(--bg-card);border:1px solid var(--border);padding:8px 11px;border-radius:10px;font-size:13px';
    if (m.role === 'assistant') renderMarkdownSafe(d, m.content); else d.textContent = m.content;
    box.appendChild(d);
  }
  box.scrollTop = box.scrollHeight;
}
$('#btn-prev-reset').onclick = () => { previewMsgs = []; renderPreviewMsgs(); };
async function sendPreview() {
  const inp = $('#prev-input'); const text = inp.value.trim(); if (!text) return;
  inp.value = '';
  const draft = collectGemFromForm();
  previewMsgs.push({ role: 'user', content: text });
  const am = { role: 'assistant', content: '…' }; previewMsgs.push(am);
  renderPreviewMsgs();
  let sys = draft.instructions;
  if (draft.knowledge?.length) {
    sys += '\n\n## Reference Knowledge\n' + draft.knowledge.map(k => `### ${k.name}\n${k.content}`).join('\n');
  }
  const msgs = [...(sys ? [{ role: 'system', content: sys }] : []), ...previewMsgs.slice(0, -1)];
  try {
    const res = await streamCompletion({
      model: draft.model, messages: msgs, temperature: draft.temperature, max_tokens: draft.max_tokens || 0, think: draft.think,
      onUpdate: ({ content }) => { am.content = content; renderPreviewMsgs(); }
    });
    am.content = res.content; renderPreviewMsgs();
  } catch (e) { am.content = 'Error: ' + e.message; renderPreviewMsgs(); }
}
$('#btn-prev-send').onclick = sendPreview;
$('#prev-input').addEventListener('keydown', (e) => { if (e.key === 'Enter') sendPreview(); });

'use strict';

// ============ LOCAL KNOWLEDGE BASE (BM25 RAG STUDIO) ============
let activeKbId = null;

async function loadKbCollections() {
  try {
    const r = await fetch(originUrl + '/kiln/kb').then(x => x.json());
    allKbCollections = r.collections || [];
    renderKbList();
    populateChatKbSelector();
    if (typeof renderGemKbCheckboxes === 'function') renderGemKbCheckboxes();
    if (activeKbId && !allKbCollections.some(c => c.id === activeKbId)) {
      activeKbId = allKbCollections[0]?.id || null;
    }
    if (!activeKbId && allKbCollections.length) activeKbId = allKbCollections[0].id;
    if (activeKbId) await loadActiveKbDetail();
    else renderKbDetail(null);
  } catch {}
}

function populateChatKbSelector() {
  const sel = $('#chat-kb-select');
  if (!sel) return;
  const cur = typeof currentChat === 'function' ? (currentChat().kbId || '') : (sel.value || '');
  sel.replaceChildren();
  sel.add(new Option('📚 No KB', '', false, cur === ''));
  if (allKbCollections.length > 1) {
    sel.add(new Option('📚 All Knowledge Bases', '__all__', false, cur === '__all__'));
  }
  for (const c of allKbCollections) {
    sel.add(new Option(`📚 ${c.name} (${c.doc_count} docs)`, c.id, false, c.id === cur));
  }
}

function renderKbList() {
  const wrap = $('#kb-col-list');
  if (!wrap) return;
  wrap.replaceChildren();
  if ($('#kb-count')) $('#kb-count').textContent = String(allKbCollections.length);
  if (!allKbCollections.length) {
    const empty = document.createElement('div');
    empty.style.cssText = 'color:var(--text-muted);font-size:12.5px;padding:10px;text-align:center';
    empty.textContent = 'No Knowledge Bases yet. Create one above to index local docs, code, or web pages!';
    wrap.appendChild(empty);
    return;
  }
  for (const c of allKbCollections) {
    const card = document.createElement('div');
    card.className = 'gem-card' + (c.id === activeKbId ? ' active' : '');
    const av = document.createElement('div'); av.className = 'gc-av'; av.textContent = '📚';
    av.style.background = 'rgba(56,189,248,0.16)';
    const body = document.createElement('div'); body.style.minWidth = '0';
    const nm = document.createElement('div'); nm.className = 'gc-name'; nm.textContent = c.name;
    const tg = document.createElement('div'); tg.className = 'gc-tag'; tg.textContent = c.description || 'Local RAG collection';
    const mt = document.createElement('div'); mt.className = 'gc-meta';
    const vecTag = c.vector_chunks > 0 ? ` · ⚡ ${c.vector_chunks} vec` : '';
    mt.textContent = `${c.doc_count} doc(s) · ${c.chunk_count} chunks${vecTag} · ${(c.total_bytes / 1024).toFixed(1)} KB`;
    body.append(nm, tg, mt);
    card.append(av, body);
    card.onclick = () => { activeKbId = c.id; renderKbList(); loadActiveKbDetail(); };
    wrap.appendChild(card);
  }
}

async function loadActiveKbDetail() {
  if (!activeKbId) { renderKbDetail(null); return; }
  try {
    const col = await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(activeKbId)}`).then(x => x.json());
    if (col.error) { renderKbDetail(null); return; }
    renderKbDetail(col);
  } catch { renderKbDetail(null); }
}

function renderKbDetail(col) {
  const emptyEl = $('#kb-detail-empty');
  const mainEl = $('#kb-detail-main');
  if (!emptyEl || !mainEl) return;
  if (!col) {
    emptyEl.style.display = 'block';
    mainEl.style.display = 'none';
    return;
  }
  emptyEl.style.display = 'none';
  mainEl.style.display = 'flex';
  $('#kb-title').textContent = col.name;
  const vecCount = col.summary?.vector_chunks || 0;
  const chunkCount = col.summary?.chunk_count || 0;
  const vecInfo = vecCount > 0
    ? `⚡ Hybrid (${vecCount}/${chunkCount} vectors${col.summary?.embedding_model ? ' · ' + col.summary.embedding_model : ''})`
    : 'BM25 lexical (click ⚡ Embed Vectors for Hybrid)';
  $('#kb-meta').textContent = `ID: ${col.id} · ${col.summary?.doc_count || 0} document(s) · ${chunkCount} chunks · ${vecInfo} · ${((col.summary?.total_bytes || 0) / 1024).toFixed(1)} KB`;

  const docsEl = $('#kb-docs-list');
  docsEl.replaceChildren();
  const docs = col.docs || [];
  if (!docs.length) {
    const d = document.createElement('div');
    d.style.cssText = 'color:var(--text-muted);font-size:12.5px;padding:12px;border:1px dashed var(--border);border-radius:9px;text-align:center';
    d.textContent = 'No documents indexed yet. Drop files or ingest a URL above.';
    docsEl.appendChild(d);
    return;
  }
  for (const doc of docs) {
    const row = document.createElement('div');
    row.style.cssText = 'padding:10px 12px;border:1px solid var(--border);border-radius:10px;background:var(--bg);display:flex;flex-direction:column;gap:5px';
    const top = document.createElement('div'); top.className = 'row between wrap';
    const left = document.createElement('div'); left.style.minWidth = '0';
    const nm = document.createElement('strong'); nm.style.cssText = 'font-family:var(--mono);font-size:12.5px'; nm.textContent = `📄 ${doc.name}`;
    const info = document.createElement('span'); info.style.cssText = 'font-size:11px;color:var(--text-muted);margin-left:8px;font-family:var(--mono)';
    info.textContent = `${doc.chunk_count} chunks · ${(doc.bytes / 1024).toFixed(1)} KB${doc.source && doc.source !== 'upload' ? ' · ' + doc.source : ''}`;
    left.append(nm, info);
    const del = document.createElement('button'); del.className = 'btn sm danger'; del.textContent = 'Remove';
    del.onclick = async () => {
      await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(col.id)}/docs/${encodeURIComponent(doc.id)}`, { method: 'DELETE' });
      showToast(`Removed ${doc.name}`);
      await loadKbCollections();
    };
    top.append(left, del);
    const prev = document.createElement('div');
    prev.style.cssText = 'font-size:11.5px;color:var(--text-dim);line-height:1.45;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
    prev.textContent = doc.preview || '';
    row.append(top, prev);
    docsEl.appendChild(row);
  }
}

$('#btn-kb-create').onclick = async () => {
  const name = ($('#kb-new-name').value || '').trim();
  const description = ($('#kb-new-desc').value || '').trim();
  if (!name) { $('#kb-new-name').focus(); return; }
  const btn = $('#btn-kb-create'); btn.disabled = true;
  try {
    const r = await fetch(originUrl + '/kiln/kb', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name, description }),
    }).then(x => x.json());
    if (r.error) throw new Error(r.error.message || 'Create failed');
    $('#kb-new-name').value = ''; $('#kb-new-desc').value = '';
    activeKbId = r.id;
    showToast(`Created Knowledge Base "${r.name}"`, 'ok');
    await loadKbCollections();
  } catch (e) {
    showToast(e.message, 'err');
  } finally { btn.disabled = false; }
};

$('#btn-kb-embed')?.addEventListener('click', async () => {
  if (!activeKbId) return;
  const btn = $('#btn-kb-embed'); btn.disabled = true; btn.textContent = 'Embedding…';
  try {
    const r = await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(activeKbId)}/embed`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({}),
    }).then(x => x.json());
    if (r.error) throw new Error(r.error.message || 'Embedding failed');
    showToast(`Embedded ${r.embedded_chunks || 0} chunk(s) with ${r.embedding_model || 'local model'}`, 'ok');
    await loadKbCollections();
  } catch (e) {
    showToast('Hybrid embed: ' + e.message, 'err');
  } finally { btn.disabled = false; btn.textContent = '⚡ Embed Vectors'; }
});

$('#btn-kb-delete').onclick = async () => {
  if (!activeKbId) return;
  await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(activeKbId)}`, { method: 'DELETE' });
  showToast('Knowledge Base deleted');
  activeKbId = null;
  await loadKbCollections();
};

$('#btn-kb-chat').onclick = () => {
  if (!activeKbId) return;
  const chat = currentChat();
  chat.kbId = activeKbId;
  saveChats();
  populateChatKbSelector();
  if ($('#chat-kb-select')) $('#chat-kb-select').value = activeKbId;
  switchTab('chat');
  showToast('Knowledge Base attached to Chat!', 'ok');
  $('#prompt-input')?.focus();
};

async function ingestKbFiles(fileList) {
  if (!activeKbId || !fileList?.length) return;
  let okCount = 0;
  for (const f of fileList) {
    try {
      const content = await f.text();
      if (!content.trim()) continue;
      const r = await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(activeKbId)}/docs`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ name: f.name, content, source: 'upload' }),
      }).then(x => x.json());
      if (r.ok) okCount++;
    } catch {}
  }
  if (okCount) {
    showToast(`Indexed ${okCount} file(s) into Knowledge Base`, 'ok');
    await loadKbCollections();
  }
}

$('#kb-dropzone').onclick = () => $('#kb-file-input').click();
$('#kb-file-input').onchange = (e) => { ingestKbFiles(e.target.files); e.target.value = ''; };
$('#kb-dropzone').ondragover = (e) => { e.preventDefault(); $('#kb-dropzone').style.borderColor = 'var(--fire-2)'; };
$('#kb-dropzone').ondragleave = () => { $('#kb-dropzone').style.borderColor = ''; };
$('#kb-dropzone').ondrop = (e) => { e.preventDefault(); $('#kb-dropzone').style.borderColor = ''; ingestKbFiles(e.dataTransfer.files); };

$('#btn-kb-add-url').onclick = async () => {
  if (!activeKbId) return;
  const url = ($('#kb-url-input').value || '').trim();
  if (!url) { $('#kb-url-input').focus(); return; }
  const btn = $('#btn-kb-add-url'); btn.disabled = true; btn.textContent = 'Fetching…';
  try {
    const r = await fetch(`${originUrl}/kiln/kb/${encodeURIComponent(activeKbId)}/url`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ url }),
    }).then(x => x.json());
    if (r.error) throw new Error(r.error.message || 'URL ingest failed');
    $('#kb-url-input').value = '';
    showToast(`Indexed ${r.doc?.name || url} (${r.doc?.chunk_count || 0} chunks)`, 'ok');
    await loadKbCollections();
  } catch (e) {
    showToast('URL error: ' + e.message, 'err');
  } finally { btn.disabled = false; btn.textContent = '🌐 Ingest URL'; }
};

$('#btn-kb-test').onclick = async () => {
  const q = ($('#kb-test-query').value || '').trim();
  if (!q) return;
  const out = $('#kb-test-results');
  out.replaceChildren();
  const cols = activeKbId ? [activeKbId] : [];
  try {
    const r = await fetch(originUrl + '/kiln/kb/query', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ query: q, collections: cols, top_k: 5 }),
    }).then(x => x.json());
    const hits = r.hits || [];
    if (!hits.length) {
      const d = document.createElement('div'); d.style.cssText = 'color:var(--text-muted);font-size:12.5px';
      d.textContent = 'No matching chunks found for that query.';
      out.appendChild(d); return;
    }
    for (const h of hits) {
      const card = document.createElement('div');
      card.style.cssText = 'padding:9px 11px;border:1px solid var(--border-hi);border-radius:9px;background:var(--bg)';
      const head = document.createElement('div'); head.className = 'row between wrap'; head.style.marginBottom = '4px';
      const src = document.createElement('span'); src.style.cssText = 'font-family:var(--mono);font-size:11.5px;color:var(--fire-1);font-weight:600';
      src.textContent = `[Source: ${h.doc_name}#${h.chunk_index + 1}]`;
      const sc = document.createElement('span'); sc.className = 'doc-pill ok';
      const modeLbl = (h.match_mode || (r.hybrid ? 'hybrid' : 'bm25')).toUpperCase();
      sc.textContent = `${modeLbl} ${h.score.toFixed(2)}`;
      head.append(src, sc);
      const txt = document.createElement('div');
      txt.style.cssText = 'font-size:12px;color:var(--text-dim);line-height:1.5;white-space:pre-wrap;max-height:140px;overflow:auto';
      txt.textContent = h.text;
      card.append(head, txt);
      out.appendChild(card);
    }
  } catch (e) {
    showToast('Query failed: ' + e.message, 'err');
  }
};
$('#kb-test-query').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); if (e.isComposing || e.keyCode === 229) return; $('#btn-kb-test').click(); }
});

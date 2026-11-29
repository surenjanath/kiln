'use strict';

// ============ MODELS, DASHBOARD, TUNER, DOCTOR, HF HUB, ABOUT & BOOT ============
async function loadModels() {
  const [r, cfgRes] = await Promise.all([
    fetch(originUrl + '/kiln/models').then(x => x.json()),
    fetch(originUrl + '/kiln/config').then(x => x.json()).catch(() => ({})),
  ]);
  allModels = r.models || [];
  const cfgDef = cfgRes?.config?.server?.default_model || '';
  if (cfgDef) {
    userDefaultModel = cfgDef;
    localStorage.setItem('kiln_default_model', cfgDef);
  }
  const servable = allModels.filter(m => m.servable);
  const preferredDefault = userDefaultModel
    || localStorage.getItem('kiln_model')
    || servable.find(m => m.loaded)?.name
    || servable[0]?.name
    || '';

  for (const selId of ['#model-select', '#g-model', '#g-gen-model', '#swarm-orch-model', '#pref-default-model', '#batch-model']) {
    const sel = $(selId); if (!sel) continue;
    const prev = selId === '#pref-default-model'
      ? (userDefaultModel || preferredDefault)
      : (sel.value || preferredDefault);
    sel.replaceChildren();
    for (const m of servable) {
      const mlxTag = m.backend === 'ollama_mlx' ? ' · ⚡ MLX' : m.backend === 'mlx_lm' ? ' · MLX-HF' : '';
      const tag = mlxTag || (m.is_moe ? ' · MoE Fast' : '');
      const star = m.name === userDefaultModel ? '★ ' : '';
      const label = `${star}${m.loaded ? '● ' : ''}${m.name} (${(m.size / 1e9).toFixed(1)} GB${tag})`;
      sel.add(new Option(label, m.name, false, m.name === prev));
    }
    if (!sel.value && servable.length) sel.value = servable[0].name;
  }
  const wSel = $('#swarm-worker-model');
  if (wSel) {
    const prevW = wSel.value || '';
    wSel.replaceChildren();
    wSel.add(new Option('Same as Orchestrator (Shared KV)', '', false, prevW === ''));
    for (const m of servable) {
      const tag = m.is_moe ? ' · MoE Fast' : (m.size < 4e9 ? ' · Fast' : '');
      const label = `${m.loaded ? '● ' : ''}${m.name} (${(m.size / 1e9).toFixed(1)} GB${tag})`;
      wSel.add(new Option(label, m.name, false, m.name === prevW));
    }
  }
  if ($('#pref-preload-default') && Array.isArray(cfgRes?.config?.server?.preload)) {
    $('#pref-preload-default').checked = cfgRes.config.server.preload.length > 0 || !cfgDef;
  }
  if ($('#pref-allow-shell')) {
    $('#pref-allow-shell').checked = Boolean(cfgRes?.config?.server?.allow_shell_exec);
  }
  if ($('#pref-resp-cache')) {
    $('#pref-resp-cache').checked = Boolean(cfgRes?.config?.server?.response_cache);
  }
  if (typeof updateSwarmHint === 'function') updateSwarmHint();
  updateModelMeta();
  populateArenaSelectors();
}

function updateModelMeta() {
  const m = allModels.find(x => x.name === $('#model-select').value);
  if (!m) return;
  localStorage.setItem('kiln_model', m.name);
  $('#model-meta').textContent = [m.arch, m.quant, m.is_moe ? 'MoE' : 'Dense', m.loaded ? 'LOADED' : 'idle'].filter(Boolean).join(' · ');
  const starBtn = $('#btn-set-default-model');
  if (starBtn) {
    const isDef = m.name === userDefaultModel;
    starBtn.classList.toggle('is-default', isDef);
    starBtn.textContent = isDef ? '★ Default' : '☆ Set Default';
  }
}
$('#model-select').onchange = updateModelMeta;
$('#btn-set-default-model').onclick = () => {
  const name = $('#model-select')?.value;
  if (name) saveDefaultModel(name, $('#pref-preload-default')?.checked !== false);
};
$('#btn-pref-save-default').onclick = () => {
  const name = $('#pref-default-model')?.value;
  if (name) saveDefaultModel(name, $('#pref-preload-default')?.checked !== false);
};
$('#pref-allow-shell')?.addEventListener('change', async (e) => {
  const enabled = Boolean(e.target.checked);
  try {
    const r = await fetch(originUrl + '/kiln/config/server', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ allow_shell_exec: enabled }),
    });
    if (!r.ok) throw new Error(await r.text());
    showToast(enabled ? 'Sandbox shell execution enabled (OS-jailed, no network)' : 'Sandbox shell execution disabled', 'ok');
  } catch (err) {
    e.target.checked = !enabled;
    showToast('Failed to update shell exec setting: ' + err.message, 'err');
  }
});

$('#pref-resp-cache')?.addEventListener('change', async (e) => {
  const enabled = Boolean(e.target.checked);
  try {
    const r = await fetch(originUrl + '/kiln/config/server', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ response_cache: enabled }),
    });
    if (!r.ok) throw new Error(await r.text());
    showToast(enabled ? 'Deterministic Response Cache (temp=0) enabled' : 'Deterministic Response Cache disabled', 'ok');
  } catch (err) {
    e.target.checked = !enabled;
    showToast('Failed to update response cache: ' + err.message, 'err');
  }
});

$('#btn-warm').onclick = async () => {
  const name = $('#model-select').value; if (!name) return;
  const btn = $('#btn-warm'); btn.disabled = true; btn.textContent = 'Warming…';
  try {
    const r = await fetch(originUrl + '/kiln/warm', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ model: name, prefetch: true, load: true }) }).then(x => x.json());
    btn.textContent = `Ready (${r.load_ms}ms)`;
    await Promise.all([loadModels(), refreshStatus()]);
    setTimeout(() => btn.textContent = 'Warm / Load', 1600);
  } finally { btn.disabled = false; }
};
$('#btn-unload').onclick = async () => {
  const name = $('#model-select').value; if (!name) return;
  await fetch(originUrl + '/kiln/stop', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ model: name }) });
  await Promise.all([loadModels(), refreshStatus()]);
};

async function refreshStatus() {
  try {
    const st = await fetch(originUrl + '/kiln/status').then(x => x.json());
    $('#hdr-ver').textContent = 'v' + st.version;
    const loaded = st.loaded || [];
    const busy = loaded.some(b => b.inflight > 0);
    $('#hdr-dot').className = 'dot ' + (busy ? 'hot' : 'live');
    $('#hdr-text').textContent = loaded.length ? `${loaded[0].model}${loaded.length > 1 ? ` +${loaded.length - 1}` : ''}` : 'ready (idle)';
    const rss = (st.memory_rss_bytes || st.memory_estimated_bytes || 0) / 1e9;
    const budget = (st.memory_budget_bytes || 1) / 1e9;
    $('#hdr-mem').textContent = `${rss.toFixed(1)} / ${budget.toFixed(0)} GB`;
    if (st.default_model) {
      userDefaultModel = st.default_model;
      localStorage.setItem('kiln_default_model', st.default_model);
    }
    if (st.power) {
      serverPowerState = st.power;
      const pEl = $('#hdr-power');
      if (pEl) {
        if (st.power.on_battery) {
          pEl.style.display = 'inline-flex';
          pEl.textContent = `🔋 ${st.power.battery_pct ?? '?'}% Battery · GPU throttled`;
        } else {
          pEl.style.display = 'none';
        }
      }
      if (typeof updateSwarmHint === 'function') updateSwarmHint();
    }
    if ($('#view-dash').classList.contains('active')) renderDashboard(st);
    if ($('#view-swarm').classList.contains('active') && (swarmState.phase === 'idle' || swarmState.phase === 'done')) renderSwarmLivebar();
  } catch {
    $('#hdr-dot').className = 'dot'; $('#hdr-text').textContent = 'offline';
  }
}

async function refreshDashboard() {
  const [st, tracesRes, cache] = await Promise.all([
    fetch(originUrl + '/kiln/status').then(x => x.json()),
    fetch(originUrl + '/kiln/traces').then(x => x.json()).catch(() => ({ traces: [] })),
    fetch(originUrl + '/kiln/cache').then(x => x.json()),
  ]);
  await loadModels();
  renderDashboard(st, tracesRes, cache);
}

function renderDashboard(st, reqs, cache) {
  const rss = (st.memory_rss_bytes || st.memory_estimated_bytes || 0) / 1e9;
  const budget = (st.memory_budget_bytes || 1) / 1e9;
  $('#d-mem').textContent = rss.toFixed(1) + ' GB';
  const llamaVer = (st.llama_server?.version || '').split('(')[0].trim();
  $('#d-mem-sub').textContent = `of ${budget.toFixed(1)} GB budget${llamaVer ? ' · llama.cpp ' + llamaVer : ''}`;
  $('#d-mem-bar').style.width = Math.min(100, (rss / budget) * 100) + '%';

  const loaded = st.loaded || [];
  let pt = 0, ct = 0, gen = 0, tpsSum = 0, tpsCnt = 0, radixHits = 0, slotHits = 0;
  for (const b of loaded) {
    pt += b.telemetry?.prompt_tokens || 0; ct += b.telemetry?.cached_tokens || 0; gen += b.telemetry?.completion_tokens || 0;
    radixHits += b.telemetry?.radix_prefix_hits || 0;
    slotHits += b.telemetry?.slot_session_hits || 0;
    if (b.telemetry?.avg_decode_tps > 0) { tpsSum += b.telemetry.avg_decode_tps; tpsCnt++; }
  }
  const ec = st.embed_cache || { entries: 0, hits: 0, misses: 0 };
  $('#d-cache').textContent = (pt > 0 ? (ct / pt) * 100 : 0).toFixed(1) + '%';
  const cacheExtra = radixHits || slotHits ? ` · ${slotHits} slot / ${radixHits} radix hits` : '';
  $('#d-cache-sub').textContent = `${ct.toLocaleString()} / ${pt.toLocaleString()} tokens cached${cacheExtra}`;
  $('#d-tps').textContent = (tpsCnt ? tpsSum / tpsCnt : 0).toFixed(1);
  $('#d-tps-sub').textContent = `tok/s · ${gen.toLocaleString()} generated` + (ec.entries ? ` · Embed LRU ${ec.hits}/${ec.hits + ec.misses} (${ec.entries})` : '');
  const aboutEl = $('#d-about-meta');
  if (aboutEl && st.version) {
    const builtStr = st.built_at ? new Date(st.built_at * 1000).toLocaleString() : 'dev';
    aboutEl.textContent = [
      `Kiln v${st.version}`,
      st.commit ? `commit ${st.commit}` : null,
      `built ${builtStr}`,
      st.os && st.arch ? `${st.os}/${st.arch}` : null,
      st.llama_server?.version ? `llama.cpp ${st.llama_server.version}` : null
    ].filter(Boolean).join(' · ');
  }

  const recBanner = $('#d-recovery-banner');
  if (recBanner) {
    const activeAlerts = (st.recovery || []).filter(r => r.state && r.state !== 'healthy');
    if (activeAlerts.length) {
      recBanner.style.display = 'block';
      recBanner.textContent = activeAlerts.map(r =>
        `${r.model}: ${r.state} (${r.total_restarts || 0} restart(s)${r.retry_in_secs ? `, retry in ${r.retry_in_secs}s` : ''})`
      ).join('  ·  ');
    } else {
      recBanner.style.display = 'none';
    }
  }

  const beWrap = $('#d-backends'); beWrap.replaceChildren();
  if (!loaded.length) { beWrap.textContent = 'No models loaded.'; }
  else {
    for (const b of loaded) {
      const box = document.createElement('div');
      box.style.cssText = 'padding:12px;border:1px solid var(--border);border-radius:10px;background:var(--bg);margin-bottom:8px';
      const head = document.createElement('div'); head.className = 'row between wrap';
      const title = document.createElement('strong'); title.style.fontFamily = 'var(--mono)'; title.style.fontSize = '12.5px';
      const hTag = b.health_state && b.health_state !== 'healthy' ? ` · ${b.health_state}` : '';
      const qTag = b.queued_waiters > 0 ? ` · ${b.queued_waiters} queued` : '';
      const rTag = b.restarts > 0 ? ` · ${b.restarts} restart(s)` : '';
      title.textContent = `${b.model} · :${b.port} · ${((b.rss_bytes || b.profile.est_bytes) / 1e9).toFixed(1)} GB RSS · KV ${b.profile.kv_type} · spec ${b.profile.spec_type}${hTag}${qTag}${rTag}`;
      const stopBtn = document.createElement('button'); stopBtn.className = 'btn sm danger'; stopBtn.textContent = 'Unload';
      stopBtn.onclick = async () => { await fetch(originUrl + '/kiln/stop', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ model: b.model }) }); refreshDashboard(); };
      head.append(title, stopBtn);
      const sgrid = document.createElement('div'); sgrid.className = 'slots-grid';
      for (const s of (b.slots || [])) {
        const sp = document.createElement('span');
        sp.className = 'slot-pill' + (s.busy ? ' busy' : s.has_session ? ' pinned' : '');
        sp.textContent = `Slot ${s.id}: ${s.busy ? 'GENERATING' : s.has_session ? 'pinned' : 'empty'}`;
        sgrid.appendChild(sp);
      }
      box.append(head, sgrid); beWrap.appendChild(box);
    }
  }

  const mb = $('#d-models-body'); mb.replaceChildren();
  for (const m of allModels) {
    const tr = document.createElement('tr');
    const td1 = document.createElement('td'); td1.className = 'mono truncate'; td1.title = m.name; td1.textContent = m.name;
    const td2 = document.createElement('td'); td2.className = 'mono nowrap'; td2.textContent = (m.size / 1e9).toFixed(1) + ' GB';
    const td3 = document.createElement('td'); td3.className = 'nowrap'; td3.textContent = (m.arch || '—') + (m.is_moe ? ' (MoE)' : '');
    const td4 = document.createElement('td'); td4.className = 'nowrap';
    if (m.loaded) { td4.textContent = 'LOADED'; td4.style.color = 'var(--ok)'; }
    else if (m.backend === 'ollama_mlx') { td4.textContent = '⚡ MLX'; td4.style.color = 'var(--info)'; }
    else if (m.backend === 'mlx_lm') { td4.textContent = 'MLX-HF'; td4.style.color = 'var(--fire-1)'; }
    else if (m.servable) { td4.textContent = 'ready'; }
    else { td4.textContent = 'unservable'; td4.style.color = 'var(--text-muted)'; }
    const td5 = document.createElement('td'); td5.className = 'nowrap';
    if (m.servable) {
      const wrap = document.createElement('div'); wrap.className = 'tbl-acts';
      const isDef = m.name === userDefaultModel;
      const star = document.createElement('button');
      star.className = 'btn sm star-btn' + (isDef ? ' is-default' : '');
      star.textContent = isDef ? '★' : '☆';
      star.title = isDef ? 'Current Default Model' : 'Set as Default Model';
      star.onclick = async () => { await saveDefaultModel(m.name, true); refreshDashboard(); };
      wrap.appendChild(star);
      if (m.backend === 'llama_cpp' || !m.backend) {
        const btn = document.createElement('button'); btn.className = 'btn sm' + (m.loaded ? ' danger' : ''); btn.textContent = m.loaded ? 'Stop' : 'Load';
        btn.onclick = async () => { btn.disabled = true; await fetch(originUrl + (m.loaded ? '/kiln/stop' : '/kiln/warm'), { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ model: m.name, prefetch: false, load: true }) }); refreshDashboard(); };
        const tune = document.createElement('button'); tune.className = 'btn sm'; tune.textContent = 'Tune';
        tune.onclick = () => openModelTuner(m.name);
        wrap.append(btn, tune);
      } else {
        const chatBtn = document.createElement('button'); chatBtn.className = 'btn sm'; chatBtn.textContent = 'Chat';
        chatBtn.onclick = () => { $('#model-select').value = m.name; updateModelMeta(); switchTab('chat'); };
        wrap.appendChild(chatBtn);
      }
      td5.appendChild(wrap);
    }
    tr.append(td1, td2, td3, td4, td5); mb.appendChild(tr);
  }

  if (cache) {
    const files = cache.files || [];
    $('#d-disk').textContent = files.length;
    $('#d-disk-sub').textContent = `${((cache.total_bytes || 0) / 1e6).toFixed(1)} MB on NVMe SSD`;
    const cb = $('#d-cache-body'); cb.replaceChildren();
    for (const f of files) {
      const tr = document.createElement('tr');
      const a = document.createElement('td'); a.className = 'mono'; a.textContent = f.model_dir;
      const b = document.createElement('td'); b.className = 'mono'; b.textContent = f.filename;
      const c = document.createElement('td'); c.className = 'mono nowrap'; c.textContent = (f.bytes / 1e6).toFixed(1) + ' MB';
      tr.append(a, b, c); cb.appendChild(tr);
    }
  }

  if (reqs) {
    const list = (reqs.traces || reqs.requests || []);
    const rb = $('#d-reqs-body'); rb.replaceChildren();
    for (const r of list) {
      const tr = document.createElement('tr');
      tr.className = 'trace-row';
      tr.title = 'Click to inspect full prompt, KV cache breakdown, and replay';
      tr.onclick = () => openTraceInspector(r);
      const idStr = r.id ? '#' + r.id : '—';
      const eng = r.cache_source === 'response_cache' ? 'CACHE' : (r.backend || 'llama_cpp');
      [idStr, r.model, eng, String(r.slot), String(r.prompt_tokens), String(r.cached_tokens), String(r.completion_tokens), (r.tps || 0).toFixed(1) + ' t/s', r.wall_ms + 'ms'].forEach((v, i) => {
        const td = document.createElement('td');
        if (i === 0 || i >= 2) td.className = 'mono nowrap';
        if (i === 1) { td.className = 'mono truncate'; td.title = v; }
        td.textContent = v;
        tr.appendChild(td);
      });
      rb.appendChild(tr);
    }
    const pts = list.slice(0, 24).reverse().map(r => r.tps || 0);
    const svg = $('#d-spark'); svg.replaceChildren();
    if (pts.length > 1) {
      const mx = Math.max(10, ...pts);
      const d = pts.map((v, i) => `${(i / (pts.length - 1)) * 180},${26 - (v / mx) * 24}`).join(' ');
      const pl = document.createElementNS('http://www.w3.org/2000/svg', 'polyline');
      pl.setAttribute('fill', 'none'); pl.setAttribute('stroke', 'var(--fire-2)'); pl.setAttribute('stroke-width', '2'); pl.setAttribute('points', d);
      svg.appendChild(pl);
    }
  }

  const ep = $('#d-endpoints'); ep.replaceChildren();
  [
    ['OpenAI Chat', `${originUrl}/v1`],
    ['OpenAI Responses', `${originUrl}/v1/responses`],
    ['Rerank API', `${originUrl}/v1/rerank`],
    ['FIM Infill', `${originUrl}/v1/infill`],
    ['Tokenize', `${originUrl}/v1/tokenize`],
    ['Voice TTS', `${originUrl}/v1/audio/speech`],
    ['Voice STT', `${originUrl}/v1/audio/transcriptions`],
    ['Batch API', `${originUrl}/v1/batches`],
    ['Ollama', originUrl],
    ['Anthropic', `${originUrl}/v1/messages`],
    ['MCP Server', `${originUrl}/mcp`],
    ['Smart Router', 'model: "auto" | "fast" | "smart" | "code" | "embed"'],
  ].forEach(([lbl, url]) => {
    const b = document.createElement('button'); b.className = 'btn sm'; b.style.fontFamily = 'var(--mono)'; b.textContent = `${lbl}: ${url}`;
    b.onclick = () => { navigator.clipboard.writeText(url); b.textContent = 'Copied!'; setTimeout(() => b.textContent = `${lbl}: ${url}`, 1100); };
    ep.appendChild(b);
  });
}

// Live Request Trace Inspector & Replay
let inspectedTrace = null;
function openTraceInspector(tr) {
  inspectedTrace = tr;
  $('#tr-title').textContent = `Trace #${tr.id || '—'} · ${tr.model}`;
  $('#tr-meta').textContent = [
    `Engine: ${tr.backend || 'llama_cpp'}`,
    tr.routed_via ? `Routed: ${tr.routed_via}` : null,
    tr.cache_source ? `Source: ${tr.cache_source}` : null,
    `Slot: ${tr.slot}`,
    `${(tr.tps || 0).toFixed(1)} tok/s`,
    `Wall: ${tr.wall_ms}ms`,
  ].filter(Boolean).join('  ·  ');
  const pct = Number(tr.cache_hit_pct || 0);
  $('#tr-kv-lbl').textContent = `KV Cache Hit: ${pct.toFixed(1)}% (${tr.cached_tokens} cached / ${tr.prompt_tokens} new prefill)`;
  $('#tr-timing-lbl').textContent = `Load ${tr.load_ms || 0}ms · Prefill ${tr.prefill_ms || 0}ms · Decode ${tr.eval_ms || 0}ms`;
  $('#tr-kv-bar').style.width = Math.min(100, pct) + '%';
  $('#tr-prompt').textContent = tr.prompt_preview || '(no prompt captured)';
  $('#tr-resp').textContent = tr.response_preview || '(no response captured)';
  $('#dlg-trace').showModal();
}
$('#btn-tr-replay')?.addEventListener('click', () => {
  if (!inspectedTrace) return;
  const msgs = Array.isArray(inspectedTrace.messages) ? inspectedTrace.messages : [];
  const lastUser = [...msgs].reverse().find(m => m.role === 'user');
  const promptText = typeof lastUser?.content === 'string' ? lastUser.content : (inspectedTrace.prompt_preview || '');
  if (allModels.some(m => m.name === inspectedTrace.model && m.servable)) {
    $('#model-select').value = inspectedTrace.model;
    updateModelMeta();
  }
  $('#prompt-input').value = promptText;
  closeTopLayer($('#dlg-trace'));
  switchTab('chat');
  $('#prompt-input').focus();
  showToast('Trace loaded into Chat — press Enter to replay!', 'ok');
});
$('#btn-clear-traces')?.addEventListener('click', async () => {
  await fetch(originUrl + '/kiln/traces', { method: 'DELETE' });
  refreshDashboard();
});

// Parallel Batch Runner UI
let lastBatchJob = null;
$('#btn-run-batch')?.addEventListener('click', async () => {
  const model = $('#batch-model')?.value;
  const lines = ($('#batch-prompts')?.value || '').split('\n').map(s => s.trim()).filter(Boolean);
  if (!model || !lines.length) { showToast('Pick a model and enter at least 1 prompt line', 'err'); return; }
  const btn = $('#btn-run-batch');
  const stEl = $('#batch-status');
  const resEl = $('#batch-results');
  btn.disabled = true; btn.textContent = 'Running…';
  stEl.textContent = `Launching ${lines.length} prompts across ${$('#batch-conc')?.value || 4} parallel slots…`;
  resEl.style.display = 'flex';
  resEl.replaceChildren();
  try {
    const created = await fetch(originUrl + '/v1/batches', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        model,
        system: ($('#batch-sys')?.value || '').trim() || null,
        concurrency: parseInt($('#batch-conc')?.value || '4', 10) || 4,
        requests: lines.map((p, i) => ({ custom_id: `item-${i + 1}`, prompt: p })),
      }),
    }).then(x => x.json());
    if (created.error) throw new Error(created.error.message || 'Batch creation failed');
    const poll = async () => {
      const job = await fetch(`${originUrl}/v1/batches/${encodeURIComponent(created.id)}`).then(x => x.json());
      lastBatchJob = job;
      const totP = (job.total_prompt_tokens || 0) + (job.total_cached_tokens || 0);
      const kvPct = totP > 0 ? ((job.total_cached_tokens / totP) * 100).toFixed(0) : '0';
      stEl.textContent = `${job.status} · ${job.completed}/${job.total} done (${job.failed} err) · KV ${kvPct}% · ${((job.elapsed_ms || 0) / 1000).toFixed(1)}s`;
      resEl.replaceChildren();
      for (const item of (job.results || [])) {
        const box = document.createElement('div');
        box.style.cssText = 'padding:7px 10px;border-radius:8px;border:1px solid var(--border);background:var(--bg);font-size:12px';
        const hd = document.createElement('div'); hd.className = 'row between';
        const idSp = document.createElement('strong'); idSp.style.fontFamily = 'var(--mono)'; idSp.textContent = `${item.custom_id} · ${item.wall_ms}ms · ${item.cached_tokens} cached`;
        const okSp = document.createElement('span'); okSp.style.color = item.status === 'completed' ? 'var(--ok)' : 'var(--err)'; okSp.textContent = item.status;
        hd.append(idSp, okSp);
        const bd = document.createElement('div'); bd.style.cssText = 'color:var(--text-dim);margin-top:4px;white-space:pre-wrap';
        bd.textContent = item.error || item.content;
        box.append(hd, bd);
        resEl.appendChild(box);
      }
      if (job.status === 'in_progress' || job.status === 'cancelling') {
        setTimeout(poll, 700);
      } else {
        btn.disabled = false; btn.textContent = '▶ Run Batch';
        if ($('#btn-batch-export')) $('#btn-batch-export').style.display = 'inline-flex';
        refreshDashboard();
      }
    };
    poll();
  } catch (e) {
    stEl.textContent = 'Error: ' + e.message;
    btn.disabled = false; btn.textContent = '▶ Run Batch';
  }
});
$('#btn-batch-export')?.addEventListener('click', () => {
  if (!lastBatchJob?.results?.length) return;
  const jsonl = lastBatchJob.results.map(r => JSON.stringify(r)).join('\n') + '\n';
  const blob = new Blob([jsonl], { type: 'application/x-ndjson' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = `${lastBatchJob.id}.jsonl`;
  a.click();
});

// One-click Draft Speculative Speedup Benchmark inside Model Tuner
$('#btn-tune-draft-bench')?.addEventListener('click', async () => {
  const draft = ($('#t-draft')?.value || $('#t-draft-select')?.value || '').trim();
  if (!tuningModel || !draft) { showToast('Select a draft model first', 'err'); return; }
  const btn = $('#btn-tune-draft-bench');
  const out = $('#tune-draft-result');
  btn.disabled = true; btn.textContent = 'Testing…';
  out.style.display = 'block';
  out.style.color = 'var(--fire-1)';
  out.textContent = `Benchmarking ${tuningModel} baseline vs +${draft} draft…`;
  try {
    const r = await fetch(originUrl + '/kiln/benchmark/draft', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: tuningModel, draft_model: draft, apply_if_faster: false }),
    }).then(x => x.json());
    if (r.error) throw new Error(r.error.message || 'Draft benchmark failed');
    out.style.color = r.recommended ? 'var(--ok)' : 'var(--text-dim)';
    out.textContent = `Baseline ${r.baseline_tps} t/s → Draft ${r.draft_tps} t/s (${r.speedup}× · ${r.draft_accept_pct}% accepted) ${r.recommended ? '✓ Faster — click Save to keep!' : '· No speedup on this pair'}`;
  } catch (e) {
    out.style.color = 'var(--err)';
    out.textContent = 'Draft benchmark error: ' + e.message;
  } finally {
    btn.disabled = false; btn.textContent = '⚡ Test Draft';
  }
});

$('#btn-copy-mcp-cfg')?.addEventListener('click', () => {
  const cfg = JSON.stringify({
    mcpServers: {
      kiln: {
        url: `${originUrl}/mcp`,
        transport: 'streamable-http',
        headers: {
          Authorization: `Bearer ${KILN_AUTH_TOKEN || '<token from ~/.config/kiln/token>'}`,
        },
      },
    },
  }, null, 2);
  navigator.clipboard.writeText(cfg);
  showToast('Copied authenticated MCP Server config JSON!', 'ok');
});

// Per-Model Tuner & Live Auto-Benchmark
async function openModelTuner(name) {
  tuningModel = name;
  $('#tune-title').textContent = `Tune Profile — ${name}`;
  $('#tune-bench-box').style.display = 'none';
  $('#tune-bench-body').replaceChildren();
  const cfg = await fetch(originUrl + '/kiln/config').then(x => x.json());
  const ov = cfg.config?.models?.[name] || {};
  $('#t-parallel').value = ov.parallel ?? '';
  $('#t-ctx').value = ov.ctx_per_slot ?? '';
  $('#t-kv').value = ov.kv_type ?? '';
  $('#t-spec').value = ov.spec_type ?? '';
  $('#t-rea').value = ov.reasoning ?? '';
  $('#t-draft').value = ov.draft_model ?? '';
  $('#t-extra').value = (ov.extra_args || []).join(' ');

  // Populate smart Draft Model selector with smaller installed models, prioritizing
  // exact GGUF tokenizer-verified compatible drafts first!
  const dSel = $('#t-draft-select');
  if (dSel) {
    const target = allModels.find(m => m.name === name);
    const verifiedDrafts = new Set(target?.compatible_drafts || []);
    const targetArch = (target?.arch || '').toLowerCase();
    const targetSize = target?.size || Infinity;
    const candidates = allModels
      .filter(m => m.servable && !m.is_embedding && !m.is_reranker && m.name !== name && m.size < targetSize * 0.6)
      .sort((a, b) => {
        const aVer = verifiedDrafts.has(a.name) ? 0 : 1;
        const bVer = verifiedDrafts.has(b.name) ? 0 : 1;
        if (aVer !== bVer) return aVer - bVer;
        const aSame = targetArch && (a.arch || '').toLowerCase() === targetArch ? 0 : 1;
        const bSame = targetArch && (b.arch || '').toLowerCase() === targetArch ? 0 : 1;
        return aSame - bSame || a.size - b.size;
      });
    dSel.replaceChildren();
    dSel.add(new Option('None (no external draft model)', '', false, !ov.draft_model));
    for (const c of candidates) {
      const isVer = verifiedDrafts.has(c.name);
      const sameFam = targetArch && (c.arch || '').toLowerCase() === targetArch;
      const prefix = isVer ? '⚡ Verified Draft (same tokenizer) · ' : sameFam ? '⭐ Same-family · ' : '';
      const lbl = `${prefix}${c.name} (${(c.size / 1e9).toFixed(1)} GB)`;
      dSel.add(new Option(lbl, c.name, false, ov.draft_model === c.name));
    }
  }
  $('#dlg-tune').showModal();
}
$('#t-draft-select')?.addEventListener('change', (e) => {
  const v = e.target.value;
  $('#t-draft').value = v;
  if (v && (!$('#t-spec').value || $('#t-spec').value === 'none')) {
    $('#t-spec').value = 'draft-simple';
  }
});
$('#btn-tune-auto').onclick = () => {
  $('#t-parallel').value = ''; $('#t-ctx').value = ''; $('#t-kv').value = '';
  $('#t-spec').value = ''; $('#t-rea').value = ''; $('#t-draft').value = ''; $('#t-extra').value = '';
  if ($('#t-draft-select')) $('#t-draft-select').value = '';
};
$('#btn-tune-bench').onclick = async () => {
  if (!tuningModel) return;
  const btn = $('#btn-tune-bench');
  const box = $('#tune-bench-box');
  const st = $('#tune-bench-status');
  const tm = $('#tune-bench-time');
  const ins = $('#tune-bench-insight');
  const body = $('#tune-bench-body');
  btn.disabled = true; btn.textContent = 'Benchmarking…';
  box.style.display = 'block';
  st.textContent = `Benchmarking ${tuningModel} across f16 / q8_0 / q4_0 & Flash Attention…`;
  tm.textContent = 'measuring real GPU tok/s…';
  ins.textContent = 'Unloading idle models for clean GPU bandwidth measurement…';
  body.replaceChildren();
  try {
    const r = await fetch(originUrl + '/kiln/benchmark/tune', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: tuningModel })
    }).then(x => x.json());
    if (r.error) throw new Error(r.error.message || 'Benchmark failed');
    const list = r.results || [];
    st.textContent = `Benchmark Complete — ${list.length} Profiles Ranked by Decode Speed`;
    tm.textContent = `${((r.elapsed_ms || 0) / 1000).toFixed(1)}s`;
    ins.textContent = r.insight || '';
    const maxTg = Math.max(1, ...list.map(x => x.tg_tps || 0));
    body.replaceChildren();
    for (const row of list) {
      const tr = document.createElement('tr');
      const td1 = document.createElement('td');
      const titleDiv = document.createElement('div'); titleDiv.style.fontWeight = '600';
      titleDiv.textContent = row.label + (row.winner ? '  🏆 Fastest' : '');
      if (row.winner) titleDiv.style.color = 'var(--ok)';
      const noteDiv = document.createElement('div'); noteDiv.style.cssText = 'font-size:11px;color:var(--text-muted)'; noteDiv.textContent = row.note;
      td1.append(titleDiv, noteDiv);

      const td2 = document.createElement('td'); td2.className = 'mono nowrap';
      const val = document.createElement('div'); val.style.cssText = 'font-weight:700;color:var(--fire-1)'; val.textContent = `${row.tg_tps.toFixed(1)} tok/s`;
      const bar = document.createElement('div'); bar.style.cssText = 'height:5px;width:92px;background:var(--bg-elev);border-radius:99px;overflow:hidden;margin-top:3px';
      const fill = document.createElement('div'); fill.style.cssText = `height:100%;width:${Math.round((row.tg_tps / maxTg) * 100)}%;background:${row.winner ? 'var(--ok)' : 'var(--fire-2)'}`;
      bar.appendChild(fill); td2.append(val, bar);

      const td3 = document.createElement('td'); td3.className = 'mono nowrap'; td3.textContent = `${row.pp_tps.toFixed(0)} tok/s`;
      const td4 = document.createElement('td'); td4.className = 'mono nowrap'; td4.textContent = `${row.est_gb.toFixed(1)} GB`;

      const td5 = document.createElement('td'); td5.className = 'nowrap';
      const selBtn = document.createElement('button');
      selBtn.className = 'btn sm' + (row.winner ? ' fire' : '');
      selBtn.textContent = 'Use Settings';
      selBtn.onclick = () => {
        const s = row.settings || {};
        $('#t-parallel').value = s.parallel ?? '';
        $('#t-ctx').value = s.ctx_per_slot ?? '';
        $('#t-kv').value = s.kv_type ?? '';
        $('#t-spec').value = s.spec_type ?? '';
        $('#t-rea').value = s.reasoning ?? '';
        $('#t-extra').value = (s.extra_args || []).join(' ');
        body.querySelectorAll('tr').forEach(x => x.style.background = '');
        tr.style.background = 'color-mix(in srgb, var(--ok) 12%, transparent)';
        selBtn.textContent = 'Selected ✓';
        setTimeout(() => selBtn.textContent = 'Use Settings', 1600);
      };
      td5.appendChild(selBtn);
      tr.append(td1, td2, td3, td4, td5);
      body.appendChild(tr);
    }
    if (!list.length) {
      const tr = document.createElement('tr'); const td = document.createElement('td'); td.colSpan = 5;
      td.textContent = 'No benchmark results returned.'; tr.appendChild(td); body.appendChild(tr);
    }
  } catch (e) {
    st.textContent = 'Benchmark error: ' + e.message;
    tm.textContent = '';
  } finally {
    btn.disabled = false; btn.textContent = '⚡ Benchmark Settings';
  }
};
$('#btn-tune-save').onclick = async () => {
  const extraStr = ($('#t-extra').value || '').trim();
  const payload = {
    model: tuningModel,
    parallel: $('#t-parallel').value ? parseInt($('#t-parallel').value, 10) : null,
    ctx_per_slot: $('#t-ctx').value ? parseInt($('#t-ctx').value, 10) : null,
    kv_type: $('#t-kv').value || null,
    spec_type: $('#t-spec').value || null,
    reasoning: $('#t-rea').value || null,
    draft_model: $('#t-draft').value.trim() || null,
    extra_args: extraStr ? extraStr.split(/\s+/).filter(Boolean) : [],
    restart: $('#t-restart').checked,
  };
  await fetch(originUrl + '/kiln/config/model', { method: 'PUT', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) });
  $('#dlg-tune').close(); refreshDashboard();
};

// Hugging Face GGUF Search + Direct Quantization Inspector & Downloader
let hfPullPoller = null;
async function refreshHfPulls() {
  const wrap = $('#d-hf-pulls');
  if (!wrap) return;
  try {
    const r = await fetch(originUrl + '/kiln/hf/pulls').then(x => x.json());
    const pulls = r.pulls || [];
    if (!pulls.length) {
      wrap.style.display = 'none';
      if (hfPullPoller) { clearInterval(hfPullPoller); hfPullPoller = null; }
      return;
    }
    wrap.style.display = 'flex';
    wrap.replaceChildren();
    let anyActive = false;
    for (const p of pulls.slice(0, 6)) {
      if (p.status === 'downloading') anyActive = true;
      const pct = p.total_bytes > 0 ? Math.min(100, (p.downloaded_bytes / p.total_bytes) * 100) : (p.status === 'done' ? 100 : 0);
      const box = document.createElement('div');
      box.style.cssText = 'padding:8px 10px;border-radius:9px;border:1px solid var(--border-hi);background:var(--bg)';
      const head = document.createElement('div'); head.className = 'row between wrap';
      const title = document.createElement('span'); title.style.cssText = 'font-family:var(--mono);font-size:12px';
      title.textContent = `${p.repo} / ${p.filename}`;
      const right = document.createElement('div'); right.className = 'row'; right.style.gap = '6px';
      const meta = document.createElement('span'); meta.style.cssText = 'font-family:var(--mono);font-size:11px;color:var(--fire-1)';
      const mbps = (p.speed_bps / 1e6).toFixed(1);
      const dlGb = (p.downloaded_bytes / 1e9).toFixed(2);
      const totGb = p.total_bytes ? (p.total_bytes / 1e9).toFixed(2) : '?';
      meta.textContent = p.status === 'done'
        ? `✓ Ready (${dlGb} GB · ${p.model_name})`
        : p.status === 'error'
          ? `✗ ${p.error || 'Error'}`
          : p.status === 'cancelled'
            ? 'Cancelled'
            : `${dlGb}/${totGb} GB · ${pct.toFixed(0)}% · ${mbps} MB/s`;
      if (p.status === 'done') meta.style.color = 'var(--ok)';
      if (p.status === 'error') meta.style.color = 'var(--err)';
      right.appendChild(meta);
      if (p.status === 'downloading') {
        const cb = document.createElement('button'); cb.className = 'btn sm danger'; cb.textContent = 'Cancel';
        cb.onclick = async () => { await fetch(`${originUrl}/kiln/hf/pulls/${encodeURIComponent(p.id)}`, { method: 'DELETE' }); refreshHfPulls(); };
        right.appendChild(cb);
      }
      head.append(title, right);
      const bar = document.createElement('div'); bar.className = 'bar'; bar.style.marginTop = '6px';
      const fill = document.createElement('div'); fill.className = 'bar-fill'; fill.style.width = pct.toFixed(1) + '%';
      bar.appendChild(fill);
      box.append(head, bar);
      wrap.appendChild(box);
    }
    if (anyActive && !hfPullPoller) {
      hfPullPoller = setInterval(refreshHfPulls, 1000);
    } else if (!anyActive && hfPullPoller) {
      clearInterval(hfPullPoller); hfPullPoller = null;
      await loadModels();
      refreshDashboard();
      showToast('GGUF download complete — model ready!', 'ok');
    }
  } catch {}
}

$('#btn-hf-search').onclick = async () => {
  const q = $('#hf-query').value.trim(); if (!q) return;
  const tb = $('#d-hf-body'); tb.replaceChildren();
  const loading = document.createElement('tr'); const td = document.createElement('td'); td.colSpan = 4; td.textContent = 'Searching Hugging Face…'; loading.appendChild(td); tb.appendChild(loading);
  try {
    const r = await fetch(originUrl + '/kiln/hf/search?q=' + encodeURIComponent(q)).then(x => x.json());
    tb.replaceChildren();
    for (const item of (r.results || [])) {
      const tr = document.createElement('tr');
      const a = document.createElement('td'); a.className = 'mono'; a.textContent = item.id;
      const b = document.createElement('td'); b.className = 'mono nowrap'; b.textContent = (item.downloads || 0).toLocaleString();
      const c = document.createElement('td'); c.className = 'mono nowrap'; c.textContent = String(item.likes || 0);
      const d = document.createElement('td'); d.className = 'nowrap';
      const acts = document.createElement('div'); acts.className = 'row'; acts.style.gap = '4px';

      const inspectBtn = document.createElement('button'); inspectBtn.className = 'btn sm fire'; inspectBtn.textContent = '⬇ GGUFs';
      inspectBtn.onclick = async () => {
        const nextRow = tr.nextElementSibling;
        if (nextRow && nextRow.dataset.repoFiles === item.id) { nextRow.remove(); return; }
        inspectBtn.disabled = true; inspectBtn.textContent = 'Loading…';
        try {
          const fr = await fetch(originUrl + '/kiln/hf/files?repo=' + encodeURIComponent(item.id)).then(x => x.json());
          const subTr = document.createElement('tr'); subTr.dataset.repoFiles = item.id;
          const subTd = document.createElement('td'); subTd.colSpan = 4;
          subTd.style.cssText = 'background:var(--bg);padding:8px 12px';
          const files = fr.files || [];
          if (!files.length) {
            subTd.textContent = 'No .gguf files found in main branch.';
          } else {
            const list = document.createElement('div'); list.style.cssText = 'display:flex;flex-direction:column;gap:5px';
            for (const f of files.slice(0, 14)) {
              const row = document.createElement('div'); row.className = 'row between wrap';
              row.style.cssText = 'padding:5px 8px;border-radius:7px;border:1px solid var(--border);background:var(--bg-card);font-size:12px';
              const l = document.createElement('span'); l.style.fontFamily = 'var(--mono)';
              l.textContent = `${f.quant} · ${f.path} (${f.size_gb.toFixed(2)} GB)`;
              const rActs = document.createElement('div'); rActs.className = 'row'; rActs.style.gap = '6px';
              const fit = document.createElement('span'); fit.className = 'doc-pill ' + (f.fits ? 'ok' : 'warn');
              fit.textContent = f.fits ? 'Fits RAM' : 'Tight RAM';
              const dl = document.createElement('button'); dl.className = 'btn sm fire'; dl.textContent = '⬇ Download';
              dl.onclick = async () => {
                dl.disabled = true; dl.textContent = 'Starting…';
                await fetch(originUrl + '/kiln/hf/pull', {
                  method: 'POST', headers: { 'content-type': 'application/json' },
                  body: JSON.stringify({ repo: item.id, filename: f.path }),
                });
                showToast(`Downloading ${f.path}…`, 'ok');
                refreshHfPulls();
                dl.textContent = 'Queued ✓';
              };
              rActs.append(fit, dl); row.append(l, rActs); list.appendChild(row);
            }
            subTd.appendChild(list);
          }
          subTr.appendChild(subTd);
          tr.after(subTr);
        } catch (e) {
          showToast('Could not list GGUF files: ' + e.message, 'err');
        } finally {
          inspectBtn.disabled = false; inspectBtn.textContent = '⬇ GGUFs';
        }
      };

      const btn = document.createElement('button'); btn.className = 'btn sm'; btn.textContent = 'Copy Cmd';
      btn.onclick = () => { navigator.clipboard.writeText(item.ollama_pull_cmd); btn.textContent = 'Copied!'; setTimeout(() => btn.textContent = 'Copy Cmd', 1300); };
      acts.append(inspectBtn, btn); d.appendChild(acts); tr.append(a, b, c, d); tb.appendChild(tr);
    }
    if (!(r.results || []).length) { const tr = document.createElement('tr'); const td2 = document.createElement('td'); td2.colSpan = 4; td2.textContent = 'No GGUF models found.'; tr.appendChild(td2); tb.appendChild(tr); }
  } catch (e) { tb.replaceChildren(); const tr = document.createElement('tr'); const td2 = document.createElement('td'); td2.colSpan = 4; td2.textContent = 'Search error: ' + e.message; tr.appendChild(td2); tb.appendChild(tr); }
};
$('#hf-query').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); if (e.isComposing || e.keyCode === 229) return; $('#btn-hf-search').click(); }
});

$('#btn-refresh-dash').onclick = () => { refreshDashboard(); refreshHfPulls(); };
$('#btn-stop-all').onclick = async () => {
  const r = await fetch(originUrl + '/kiln/stop-all', { method: 'POST' }).then(x => x.json());
  const n = (r.stopped || []).length;
  showToast(n ? `Unloaded ${n} model(s) — GPU RAM freed` : 'No models were loaded', 'ok');
  refreshDashboard(); refreshStatus();
};
$('#btn-clear-cache').onclick = async () => { await fetch(originUrl + '/kiln/cache', { method: 'DELETE' }); showToast('NVMe prefix cache cleared'); refreshDashboard(); };

// Dependency Auto-Detect Doctor
async function refreshDoctor() {
  try {
    const doc = await fetch(originUrl + '/kiln/doctor').then(x => x.json());
    const sum = doc.summary || {};
    $('#d-doc-summary').textContent = `${sum.ok || 0} ok · ${sum.warn || 0} warn · ${sum.fail || 0} fail`;
    const body = $('#d-doctor-body'); body.replaceChildren();
    for (const c of (doc.checks || [])) {
      const tr = document.createElement('tr');
      const tdName = document.createElement('td'); tdName.style.fontWeight = '600'; tdName.textContent = c.name;
      const tdSt = document.createElement('td');
      const pill = document.createElement('span'); pill.className = 'doc-pill ' + (c.status || 'info'); pill.textContent = c.status || 'info';
      tdSt.appendChild(pill);
      const tdDet = document.createElement('td'); tdDet.className = 'mono'; tdDet.style.fontSize = '11.5px'; tdDet.textContent = c.detail || '';
      const tdAct = document.createElement('td'); tdAct.className = 'nowrap';
      if (c.fix && c.fix.id) {
        const b = document.createElement('button'); b.className = 'btn sm'; b.textContent = c.fix.label || 'Fix';
        b.onclick = async () => {
          b.disabled = true; b.textContent = 'Running…';
          const res = await fetch(originUrl + '/kiln/doctor/fix', {
            method: 'POST', headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ id: c.fix.id })
          }).then(x => x.json());
          const msg = $('#d-doc-msg');
          msg.style.display = 'block'; msg.style.color = res.ok ? 'var(--ok)' : 'var(--err)';
          msg.textContent = res.message || (res.ok ? 'Fixed.' : 'Failed.');
          await Promise.all([refreshDoctor(), refreshDashboard()]);
        };
        tdAct.appendChild(b);
      } else {
        tdAct.textContent = '—'; tdAct.style.color = 'var(--text-muted)';
      }
      tr.append(tdName, tdSt, tdDet, tdAct); body.appendChild(tr);
    }
  } catch {}
}
$('#btn-run-doctor').onclick = refreshDoctor;

// Version & GitHub Releases Update Check
let lastUpdateInfo = null;
async function checkUpdates(force = false) {
  const stEl = $('#d-update-status');
  const abBanner = $('#ab-update-banner');
  if (stEl && force) stEl.textContent = 'Checking GitHub Releases…';
  try {
    const r = await fetch(originUrl + '/kiln/update-check' + (force ? '?force=1' : '')).then(x => x.json());
    lastUpdateInfo = r;
    const badge = $('#hdr-update');
    if (r.update_available && r.latest) {
      badge.textContent = `⬆ v${r.latest}`; badge.href = r.release_url; badge.style.display = 'inline-block';
      if (stEl) {
        stEl.replaceChildren();
        const a = document.createElement('a'); a.href = r.release_url; a.target = '_blank'; a.rel = 'noopener';
        a.style.cssText = 'color:var(--ok);font-weight:600;text-decoration:underline';
        a.textContent = `Update available: v${r.latest} (current v${r.current})`;
        stEl.appendChild(a);
      }
      if (abBanner) {
        abBanner.style.display = 'block'; abBanner.replaceChildren();
        const strong = document.createElement('strong'); strong.textContent = `Update available: Kiln v${r.latest} `;
        const a = document.createElement('a'); a.href = r.release_url; a.target = '_blank'; a.rel = 'noopener';
        a.style.cssText = 'color:var(--ok);text-decoration:underline;margin-left:6px';
        a.textContent = 'Download from GitHub Releases ↗';
        abBanner.append(strong, a);
      }
    } else {
      badge.style.display = 'none';
      if (abBanner) abBanner.style.display = 'none';
      if (stEl) {
        stEl.textContent = r.status === 'no_releases_yet'
          ? `v${r.current} · no GitHub release published yet`
          : r.status === 'offline'
          ? `v${r.current} · offline (could not reach GitHub)`
          : `Up to date (v${r.current}${r.latest ? ` · latest v${r.latest}` : ''})`;
      }
    }
    if ($('#view-about').classList.contains('active')) renderAboutRelease();
  } catch { if (stEl) stEl.textContent = 'Update check unavailable'; }
}
$('#btn-check-update').onclick = () => checkUpdates(true);
$('#btn-ab-check-update').onclick = () => checkUpdates(true);

// About Page
let lastSystemInfo = null;
function fillFacts(el, pairs) {
  el.replaceChildren();
  for (const [k, v, isMono] of pairs) {
    if (v === null || v === undefined || v === '') continue;
    const dk = document.createElement('div'); dk.className = 'fk'; dk.textContent = k;
    const dv = document.createElement('div'); dv.className = 'fv' + (isMono ? ' mono' : ''); dv.textContent = String(v);
    el.append(dk, dv);
  }
}
function renderAboutRelease() {
  const r = lastUpdateInfo;
  fillFacts($('#ab-release'), [
    ['Update channel', 'GitHub Releases (auto-built)'],
    ['Repository', 'github.com/surenjanath/kiln', true],
    ['Latest release', r?.latest ? 'v' + r.latest : (r?.status || 'checking…'), true],
    ['Status', r?.update_available ? `Update available (v${r.latest})` : 'Up to date'],
  ]);
}
async function refreshAbout() {
  try {
    const sys = await fetch(originUrl + '/kiln/system').then(x => x.json());
    lastSystemInfo = sys;
    const b = sys.build || {}, m = sys.machine || {}, rt = sys.runtime || {}, f = sys.files || {};
    const builtStr = b.built_at ? new Date(b.built_at * 1000).toLocaleString() : 'dev build';
    const upMin = Math.floor((rt.uptime_secs || 0) / 60);
    const upStr = upMin >= 60 ? `${Math.floor(upMin / 60)}h ${upMin % 60}m` : `${upMin}m ${(rt.uptime_secs || 0) % 60}s`;
    $('#ab-subtitle').textContent = `Version ${b.version} · commit ${b.commit || 'dev'} · created by ${b.author}`;
    fillFacts($('#ab-build'), [
      ['Version', 'v' + b.version, true],
      ['Author', b.author],
      ['Commit', b.commit || 'not recorded', true],
      ['Built', builtStr],
      ['Platform', `${b.os}/${b.arch}`, true],
      ['llama.cpp', b.llama_server_version || 'detected', true],
    ]);
    const acc = m.accelerator || {};
    fillFacts($('#ab-machine'), [
      ['Computer', m.hostname],
      ['System', m.os_version],
      ['Processors', `${m.cpus || '?'} CPU cores`],
      ['Accelerator', [acc.backend, acc.device, acc.gpu_cores ? `${acc.gpu_cores} GPU cores` : null].filter(Boolean).join(' · ')],
      ['Memory', `${((m.mem_total_bytes || 0) / (1024 ** 3)).toFixed(0)} GB total · ${((m.mem_budget_bytes || 0) / (1024 ** 3)).toFixed(1)} GB budget`],
    ]);
    fillFacts($('#ab-runtime'), [
      ['Address', originUrl, true],
      ['Process ID', String(rt.pid || '?'), true],
      ['Uptime', upStr],
      ['Models ready', `${rt.models_servable || 0} servable (${rt.models_total || 0} total)`],
      ['Custom Gems', `${rt.gems_count || 0} configured`],
      ['Active backends', String(rt.loaded_backends || 0)],
    ]);
    renderAboutRelease();
    fillFacts($('#ab-files'), [
      ['Executable', f.executable, true],
      ['llama-server', b.llama_server_path, true],
      ['Config', f.config + (f.config_exists ? ' (active)' : ' (auto-defaults)'), true],
      ['Custom Gems', f.agents, true],
      ['NVMe KV cache', f.slot_cache_dir, true],
      ['Ollama store', f.ollama_store || 'not found', true],
      ['HF Hub cache', f.hf_cache || 'not found', true],
    ]);
  } catch {}
}
$('#btn-ab-copy').onclick = () => {
  if (!lastSystemInfo) return;
  navigator.clipboard.writeText(JSON.stringify(lastSystemInfo, null, 2));
  $('#btn-ab-copy').textContent = 'Copied!';
  setTimeout(() => $('#btn-ab-copy').textContent = 'Copy System Report', 1400);
};

// Boot
renderChatList();
renderMessages();
Promise.all([loadModels(), loadAgents(), syncChatsFromServer(), loadKbCollections()]).then(() => {
  updateActiveGemBanner(); refreshStatus(); checkUpdates(false); refreshDoctor();
});
setInterval(refreshStatus, 2500);

'use strict';

// ============ SERVER-SIDE MULTI-ROUND SWARM UI & SSE CONTROLLER (v0.18.0) ============

let activeServerRunId = null;
let activeSwarmEs = null;
let activeSwarmPollTimer = null;
let lastRenderedEventCount = 0;
let lastRefreshedFilesKey = '';

const SWARM_TERMINAL_STATUSES = new Set(['completed', 'stuck', 'cancelled', 'failed']);

function renderSwarmWorkerCards() {
  const g = $('#swarm-grid');
  if (!g) return;
  g.replaceChildren();
  for (const w of swarmState.workers || []) {
    const card = document.createElement('div');
    card.className = 'card';
    card.id = 'sw-card-' + w.id;
    const h = document.createElement('h2');
    const s1 = document.createElement('span');
    const waveTag = w.wave != null ? ` · Wave ${w.wave + 1}` : '';
    const roundTag = w.round && w.round > 1 ? ` · R${w.round}` : '';
    s1.textContent = `Worker ${w.id + 1} · ${w.role}${waveTag}${roundTag}`;

    const right = document.createElement('span');
    right.style.cssText = 'display:inline-flex;align-items:center;gap:8px;font-family:var(--mono);font-size:11.5px';
    const tm = document.createElement('span');
    tm.id = 'sw-wt-' + w.id;
    tm.style.color = 'var(--text-muted)';
    tm.textContent = w.elapsedMs ? formatShortDur(w.elapsedMs) : '0.0s';
    const s2 = document.createElement('span');
    s2.id = 'sw-meta-' + w.id;
    s2.style.color = w.status === 'done'
      ? 'var(--ok)'
      : (w.status === 'error' || w.status === 'stuck')
        ? 'var(--err, #f87171)'
        : 'var(--fire-1)';
    s2.textContent = w.status === 'done'
      ? `${w.evalN || 0} tok · ${(w.tps || 0).toFixed(1)} t/s${w.filesWritten ? ' · ' + w.filesWritten + 'f' : ''}${w.cachePct != null && w.cachePct > 0 ? ' · KV ' + w.cachePct.toFixed(0) + '%' : ''}`
      : w.status === 'idle'
        ? 'waiting…'
        : w.status;
    right.append(tm, s2);
    h.append(s1, right);

    const sub = document.createElement('div');
    sub.style.cssText = 'font-size:12px;color:var(--text-muted);margin:-4px 0 8px';
    const fileTag = w.ownedFiles?.length ? `[${w.ownedFiles.join(', ')}] ` : '';
    const depTag = w.dependsOn?.length ? `(after W${w.dependsOn.map(d => d + 1).join(', W')}) ` : '';
    sub.textContent = depTag + fileTag + (w.subtask || '');

    const out = document.createElement('div');
    out.className = 'swarm-out scroller md';
    out.id = 'sw-out-' + w.id;
    if (w.output) renderMarkdownSafe(out, w.output);
    else out.textContent = w.status === 'running' ? 'Executing in isolated sandbox…' : 'Waiting for DAG wave…';

    card.append(h, sub, out);
    g.appendChild(card);
  }
}

function mapServerPhaseToUi(run) {
  const st = String(run.status || '');
  const ph = String(run.phase || '');
  if (st === 'completed') return 'done';
  if (st === 'failed' || st === 'cancelled' || st === 'stuck') return 'error';
  if (ph === 'planning' || st === 'planning') return 'planning';
  if (ph === 'testing' || ph === 'verify' || st === 'verifying') return 'testing';
  if (ph === 'synthesizing' || st === 'synthesizing') return 'synthesizing';
  if (ph === 'working' || ph === 'workers' || st === 'running' || st === 'paused' || st === 'waiting_approval') return 'working';
  return 'working';
}

function renderSwarmControlAndBlackboard(run) {
  const bar = $('#swarm-control-bar');
  const bbCard = $('#swarm-bb-card');
  if (!bar || !bbCard) return;

  bar.style.display = 'block';
  bbCard.style.display = 'block';

  const isTerminal = SWARM_TERMINAL_STATUSES.has(run.status);
  const badge = $('#swarm-run-badge');
  if (badge) {
    badge.textContent = `${run.id} · Round ${run.round}/${run.max_rounds} · ${String(run.status || '').toUpperCase()}`;
    badge.style.color = run.status === 'completed'
      ? 'var(--ok)'
      : (run.status === 'waiting_approval' || run.status === 'paused' || run.status === 'stuck')
        ? 'var(--fire-1)'
        : 'var(--info)';
  }

  const pauseBtn = $('#btn-swarm-pause');
  const resumeBtn = $('#btn-swarm-resume');
  const approveBtn = $('#btn-swarm-approve');
  if (pauseBtn) pauseBtn.style.display = (!isTerminal && run.status !== 'paused' && run.status !== 'waiting_approval') ? 'inline-flex' : 'none';
  if (resumeBtn) resumeBtn.style.display = (run.status === 'paused') ? 'inline-flex' : 'none';
  if (approveBtn) approveBtn.style.display = (run.status === 'waiting_approval') ? 'inline-flex' : 'none';

  const alertEl = $('#swarm-alert-banner');
  if (alertEl) {
    if (run.pending_question) {
      alertEl.textContent = `✋ Checkpoint / Worker Question: ${run.pending_question} — Answer via Steer below or click Approve & Continue.`;
      alertEl.style.display = 'block';
    } else if (run.stuck_reason) {
      alertEl.textContent = `🛑 Anti-Loop Guard Halted Run: ${run.stuck_reason}`;
      alertEl.style.display = 'block';
    } else if (run.status === 'paused') {
      alertEl.textContent = '⏸ Swarm paused. Send a steering note below or click Resume to continue.';
      alertEl.style.display = 'block';
    } else {
      alertEl.style.display = 'none';
    }
  }

  // Round verification strip
  const roundsStrip = $('#swarm-rounds-strip');
  if (roundsStrip) {
    roundsStrip.replaceChildren();
    for (const v of run.verify_history || []) {
      const pill = document.createElement('span');
      pill.className = 'pill';
      pill.style.cssText = 'font-family:var(--mono);font-size:11px;padding:2px 8px;' + (v.ok
        ? 'border-color:rgba(52,211,153,0.45);color:var(--ok)'
        : 'border-color:rgba(251,146,60,0.5);color:var(--fire-1)');
      pill.textContent = `R${v.round} ${v.ok ? '✓' : '⚠'} ${v.passed}/${v.passed + v.failed}`;
      roundsStrip.appendChild(pill);
    }
  }

  // DAG waves strip
  const wavesStrip = $('#swarm-waves-strip');
  if (wavesStrip) {
    wavesStrip.replaceChildren();
    (run.waves || []).forEach((wave, idx) => {
      const chip = document.createElement('span');
      chip.className = 'pill';
      chip.style.cssText = 'font-family:var(--mono);font-size:11px;padding:2px 8px;color:var(--info)';
      chip.textContent = `Wave ${idx + 1}: ${wave.map(w => 'W' + (w + 1)).join(', ')}`;
      wavesStrip.appendChild(chip);
    });
  }

  // Goal criteria list
  const critList = $('#swarm-criteria-list');
  if (critList) {
    critList.replaceChildren();
    if (!(run.criteria || []).length) {
      const empty = document.createElement('div');
      empty.style.cssText = 'font-size:12px;color:var(--text-muted)';
      empty.textContent = 'Waiting for Orchestrator to emit verifiable goal criteria…';
      critList.appendChild(empty);
    } else {
      for (const c of run.criteria) {
        const row = document.createElement('div');
        row.style.cssText = 'padding:6px 9px;border-radius:8px;border:1px solid var(--border);background:var(--bg);font-size:12px';
        const top = document.createElement('div');
        top.style.cssText = 'display:flex;align-items:center;gap:6px;font-weight:600';
        const ic = document.createElement('span');
        ic.style.fontFamily = 'var(--mono)';
        if (c.status === 'passed') { ic.textContent = '✓'; ic.style.color = 'var(--ok)'; }
        else if (c.status === 'failed') { ic.textContent = '✗'; ic.style.color = 'var(--fire-1)'; }
        else { ic.textContent = '○'; ic.style.color = 'var(--text-muted)'; }
        const desc = document.createElement('span');
        desc.textContent = c.description;
        top.append(ic, desc);
        row.appendChild(top);
        if (c.evidence) {
          const ev = document.createElement('div');
          ev.style.cssText = 'font-family:var(--mono);font-size:11px;color:var(--text-muted);margin-top:2px';
          ev.textContent = c.evidence;
          row.appendChild(ev);
        }
        critList.appendChild(row);
      }
    }
  }

  // Shared Blackboard feed
  const bbList = $('#swarm-bb-list');
  if (bbList) {
    bbList.replaceChildren();
    if (!(run.blackboard || []).length) {
      const empty = document.createElement('div');
      empty.style.cssText = 'font-size:12px;color:var(--text-muted)';
      empty.textContent = 'No shared Blackboard notes yet. Workers & Orchestrator post discoveries, decisions, and blockers here.';
      bbList.appendChild(empty);
    } else {
      const kindColor = {
        fact: 'var(--info)',
        decision: 'var(--ok)',
        schema: '#a78bfa',
        blocker: '#f87171',
        critique: 'var(--fire-1)',
        user: 'var(--fire-2)',
      };
      for (const b of run.blackboard) {
        const row = document.createElement('div');
        row.style.cssText = 'padding:6px 9px;border-radius:8px;border:1px solid var(--border);background:var(--bg);font-size:12px';
        const head = document.createElement('div');
        head.style.cssText = 'display:flex;align-items:center;gap:6px;font-family:var(--mono);font-size:10.5px;margin-bottom:2px';
        const tag = document.createElement('span');
        tag.style.cssText = `font-weight:700;color:${kindColor[b.kind] || 'var(--info)'}`;
        tag.textContent = `[${String(b.kind || 'fact').toUpperCase()}]`;
        const meta = document.createElement('span');
        meta.style.color = 'var(--text-muted)';
        meta.textContent = `R${b.round} · ${b.author}`;
        head.append(tag, meta);
        const body = document.createElement('div');
        body.style.color = 'var(--text-dim)';
        body.textContent = b.content;
        row.append(head, body);
        bbList.appendChild(row);
      }
      bbList.scrollTop = bbList.scrollHeight;
    }
  }
}

async function syncServerSwarmRun(run) {
  if (!run || !run.id) return;
  activeServerRunId = run.id;
  const isTerminal = SWARM_TERMINAL_STATUSES.has(run.status);

  swarmState.orchModel = run.orch_model || swarmState.orchModel;
  swarmState.workerModel = run.worker_model || swarmState.workerModel;
  swarmState.maxWorkers = run.max_workers || swarmState.maxWorkers;
  swarmState.sandboxEnabled = Boolean(run.sandbox_enabled);
  swarmState.totalTok = run.total_tokens || 0;
  swarmState.cmdsRun = run.total_cmds || 0;
  swarmState.wallSec = (run.elapsed_ms || 0) / 1000;
  swarmState.finalMd = run.final_markdown || '';

  const uiPhase = mapServerPhaseToUi(run);
  if (swarmState.phase !== uiPhase) {
    beginSwarmPhase(uiPhase);
  }

  // Sync Sandbox panel
  if (run.sandbox_enabled && run.sandbox_id) {
    const newSb = swarmState.sandboxId !== run.sandbox_id;
    swarmState.sandboxId = run.sandbox_id;
    swarmState.sandboxPath = run.sandbox_path || '';
    swarmState.sandboxPreviewUrl = run.sandbox_preview_url || `/kiln/sandbox/${run.sandbox_id}/preview/`;
    $('#swarm-sandbox-card').style.display = 'block';
    $('#sb-meta-id').textContent = run.sandbox_id;
    $('#sb-meta-path').textContent = swarmState.sandboxPath;
    if (newSb) {
      $('#sb-preview-iframe').src = originUrl + swarmState.sandboxPreviewUrl;
      switchSandboxTab('terminal');
    }
  } else {
    $('#swarm-sandbox-card').style.display = 'none';
  }

  // Sync Plan Card
  if (run.contract || (run.workers && run.workers.length)) {
    $('#swarm-plan-card').style.display = 'block';
    $('#swarm-plan-meta').textContent = `Round ${run.round}/${run.max_rounds} · ${(run.waves || []).length || 1} DAG wave(s) · ${run.workers.length} worker(s)`;
    const pl = $('#swarm-plan-list');
    pl.replaceChildren();
    if (run.contract) {
      const cBox = document.createElement('div');
      cBox.style.cssText = 'width:100%;padding:8px 10px;border-radius:8px;border:1px solid color-mix(in srgb,var(--info) 35%,transparent);background:color-mix(in srgb,var(--info) 8%,var(--bg));font-size:12px;color:var(--text-dim)';
      const cb = document.createElement('strong');
      cb.style.color = 'var(--info)';
      cb.textContent = 'Shared Interface Contract: ';
      cBox.append(cb, document.createTextNode(run.contract));
      pl.appendChild(cBox);
    }
    for (const w of run.workers || []) {
      const chip = document.createElement('div');
      chip.style.cssText = 'padding:7px 10px;border-radius:8px;border:1px solid var(--border-hi);background:var(--bg);font-size:12px;flex:1 1 215px';
      const b = document.createElement('strong');
      b.style.color = 'var(--fire-1)';
      const own = w.owned_files?.length ? ` (${w.owned_files.join(', ')})` : '';
      const dep = w.depends_on?.length ? ` · after W${w.depends_on.map(d => d + 1).join(',')}` : '';
      b.textContent = `W${w.id + 1} · ${w.role} [Wave ${(w.wave || 0) + 1}]${own}${dep}`;
      const d = document.createElement('div');
      d.style.cssText = 'color:var(--text-dim);margin-top:3px';
      d.textContent = w.subtask;
      chip.append(b, d);
      pl.appendChild(chip);
    }
  }

  // Sync Workers & aggregate stats
  swarmState.workers = (run.workers || []).map(w => ({
    id: w.id,
    round: w.round,
    wave: w.wave,
    role: w.role,
    ownedFiles: w.owned_files || [],
    dependsOn: w.depends_on || [],
    subtask: w.subtask,
    status: w.status || 'idle',
    tps: w.tps || 0,
    cachePct: w.cache_pct || 0,
    evalN: w.tokens || 0,
    output: w.output || '',
    activeTool: w.status === 'running' ? 'working…' : null,
    filesWritten: w.files_written || 0,
    cmdsRun: w.cmds_run || 0,
    elapsedMs: w.elapsed_ms || 0,
  }));
  renderSwarmWorkerCards();

  const cached = swarmState.workers.filter(x => x.cachePct > 0);
  swarmState.avgCachePct = cached.length
    ? cached.reduce((a, x) => a + x.cachePct, 0) / cached.length
    : 0;
  const activeTps = swarmState.workers.reduce((a, x) => a + (x.tps || 0), 0);
  swarmState.aggTps = activeTps || (swarmState.wallSec > 0.1 ? swarmState.totalTok / swarmState.wallSec : 0);

  // Sync latest verification summary
  const lastVer = (run.verify_history || []).length
    ? run.verify_history[run.verify_history.length - 1]
    : null;
  if (lastVer) {
    renderVerifyReport({
      passed: lastVer.ok,
      checks_passed: lastVer.passed,
      checks_total: lastVer.passed + lastVer.failed,
      checks: lastVer.checks || [],
      summary: `Round ${lastVer.round}: ${lastVer.passed}/${lastVer.passed + lastVer.failed} checks passed`,
    });
  }

  // Sync server events into Terminal & Tool Log feed incrementally
  const evs = run.events || [];
  if (evs.length < lastRenderedEventCount) {
    lastRenderedEventCount = 0;
    swarmState.terminalLog = [];
    const feed = $('#sb-terminal-log');
    if (feed) feed.replaceChildren();
  }
  for (let i = lastRenderedEventCount; i < evs.length; i++) {
    const ev = evs[i];
    if (ev.kind === 'worker_progress') continue;
    const ok = ev.kind !== 'stuck' && ev.data?.ok !== false;
    appendTerminalEvent({
      actor: `R${ev.round || 1} · ${ev.kind}`,
      kind: ev.kind === 'tool' || ev.kind === 'verify' || ev.kind === 'verify_done' ? 'exec' : 'io',
      title: ev.message,
      ok,
      badge: ev.kind.toUpperCase(),
      detail: ev.data?.detail || ev.data?.stdout || ev.data?.error || '',
    });
  }
  lastRenderedEventCount = evs.length;

  // Refresh sandbox files when files count or verification changes
  const filesKey = `${run.sandbox_id}:${swarmState.workers.reduce((a, w) => a + w.filesWritten, 0)}:${(run.verify_history || []).length}:${run.status}`;
  if (run.sandbox_enabled && run.sandbox_id && filesKey !== lastRefreshedFilesKey) {
    lastRefreshedFilesKey = filesKey;
    await refreshSandboxFiles(isTerminal);
    if (isTerminal) {
      if (swarmState.sandboxHasIndex) switchSandboxTab('preview');
      else if (swarmState.sandboxFiles.length > 0) switchSandboxTab('files');
      else switchSandboxTab('terminal');
    }
  }

  // Sync Final Deliverable Card
  if (run.final_markdown) {
    $('#swarm-final-card').style.display = 'block';
    renderMarkdownSafe($('#swarm-final-out'), run.final_markdown);
    $('#swarm-final-meta').textContent = `${run.total_tokens || 0} tok · Round ${run.round}/${run.max_rounds}`;
  }

  renderSwarmControlAndBlackboard(run);
  renderSwarmDiagram();

  const statsEl = $('#swarm-stats');
  if (statsEl) {
    statsEl.textContent = isTerminal
      ? `${String(run.status).toUpperCase()} in ${formatSwarmClock(swarmState.wallSec)} · R${run.round}/${run.max_rounds} · ${swarmState.totalTok} tok · ${(swarmState.sandboxFiles || []).length} files`
      : `Round ${run.round}/${run.max_rounds} · ${swarmState.totalTok} tok · ${swarmState.aggTps.toFixed(1)} tok/s · KV ${swarmState.avgCachePct.toFixed(0)}%`;
  }

  const runBtn = $('#btn-run-swarm');
  const stopBtn = $('#btn-stop-swarm');
  if (isTerminal) {
    stopSwarmTimer();
    disconnectSwarmStream();
    if (runBtn) { runBtn.disabled = false; runBtn.textContent = '▶ Run Orchestrator Swarm'; }
    if (stopBtn) stopBtn.style.display = 'none';
    sessionStorage.removeItem('kiln_active_swarm_run');
    refreshStatus();
    refreshSandboxHistory();
    refreshServerSwarmRuns();
  } else {
    if (runBtn) { runBtn.disabled = true; runBtn.textContent = `Swarm Running (R${run.round}/${run.max_rounds})…`; }
    if (stopBtn) stopBtn.style.display = 'inline-flex';
  }
}

function disconnectSwarmStream() {
  if (activeSwarmEs) {
    try { activeSwarmEs.close(); } catch {}
    activeSwarmEs = null;
  }
  if (activeSwarmPollTimer) {
    clearInterval(activeSwarmPollTimer);
    activeSwarmPollTimer = null;
  }
}

async function fetchAndSyncServerRun(runId) {
  try {
    const r = await fetch(`${originUrl}/kiln/swarm/runs/${encodeURIComponent(runId)}`);
    if (!r.ok) return null;
    const run = await r.json();
    await syncServerSwarmRun(run);
    return run;
  } catch {
    return null;
  }
}

function attachToServerRun(runId) {
  disconnectSwarmStream();
  activeServerRunId = runId;
  lastRenderedEventCount = 0;
  lastRefreshedFilesKey = '';
  swarmState.terminalLog = [];
  if ($('#sb-terminal-log')) $('#sb-terminal-log').replaceChildren();
  renderVerifyReport(null);
  $('#swarm-final-card').style.display = 'none';

  let pendingFetch = false;
  const triggerSync = () => {
    if (pendingFetch || !activeServerRunId) return;
    pendingFetch = true;
    fetchAndSyncServerRun(activeServerRunId).finally(() => { pendingFetch = false; });
  };

  try {
    const es = new EventSource(`${originUrl}/kiln/swarm/runs/${encodeURIComponent(runId)}/events`);
    activeSwarmEs = es;
    es.addEventListener('snapshot', (ev) => {
      try { syncServerSwarmRun(JSON.parse(ev.data)); } catch {}
    });
    for (const kind of ['phase', 'plan', 'round_start', 'wave', 'worker_start', 'worker_progress', 'worker_done', 'tool', 'verify', 'verify_done', 'replan', 'blackboard', 'checkpoint', 'stuck', 'done']) {
      es.addEventListener(kind, () => triggerSync());
    }
    es.onerror = () => {
      // EventSource may close cleanly once run completes; safety poll handles fallback
    };
  } catch {}

  triggerSync();
  activeSwarmPollTimer = setInterval(() => {
    if (activeServerRunId) triggerSync();
  }, 1800);
}

async function refreshServerSwarmRuns(autoAttach = false) {
  const sel = $('#swarm-run-select');
  if (!sel) return;
  try {
    const data = await fetch(originUrl + '/kiln/swarm/runs').then(x => x.json());
    const runs = data.runs || [];
    const prevVal = sel.value || activeServerRunId || '';
    sel.replaceChildren();
    sel.add(new Option(runs.length ? `⚡ Server Runs (${runs.length})…` : '⚡ No Server Runs yet', ''));
    for (const r of runs) {
      const icon = r.status === 'completed' ? '✓'
        : r.status === 'waiting_approval' ? '✋'
          : r.status === 'stuck' || r.status === 'failed' ? '⚠'
            : r.status === 'cancelled' ? '⏹'
              : '●';
      const label = `${icon} R${r.round}/${r.max_rounds} · ${(r.task || r.id).slice(0, 36)}`;
      sel.add(new Option(label, r.id));
    }
    if (prevVal && runs.some(r => r.id === prevVal)) sel.value = prevVal;

    if (autoAttach && !activeServerRunId) {
      const savedId = sessionStorage.getItem('kiln_active_swarm_run');
      const liveRun = runs.find(r => r.id === savedId && !SWARM_TERMINAL_STATUSES.has(r.status))
        || runs.find(r => !SWARM_TERMINAL_STATUSES.has(r.status));
      if (liveRun) {
        sel.value = liveRun.id;
        swarmState.tStart = performance.now() - (liveRun.elapsed_ms || 0);
        startSwarmTimer();
        attachToServerRun(liveRun.id);
      }
    }
  } catch {}
}

$('#swarm-run-select')?.addEventListener('change', async (e) => {
  const id = e.target.value;
  if (!id) return;
  const run = await fetchAndSyncServerRun(id);
  if (run && !SWARM_TERMINAL_STATUSES.has(run.status)) {
    swarmState.tStart = performance.now() - (run.elapsed_ms || 0);
    startSwarmTimer();
    attachToServerRun(id);
  } else {
    disconnectSwarmStream();
    stopSwarmTimer();
  }
  showToast(`Loaded Swarm run ${id}`, 'ok');
});

// ============ LIVE HUMAN-IN-THE-LOOP CONTROLS ============
async function postSwarmControl(action) {
  if (!activeServerRunId) return;
  try {
    const r = await fetch(`${originUrl}/kiln/swarm/runs/${encodeURIComponent(activeServerRunId)}/${action}`, {
      method: 'POST',
    });
    if (!r.ok) { showToast(await r.text(), 'err'); return; }
    showToast(`Swarm: ${action}`, 'ok');
    await fetchAndSyncServerRun(activeServerRunId);
  } catch (e) {
    showToast(`Control failed: ${e.message}`, 'err');
  }
}

$('#btn-stop-swarm').onclick = () => postSwarmControl('cancel');
$('#btn-swarm-pause')?.addEventListener('click', () => postSwarmControl('pause'));
$('#btn-swarm-resume')?.addEventListener('click', () => postSwarmControl('resume'));
$('#btn-swarm-approve')?.addEventListener('click', () => postSwarmControl('approve'));

async function submitSwarmSteer() {
  if (!activeServerRunId) return;
  const inp = $('#swarm-steer-input');
  const message = (inp?.value || '').trim();
  if (!message) return;
  try {
    const r = await fetch(`${originUrl}/kiln/swarm/runs/${encodeURIComponent(activeServerRunId)}/steer`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ message }),
    });
    if (!r.ok) { showToast(await r.text(), 'err'); return; }
    inp.value = '';
    showToast('Steering guidance injected into Swarm', 'ok');
    await fetchAndSyncServerRun(activeServerRunId);
  } catch (e) {
    showToast('Steer failed: ' + e.message, 'err');
  }
}
$('#btn-swarm-steer')?.addEventListener('click', submitSwarmSteer);
$('#swarm-steer-input')?.addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); submitSwarmSteer(); }
});

async function submitBlackboardNote() {
  if (!activeServerRunId) return;
  const inp = $('#swarm-bb-input');
  const kind = $('#swarm-bb-kind')?.value || 'fact';
  const content = (inp?.value || '').trim();
  if (!content) return;
  try {
    const r = await fetch(`${originUrl}/kiln/swarm/runs/${encodeURIComponent(activeServerRunId)}/blackboard`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ kind, content }),
    });
    if (!r.ok) { showToast(await r.text(), 'err'); return; }
    inp.value = '';
    showToast('Posted to Shared Blackboard', 'ok');
    await fetchAndSyncServerRun(activeServerRunId);
  } catch (e) {
    showToast('Blackboard post failed: ' + e.message, 'err');
  }
}
$('#btn-swarm-bb-add')?.addEventListener('click', submitBlackboardNote);
$('#swarm-bb-input')?.addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); submitBlackboardNote(); }
});

// ✨ Enhance Task using the selected Orchestrator model (strictly preserves user intent!)
let swarmOriginalTask = null;
$('#btn-swarm-undo').onclick = () => {
  if (swarmOriginalTask != null) {
    $('#swarm-task').value = swarmOriginalTask;
    swarmOriginalTask = null;
    $('#btn-swarm-undo').style.display = 'none';
    showToast('Restored original task');
  }
};
$('#btn-swarm-enhance').onclick = async () => {
  const box = $('#swarm-task');
  const raw = (box.value || '').trim();
  const model = $('#swarm-orch-model')?.value || $('#model-select')?.value;
  if (!raw) { showToast('Write a brief task first, then click Enhance Task', 'err'); box.focus(); return; }
  if (!model) { showToast('Select an Orchestrator model first', 'err'); return; }

  const btn = $('#btn-swarm-enhance');
  btn.disabled = true; btn.textContent = '✨ Enhancing…';
  swarmOriginalTask = raw;
  const sandboxOn = $('#swarm-sandbox-mode')?.checked !== false;

  try {
    const res = await streamCompletion({
      model,
      temperature: 0.3,
      max_tokens: 900,
      think: false,
      messages: [
        {
          role: 'system',
          content: [
            'You are a sharp technical task refiner for an autonomous multi-agent AI Swarm.',
            'Rewrite the user\'s rough task into a crisp, concrete, actionable mission brief (1 short paragraph + 3-5 clear numbered verifiable objectives).',
            'CRITICAL RULES:',
            '1. Preserve the user\'s EXACT domain, intent, targets, APIs, languages, and goals.',
            '2. NEVER turn a non-web task into a website or HTML/CSS project!',
            sandboxOn
              ? '3. Note that the Swarm has an OS-isolated file & test sandbox (write_file, patch_file, read_file, run_command, verify_sandbox) and a Shared Blackboard for cross-worker handoffs.'
              : '3. Focus on clear research, design, and analytical deliverables.',
            '4. Return ONLY the enhanced task text — no preamble or surrounding quotes.',
          ].join('\n'),
        },
        { role: 'user', content: `Original task:\n${raw}` },
      ],
      onUpdate: ({ content }) => {
        if (content.trim()) box.value = content.trim();
      },
    });
    if (res.content?.trim()) {
      box.value = res.content.trim();
      $('#btn-swarm-undo').style.display = 'inline-flex';
      showToast('Task enhanced! Click Undo to revert.', 'ok');
    }
  } catch (e) {
    box.value = swarmOriginalTask;
    showToast('Enhance failed: ' + e.message, 'err');
  } finally {
    btn.disabled = false; btn.textContent = '✨ Enhance Task';
  }
};

$('#btn-swarm-copy').onclick = () => {
  navigator.clipboard.writeText(swarmState.finalMd || '');
  $('#btn-swarm-copy').textContent = 'Copied!';
  setTimeout(() => $('#btn-swarm-copy').textContent = 'Copy', 1200);
};
$('#btn-swarm-export').onclick = () => {
  const blob = new Blob([swarmState.finalMd || ''], { type: 'text/markdown' });
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = `kiln-${activeServerRunId || 'swarm'}-deliverable.md`;
  a.click();
};

// ============ LAUNCH SERVER-SIDE MULTI-ROUND SWARM RUN ============
$('#btn-run-swarm').onclick = async () => {
  const task = ($('#swarm-task').value || '').trim();
  const orchModel = $('#swarm-orch-model').value;
  if (!task || !orchModel) return;
  const workerModel = $('#swarm-worker-model').value || orchModel;
  const maxWorkers = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers').value, 10) || 4));
  const maxRounds = Math.min(50, Math.max(1, parseInt($('#swarm-max-rounds')?.value || '3', 10) || 3));
  const depth = Math.min(12, Math.max(2, parseInt($('#swarm-depth')?.value || '6', 10) || 6));
  const synthesize = $('#swarm-synth').checked;
  const sandboxEnabled = $('#swarm-sandbox-mode')?.checked !== false;
  const requireCheckpoint = Boolean($('#swarm-checkpoint')?.checked);
  const think = Boolean($('#swarm-think')?.checked);

  const btn = $('#btn-run-swarm');
  const stopBtn = $('#btn-stop-swarm');
  btn.disabled = true; btn.textContent = 'Starting Swarm…';
  stopBtn.style.display = 'inline-flex';
  $('#swarm-plan-card').style.display = 'none';
  $('#swarm-final-card').style.display = 'none';

  const tStart = performance.now();
  swarmState = {
    phase: 'idle',
    orchModel, workerModel, maxWorkers, sandboxEnabled,
    sandboxId: null, sandboxPath: '', sandboxPreviewUrl: '', sandboxFiles: [], sandboxHasIndex: false,
    selectedFile: null, terminalLog: [], cmdsRun: 0, verifyReport: null, verifyNote: '',
    workers: [], totalTok: 0, avgCachePct: 0, aggTps: 0, wallSec: 0,
    tStart, phaseStart: {}, phaseMs: {}, finalMd: '',
  };
  startSwarmTimer();
  beginSwarmPhase('planning');

  try {
    const resp = await fetch(originUrl + '/kiln/swarm/runs', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        task,
        orch_model: orchModel,
        worker_model: workerModel,
        max_workers: maxWorkers,
        max_rounds: maxRounds,
        depth,
        sandbox_enabled: sandboxEnabled,
        synthesize,
        require_checkpoint_approval: requireCheckpoint,
        think,
      }),
    });
    if (!resp.ok) throw new Error(await resp.text());
    const run = await resp.json();
    sessionStorage.setItem('kiln_active_swarm_run', run.id);
    await refreshServerSwarmRuns(false);
    const sel = $('#swarm-run-select');
    if (sel) sel.value = run.id;
    attachToServerRun(run.id);
    showToast(`Server Swarm ${run.id} started (up to ${maxRounds} rounds)`, 'ok');
  } catch (e) {
    swarmState.phase = 'error';
    stopSwarmTimer();
    btn.disabled = false; btn.textContent = '▶ Run Orchestrator Swarm';
    stopBtn.style.display = 'none';
    showToast('Swarm launch failed: ' + e.message, 'err');
    renderSwarmDiagram();
  }
};

renderSwarmDiagram();
refreshServerSwarmRuns(true);

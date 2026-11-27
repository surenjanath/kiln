'use strict';

// ============ ORCHESTRATOR SWARM STUDIO + LIVE ANIMATED DIAGRAM ============
const SWARM_EXAMPLES = [
  { label: '⚡ SaaS API & Rust Architecture', task: 'Design a fast local-first task queue service in Rust. Cover: (1) core architecture & data structures, (2) REST/WebSocket API contract, (3) failure recovery & retries, and (4) unit + load testing strategy.' },
  { label: '📊 Database Comparison', task: 'Compare PostgreSQL, SQLite (WAL), DuckDB, and Redis for a local-first AI agent platform with telemetry, vector search, and real-time dashboards. Give concrete trade-offs and a final recommendation.' },
  { label: '🚀 Product Launch Plan', task: 'Create a developer launch plan for an open-source local LLM server: positioning vs Ollama/LM Studio, viral GitHub README hooks, benchmark proof points, and a 7-day launch checklist.' },
  { label: '🛡 Security & Perf Audit', task: 'Produce a complete production readiness guide for running local AI agents with tool execution: sandboxing, prompt injection defense, memory budgeting, and latency optimization.' },
];

let swarmState = {
  phase: 'idle',
  orchModel: '',
  workerModel: '',
  maxWorkers: defaultSwarmMax,
  workers: [],
  totalTok: 0,
  avgCachePct: 0,
  aggTps: 0,
  wallSec: 0,
  finalMd: '',
};
let swarmAbort = null;

function escXml(s) {
  return String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}
function svgBox(x, y, w, h, l1, l2, cls = '', l2cls = 't2') {
  return `<g class="bx ${cls}"><rect x="${x}" y="${y}" width="${w}" height="${h}" rx="5"/><text class="t1" x="${x + w / 2}" y="${y + h / 2 - (l2 ? 3 : -4)}" text-anchor="middle">${escXml(l1)}</text>${l2 ? `<text class="${l2cls}" x="${x + w / 2}" y="${y + h / 2 + 11}" text-anchor="middle">${escXml(l2)}</text>` : ''}</g>`;
}
function svgNum(x, y, n) {
  return `<g class="num"><circle cx="${x}" cy="${y}" r="8.5"/><text x="${x}" y="${y + 3.5}">${n}</text></g>`;
}
const KILN_SVG_DEFS = `<defs><marker id="k-ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6.5" markerHeight="6.5" orient="auto-start-reverse"><path class="ahp" d="M0,0 L10,5 L0,10 z"/></marker></defs>`;

function updateSwarmHint() {
  const orch = $('#swarm-orch-model')?.value || '';
  const wk = $('#swarm-worker-model')?.value || orch;
  const m = allModels.find(x => x.name === wk);
  const el = $('#swarm-model-hint');
  if (!el || !m) return;
  if (m.is_moe || m.size < 4.5e9) {
    el.textContent = `⚡ ${m.name} scales fast to 4 parallel workers`;
    el.style.color = 'var(--ok)';
  } else if (m.size >= 8e9) {
    el.textContent = `💡 ${m.name} is dense (${(m.size / 1e9).toFixed(1)} GB · auto-f16 KV): try 2–3 workers or pair a fast MoE/3B Worker model`;
    el.style.color = 'var(--fire-1)';
  } else {
    el.textContent = `${m.name} · auto-optimized f16 KV + shared prefix cache`;
    el.style.color = 'var(--text-muted)';
  }
}
$('#swarm-orch-model').onchange = () => { updateSwarmHint(); renderSwarmDiagram(); };
$('#swarm-worker-model').onchange = () => { updateSwarmHint(); renderSwarmDiagram(); };
$('#swarm-max-workers').onchange = (e) => {
  defaultSwarmMax = Math.min(4, Math.max(1, parseInt(e.target.value, 10) || 4));
  localStorage.setItem('kiln_swarm_max', String(defaultSwarmMax));
  swarmState.maxWorkers = defaultSwarmMax;
  renderSwarmDiagram();
};

(function initSwarmExamples() {
  const wrap = $('#swarm-examples'); if (!wrap) return;
  wrap.replaceChildren();
  for (const ex of SWARM_EXAMPLES) {
    const b = document.createElement('button'); b.type = 'button'; b.className = 'btn sm'; b.textContent = ex.label;
    b.onclick = () => { $('#swarm-task').value = ex.task; };
    wrap.appendChild(b);
  }
  $('#swarm-task').value = SWARM_EXAMPLES[0].task;
})();

function renderSwarmLivebar() {
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers')?.value || defaultSwarmMax, 10) || 4));
  const ph = swarmState.phase;
  const workers = swarmState.workers.length ? swarmState.workers : Array.from({ length: maxW }, (_, i) => ({
    id: i, role: `Worker ${i + 1}`, status: 'idle', tps: 0, cachePct: null, evalN: 0
  }));
  const n = workers.length;
  const lb = $('#swarm-livebar'); if (!lb) return;
  lb.replaceChildren();
  const stSp = document.createElement('span');
  const dot = document.createElement('span');
  const isHot = ph === 'planning' || ph === 'caching' || ph === 'working' || ph === 'synthesizing';
  dot.className = 'dot ' + (isHot ? 'hot' : 'live');
  dot.style.cssText = 'display:inline-block;margin-right:6px';
  const phaseLabel = {
    idle: 'IDLE — READY FOR TASK',
    planning: 'PHASE 1 · ORCHESTRATOR PLANNING',
    caching: 'PHASE 2 · WARMING SHARED KV CACHE',
    working: `PHASE 3 · ${workers.filter(w => w.status === 'running').length}/${n} WORKERS STREAMING`,
    synthesizing: 'PHASE 4 · SYNTHESIZING DELIVERABLE',
    done: 'SWARM COMPLETE',
    error: 'STOPPED / ERROR',
  }[ph] || ph.toUpperCase();
  stSp.append(dot, document.createTextNode(phaseLabel));
  const mk = (k, v) => { const s = document.createElement('span'); s.textContent = k + ' '; const b = document.createElement('b'); b.textContent = v; s.appendChild(b); return s; };
  lb.append(
    stSp,
    mk('WORKERS', `${n} max`),
    mk('KV CACHE', `${swarmState.avgCachePct.toFixed(0)}%`),
    mk('SPEED', `${swarmState.aggTps.toFixed(1)} tok/s`),
    mk('TOKENS', String(swarmState.totalTok)),
    mk('WALL', swarmState.wallSec ? `${swarmState.wallSec.toFixed(1)}s` : '—'),
  );
}

function renderSwarmDiagram() {
  renderSwarmLivebar();
  const container = $('#swarm-diagram'); if (!container) return;
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers')?.value || defaultSwarmMax, 10) || 4));
  const orchName = ($('#swarm-orch-model')?.value || 'ornith:35b').slice(0, 18);
  const workName = ($('#swarm-worker-model')?.value || orchName).slice(0, 18);
  const ph = swarmState.phase;
  const workers = swarmState.workers.length ? swarmState.workers : Array.from({ length: maxW }, (_, i) => ({
    id: i, role: `Worker ${i + 1}`, status: 'idle', tps: 0, cachePct: null, evalN: 0
  }));
  const n = workers.length;

  const wH = 48, wGap = 12;
  const totalH = Math.max(255, n * (wH + wGap) + 64);
  const midY = Math.round(totalH / 2);
  const startY = Math.round((totalH - (n * wH + (n - 1) * wGap)) / 2);

  let o = `<svg viewBox="0 0 1080 ${totalH}" role="img" aria-label="Live Kiln Orchestrator Swarm Flow">${KILN_SVG_DEFS}`;

  o += svgNum(75, midY - 40, 1);
  o += svgBox(14, midY - 26, 122, 52, 'YOUR TASK', 'GOAL + CONSTRAINTS', ph !== 'idle' ? 'pinned' : '', 't2');

  const w1Hot = ph === 'planning';
  o += `<path class="main ${w1Hot ? 'hot' : ''}" id="sw-p1" d="M136,${midY} H182"/>`;
  if (w1Hot) o += `<circle r="4.5" class="pkt"><animateMotion dur="0.7s" repeatCount="indefinite"><mpath href="#sw-p1"/></animateMotion></circle>`;

  o += svgNum(256, midY - 44, 2);
  const orchCls = ph === 'planning' ? 'now' : (['caching', 'working', 'synthesizing', 'done'].includes(ph) ? 'pinned' : '');
  o += svgBox(184, midY - 30, 144, 60, 'ORCHESTRATOR', orchName, orchCls, 't2 tacc');

  const w2Hot = ph === 'caching' || ph === 'working';
  o += `<path class="main ${w2Hot ? 'hot' : ''}" id="sw-p2" d="M328,${midY} H376"/>`;
  if (w2Hot) o += `<circle r="4.5" class="pkt cache"><animateMotion dur="0.75s" repeatCount="indefinite"><mpath href="#sw-p2"/></animateMotion></circle>`;

  o += svgNum(438, midY - 46, 3);
  const kvCls = (ph === 'caching' || ph === 'working') ? 'flash-cache' : (ph === 'done' ? 'pinned' : '');
  o += `<g class="bx ${kvCls}"><path class="cyl" d="M378,${midY - 22} a60,9 0 0 0 120,0 a60,9 0 0 0 -120,0 v44 a60,9 0 0 0 120,0 v-44"/><text class="t1" x="438" y="${midY + 2}" text-anchor="middle">SHARED KV</text><text class="t2 tok" x="438" y="${midY + 15}" text-anchor="middle">${swarmState.avgCachePct > 0 ? swarmState.avgCachePct.toFixed(0) + '% HIT' : 'PREFILL ONCE'}</text></g>`;

  o += `<rect class="grp" x="540" y="${startY - 22}" width="290" height="${n * wH + (n - 1) * wGap + 34}" rx="8"/>`;
  o += `<text class="t3" x="552" y="${startY - 8}">PARALLEL WORKERS (${n} MAX · ${escXml(workName)})</text>`;
  o += svgNum(814, startY - 8, 4);

  const synthEnabled = $('#swarm-synth')?.checked !== false;
  for (let i = 0; i < n; i++) {
    const w = workers[i];
    const wy = startY + i * (wH + wGap);
    const wcy = wy + wH / 2;
    const isRun = w.status === 'running';
    const isDone = w.status === 'done';
    const cls = isRun ? 'now' : isDone ? 'pinned' : 'dash';
    const sub = isRun ? `${w.tps > 0 ? w.tps.toFixed(1) + ' t/s · ' : ''}STREAMING`
      : isDone ? `${w.evalN} tok · ${w.tps.toFixed(1)} t/s${w.cachePct != null ? ' · ' + w.cachePct.toFixed(0) + '% KV' : ''}`
      : 'READY SLOT';
    o += `<path class="main ${isRun ? 'hot' : ''}" id="sw-w-in-${i}" d="M498,${midY} H520 V${wcy} H552"/>`;
    if (isRun) o += `<circle r="4.5" class="pkt"><animateMotion dur="${(0.95 + i * 0.14).toFixed(2)}s" repeatCount="indefinite"><mpath href="#sw-w-in-${i}"/></animateMotion></circle>`;
    const roleLbl = w.role.length > 22 ? w.role.slice(0, 21) + '…' : w.role;
    o += svgBox(552, wy, 266, wH, roleLbl, sub, cls, isRun ? 't2 tacc' : isDone ? 't2 tok' : 't2');
    const outHot = ph === 'synthesizing' && isDone;
    o += `<path class="evt ${outHot ? 'hot' : ''}" id="sw-w-out-${i}" d="M818,${wcy} H864 V${midY} H896"/>`;
    if (outHot) o += `<circle r="4" class="pkt synth"><animateMotion dur="${(0.85 + i * 0.12).toFixed(2)}s" repeatCount="indefinite"><mpath href="#sw-w-out-${i}"/></animateMotion></circle>`;
  }

  o += svgNum(982, midY - 44, 5);
  const synCls = ph === 'synthesizing' ? 'now' : ph === 'done' ? 'pinned' : (!synthEnabled ? 'dash' : '');
  o += svgBox(898, midY - 30, 168, 60, synthEnabled ? 'SYNTHESIZER' : 'WORKER OUTPUTS', ph === 'synthesizing' ? 'MERGING RESULTS…' : ph === 'done' ? 'DELIVERABLE READY' : (synthEnabled ? 'FINAL ANSWER' : 'DIRECT MODE'), synCls, ph === 'done' ? 't2 tok' : 't2 tinfo');

  o += `</svg>`;
  container.innerHTML = o;
}

function parseOrchestratorPlan(raw, task, maxW) {
  try {
    const m = raw.match(/\[[\s\S]*\]/);
    if (m) {
      const arr = JSON.parse(m[0]);
      if (Array.isArray(arr) && arr.length) {
        return arr.slice(0, maxW).map((item, idx) => ({
          id: idx,
          role: String(item.role || item.title || `Specialist ${idx + 1}`).slice(0, 40),
          subtask: String(item.subtask || item.task || item.instructions || task),
        }));
      }
    }
  } catch {}
  const defaultRoles = [
    ['Architect', `Design the core architecture and technical approach for: ${task}`],
    ['Implementation Engineer', `Provide concrete implementation details, interfaces, or code for: ${task}`],
    ['Reliability & Security Analyst', `Identify key edge cases, security risks, and performance optimizations for: ${task}`],
    ['Strategy & Verification Lead', `Define testing, rollout steps, trade-offs, and concrete recommendations for: ${task}`],
  ];
  return defaultRoles.slice(0, maxW).map(([role, subtask], idx) => ({ id: idx, role, subtask }));
}

function renderSwarmWorkerCards() {
  const g = $('#swarm-grid'); g.replaceChildren();
  for (const w of swarmState.workers) {
    const card = document.createElement('div'); card.className = 'card';
    const h = document.createElement('h2');
    const s1 = document.createElement('span'); s1.textContent = `Worker ${w.id + 1} · ${w.role}`;
    const s2 = document.createElement('span'); s2.id = 'sw-meta-' + w.id; s2.style.cssText = 'font-family:var(--mono);font-size:11.5px;color:var(--fire-1)';
    s2.textContent = w.status === 'idle' ? 'waiting…' : w.status;
    h.append(s1, s2);
    const sub = document.createElement('div');
    sub.style.cssText = 'font-size:12px;color:var(--text-muted);margin:-4px 0 8px';
    sub.textContent = w.subtask || '';
    const out = document.createElement('div'); out.className = 'swarm-out scroller md'; out.id = 'sw-out-' + w.id;
    out.textContent = 'Waiting for Orchestrator…';
    card.append(h, sub, out); g.appendChild(card);
  }
}

$('#btn-stop-swarm').onclick = () => { if (swarmAbort) swarmAbort.abort(); };
$('#btn-swarm-copy').onclick = () => {
  navigator.clipboard.writeText(swarmState.finalMd || '');
  $('#btn-swarm-copy').textContent = 'Copied!';
  setTimeout(() => $('#btn-swarm-copy').textContent = 'Copy', 1200);
};
$('#btn-swarm-export').onclick = () => {
  const blob = new Blob([swarmState.finalMd || ''], { type: 'text/markdown' });
  const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = 'kiln-swarm-deliverable.md'; a.click();
};

$('#btn-run-swarm').onclick = async () => {
  const task = ($('#swarm-task').value || '').trim();
  const orchModel = $('#swarm-orch-model').value;
  if (!task || !orchModel) return;
  const workerModel = $('#swarm-worker-model').value || orchModel;
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers').value, 10) || 4));
  const doSynth = $('#swarm-synth').checked;

  swarmAbort = new AbortController();
  const btn = $('#btn-run-swarm'), stopBtn = $('#btn-stop-swarm');
  btn.disabled = true; btn.textContent = 'Swarm Running…'; stopBtn.style.display = 'inline-flex';
  $('#swarm-plan-card').style.display = 'none';
  $('#swarm-final-card').style.display = 'none';

  const tStart = performance.now();
  swarmState = { phase: 'planning', orchModel, workerModel, maxWorkers: maxW, workers: [], totalTok: 0, avgCachePct: 0, aggTps: 0, wallSec: 0, finalMd: '' };
  renderSwarmDiagram();

  try {
    const planPrompt = `You are a lead AI Orchestrator. Decompose the user's task into exactly ${maxW} distinct, non-overlapping specialist worker subtasks that can execute in parallel.\nReturn ONLY a JSON array of ${maxW} objects with keys "role" (2-4 words) and "subtask" (1-2 clear sentences). No prose outside JSON.\n\nUser Task:\n${task}`;
    const planRes = await streamCompletion({
      model: orchModel, temperature: 0.2, max_tokens: 700, think: false, signal: swarmAbort.signal,
      messages: [{ role: 'system', content: 'You are a concise Orchestrator that outputs valid JSON arrays only.' }, { role: 'user', content: planPrompt }],
    });
    swarmState.totalTok += planRes.hud.eval_n;
    const plan = parseOrchestratorPlan(planRes.content, task, maxW);

    $('#swarm-plan-card').style.display = 'block';
    $('#swarm-plan-meta').textContent = `${plan.length} workers planned in ${((performance.now() - tStart) / 1000).toFixed(1)}s (${planRes.hud.tps.toFixed(1)} tok/s)`;
    const pl = $('#swarm-plan-list'); pl.replaceChildren();
    for (const p of plan) {
      const chip = document.createElement('div');
      chip.style.cssText = 'padding:6px 10px;border-radius:8px;border:1px solid var(--border-hi);background:var(--bg);font-size:12px;flex:1 1 210px';
      const b = document.createElement('strong'); b.style.color = 'var(--fire-1)'; b.textContent = `W${p.id + 1} · ${p.role}`;
      const d = document.createElement('div'); d.style.cssText = 'color:var(--text-dim);margin-top:2px'; d.textContent = p.subtask;
      chip.append(b, d); pl.appendChild(chip);
    }

    swarmState.phase = 'caching';
    swarmState.workers = plan.map(p => ({ id: p.id, role: p.role, subtask: p.subtask, status: 'running', tps: 0, cachePct: null, evalN: 0, output: '' }));
    renderSwarmWorkerCards();
    renderSwarmDiagram();

    const sharedSystemBrief = [
      '=== KILN SWARM SHARED MISSION BRIEF ===',
      `Primary Objective: ${task}`,
      '',
      'Orchestrator Work Breakdown across Parallel Specialist Workers:',
      ...plan.map(p => `- Worker ${p.id + 1} (${p.role}): ${p.subtask}`),
      '',
      'Execution Rules for All Workers:',
      '1. Stay strictly focused on your assigned specialist scope without duplicating other workers.',
      '2. Be concrete, structured, and actionable (use bullet points, schemas, or concise code where helpful).',
      '3. Finish your thought cleanly without leaving incomplete sentences or stubs.',
      '4. Never invent placeholders or filler; deliver directly usable output.',
    ].join('\n');

    if (workerModel !== orchModel) {
      await fetch(originUrl + '/kiln/warm', {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ model: workerModel, prefetch: false, load: true }),
        signal: swarmAbort.signal,
      });
    }

    swarmState.phase = 'working';
    renderSwarmDiagram();
    const tWork = performance.now();
    let lastDiagramTick = 0;

    const runWorker = async (w) => {
      const outEl = $('#sw-out-' + w.id), metaEl = $('#sw-meta-' + w.id);
      outEl.textContent = ''; metaEl.textContent = 'streaming…';
      const res = await streamCompletion({
        model: workerModel, temperature: 0.35, max_tokens: 1024, think: false, signal: swarmAbort.signal,
        messages: [
          { role: 'system', content: sharedSystemBrief },
          { role: 'user', content: `You are Worker ${w.id + 1} (${w.role}). Execute your assigned subtask now:\n${w.subtask}` },
        ],
        onUpdate: ({ content, liveTps }) => {
          w.tps = liveTps;
          outEl.textContent = content;
          metaEl.textContent = `${liveTps.toFixed(1)} tok/s…`;
          if (performance.now() - lastDiagramTick > 500) {
            lastDiagramTick = performance.now();
            swarmState.aggTps = swarmState.workers.reduce((acc, x) => acc + (x.tps || 0), 0);
            swarmState.wallSec = (performance.now() - tStart) / 1000;
            renderSwarmLivebar();
          }
        },
      });
      w.status = 'done'; w.output = res.content; w.tps = res.hud.tps; w.evalN = res.hud.eval_n; w.cachePct = res.hud.cache_pct;
      renderMarkdownSafe(outEl, res.content);
      metaEl.textContent = `${w.evalN} tok · ${w.tps.toFixed(1)} t/s${w.cachePct != null ? ' · KV ' + w.cachePct.toFixed(0) + '%' : ''}`;
      swarmState.totalTok += w.evalN;
      const cachedWorkers = swarmState.workers.filter(x => x.cachePct != null);
      swarmState.avgCachePct = cachedWorkers.length ? cachedWorkers.reduce((a, x) => a + x.cachePct, 0) / cachedWorkers.length : 0;
      const workSec = Math.max(0.1, (performance.now() - tWork) / 1000);
      swarmState.aggTps = swarmState.workers.reduce((a, x) => a + x.evalN, 0) / workSec;
      swarmState.wallSec = (performance.now() - tStart) / 1000;
      $('#swarm-stats').textContent = `${swarmState.totalTok} tok · ${swarmState.aggTps.toFixed(1)} tok/s · KV ${swarmState.avgCachePct.toFixed(0)}%`;
      renderSwarmDiagram();
    };

    await Promise.all(swarmState.workers.map(runWorker));

    if (doSynth) {
      swarmState.phase = 'synthesizing';
      renderSwarmDiagram();
      $('#swarm-final-card').style.display = 'block';
      const finalOut = $('#swarm-final-out'), finalMeta = $('#swarm-final-meta');
      finalOut.textContent = ''; finalMeta.textContent = 'synthesizing…';
      const combinedInputs = swarmState.workers.map(w => `### Worker ${w.id + 1}: ${w.role}\n${w.output}`).join('\n\n');
      const synRes = await streamCompletion({
        model: orchModel, temperature: 0.3, max_tokens: 0, think: false, signal: swarmAbort.signal,
        messages: [
          { role: 'system', content: 'You are the lead Orchestrator Synthesizer. Merge the parallel specialist outputs into one clean, cohesive, well-structured Markdown deliverable that directly answers the user task.' },
          { role: 'user', content: `Original Task:\n${task}\n\nSpecialist Worker Outputs:\n${combinedInputs}\n\nProduce the unified final deliverable:` },
        ],
        onUpdate: ({ content, liveTps }) => {
          finalOut.textContent = content;
          finalMeta.textContent = `${liveTps.toFixed(1)} tok/s…`;
        },
      });
      swarmState.finalMd = synRes.content;
      swarmState.totalTok += synRes.hud.eval_n;
      renderMarkdownSafe(finalOut, synRes.content);
      finalMeta.textContent = `${synRes.hud.eval_n} tok · ${synRes.hud.tps.toFixed(1)} tok/s`;
    }

    swarmState.phase = 'done';
    swarmState.wallSec = (performance.now() - tStart) / 1000;
    $('#swarm-stats').textContent = `Done in ${swarmState.wallSec.toFixed(1)}s · ${swarmState.totalTok} tok · ${swarmState.aggTps.toFixed(1)} tok/s workers · KV ${swarmState.avgCachePct.toFixed(0)}%`;
    renderSwarmDiagram();
  } catch (e) {
    swarmState.phase = 'error';
    $('#swarm-stats').textContent = e.name === 'AbortError' ? 'Swarm stopped' : ('Error: ' + e.message);
    renderSwarmDiagram();
  } finally {
    swarmAbort = null;
    btn.disabled = false; btn.textContent = '▶ Run Orchestrator Swarm'; stopBtn.style.display = 'none';
    refreshStatus();
  }
};
renderSwarmDiagram();

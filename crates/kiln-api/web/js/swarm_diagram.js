'use strict';

// ============ SWARM LIVE TIMER, PHASE TIMELINE & INTERACTIVE SANDBOX DIAGRAM ============

let swarmTimerHandle = null;

function formatSwarmClock(sec) {
  const s = Math.max(0, Number(sec) || 0);
  const mins = Math.floor(s / 60);
  const rem = s - mins * 60;
  const whole = Math.floor(rem);
  const tenths = Math.floor((rem - whole) * 10);
  return `${String(mins).padStart(2, '0')}:${String(whole).padStart(2, '0')}.${tenths}`;
}

function formatShortDur(ms) {
  if (ms == null || ms <= 0) return '—';
  const s = ms / 1000;
  return s < 10 ? s.toFixed(1) + 's' : s.toFixed(0) + 's';
}

function startSwarmTimer() {
  stopSwarmTimer();
  const update = () => {
    if (!swarmState.tStart) return;
    const now = performance.now();
    swarmState.wallSec = (now - swarmState.tStart) / 1000;
    const el = $('#swarm-timer-val');
    if (el) el.textContent = formatSwarmClock(swarmState.wallSec);
    const pill = $('#swarm-timer-pill');
    if (pill) {
      pill.classList.toggle('running', ['planning', 'caching', 'working', 'testing', 'synthesizing'].includes(swarmState.phase));
      pill.classList.toggle('done', swarmState.phase === 'done');
      pill.classList.toggle('err', swarmState.phase === 'error');
    }
    // Live-tick active phase duration without rebuilding SVG
    const ph = swarmState.phase;
    if (swarmState.phaseStart && swarmState.phaseStart[ph]) {
      const pEl = $('#sw-pt-' + ph);
      if (pEl) pEl.textContent = formatShortDur(now - swarmState.phaseStart[ph]);
    }
    // Live-tick running worker stopwatches
    for (const w of swarmState.workers || []) {
      if (w.status === 'running' && w.tStart) {
        const wEl = $('#sw-wt-' + w.id);
        if (wEl) wEl.textContent = formatShortDur(now - w.tStart);
      }
    }
    const wallEl = $('#sw-lb-wall');
    if (wallEl) wallEl.textContent = formatSwarmClock(swarmState.wallSec);
  };
  update();
  swarmTimerHandle = setInterval(update, 100);
}

function stopSwarmTimer() {
  if (swarmTimerHandle) {
    clearInterval(swarmTimerHandle);
    swarmTimerHandle = null;
  }
  const el = $('#swarm-timer-val');
  if (el) el.textContent = formatSwarmClock(swarmState.wallSec || 0);
  const pill = $('#swarm-timer-pill');
  if (pill) {
    pill.classList.remove('running');
    pill.classList.toggle('done', swarmState.phase === 'done');
    pill.classList.toggle('err', swarmState.phase === 'error');
  }
}

function beginSwarmPhase(ph) {
  const now = performance.now();
  const prev = swarmState.phase;
  if (prev && swarmState.phaseStart && swarmState.phaseStart[prev] && !swarmState.phaseMs[prev]) {
    swarmState.phaseMs[prev] = now - swarmState.phaseStart[prev];
  }
  swarmState.phase = ph;
  if (!swarmState.phaseStart) swarmState.phaseStart = {};
  if (!swarmState.phaseMs) swarmState.phaseMs = {};
  if (['planning', 'caching', 'working', 'testing', 'synthesizing'].includes(ph)) {
    swarmState.phaseStart[ph] = now;
  }
  renderSwarmPhases();
  renderSwarmDiagram();
}

function renderSwarmPhases() {
  const wrap = $('#swarm-phases');
  if (!wrap) return;
  wrap.replaceChildren();
  const sandboxOn = swarmState.sandboxEnabled !== false;
  const steps = [
    { id: 'planning', num: 1, label: 'Orchestrator' },
    { id: 'caching', num: 2, label: 'Shared KV' },
    { id: 'working', num: 3, label: sandboxOn ? 'Workers + Code' : 'Parallel Workers' },
    ...(sandboxOn ? [{ id: 'testing', num: 4, label: 'Sandbox Tests' }] : []),
    { id: 'synthesizing', num: sandboxOn ? 5 : 4, label: 'Synthesizer' },
  ];
  const order = steps.map(s => s.id);
  const curIdx = order.indexOf(swarmState.phase);
  const allDone = swarmState.phase === 'done';

  for (let i = 0; i < steps.length; i++) {
    const st = steps[i];
    const done = allDone || (curIdx > i) || (swarmState.phaseMs && swarmState.phaseMs[st.id] > 0 && swarmState.phase !== st.id);
    const active = swarmState.phase === st.id;
    const chip = document.createElement('div');
    chip.className = 'phase-chip' + (active ? ' active' : done ? ' done' : '');
    const badge = document.createElement('span');
    badge.className = 'phase-num';
    badge.textContent = done ? '✓' : String(st.num);
    const lbl = document.createElement('span');
    lbl.textContent = st.label;
    const tm = document.createElement('span');
    tm.className = 'phase-tm';
    tm.id = 'sw-pt-' + st.id;
    const ms = swarmState.phaseMs?.[st.id];
    tm.textContent = ms ? formatShortDur(ms) : (active ? '0.0s' : '—');
    chip.append(badge, lbl, tm);
    wrap.appendChild(chip);
  }
}

function escXml(s) {
  return String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

function svgBox(x, y, w, h, l1, l2, cls = '', l2cls = 't2', extraAttrs = '') {
  return `<g class="bx ${cls}" ${extraAttrs}><rect x="${x}" y="${y}" width="${w}" height="${h}" rx="7"/><text class="t1" x="${x + w / 2}" y="${y + h / 2 - (l2 ? 4 : -4)}" text-anchor="middle">${escXml(l1)}</text>${l2 ? `<text class="${l2cls}" x="${x + w / 2}" y="${y + h / 2 + 12}" text-anchor="middle">${escXml(l2)}</text>` : ''}</g>`;
}

function svgNum(x, y, n) {
  return `<g class="num"><circle cx="${x}" cy="${y}" r="8.5"/><text x="${x}" y="${y + 3.5}">${n}</text></g>`;
}

const KILN_SVG_DEFS = `<defs>
  <pattern id="k-grid" width="22" height="22" patternUnits="userSpaceOnUse">
    <circle cx="1.5" cy="1.5" r="0.9" fill="currentColor" opacity="0.11"/>
  </pattern>
  <filter id="k-glow-f" x="-18%" y="-18%" width="136%" height="136%">
    <feGaussianBlur stdDeviation="3.2" result="blur"/>
    <feMerge><feMergeNode in="blur"/><feMergeNode in="SourceGraphic"/></feMerge>
  </filter>
  <marker id="k-ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
    <path class="ahp" d="M0,0 L10,5 L0,10 z"/>
  </marker>
</defs>`;

function renderSwarmLivebar() {
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers')?.value || defaultSwarmMax, 10) || 4));
  const ph = swarmState.phase;
  const workers = swarmState.workers.length ? swarmState.workers : Array.from({ length: maxW }, (_, i) => ({
    id: i, role: `Worker ${i + 1}`, status: 'idle', tps: 0, cachePct: null, evalN: 0, activeTool: null, filesWritten: 0, cmdsRun: 0,
  }));
  const n = workers.length;
  const lb = $('#swarm-livebar');
  if (!lb) return;
  lb.replaceChildren();

  const stSp = document.createElement('span');
  const dot = document.createElement('span');
  const isHot = ['planning', 'caching', 'working', 'testing', 'synthesizing'].includes(ph);
  dot.className = 'dot ' + (isHot ? 'hot' : 'live');
  dot.style.cssText = 'display:inline-block;margin-right:6px';
  const phaseLabel = {
    idle: 'IDLE — READY FOR TASK',
    planning: 'PHASE 1 · ORCHESTRATOR PLANNING',
    caching: 'PHASE 2 · WARMING SHARED KV CACHE',
    working: `PHASE 3 · ${workers.filter(w => w.status === 'running').length}/${n} SANDBOX WORKERS ACTIVE`,
    testing: 'PHASE 4 · EXECUTING & VERIFYING IN SANDBOX',
    synthesizing: 'PHASE 5 · SYNTHESIZING DELIVERABLE',
    done: 'SWARM COMPLETE',
    error: 'STOPPED / ERROR',
  }[ph] || ph.toUpperCase();
  stSp.append(dot, document.createTextNode(phaseLabel));

  const mk = (k, v, id) => {
    const s = document.createElement('span');
    s.textContent = k + ' ';
    const b = document.createElement('b');
    if (id) b.id = id;
    b.textContent = v;
    s.appendChild(b);
    return s;
  };

  lb.append(
    stSp,
    mk('WORKERS', `${n} max`),
    mk('KV CACHE', `${(swarmState.avgCachePct || 0).toFixed(0)}%`),
    mk('SPEED', `${(swarmState.aggTps || 0).toFixed(1)} tok/s`),
    mk('FILES', String((swarmState.sandboxFiles || []).length)),
    mk('EXECS', String(swarmState.cmdsRun || 0)),
    mk('TESTS', swarmState.verifyReport
      ? (swarmState.verifyReport.passed
        ? `✓ ${swarmState.verifyReport.checks_passed}/${swarmState.verifyReport.checks_total}`
        : `⚠ ${swarmState.verifyReport.checks_passed}/${swarmState.verifyReport.checks_total}`)
      : '—'),
    mk('ELAPSED', formatSwarmClock(swarmState.wallSec || 0), 'sw-lb-wall'),
  );
}

function shortModelLabel(name, maxLen = 14) {
  let s = String(name || 'model').trim();
  // Strip hf.co/<org>/ or hf:<org>/ prefix so long HF model IDs fit neatly inside diagram boxes
  s = s.replace(/^hf\.co\/[^/]+\//i, '').replace(/^hf:[^/]+\//i, '').replace(/:latest$/i, '');
  return s.length > maxLen ? s.slice(0, maxLen - 1) + '…' : s;
}

function renderSwarmDiagram() {
  renderSwarmLivebar();
  renderSwarmPhases();
  const container = $('#swarm-diagram');
  if (!container) return;

  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers')?.value || defaultSwarmMax, 10) || 4));
  const sandboxOn = ($('#swarm-sandbox-mode')?.checked ?? true);
  const rawOrch = $('#swarm-orch-model')?.value || userDefaultModel || 'model';
  const rawWork = $('#swarm-worker-model')?.value || rawOrch;
  const orchName = shortModelLabel(rawOrch, 13);
  const workName = shortModelLabel(rawWork, 15);
  const ph = swarmState.phase;
  const workers = swarmState.workers.length ? swarmState.workers : Array.from({ length: maxW }, (_, i) => ({
    id: i, role: `Worker ${i + 1}`, status: 'idle', tps: 0, cachePct: null, evalN: 0, activeTool: null, filesWritten: 0, cmdsRun: 0, elapsedMs: 0,
  }));
  const n = workers.length;

  const wH = 52, wGap = 11;
  const workersBlockH = n * wH + (n - 1) * wGap;
  const topPad = 42;
  const startY = topPad + 12;
  const midY = Math.round(startY + workersBlockH / 2);
  const sbY = sandboxOn ? (startY + workersBlockH + 46) : 0;
  const totalH = sandboxOn ? (sbY + 92) : Math.max(255, startY + workersBlockH + 40);

  let o = `<svg viewBox="0 0 1180 ${totalH}" role="img" aria-label="Live Kiln Sandboxed Swarm Flow">${KILN_SVG_DEFS}`;
  o += `<rect x="0" y="0" width="1180" height="${totalH}" rx="10" fill="url(#k-grid)" class="grid-bg"/>`;

  // 1. YOUR GOAL
  o += svgNum(66, midY - 40, 1);
  o += svgBox(12, midY - 27, 108, 54, 'YOUR GOAL', sandboxOn ? 'CODE + TEST' : 'TASK PROMPT', ph !== 'idle' ? 'pinned' : '', 't2');

  const w1Hot = ph === 'planning';
  o += `<path class="main ${w1Hot ? 'hot' : ''}" id="sw-p1" d="M120,${midY} H156"/>`;
  if (w1Hot) o += `<circle r="4.5" class="pkt"><animateMotion dur="0.65s" repeatCount="indefinite"><mpath href="#sw-p1"/></animateMotion></circle>`;

  // 2. ORCHESTRATOR
  o += svgNum(224, midY - 44, 2);
  const orchCls = ph === 'planning' ? 'now' : (['caching', 'working', 'testing', 'synthesizing', 'done'].includes(ph) ? 'pinned' : '');
  const orchSub = swarmState.phaseMs?.planning ? `${orchName} · ${formatShortDur(swarmState.phaseMs.planning)}` : orchName;
  o += svgBox(158, midY - 31, 134, 62, 'ORCHESTRATOR', orchSub, orchCls, 't2 tacc');

  const w2Hot = ph === 'caching' || ph === 'working';
  o += `<path class="main ${w2Hot ? 'hot' : ''}" id="sw-p2" d="M292,${midY} H328"/>`;
  if (w2Hot) o += `<circle r="4.5" class="pkt cache"><animateMotion dur="0.72s" repeatCount="indefinite"><mpath href="#sw-p2"/></animateMotion></circle>`;

  // 3. SHARED KV CYLINDER
  o += svgNum(382, midY - 46, 3);
  const kvCls = (ph === 'caching' || ph === 'working') ? 'flash-cache' : (ph === 'done' || ph === 'testing' || ph === 'synthesizing' ? 'pinned' : '');
  const kvPct = swarmState.avgCachePct > 0 ? `${swarmState.avgCachePct.toFixed(0)}% KV HIT` : 'PREFILL ONCE';
  o += `<g class="bx ${kvCls}"><path class="cyl" d="M330,${midY - 22} a52,8.5 0 0 0 104,0 a52,8.5 0 0 0 -104,0 v44 a52,8.5 0 0 0 104,0 v-44"/><text class="t1" x="382" y="${midY + 2}" text-anchor="middle">SHARED KV</text><text class="t2 tok" x="382" y="${midY + 15}" text-anchor="middle">${escXml(kvPct)}</text></g>`;

  // 4. PARALLEL WORKERS CLUSTER
  const grpX = 468, grpW = 310;
  o += `<rect class="grp" x="${grpX}" y="${startY - 24}" width="${grpW}" height="${workersBlockH + 38}" rx="10"/>`;
  o += `<text class="t3" x="${grpX + 12}" y="${startY - 9}">PARALLEL WORKERS (${n} MAX · ${escXml(workName)})</text>`;
  o += svgNum(grpX + grpW - 14, startY - 10, 4);

  const synthEnabled = $('#swarm-synth')?.checked !== false;
  const verifyX = 818, verifyW = 148;
  const synthX = sandboxOn ? 1002 : 830;
  const synthW = sandboxOn ? 164 : 186;

  for (let i = 0; i < n; i++) {
    const w = workers[i];
    const wy = startY + i * (wH + wGap);
    const wcy = wy + wH / 2;
    const isRun = w.status === 'running';
    const isDone = w.status === 'done';
    const isErr = w.status === 'error';
    const cls = isRun ? 'now clickable' : isDone ? 'pinned clickable' : isErr ? 'errbox clickable' : 'dash clickable';

    // Fan-in from Shared KV
    o += `<path class="main ${isRun ? 'hot' : ''}" id="sw-w-in-${i}" d="M434,${midY} H452 V${wcy} H480"/>`;
    if (isRun) {
      o += `<circle r="4" class="pkt"><animateMotion dur="${(0.9 + i * 0.13).toFixed(2)}s" repeatCount="indefinite"><mpath href="#sw-w-in-${i}"/></animateMotion></circle>`;
    }

    // Worker box with LED dot + active tool badge + metrics
    const roleLbl = w.role.length > 22 ? w.role.slice(0, 21) + '…' : w.role;
    let sub = 'READY GPU SLOT';
    if (isRun) {
      if (w.activeTool) sub = `⚡ ${w.activeTool}`;
      else sub = `${w.tps > 0 ? w.tps.toFixed(1) + ' t/s · ' : ''}GENERATING…`;
    } else if (isDone) {
      const fPart = w.filesWritten ? ` · ${w.filesWritten}f` : '';
      const cPart = w.cmdsRun ? ` · ${w.cmdsRun}cmd` : '';
      const tPart = w.elapsedMs ? ` · ${formatShortDur(w.elapsedMs)}` : '';
      sub = `${w.tps.toFixed(1)} t/s${fPart}${cPart}${tPart}`;
    } else if (isErr) {
      sub = 'ERROR — SEE CARD';
    }
    const subCls = isRun ? (w.activeTool ? 't2 twarn' : 't2 tacc') : isDone ? 't2 tok' : 't2';
    o += `<g class="bx ${cls}" data-jump-worker="${i}"><rect x="480" y="${wy}" width="286" height="${wH}" rx="7"/>`;
    const ledFill = isRun ? 'var(--fire-2)' : isDone ? 'var(--ok)' : isErr ? 'var(--err)' : 'var(--border-hi)';
    o += `<circle cx="495" cy="${wy + 19}" r="4" fill="${ledFill}"/>`;
    o += `<text class="t1" x="507" y="${wy + 22}" text-anchor="start">${escXml(roleLbl)}</text>`;
    // Mini right-aligned token/slot pill
    const rightTag = isRun ? `SLOT ${i}` : isDone ? `${w.evalN} tok` : `SLOT ${i}`;
    o += `<text class="t3" x="756" y="${wy + 21}" text-anchor="end">${escXml(rightTag)}</text>`;
    o += `<text class="${subCls}" x="507" y="${wy + 39}" text-anchor="start">${escXml(sub.slice(0, 38))}</text></g>`;

    // Fan-out to Verifier (sandbox mode) or Synthesizer (text mode)
    const nextX = sandboxOn ? verifyX : synthX;
    const outHot = (sandboxOn ? ph === 'testing' : ph === 'synthesizing') && isDone;
    o += `<path class="evt ${outHot ? 'hot' : ''}" id="sw-w-out-${i}" d="M766,${wcy} H794 V${midY} H${nextX - 2}"/>`;
    if (outHot) {
      o += `<circle r="4" class="pkt ${sandboxOn ? 'exec' : 'synth'}"><animateMotion dur="${(0.82 + i * 0.11).toFixed(2)}s" repeatCount="indefinite"><mpath href="#sw-w-out-${i}"/></animateMotion></circle>`;
    }
  }

  // 5. SANDBOX ENVIRONMENT CONTAINER + BIDIRECTIONAL BUS (when Sandbox Mode ON)
  if (sandboxOn) {
    const sbX = 468, sbW = 498, sbH = 74;
    const sbId = swarmState.sandboxId ? swarmState.sandboxId.slice(0, 16) : 'ISOLATED WORKSPACE';
    const fCount = (swarmState.sandboxFiles || []).length;
    const cCount = swarmState.cmdsRun || 0;
    const anyToolActive = workers.some(w => w.status === 'running' && w.activeTool) || ph === 'testing';
    const sbPassed = swarmState.verifyReport?.passed === true;
    const sbFailed = swarmState.verifyReport && !swarmState.verifyReport.passed;
    const sbCls = anyToolActive ? 'now clickable' : sbPassed ? 'pinned clickable' : sbFailed ? 'errbox clickable' : 'clickable';
    const sbTitle = `SANDBOX · ${sbId}`;
    const sbSub = `${fCount} FILES · ${cCount} COMMANDS · ${sbPassed ? '✓ ALL TESTS PASSED' : sbFailed ? '⚠ CHECKS FAILED' : anyToolActive ? 'EXECUTING CODE…' : 'WRITE / EXEC / LIVE PREVIEW'}`;

    // Vertical bidirectional conduits between Parallel Workers cluster <-> Sandbox
    const busXs = [545, 623, 701];
    const workersBottom = startY + workersBlockH + 14;
    const anyWriting = workers.some(w => w.status === 'running' && w.activeTool && w.activeTool.includes('file'));
    const anyRunningCmd = workers.some(w => w.status === 'running' && w.activeTool && (w.activeTool.includes('run') || w.activeTool.includes('verify')));

    busXs.forEach((bx, idx) => {
      const hot = anyToolActive && (idx === 0 || (idx === 1 && anyWriting) || (idx === 2 && anyRunningCmd) || ph === 'working');
      o += `<path class="sb-bus ${hot ? 'hot' : ''}" id="sw-sb-bus-${idx}" d="M${bx},${workersBottom} V${sbY}"/>`;
      if (hot) {
        const clsPkt = idx === 2 ? 'exec' : 'io';
        o += `<circle r="4" class="pkt ${clsPkt}"><animateMotion dur="${(0.85 + idx * 0.18).toFixed(2)}s" repeatCount="indefinite"><mpath href="#sw-sb-bus-${idx}"/></animateMotion></circle>`;
      }
    });

    // Conduit between Verifier & Sandbox
    const verMidX = verifyX + verifyW / 2;
    const verHot = ph === 'testing';
    o += `<path class="sb-bus ${verHot ? 'hot' : ''}" id="sw-sb-ver" d="M${verMidX},${midY + 34} V${sbY}"/>`;
    if (verHot) {
      o += `<circle r="4.5" class="pkt exec"><animateMotion dur="0.72s" repeatCount="indefinite"><mpath href="#sw-sb-ver"/></animateMotion></circle>`;
    }

    // Sandbox Box itself
    o += `<g class="bx sb-box ${sbCls}" data-jump-sandbox="1"><rect x="${sbX}" y="${sbY}" width="${sbW}" height="${sbH}" rx="10"/>`;
    o += `<text class="t3" x="${sbX + 16}" y="${sbY + 20}" text-anchor="start">🧪 ISOLATED CODE &amp; TEST RUNTIME (CLICK TO INSPECT)</text>`;
    o += `<text class="t1" x="${sbX + 16}" y="${sbY + 41}" text-anchor="start">${escXml(sbTitle)}</text>`;
    o += `<text class="t2 ${sbPassed ? 'tok' : anyToolActive ? 'twarn' : 'tinfo'}" x="${sbX + 16}" y="${sbY + 59}" text-anchor="start">${escXml(sbSub)}</text>`;
    // Tool pills on right side of Sandbox box
    const pillLabels = ['write_file', 'run_command', 'live_preview'];
    pillLabels.forEach((pl, pi) => {
      const px = sbX + sbW - 252 + pi * 81;
      o += `<rect x="${px}" y="${sbY + 24}" width="75" height="24" rx="5" class="sb-pill"/>`;
      o += `<text class="t2" x="${px + 37.5}" y="${sbY + 40}" text-anchor="middle">${pl}</text>`;
    });
    o += `</g>`;

    // 5. VERIFIER & TESTS NODE
    o += svgNum(verifyX + verifyW / 2, midY - 46, 5);
    const verCls = ph === 'testing' ? 'now' : sbPassed ? 'pinned' : sbFailed ? 'errbox' : '';
    const verSub = ph === 'testing'
      ? (swarmState.verifyNote || 'RUNNING TESTS…')
      : sbPassed
        ? `✓ ${swarmState.verifyReport.checks_passed}/${swarmState.verifyReport.checks_total} PASSED`
        : sbFailed
          ? `⚠ ${swarmState.verifyReport.checks_passed}/${swarmState.verifyReport.checks_total} CHECKS`
          : 'SYNTAX + AUTO-TESTS';
    o += svgBox(verifyX, midY - 32, verifyW, 64, 'VERIFIER & QA', verSub, verCls, sbPassed ? 't2 tok' : ph === 'testing' ? 't2 texec' : 't2');

    // Arrow Verifier -> Synthesizer
    const synHot = ph === 'synthesizing';
    o += `<path class="main ${synHot ? 'hot' : ''}" id="sw-p-syn" d="M${verifyX + verifyW},${midY} H${synthX - 2}"/>`;
    if (synHot) o += `<circle r="4.5" class="pkt synth"><animateMotion dur="0.7s" repeatCount="indefinite"><mpath href="#sw-p-syn"/></animateMotion></circle>`;
  }

  // FINAL NODE: SYNTHESIZER & LIVE PREVIEW
  o += svgNum(synthX + synthW / 2, midY - 46, sandboxOn ? 6 : 5);
  const synCls = ph === 'synthesizing' ? 'now clickable' : ph === 'done' ? 'pinned clickable' : (!synthEnabled ? 'dash' : '');
  const synTitle = sandboxOn ? 'OUTPUT & PREVIEW' : (synthEnabled ? 'SYNTHESIZER' : 'WORKER OUTPUTS');
  const synSub = ph === 'synthesizing'
    ? 'MERGING REPORT…'
    : ph === 'done'
      ? (swarmState.sandboxHasIndex ? '🌐 LIVE SITE READY' : 'DELIVERABLE READY')
      : (sandboxOn ? 'REPORT + LIVE SITE' : 'FINAL ANSWER');
  o += svgBox(synthX, midY - 32, synthW, 64, synTitle, synSub, synCls, ph === 'done' ? 't2 tok' : 't2 tinfo', 'data-jump-output="1"');

  o += `</svg>`;
  container.innerHTML = o;

  // Bind interactive click navigation on SVG nodes
  container.querySelectorAll('[data-jump-worker]').forEach(el => {
    el.onclick = () => {
      const idx = el.getAttribute('data-jump-worker');
      const card = $('#sw-card-' + idx);
      if (card) {
        card.scrollIntoView({ behavior: 'smooth', block: 'center' });
        card.classList.add('flash-hi');
        setTimeout(() => card.classList.remove('flash-hi'), 1100);
      }
    };
  });
  const sbJump = container.querySelector('[data-jump-sandbox]');
  if (sbJump) {
    sbJump.onclick = () => {
      const card = $('#swarm-sandbox-card');
      if (card && card.style.display !== 'none') card.scrollIntoView({ behavior: 'smooth', block: 'start' });
    };
  }
  const outJump = container.querySelector('[data-jump-output]');
  if (outJump) {
    outJump.onclick = () => {
      const target = swarmState.sandboxHasIndex ? $('#swarm-sandbox-card') : $('#swarm-final-card');
      if (target && target.style.display !== 'none') target.scrollIntoView({ behavior: 'smooth', block: 'start' });
    };
  }
}

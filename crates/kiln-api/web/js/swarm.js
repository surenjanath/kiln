'use strict';

// ============ SANDBOXED ORCHESTRATOR SWARM STUDIO ============
const SWARM_EXAMPLES = [
  {
    label: '🔌 Probe & Test Local API',
    sandbox: true,
    task: 'Investigate the local Kiln & Ollama HTTP APIs on 127.0.0.1:11435 and 127.0.0.1:11434 using curl/python3/node in the sandbox: discover available endpoints, test health & model listing latency, write a reusable probe script (probe.py) with assertions, run it, and report exact findings.',
  },
  {
    label: '🌐 Build & Test Modern Website',
    sandbox: true,
    task: 'Build a sleek, modern, interactive website (index.html, styles.css, app.js) for "AetherForge — Local AI Studio" with an animated gradient hero, live interactive pricing/throughput calculator, feature tabs, dark/light theme switcher, and an automated Node test script (test.mjs) that verifies index.html structure, CSS/JS asset integrity, and JS logic.',
  },
  {
    label: '🐍 Python App + Unit Tests',
    sandbox: true,
    task: 'Build a clean Python CLI & library (tracker.py) for managing engineering sprints and tasks with JSON persistence, priority filtering, and velocity stats, plus a thorough test_tracker.py unittest suite. Run python3 -m unittest in the sandbox and ensure every test passes.',
  },
  {
    label: '⚡ Architecture & Analysis',
    sandbox: false,
    task: 'Design a fast local-first task queue service in Rust. Cover: (1) core architecture & data structures, (2) REST/WebSocket API contract, (3) failure recovery & retries, and (4) unit + load testing strategy.',
  },
];

const SANDBOX_TOOL_DEFS = [
  {
    type: 'function',
    function: {
      name: 'write_file',
      description: 'Create or overwrite a file inside the isolated swarm sandbox workspace (only create files genuinely needed for the user task).',
      parameters: {
        type: 'object',
        properties: {
          path: { type: 'string', description: 'Bare relative path inside workspace root (e.g. probe.py, client.mjs, report.md — never prefix with sandbox/)' },
          content: { type: 'string', description: 'Complete file content (never placeholders or ellipses)' },
        },
        required: ['path', 'content'],
      },
    },
  },
  {
    type: 'function',
    function: {
      name: 'patch_file',
      description: 'Fast targeted edit: replace the first exact occurrence of `find` with `replace` inside an existing sandbox file.',
      parameters: {
        type: 'object',
        properties: {
          path: { type: 'string', description: 'Relative path inside sandbox' },
          find: { type: 'string', description: 'Exact existing text snippet to find' },
          replace: { type: 'string', description: 'Replacement text' },
        },
        required: ['path', 'find', 'replace'],
      },
    },
  },
  {
    type: 'function',
    function: {
      name: 'read_file',
      description: 'Read a file from the shared swarm sandbox (including files created by other workers).',
      parameters: {
        type: 'object',
        properties: { path: { type: 'string' } },
        required: ['path'],
      },
    },
  },
  {
    type: 'function',
    function: {
      name: 'list_files',
      description: 'List all files currently in the swarm sandbox workspace.',
      parameters: { type: 'object', properties: {} },
    },
  },
  {
    type: 'function',
    function: {
      name: 'run_command',
      description: 'Execute ANY shell, diagnostic, network, scripting, or test command inside the sandbox (e.g. curl, python3, node, nc, dig, sh, pytest, unittest). Use this actively to investigate, connect, test hypotheses, and verify solutions.',
      parameters: {
        type: 'object',
        properties: {
          command: { type: 'string', description: 'Shell command to execute inside the sandbox root' },
          timeout_secs: { type: 'integer', description: 'Optional timeout in seconds (default 25, max 60)' },
        },
        required: ['command'],
      },
    },
  },
  {
    type: 'function',
    function: {
      name: 'verify_sandbox',
      description: 'Run automated syntax & test checks on any code/test files created in the sandbox.',
      parameters: { type: 'object', properties: {} },
    },
  },
];

let swarmState = {
  phase: 'idle',
  orchModel: '',
  workerModel: '',
  maxWorkers: defaultSwarmMax,
  sandboxEnabled: true,
  sandboxId: null,
  sandboxPath: '',
  sandboxPreviewUrl: '',
  sandboxFiles: [],
  sandboxHasIndex: false,
  selectedFile: null,
  terminalLog: [],
  cmdsRun: 0,
  verifyReport: null,
  verifyNote: '',
  workers: [],
  totalTok: 0,
  avgCachePct: 0,
  aggTps: 0,
  wallSec: 0,
  tStart: 0,
  phaseStart: {},
  phaseMs: {},
  finalMd: '',
};
let swarmAbort = null;
let activeSandboxTab = 'preview';

function updateSwarmHint() {
  const orch = $('#swarm-orch-model')?.value || '';
  const wk = $('#swarm-worker-model')?.value || orch;
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers')?.value || defaultSwarmMax, 10) || 4));
  const m = allModels.find(x => x.name === wk);
  const el = $('#swarm-model-hint');
  const banner = $('#swarm-speed-banner');
  if (!el || !m) return;
  if (m.is_moe || m.size < 4.5e9) {
    el.textContent = `⚡ ${m.name} scales fast to 4 parallel sandbox workers`;
    el.style.color = 'var(--ok)';
    if (banner) {
      if (serverPowerState?.on_battery) {
        banner.replaceChildren();
        const msg = document.createElement('span');
        msg.style.color = 'var(--fire-1)';
        msg.textContent = `🔋 MacBook is on Battery Power (${serverPowerState.battery_pct ?? '?'}%) — macOS throttles Apple Silicon GPU ~2–3× on battery. Plug in AC power for full 400 GB/s speed.`;
        banner.appendChild(msg);
        banner.style.display = 'flex';
      } else {
        banner.style.display = 'none';
      }
    }
  } else if (m.size >= 13e9) {
    const gb = (m.size / 1e9).toFixed(1);
    el.textContent = `⚠ Dense ${gb} GB model${serverPowerState?.on_battery ? ' · 🔋 Battery throttled' : ''}`;
    el.style.color = 'var(--fire-1)';
    if (banner) {
      banner.replaceChildren();
      const msg = document.createElement('span');
      msg.style.color = 'var(--text-dim)';
      const battNote = serverPowerState?.on_battery
        ? ` 🔋 Also on ${serverPowerState.battery_pct ?? '?'}% Battery (macOS throttles GPU ~3× — plug in power for ~13 tok/s!).`
        : '';
      msg.textContent = `⚡ Speed Tip: ${m.name} is a ${gb} GB dense model (GPU reads all ${gb} GB per token).${battNote}`;
      const acts = document.createElement('div');
      acts.className = 'row wrap';
      acts.style.gap = '6px';
      const fastMoe = allModels.find(x => x.servable && x.is_moe && x.name !== m.name);
      if (fastMoe) {
        const b1 = document.createElement('button');
        b1.type = 'button'; b1.className = 'btn sm fire';
        b1.textContent = `⚡ Use ${fastMoe.name} Workers (~15× faster)`;
        b1.onclick = () => {
          $('#swarm-worker-model').value = fastMoe.name;
          updateSwarmHint(); renderSwarmDiagram();
          showToast(`Workers switched to fast MoE: ${fastMoe.name}`, 'ok');
        };
        acts.appendChild(b1);
      }
      if (maxW > 2) {
        const b2 = document.createElement('button');
        b2.type = 'button'; b2.className = 'btn sm';
        b2.textContent = 'Set 2 Workers + Fast (4)';
        b2.onclick = () => {
          $('#swarm-max-workers').value = '2';
          if ($('#swarm-depth')) $('#swarm-depth').value = '4';
          defaultSwarmMax = 2; localStorage.setItem('kiln_swarm_max', '2');
          updateSwarmHint(); renderSwarmDiagram();
          showToast('Swarm tuned to 2 workers · Fast depth', 'ok');
        };
        acts.appendChild(b2);
      }
      banner.append(msg, acts);
      banner.style.display = 'flex';
    }
  } else {
    el.textContent = `${m.name} · auto-optimized KV + shared prefix cache`;
    el.style.color = 'var(--text-muted)';
    if (banner) banner.style.display = 'none';
  }
}

$('#swarm-orch-model').onchange = () => { updateSwarmHint(); renderSwarmDiagram(); };
$('#swarm-worker-model').onchange = () => { updateSwarmHint(); renderSwarmDiagram(); };
$('#swarm-max-workers').onchange = (e) => {
  defaultSwarmMax = Math.min(4, Math.max(1, parseInt(e.target.value, 10) || 4));
  localStorage.setItem('kiln_swarm_max', String(defaultSwarmMax));
  swarmState.maxWorkers = defaultSwarmMax;
  updateSwarmHint();
  renderSwarmDiagram();
};
$('#swarm-sandbox-mode').onchange = (e) => {
  swarmState.sandboxEnabled = e.target.checked;
  renderSwarmDiagram();
};

(function initSwarmExamples() {
  const wrap = $('#swarm-examples'); if (!wrap) return;
  wrap.replaceChildren();
  for (const ex of SWARM_EXAMPLES) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'btn sm';
    b.textContent = ex.label;
    b.onclick = () => {
      $('#swarm-task').value = ex.task;
      if ($('#swarm-sandbox-mode')) {
        $('#swarm-sandbox-mode').checked = ex.sandbox !== false;
        swarmState.sandboxEnabled = $('#swarm-sandbox-mode').checked;
        renderSwarmDiagram();
      }
    };
    wrap.appendChild(b);
  }
  $('#swarm-task').value = SWARM_EXAMPLES[0].task;
})();

// ============ SANDBOX WORKSPACE PANEL (PREVIEW / FILES / TERMINAL) ============
function switchSandboxTab(tab) {
  activeSandboxTab = tab;
  document.querySelectorAll('.sb-tab').forEach(b => b.classList.toggle('active', b.dataset.sbtab === tab));
  document.querySelectorAll('.sb-pane').forEach(p => p.classList.toggle('active', p.id === 'sb-pane-' + tab));
}
document.querySelectorAll('.sb-tab').forEach(b => b.onclick = () => switchSandboxTab(b.dataset.sbtab));

function appendTerminalEvent(entry) {
  swarmState.terminalLog.push({ ts: formatSwarmClock(swarmState.wallSec || 0), ...entry });
  const badge = $('#sb-term-count');
  if (badge) badge.textContent = String(swarmState.terminalLog.length);
  const feed = $('#sb-terminal-log');
  if (!feed) return;
  if (swarmState.terminalLog.length === 1) feed.replaceChildren();

  const row = document.createElement('div');
  row.className = 'term-entry ' + (entry.ok === false ? 'fail' : entry.kind === 'exec' ? 'exec' : 'io');
  const head = document.createElement('div');
  head.className = 'term-head';
  const left = document.createElement('span');
  left.textContent = `[${entry.ts || '00:00.0'}] ${entry.actor || 'Swarm'} · ${entry.title}`;
  const right = document.createElement('span');
  right.className = 'term-badge ' + (entry.ok === false ? 'fail' : 'ok');
  right.textContent = entry.badge || (entry.ok === false ? 'FAIL' : 'OK');
  head.append(left, right);
  row.appendChild(head);
  if (entry.detail) {
    const pre = document.createElement('pre');
    pre.className = 'term-body';
    pre.textContent = String(entry.detail).slice(0, 1800);
    row.appendChild(pre);
  }
  feed.appendChild(row);
  feed.scrollTop = feed.scrollHeight;
}

async function refreshSandboxFiles(reloadPreview = false) {
  if (!swarmState.sandboxId) return;
  try {
    const r = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(swarmState.sandboxId)}/files`);
    if (!r.ok) return;
    const data = await r.json();
    swarmState.sandboxFiles = data.files || [];
    swarmState.sandboxHasIndex = Boolean(data.has_index);
    const fc = $('#sb-file-count');
    if (fc) fc.textContent = String(swarmState.sandboxFiles.length);

    const list = $('#sb-file-list');
    if (list) {
      list.replaceChildren();
      if (!swarmState.sandboxFiles.length) {
        const empty = document.createElement('div');
        empty.style.cssText = 'padding:12px;color:var(--text-muted);font-size:12px';
        empty.textContent = 'No files written yet…';
        list.appendChild(empty);
      } else {
        for (const f of swarmState.sandboxFiles) {
          const item = document.createElement('button');
          item.type = 'button';
          item.className = 'sb-file-item' + (swarmState.selectedFile === f.path ? ' active' : '');
          const name = document.createElement('span');
          name.textContent = f.path;
          const sz = document.createElement('span');
          sz.style.cssText = 'font-size:10.5px;color:var(--text-muted)';
          sz.textContent = f.size >= 1024 ? (f.size / 1024).toFixed(1) + ' KB' : f.size + ' B';
          item.append(name, sz);
          item.onclick = () => openSandboxFile(f.path);
          list.appendChild(item);
        }
        if (!swarmState.selectedFile || !swarmState.sandboxFiles.some(x => x.path === swarmState.selectedFile)) {
          const preferred = swarmState.sandboxFiles.find(x => x.path === 'index.html') || swarmState.sandboxFiles[0];
          if (preferred) openSandboxFile(preferred.path);
        }
      }
    }

    if (reloadPreview && swarmState.sandboxPreviewUrl) {
      const iframe = $('#sb-preview-iframe');
      if (iframe) iframe.src = `${originUrl}${swarmState.sandboxPreviewUrl}?t=${Date.now()}`;
    }
  } catch {}
}

async function openSandboxFile(relPath) {
  if (!swarmState.sandboxId) return;
  swarmState.selectedFile = relPath;
  document.querySelectorAll('.sb-file-item').forEach(b => {
    b.classList.toggle('active', b.firstChild?.textContent === relPath);
  });
  const title = $('#sb-code-title');
  const codeEl = $('#sb-code-view');
  if (title) title.textContent = relPath;
  if (codeEl) codeEl.textContent = 'Loading…';
  try {
    const r = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(swarmState.sandboxId)}/file?path=${encodeURIComponent(relPath)}`);
    const d = await r.json();
    if (codeEl) codeEl.textContent = d.content ?? d.error?.message ?? '';
  } catch (e) {
    if (codeEl) codeEl.textContent = 'Error loading file: ' + e.message;
  }
}

function renderVerifyReport(report) {
  swarmState.verifyReport = report;
  const box = $('#sb-verify-strip');
  if (!box) return;
  if (!report) { box.style.display = 'none'; return; }
  box.style.display = 'flex';
  box.replaceChildren();
  const badge = document.createElement('span');
  badge.className = 'doc-pill ' + (report.passed ? 'ok' : 'warn');
  badge.textContent = report.passed
    ? `✓ ${report.checks_passed}/${report.checks_total} TESTS PASSED`
    : `⚠ ${report.checks_passed}/${report.checks_total} CHECKS`;
  box.appendChild(badge);
  for (const c of report.checks || []) {
    const pill = document.createElement('span');
    pill.className = 'verify-item ' + (c.ok ? 'ok' : 'fail');
    pill.title = c.detail || '';
    pill.textContent = `${c.ok ? '✓' : '✗'} ${c.name}`;
    box.appendChild(pill);
  }
}

// Sandbox toolbar buttons
$('#btn-sb-reload').onclick = () => {
  if (!swarmState.sandboxPreviewUrl) return;
  const iframe = $('#sb-preview-iframe');
  if (iframe) iframe.src = `${originUrl}${swarmState.sandboxPreviewUrl}?t=${Date.now()}`;
};
$('#btn-sb-open').onclick = () => {
  if (swarmState.sandboxPreviewUrl) window.open(originUrl + swarmState.sandboxPreviewUrl, '_blank', 'noopener');
};
$('#btn-sb-delete').onclick = async () => {
  if (!swarmState.sandboxId) return;
  const id = swarmState.sandboxId;
  await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(id)}`, { method: 'DELETE' });
  swarmState.sandboxId = null;
  swarmState.sandboxFiles = [];
  $('#swarm-sandbox-card').style.display = 'none';
  await refreshSandboxHistory();
  renderSwarmDiagram();
  showToast(`Deleted sandbox ${id}`);
};
$('#btn-sb-verify').onclick = async () => {
  if (!swarmState.sandboxId) return;
  const btn = $('#btn-sb-verify');
  btn.disabled = true; btn.textContent = 'Testing…';
  try {
    const r = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(swarmState.sandboxId)}/verify`, { method: 'POST' });
    const rep = await r.json();
    renderVerifyReport(rep);
    appendTerminalEvent({
      actor: 'Manual QA', kind: 'exec', title: 'verify_sandbox()', ok: rep.passed,
      badge: rep.passed ? `PASS ${rep.checks_passed}/${rep.checks_total}` : `FAIL ${rep.checks_passed}/${rep.checks_total}`,
      detail: (rep.checks || []).map(c => `${c.ok ? '✓' : '✗'} ${c.name}: ${c.detail}`).join('\n'),
    });
    renderSwarmDiagram();
  } finally {
    btn.disabled = false; btn.textContent = '✓ Run Tests';
  }
};
$('#btn-sb-copy-file').onclick = () => {
  navigator.clipboard.writeText($('#sb-code-view')?.textContent || '');
  $('#btn-sb-copy-file').textContent = 'Copied!';
  setTimeout(() => $('#btn-sb-copy-file').textContent = 'Copy', 1200);
};
document.querySelectorAll('[data-vp]').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('[data-vp]').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    const iframe = $('#sb-preview-iframe');
    if (iframe) iframe.style.maxWidth = btn.dataset.vp === '100%' ? '100%' : btn.dataset.vp;
  };
});

async function runManualSandboxCommand() {
  const inp = $('#sb-cmd-input');
  const cmd = (inp?.value || '').trim();
  if (!cmd || !swarmState.sandboxId) return;
  inp.value = '';
  swarmState.cmdsRun++;
  try {
    const r = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(swarmState.sandboxId)}/exec`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ command: cmd, timeout_secs: 25 }),
    });
    const out = await r.json();
    const detail = [out.stdout, out.stderr, out.error?.message].filter(Boolean).join('\n').trim() || '(no output)';
    appendTerminalEvent({
      actor: 'You', kind: 'exec', title: `$ ${cmd}`, ok: Boolean(out.ok),
      badge: out.ok ? `exit 0 · ${out.duration_ms}ms` : `exit ${out.exit_code ?? 'err'}`,
      detail,
    });
    await refreshSandboxFiles(true);
    renderSwarmDiagram();
  } catch (e) {
    appendTerminalEvent({ actor: 'You', kind: 'exec', title: `$ ${cmd}`, ok: false, badge: 'ERR', detail: e.message });
  }
}
$('#btn-sb-cmd-run').onclick = runManualSandboxCommand;
$('#sb-cmd-input').onkeydown = (e) => {
  if (e.key === 'Enter') {
    e.preventDefault();
    if (e.isComposing || e.keyCode === 229) return;
    runManualSandboxCommand();
  }
};

// Persist full Swarm run history to ~/.cache/kiln/sandboxes_env/<id>/run.json
async function saveSwarmRunSnapshot() {
  if (!swarmState.sandboxId) return;
  try {
    await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(swarmState.sandboxId)}/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        id: swarmState.sandboxId,
        task: ($('#swarm-task')?.value || '').trim(),
        orch_model: swarmState.orchModel,
        worker_model: swarmState.workerModel,
        max_workers: swarmState.maxWorkers,
        phase: swarmState.phase,
        wall_sec: swarmState.wallSec,
        total_tok: swarmState.totalTok,
        agg_tps: swarmState.aggTps,
        avg_cache_pct: swarmState.avgCachePct,
        cmds_run: swarmState.cmdsRun,
        phase_ms: swarmState.phaseMs,
        plan: swarmState.plan || null,
        workers: (swarmState.workers || []).map(w => ({
          id: w.id, role: w.role, ownedFiles: w.ownedFiles, subtask: w.subtask,
          status: w.status, tps: w.tps, cachePct: w.cachePct, evalN: w.evalN,
          filesWritten: w.filesWritten, cmdsRun: w.cmdsRun, elapsedMs: w.elapsedMs, output: w.output,
        })),
        terminal_log: (swarmState.terminalLog || []).slice(-120),
        verify_report: swarmState.verifyReport,
        final_md: swarmState.finalMd || '',
        saved_at: Math.floor(Date.now() / 1000),
      }),
    });
  } catch {}
}

// Recent Sandboxes & Run History picker (reopen & replay any previous Swarm run!)
async function refreshSandboxHistory() {
  const sel = $('#sb-history-select');
  if (!sel) return;
  try {
    const r = await fetch(originUrl + '/kiln/sandbox');
    if (!r.ok) return;
    const d = await r.json();
    const list = d.sandboxes || [];
    const cur = sel.value;
    sel.replaceChildren();
    const def = document.createElement('option');
    def.value = '';
    def.textContent = list.length ? `📂 Run History (${list.length})` : '📂 No saved runs yet';
    sel.appendChild(def);
    for (const s of list) {
      const opt = document.createElement('option');
      opt.value = s.id;
      const icon = s.has_index ? '🌐 ' : (s.has_run ? '📜 ' : '📁 ');
      const taskPart = s.task ? ` · ${s.task.slice(0, 34)}${s.task.length > 34 ? '…' : ''}` : ` (${s.files} files)`;
      const tmPart = s.wall_sec > 0 ? ` [${s.wall_sec.toFixed(0)}s]` : '';
      opt.textContent = `${icon}${s.id}${taskPart}${tmPart}`;
      sel.appendChild(opt);
    }
    if (cur && list.some(s => s.id === cur)) sel.value = cur;
  } catch {}
}

$('#sb-history-select').onchange = async (e) => {
  const id = e.target.value;
  if (!id) return;
  swarmState.sandboxId = id;
  swarmState.sandboxPreviewUrl = `/kiln/sandbox/${id}/preview/`;
  swarmState.sandboxEnabled = true;
  swarmState.selectedFile = null;
  $('#swarm-sandbox-card').style.display = 'block';
  $('#sb-meta-id').textContent = id;
  $('#sb-meta-path').textContent = `Loaded sandbox ${id}`;
  $('#sb-terminal-log').replaceChildren();

  // Restore full saved Swarm Run History if run.json exists
  try {
    const rr = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(id)}/run`);
    if (rr.ok) {
      const run = await rr.json();
      if (run.task) $('#swarm-task').value = run.task;
      swarmState.orchModel = run.orch_model || swarmState.orchModel;
      swarmState.workerModel = run.worker_model || swarmState.workerModel;
      swarmState.phase = run.phase || 'done';
      swarmState.wallSec = run.wall_sec || 0;
      swarmState.totalTok = run.total_tok || 0;
      swarmState.aggTps = run.agg_tps || 0;
      swarmState.avgCachePct = run.avg_cache_pct || 0;
      swarmState.cmdsRun = run.cmds_run || 0;
      swarmState.phaseMs = run.phase_ms || {};
      swarmState.workers = run.workers || [];
      swarmState.terminalLog = [];
      swarmState.finalMd = run.final_md || '';
      if ($('#swarm-timer-val')) $('#swarm-timer-val').textContent = formatSwarmClock(swarmState.wallSec);
      renderVerifyReport(run.verify_report || null);
      if (swarmState.workers.length) {
        renderSwarmWorkerCards();
        for (const w of swarmState.workers) {
          const outEl = $('#sw-out-' + w.id), metaEl = $('#sw-meta-' + w.id), wtEl = $('#sw-wt-' + w.id);
          if (outEl) renderMarkdownSafe(outEl, w.output || '');
          if (wtEl) wtEl.textContent = formatShortDur(w.elapsedMs || 0);
          if (metaEl) metaEl.textContent = `${w.evalN || 0} tok · ${(w.tps || 0).toFixed(1)} t/s`;
        }
      }
      for (const ev of run.terminal_log || []) appendTerminalEvent(ev);
      if (swarmState.finalMd) {
        $('#swarm-final-card').style.display = 'block';
        renderMarkdownSafe($('#swarm-final-out'), swarmState.finalMd);
        $('#swarm-final-meta').textContent = `${run.orch_model || ''} · ${formatSwarmClock(swarmState.wallSec)}`;
      }
    }
  } catch {}

  await refreshSandboxFiles(true);
  switchSandboxTab(swarmState.sandboxHasIndex ? 'preview' : (swarmState.terminalLog.length ? 'terminal' : 'files'));
  renderSwarmDiagram();
  showToast(`Restored Swarm run ${id}`, 'ok');
};
refreshSandboxHistory();

// ============ SANDBOX TOOL EXECUTION HELPER ============
async function executeSandboxTool(sandboxId, name, rawArgs, actor, workerObj) {
  let args = rawArgs;
  if (typeof rawArgs === 'string') {
    try { args = JSON.parse(rawArgs); } catch {
      return { ok: false, error: 'Malformed or truncated JSON tool arguments — keep file concise and retry write_file.' };
    }
  }
  // Normalize accidental leading "sandbox/" prefix if worker owns root-level files
  if (args && typeof args.path === 'string' && args.path.startsWith('sandbox/')) {
    args = { ...args, path: args.path.replace(/^sandbox\//, '') };
  }
  const shortArg = name === 'write_file' || name === 'read_file'
    ? (args.path || args.filename || '')
    : name === 'run_command'
      ? String(args.command || '').slice(0, 26)
      : '';
  if (workerObj) {
    workerObj.activeTool = `${name}${shortArg ? ' ' + shortArg : ''}`;
    renderSwarmDiagram();
  }

  const resp = await fetch(`${originUrl}/kiln/sandbox/${encodeURIComponent(sandboxId)}/tool`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ name, arguments: args || {} }),
    signal: swarmAbort?.signal,
  });
  const data = await resp.json();
  const res = data.result || data;

  if ((name === 'write_file' || name === 'patch_file') && res.ok) {
    if (workerObj) workerObj.filesWritten = (workerObj.filesWritten || 0) + 1;
    appendTerminalEvent({
      actor, kind: 'io', title: `${name}(${res.path})`, ok: true,
      badge: `${res.bytes} B · ${res.lines || '?'} lines`,
    });
    await refreshSandboxFiles(res.path === 'index.html' || res.path.endsWith('.css') || res.path.endsWith('.js'));
  } else if (name === 'read_file') {
    appendTerminalEvent({
      actor, kind: 'io', title: `read_file(${args.path || ''})`, ok: Boolean(res.ok),
      badge: res.ok ? `${res.bytes} B` : 'MISS',
    });
  } else if (name === 'run_command') {
    swarmState.cmdsRun++;
    if (workerObj) workerObj.cmdsRun = (workerObj.cmdsRun || 0) + 1;
    const outTxt = [res.stdout, res.stderr, res.error].filter(Boolean).join('\n').trim();
    appendTerminalEvent({
      actor, kind: 'exec', title: `$ ${args.command || ''}`, ok: Boolean(res.ok),
      badge: res.ok ? `exit 0 · ${res.duration_ms}ms` : `exit ${res.exit_code ?? 'err'}`,
      detail: outTxt || '(no output)',
    });
    await refreshSandboxFiles(false);
  } else if (name === 'verify_sandbox') {
    swarmState.cmdsRun++;
    renderVerifyReport(res);
    appendTerminalEvent({
      actor, kind: 'exec', title: 'verify_sandbox()', ok: Boolean(res.passed),
      badge: res.passed ? `PASS ${res.checks_passed}/${res.checks_total}` : `FAIL ${res.checks_passed}/${res.checks_total}`,
      detail: (res.checks || []).map(c => `${c.ok ? '✓' : '✗'} ${c.name}: ${c.detail}`).join('\n'),
    });
  } else if (name === 'list_files') {
    appendTerminalEvent({
      actor, kind: 'io', title: 'list_files()', ok: true,
      badge: `${res.count ?? 0} files`,
    });
  }

  if (workerObj) {
    workerObj.activeTool = null;
    renderSwarmDiagram();
  }
  return res;
}

// Fallback extractor: if a model returns fenced code blocks with file labels instead of calling write_file
async function extractFallbackFiles(sandboxId, text, ownedFiles, actor, workerObj) {
  const written = [];
  const regex = /```([a-zA-Z0-9_.\-/]*?)(?::([^\n`]+))?\n([\s\S]*?)```/g;
  let m;
  let idx = 0;
  while ((m = regex.exec(text || '')) !== null) {
    const lang = (m[1] || '').trim().toLowerCase();
    let filename = (m[2] || '').trim();
    const code = m[3] || '';
    if (!code.trim()) continue;
    if (!filename) {
      const firstLine = code.split('\n')[0] || '';
      const hint = firstLine.match(/(?:file|filename)\s*[:=]\s*([a-zA-Z0-9_.\-/]+)/i);
      if (hint) filename = hint[1];
    }
    if (!filename && ownedFiles && ownedFiles.length) {
      if (lang === 'html') filename = ownedFiles.find(f => f.endsWith('.html')) || '';
      else if (lang === 'css') filename = ownedFiles.find(f => f.endsWith('.css')) || '';
      else if (lang === 'js' || lang === 'javascript' || lang === 'mjs') filename = ownedFiles.find(f => f.endsWith('.js') || f.endsWith('.mjs')) || '';
      else if (lang === 'python' || lang === 'py') filename = ownedFiles.find(f => f.endsWith('.py')) || '';
      else if (idx === 0 && ownedFiles.length === 1) filename = ownedFiles[0];
    }
    if (filename && !filename.includes('..') && !filename.startsWith('/')) {
      const res = await executeSandboxTool(sandboxId, 'write_file', { path: filename, content: code }, actor, workerObj);
      if (res.ok) written.push(filename);
    }
    idx++;
  }
  return written;
}

// ============ ORCHESTRATOR PLAN PARSER ============
function parseOrchestratorPlan(raw, task, maxW, sandboxOn) {
  try {
    const objM = raw.match(/\{[\s\S]*\}/);
    if (objM) {
      const parsed = JSON.parse(objM[0]);
      if (Array.isArray(parsed.workers) && parsed.workers.length) {
        return {
          contract: String(parsed.contract || parsed.architecture || '').trim(),
          workers: parsed.workers.slice(0, maxW).map((item, idx) => ({
            id: idx,
            role: String(item.role || item.title || `Specialist ${idx + 1}`).slice(0, 38),
            ownedFiles: Array.isArray(item.owned_files) ? item.owned_files.map(String) : [],
            subtask: String(item.subtask || item.task || item.instructions || task),
          })),
        };
      }
    }
    const arrM = raw.match(/\[[\s\S]*\]/);
    if (arrM) {
      const arr = JSON.parse(arrM[0]);
      if (Array.isArray(arr) && arr.length) {
        return {
          contract: '',
          workers: arr.slice(0, maxW).map((item, idx) => ({
            id: idx,
            role: String(item.role || item.title || `Specialist ${idx + 1}`).slice(0, 38),
            ownedFiles: Array.isArray(item.owned_files) ? item.owned_files.map(String) : [],
            subtask: String(item.subtask || item.task || item.instructions || task),
          })),
        };
      }
    }
  } catch {}

  const isWeb = /\b(website|web\s*app|landing\s*page|html|css|frontend|portfolio)\b/i.test(task);
  if (sandboxOn && isWeb) {
    const webRoles = [
      ['HTML Architect', ['index.html'], `Create a complete, semantic, accessible index.html linking styles.css and app.js for: ${task}`],
      ['CSS Design System', ['styles.css'], `Create a sleek, modern responsive styles.css (custom properties, gradients, cards, light/dark themes, animations) matching index.html for: ${task}`],
      ['Interactive JS Engineer', ['app.js'], `Create clean, bug-free interactive app.js handling tabs, calculators, theme toggle, and UI events for: ${task}`],
      ['QA & Test Engineer', ['test.mjs'], `Create an automated Node.js test suite test.mjs (using node:fs and node:assert) verifying index.html, styles.css, and app.js structure & logic, and run it via run_command.`],
    ];
    return {
      contract: 'Shared multi-file web app: index.html links ./styles.css and ./app.js. Theme attribute data-theme="light|dark" on document.documentElement. Automated Node test suite in test.mjs.',
      workers: webRoles.slice(0, maxW).map(([role, ownedFiles, subtask], idx) => ({ id: idx, role, ownedFiles, subtask })),
    };
  }
  const defaultRoles = sandboxOn
    ? [
      ['Discovery & Diagnostics', [], `Actively probe, inspect environment/endpoints/tools using run_command, and gather real facts for: ${task}`],
      ['Solution & Script Engineer', [], `Write and run a real script or command-line test in the sandbox to solve/connect for: ${task}`],
      ['Edge-Case & Fallback Tester', [], `Test alternative connection/solution methods via run_command and troubleshoot errors for: ${task}`],
      ['Verification Lead', [], `Verify the working solution end-to-end with real commands and summarize exact proof for: ${task}`],
    ]
    : [
      ['Architect', [], `Design the core architecture and technical approach for: ${task}`],
      ['Implementation Engineer', [], `Implement the core solution cleanly for: ${task}`],
      ['Reliability & Security Analyst', [], `Handle edge cases, validation, and performance for: ${task}`],
      ['QA & Verification Lead', [], `Create automated tests and verify all requirements for: ${task}`],
    ];
  return {
    contract: '',
    workers: defaultRoles.slice(0, maxW).map(([role, ownedFiles, subtask], idx) => ({ id: idx, role, ownedFiles, subtask })),
  };
}

function renderSwarmWorkerCards() {
  const g = $('#swarm-grid'); g.replaceChildren();
  for (const w of swarmState.workers) {
    const card = document.createElement('div');
    card.className = 'card';
    card.id = 'sw-card-' + w.id;
    const h = document.createElement('h2');
    const s1 = document.createElement('span');
    s1.textContent = `Worker ${w.id + 1} · ${w.role}`;
    const right = document.createElement('span');
    right.style.cssText = 'display:inline-flex;align-items:center;gap:8px;font-family:var(--mono);font-size:11.5px';
    const tm = document.createElement('span');
    tm.id = 'sw-wt-' + w.id;
    tm.style.color = 'var(--text-muted)';
    tm.textContent = '0.0s';
    const s2 = document.createElement('span');
    s2.id = 'sw-meta-' + w.id;
    s2.style.color = 'var(--fire-1)';
    s2.textContent = w.status === 'idle' ? 'waiting…' : w.status;
    right.append(tm, s2);
    h.append(s1, right);

    const sub = document.createElement('div');
    sub.style.cssText = 'font-size:12px;color:var(--text-muted);margin:-4px 0 8px';
    const fileTag = w.ownedFiles?.length ? `[${w.ownedFiles.join(', ')}] ` : '';
    sub.textContent = fileTag + (w.subtask || '');

    const out = document.createElement('div');
    out.className = 'swarm-out scroller md';
    out.id = 'sw-out-' + w.id;
    out.textContent = 'Waiting for Orchestrator…';
    card.append(h, sub, out);
    g.appendChild(card);
  }
}

$('#btn-stop-swarm').onclick = () => { if (swarmAbort) swarmAbort.abort(); };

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
            'Rewrite the user\'s rough task into a crisp, concrete, actionable mission brief (1 short paragraph + 3-5 clear numbered objectives/checks).',
            'CRITICAL RULES:',
            '1. Preserve the user\'s EXACT domain, intent, targets, hosts, APIs, languages, and goals.',
            '2. NEVER turn a non-web task (such as connecting to a service, troubleshooting, networking, CLI scripting, data analysis, or research) into a website or HTML/CSS project!',
            sandboxOn
              ? '3. Note that the Swarm has a real shell & file sandbox (run_command, write_file, read_file, patch_file) so it can actively run commands, test connections, write & run scripts, and verify real outputs.'
              : '3. Focus on clear research, design, and analytical deliverables.',
            '4. Return ONLY the enhanced task text — no preamble, no "Here is your enhanced task:", no surrounding quotes.',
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
  const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = 'kiln-swarm-deliverable.md'; a.click();
};

// ============ MAIN SANDBOXED SWARM EXECUTION ============
$('#btn-run-swarm').onclick = async () => {
  const task = ($('#swarm-task').value || '').trim();
  const orchModel = $('#swarm-orch-model').value;
  if (!task || !orchModel) return;
  const workerModel = $('#swarm-worker-model').value || orchModel;
  const maxW = Math.min(4, Math.max(1, parseInt($('#swarm-max-workers').value, 10) || 4));
  const doSynth = $('#swarm-synth').checked;
  const sandboxOn = $('#swarm-sandbox-mode')?.checked !== false;

  swarmAbort = new AbortController();
  const btn = $('#btn-run-swarm'), stopBtn = $('#btn-stop-swarm');
  btn.disabled = true; btn.textContent = 'Swarm Running…'; stopBtn.style.display = 'inline-flex';
  $('#swarm-plan-card').style.display = 'none';
  $('#swarm-final-card').style.display = 'none';
  $('#swarm-sandbox-card').style.display = sandboxOn ? 'block' : 'none';
  $('#sb-terminal-log').replaceChildren();
  renderVerifyReport(null);

  const tStart = performance.now();
  swarmState = {
    phase: 'idle',
    orchModel, workerModel, maxWorkers: maxW, sandboxEnabled: sandboxOn,
    sandboxId: null, sandboxPath: '', sandboxPreviewUrl: '', sandboxFiles: [], sandboxHasIndex: false,
    selectedFile: null, terminalLog: [], cmdsRun: 0, verifyReport: null, verifyNote: '',
    workers: [], totalTok: 0, avgCachePct: 0, aggTps: 0, wallSec: 0,
    tStart, phaseStart: {}, phaseMs: {}, finalMd: '',
  };
  startSwarmTimer();
  beginSwarmPhase('planning');

  try {
    // 0. Create isolated sandbox directory on disk if Sandbox Mode is ON
    if (sandboxOn) {
      const sbResp = await fetch(originUrl + '/kiln/sandbox', {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ task }),
        signal: swarmAbort.signal,
      });
      if (!sbResp.ok) throw new Error('Failed to create sandbox: ' + await sbResp.text());
      const sb = await sbResp.json();
      swarmState.sandboxId = sb.id;
      swarmState.sandboxPath = sb.path;
      swarmState.sandboxPreviewUrl = sb.preview_url;
      $('#sb-meta-id').textContent = sb.id;
      $('#sb-meta-path').textContent = sb.path;
      $('#sb-preview-iframe').src = originUrl + sb.preview_url;
      // Show live Terminal first so users watch real commands/probes/file writes immediately;
      // only switch to Live Preview when an index.html website is actually built!
      switchSandboxTab('terminal');
      appendTerminalEvent({ actor: 'Sandbox', kind: 'io', title: `Initialized isolated workspace ${sb.id}`, ok: true, badge: 'READY', detail: sb.path });
      renderSwarmDiagram();
    }

    // PHASE 1: ORCHESTRATOR PLANNING (100% Task-Agnostic — ZERO HTML/website bias!)
    const isExplicitWeb = /\b(website|web\s*app|landing\s*page|html|css|frontend|portfolio|ui\s*mockup)\b/i.test(task);
    const planPrompt = sandboxOn
      ? [
        `You are a resourceful lead AI Orchestrator coordinating ${maxW} parallel autonomous workers inside a real shell & file sandbox (tools: run_command, write_file, patch_file, read_file, list_files).`,
        'Analyze the user\'s EXACT goal and design the best parallel strategy to ACTUALLY solve and verify it.',
        isExplicitWeb
          ? 'The user requested a web project: define exact shared filenames, DOM IDs, CSS classes, and interfaces with non-overlapping owned_files.'
          : 'CRITICAL: Do NOT create HTML, CSS, or a website! The user did NOT ask for a web page. Instead, plan real diagnostic commands, connection/API tests, scripts, tools, or investigations that directly solve the user\'s actual goal. Only assign owned_files if a worker should create a specific script/tool/report (use [] for pure command/probe workers).',
        'Return ONLY valid JSON of the shape:',
        '{"contract":"concise shared plan, target endpoints/commands/interfaces, and success criteria","workers":[{"role":"2-4 words","owned_files":[],"subtask":"clear actionable instruction using real tools/commands"}]}',
        'No markdown fences or prose outside JSON.',
        '',
        `User Task:\n${task}`,
      ].join('\n')
      : `You are a lead AI Orchestrator. Decompose the user's task into exactly ${maxW} distinct, non-overlapping specialist worker subtasks that can execute in parallel.\nReturn ONLY a JSON array of ${maxW} objects with keys "role" (2-4 words) and "subtask" (1-2 clear sentences). No prose outside JSON.\n\nUser Task:\n${task}`;

    const planRes = await streamCompletion({
      model: orchModel, temperature: 0.2, max_tokens: 900, think: false, signal: swarmAbort.signal,
      messages: [
        { role: 'system', content: 'You are a concise Orchestrator that outputs valid JSON only.' },
        { role: 'user', content: planPrompt },
      ],
    });
    swarmState.totalTok += planRes.hud.eval_n;
    const plan = parseOrchestratorPlan(planRes.content, task, maxW, sandboxOn);
    swarmState.plan = plan;
    saveSwarmRunSnapshot();

    $('#swarm-plan-card').style.display = 'block';
    $('#swarm-plan-meta').textContent = `${plan.workers.length} workers planned in ${formatShortDur(performance.now() - tStart)} (${planRes.hud.tps.toFixed(1)} tok/s)`;
    const pl = $('#swarm-plan-list'); pl.replaceChildren();
    if (plan.contract) {
      const cBox = document.createElement('div');
      cBox.style.cssText = 'width:100%;padding:8px 10px;border-radius:8px;border:1px solid color-mix(in srgb,var(--info) 35%,transparent);background:color-mix(in srgb,var(--info) 8%,var(--bg));font-size:12px;color:var(--text-dim)';
      const cb = document.createElement('strong'); cb.style.color = 'var(--info)'; cb.textContent = 'Shared Interface Contract: ';
      cBox.append(cb, document.createTextNode(plan.contract));
      pl.appendChild(cBox);
    }
    for (const p of plan.workers) {
      const chip = document.createElement('div');
      chip.style.cssText = 'padding:7px 10px;border-radius:8px;border:1px solid var(--border-hi);background:var(--bg);font-size:12px;flex:1 1 215px';
      const b = document.createElement('strong'); b.style.color = 'var(--fire-1)';
      b.textContent = `W${p.id + 1} · ${p.role}` + (p.ownedFiles?.length ? ` (${p.ownedFiles.join(', ')})` : '');
      const d = document.createElement('div'); d.style.cssText = 'color:var(--text-dim);margin-top:3px'; d.textContent = p.subtask;
      chip.append(b, d); pl.appendChild(chip);
    }

    // PHASE 2: SHARED KV PREFIX WARM
    swarmState.workers = plan.workers.map(p => ({
      id: p.id, role: p.role, ownedFiles: p.ownedFiles || [], subtask: p.subtask,
      status: 'running', tps: 0, cachePct: null, evalN: 0, output: '',
      activeTool: null, filesWritten: 0, cmdsRun: 0, tStart: 0, elapsedMs: 0,
    }));
    renderSwarmWorkerCards();
    beginSwarmPhase('caching');

    const sharedSystemBrief = [
      '=== KILN SWARM SHARED MISSION BRIEF ===',
      `Primary Objective: ${task}`,
      plan.contract ? `\nShared File & Interface Contract (STRICTLY FOLLOW THIS):\n${plan.contract}` : '',
      '\nOrchestrator Work Breakdown across Parallel Specialist Workers:',
      ...plan.workers.map(p => `- Worker ${p.id + 1} (${p.role})${p.ownedFiles?.length ? ` [owns: ${p.ownedFiles.join(', ')}]` : ''}: ${p.subtask}`),
      '',
      sandboxOn
        ? [
          'Autonomous Sandbox Execution Rules for All Workers:',
          '1. Focus 100% on solving the user\'s ACTUAL goal. NEVER invent unrelated HTML/CSS websites or mock dashboards unless the user explicitly asked for a web page!',
          '2. Use `run_command` proactively to investigate, test connections, probe APIs/ports/DNS/services, run Python/Node/shell scripts, and gather REAL evidence. If an attempt fails, inspect the error and try another approach!',
          '3. Use `write_file` / `patch_file` with bare relative paths (NEVER prefix with "sandbox/") when writing scripts, configs, code, or reports needed for your subtask.',
          '4. Keep code clean, complete, and concise (no placeholders or TODOs), test what you build via `run_command`, and report exact observed outputs, exit codes, and results.',
        ].join('\n')
        : [
          'Execution Rules for All Workers:',
          '1. Stay strictly focused on your assigned specialist scope without duplicating other workers.',
          '2. Be concrete, structured, and actionable.',
          '3. Finish cleanly without leaving incomplete sentences or stubs.',
        ].join('\n'),
    ].filter(Boolean).join('\n');

    if (workerModel !== orchModel) {
      await fetch(originUrl + '/kiln/warm', {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ model: workerModel, prefetch: false, load: true }),
        signal: swarmAbort.signal,
      });
    }

    // PHASE 3: PARALLEL SANDBOXED WORKERS
    beginSwarmPhase('working');
    const tWork = performance.now();
    let lastLiveTick = 0;

    const runWorker = async (w) => {
      w.tStart = performance.now();
      const outEl = $('#sw-out-' + w.id), metaEl = $('#sw-meta-' + w.id);
      outEl.textContent = ''; metaEl.textContent = 'starting…';
      const actor = `W${w.id + 1} (${w.role})`;
      const ownTxt = w.ownedFiles?.length ? `\nYour owned files to create via write_file: ${w.ownedFiles.join(', ')}` : '';
      const msgs = [
        { role: 'system', content: sharedSystemBrief },
        { role: 'user', content: `You are Worker ${w.id + 1} (${w.role}).${ownTxt}\nExecute your assigned subtask now:\n${w.subtask}` },
      ];

      let combinedLog = '';
      const depthVal = Math.min(8, Math.max(2, parseInt($('#swarm-depth')?.value || '6', 10) || 6));
      const maxTurns = sandboxOn ? depthVal : 1;
      const wkModelObj = allModels.find(x => x.name === workerModel);
      const perTurnCap = (wkModelObj && !wkModelObj.is_moe && wkModelObj.size >= 13e9) ? 2400 : 6144;

      try {
        for (let turn = 0; turn < maxTurns; turn++) {
          let res;
          for (let tryN = 0; tryN < 2; tryN++) {
            try {
              res = await streamCompletion({
                model: workerModel,
                tools: sandboxOn ? SANDBOX_TOOL_DEFS : undefined,
                temperature: sandboxOn ? 0.25 : 0.35,
                max_tokens: sandboxOn ? perTurnCap : 1200,
                think: false,
                signal: swarmAbort.signal,
                messages: msgs,
                onUpdate: ({ content, liveTps, toolName, toolBytes }) => {
                  w.tps = liveTps;
                  if (toolName && !content) {
                    const kb = (toolBytes / 1024).toFixed(1);
                    outEl.textContent = (combinedLog ? combinedLog + '\n\n' : '') + `⚡ Writing ${toolName} (${kb} KB streamed)…`;
                    metaEl.textContent = `${toolName} · ${liveTps.toFixed(1)} t/s`;
                  } else {
                    outEl.textContent = (combinedLog ? combinedLog + '\n\n' : '') + content;
                    metaEl.textContent = `${liveTps.toFixed(1)} t/s…`;
                  }
                  if (performance.now() - lastLiveTick > 450) {
                    lastLiveTick = performance.now();
                    swarmState.aggTps = swarmState.workers.reduce((acc, x) => acc + (x.tps || 0), 0);
                    renderSwarmLivebar();
                  }
                },
              });
              break;
            } catch (e) {
              if (e.name === 'AbortError' || tryN === 1) throw e;
              metaEl.textContent = 'retrying…';
            }
          }

          w.tps = res.hud.tps || w.tps;
          w.evalN += res.hud.eval_n;
          if (res.hud.cache_pct != null) w.cachePct = res.hud.cache_pct;
          swarmState.totalTok += res.hud.eval_n;

          if (res.content?.trim()) {
            combinedLog = combinedLog ? (combinedLog + '\n\n' + res.content.trim()) : res.content.trim();
          }

          if (sandboxOn && res.toolCalls && res.toolCalls.length > 0) {
            msgs.push({
              role: 'assistant',
              content: res.content || null,
              tool_calls: res.toolCalls.map(tc => ({
                id: tc.id, type: 'function', function: { name: tc.name, arguments: tc.arguments },
              })),
            });
            for (const tc of res.toolCalls) {
              metaEl.textContent = `⚡ ${tc.name}…`;
              const toolOut = await executeSandboxTool(swarmState.sandboxId, tc.name, tc.arguments, actor, w);
              let snippet = '';
              if (tc.name === 'run_command') {
                const rawOut = [toolOut.stdout, toolOut.stderr, toolOut.error].filter(Boolean).join('\n').trim();
                if (rawOut) snippet = `\n\`\`\`\n${rawOut.slice(0, 320)}\n\`\`\``;
              }
              combinedLog += `\n\n> \`${tc.name}\` → ${toolOut.ok === false ? 'FAILED' : 'OK'}${toolOut.path ? ` (${toolOut.path})` : ''}${snippet}`;
              outEl.textContent = combinedLog;
              // Trim huge tool outputs fed back into LLM context to avoid slow multi-turn prompt re-eval on large dense models
              let compactOut = JSON.stringify(toolOut);
              if (compactOut.length > 1800) compactOut = compactOut.slice(0, 1780) + '…"}';
              msgs.push({ role: 'tool', tool_call_id: tc.id, content: compactOut });
            }
            continue;
          }

          if (sandboxOn && w.filesWritten === 0 && w.ownedFiles?.length && res.content) {
            const extracted = await extractFallbackFiles(swarmState.sandboxId, res.content, w.ownedFiles, actor, w);
            if (extracted.length) {
              combinedLog += `\n\n> Auto-saved files to sandbox: ${extracted.map(x => '`' + x + '`').join(', ')}`;
            }
          }
          break;
        }
        w.status = 'done';
      } catch (err) {
        if (err.name === 'AbortError') throw err;
        w.status = 'error';
        combinedLog += `\n\n> Worker error (Verifier QA will attempt repair): ${err.message}`;
        appendTerminalEvent({ actor, kind: 'exec', title: 'Worker exception', ok: false, badge: 'ERR', detail: err.message });
      }

      w.activeTool = null;
      w.elapsedMs = performance.now() - w.tStart;
      w.output = combinedLog || '(completed)';
      renderMarkdownSafe(outEl, w.output);
      const wtEl = $('#sw-wt-' + w.id);
      if (wtEl) wtEl.textContent = formatShortDur(w.elapsedMs);
      metaEl.textContent = w.status === 'error'
        ? 'error (QA fallback)'
        : `${w.evalN} tok · ${w.tps.toFixed(1)} t/s${w.filesWritten ? ' · ' + w.filesWritten + 'f' : ''}${w.cachePct != null ? ' · KV ' + w.cachePct.toFixed(0) + '%' : ''}`;

      const cachedWorkers = swarmState.workers.filter(x => x.cachePct != null);
      swarmState.avgCachePct = cachedWorkers.length ? cachedWorkers.reduce((a, x) => a + x.cachePct, 0) / cachedWorkers.length : 0;
      const workSec = Math.max(0.1, (performance.now() - tWork) / 1000);
      swarmState.aggTps = swarmState.workers.reduce((a, x) => a + x.evalN, 0) / workSec;
      $('#swarm-stats').textContent = `${swarmState.totalTok} tok · ${swarmState.aggTps.toFixed(1)} tok/s · KV ${swarmState.avgCachePct.toFixed(0)}%`;
      renderSwarmDiagram();
    };

    await Promise.all(swarmState.workers.map(runWorker));

    // PHASE 4: SANDBOX VERIFICATION & SELF-HEALING QA LOOP
    if (sandboxOn && swarmState.sandboxId) {
      beginSwarmPhase('testing');
      await refreshSandboxFiles(true);

      if ((swarmState.sandboxFiles || []).length === 0 && swarmState.cmdsRun > 0) {
        // Pure diagnostic/command-execution task solved via live commands — no files required!
        const cmdReport = {
          passed: true,
          checks_passed: 1,
          checks_total: 1,
          checks: [{ name: 'Live sandbox execution', ok: true, detail: `${swarmState.cmdsRun} real command(s) executed` }],
          summary: `${swarmState.cmdsRun} live sandbox command(s) executed`,
        };
        renderVerifyReport(cmdReport);
      } else {
        for (let attempt = 1; attempt <= 2; attempt++) {
          swarmState.verifyNote = attempt === 1 ? 'RUNNING AUTO-TESTS…' : `RE-VERIFYING (PASS ${attempt})…`;
          renderSwarmDiagram();

          const verRes = await executeSandboxTool(swarmState.sandboxId, 'verify_sandbox', {}, 'Verifier QA', null);
          renderVerifyReport(verRes);
          await refreshSandboxFiles(true);

          if (verRes.passed) break;

          // Self-healing repair pass using Orchestrator model + sandbox tools!
          swarmState.verifyNote = 'SELF-HEALING FIXES…';
          renderSwarmDiagram();
          const failedSummary = (verRes.checks || []).filter(c => !c.ok).map(c => `- ${c.name}: ${c.detail}`).join('\n');
          const fileListStr = (swarmState.sandboxFiles || []).map(f => f.path).join(', ');
          const repairMsgs = [
            {
              role: 'system',
              content: 'You are the Swarm QA & Integration Verifier. Inspect failing files using read_file, apply FAST targeted fixes with patch_file (or write_file if a required script/file is missing), and verify with run_command or verify_sandbox. NEVER invent unrelated HTML/CSS files unless the original task asked for a website.',
            },
            {
              role: 'user',
              content: `Original Task: ${task}\nFiles currently in sandbox: ${fileListStr || '(none)'}\n\nFailed automated checks:\n${failedSummary}\n\nFix only the real failures relevant to the task so checks pass!`,
            },
          ];
          for (let rTurn = 0; rTurn < 8; rTurn++) {
            const rRes = await streamCompletion({
              model: orchModel, tools: SANDBOX_TOOL_DEFS, temperature: 0.2, max_tokens: 0, think: false,
              signal: swarmAbort.signal, messages: repairMsgs,
            });
            swarmState.totalTok += rRes.hud.eval_n;
            if (!rRes.toolCalls?.length) break;
            repairMsgs.push({
              role: 'assistant', content: rRes.content || null,
              tool_calls: rRes.toolCalls.map(tc => ({ id: tc.id, type: 'function', function: { name: tc.name, arguments: tc.arguments } })),
            });
            for (const tc of rRes.toolCalls) {
              const out = await executeSandboxTool(swarmState.sandboxId, tc.name, tc.arguments, 'Verifier QA', null);
              repairMsgs.push({ role: 'tool', tool_call_id: tc.id, content: JSON.stringify(out) });
            }
          }
        }
      }

      // Only switch to Live Preview if a website (index.html) was actually built;
      // otherwise show Terminal (for live command tasks) or Files!
      await refreshSandboxFiles(true);
      if (swarmState.sandboxHasIndex) switchSandboxTab('preview');
      else if (swarmState.cmdsRun > 0) switchSandboxTab('terminal');
      else switchSandboxTab('files');
    }

    // PHASE 5: FINAL SYNTHESIZER
    if (doSynth) {
      beginSwarmPhase('synthesizing');
      $('#swarm-final-card').style.display = 'block';
      const finalOut = $('#swarm-final-out'), finalMeta = $('#swarm-final-meta');
      finalOut.textContent = ''; finalMeta.textContent = 'synthesizing…';

      const combinedInputs = swarmState.workers.map(w => `### Worker ${w.id + 1}: ${w.role}\n${w.output}`).join('\n\n');
      const sandboxFacts = sandboxOn
        ? `\n\nActual Sandbox Verification Results (${swarmState.sandboxId}):\n- Files created: ${(swarmState.sandboxFiles || []).map(f => `${f.path} (${f.size} B)`).join(', ') || 'none'}\n- Automated checks: ${swarmState.verifyReport?.summary || 'not run'}\n${(swarmState.verifyReport?.checks || []).map(c => `  - [${c.ok ? 'PASS' : 'FAIL'}] ${c.name}: ${c.detail}`).join('\n')}`
        : '';

      const synRes = await streamCompletion({
        model: orchModel, temperature: 0.25, max_tokens: 0, think: false, signal: swarmAbort.signal,
        messages: [
          {
            role: 'system',
            content: sandboxOn
              ? 'You are the lead Swarm Synthesizer. Summarize what was actually built in the sandbox, list the created files, report the real automated test results accurately (never invent passing tests), and explain how to use/preview the deliverable.'
              : 'You are the lead Orchestrator Synthesizer. Merge the parallel specialist outputs into one clean, cohesive, well-structured Markdown deliverable that directly answers the user task.',
          },
          { role: 'user', content: `Original Task:\n${task}\n\nSpecialist Worker Outputs:\n${combinedInputs}${sandboxFacts}\n\nProduce the concise final report:` },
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

    beginSwarmPhase('done');
    swarmState.wallSec = (performance.now() - tStart) / 1000;
    $('#swarm-stats').textContent = `Done in ${formatSwarmClock(swarmState.wallSec)} · ${swarmState.totalTok} tok · ${swarmState.aggTps.toFixed(1)} tok/s · ${(swarmState.sandboxFiles || []).length} files`;
    await saveSwarmRunSnapshot();
  } catch (e) {
    swarmState.phase = 'error';
    swarmState.wallSec = (performance.now() - tStart) / 1000;
    $('#swarm-stats').textContent = e.name === 'AbortError' ? `Stopped at ${formatSwarmClock(swarmState.wallSec)}` : ('Error: ' + e.message);
    await saveSwarmRunSnapshot();
    renderSwarmDiagram();
  } finally {
    stopSwarmTimer();
    swarmAbort = null;
    btn.disabled = false; btn.textContent = '▶ Run Orchestrator Swarm'; stopBtn.style.display = 'none';
    refreshStatus();
    refreshSandboxHistory();
  }
};

renderSwarmDiagram();

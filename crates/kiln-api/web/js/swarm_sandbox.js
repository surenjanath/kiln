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


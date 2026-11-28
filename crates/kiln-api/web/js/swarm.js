'use strict';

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

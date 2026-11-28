'use strict';

// ============ ARENA: MULTI-TURN SIDE-BY-SIDE COMPARE + WINNER BADGE + LOCAL LEADERBOARD ============
let arenaHistoryA = [];
let arenaHistoryB = [];
let lastArenaRound = null;
let arenaStats = JSON.parse(localStorage.getItem('kiln_arena_leaderboard_v1') || '{}');

function saveArenaStats() {
  localStorage.setItem('kiln_arena_leaderboard_v1', JSON.stringify(arenaStats));
}

function recordArenaSpeed(name, tps) {
  if (!name || !tps) return;
  const cur = arenaStats[name] || { wins: 0, ties: 0, losses: 0, tpsSum: 0, tpsN: 0 };
  cur.tpsSum += tps; cur.tpsN += 1;
  arenaStats[name] = cur;
  saveArenaStats();
  renderArenaLeaderboard();
}

function renderArenaLeaderboard() {
  const tb = $('#arena-lb-body'); if (!tb) return;
  const rows = Object.entries(arenaStats).map(([name, s]) => ({
    name, wins: s.wins || 0, ties: s.ties || 0, losses: s.losses || 0,
    avgTps: s.tpsN ? s.tpsSum / s.tpsN : 0,
    score: (s.wins || 0) * 3 + (s.ties || 0) - (s.losses || 0),
  })).sort((a, b) => b.score - a.score || b.avgTps - a.avgTps);
  tb.replaceChildren();
  if (!rows.length) {
    const tr = document.createElement('tr'); const td = document.createElement('td'); td.colSpan = 5;
    td.style.color = 'var(--text-muted)';
    td.textContent = 'Run a comparison and vote to track your local model rankings.';
    tr.appendChild(td); tb.appendChild(tr); return;
  }
  for (const r of rows) {
    const tr = document.createElement('tr');
    const c1 = document.createElement('td'); c1.className = 'mono'; c1.textContent = r.name;
    const c2 = document.createElement('td'); c2.className = 'mono'; c2.style.color = 'var(--ok)'; c2.textContent = String(r.wins);
    const c3 = document.createElement('td'); c3.className = 'mono'; c3.textContent = String(r.ties);
    const c4 = document.createElement('td'); c4.className = 'mono'; c4.style.color = 'var(--text-muted)'; c4.textContent = String(r.losses);
    const c5 = document.createElement('td'); c5.className = 'mono'; c5.style.color = 'var(--fire-1)'; c5.textContent = r.avgTps ? r.avgTps.toFixed(1) + ' tok/s' : '—';
    tr.append(c1, c2, c3, c4, c5); tb.appendChild(tr);
  }
}

function populateArenaSelectors() {
  const opts = [
    ...allAgents.map(g => ({ val: 'gem:' + g.id, label: `${g.avatar} Gem: ${g.name}` })),
    ...allModels.filter(m => m.servable).map(m => ({ val: m.name, label: `Model: ${m.name}` }))
  ];
  for (const selId of ['#arena-a', '#arena-b']) {
    const sel = $(selId); if (!sel) continue;
    const prev = sel.value;
    sel.replaceChildren();
    for (const o of opts) sel.add(new Option(o.label, o.val));
    if (prev && opts.some(x => x.val === prev)) sel.value = prev;
  }
  if ($('#arena-b')?.options.length > 1 && $('#arena-a').value === $('#arena-b').value) {
    $('#arena-b').selectedIndex = 1;
  }
  renderArenaLeaderboard();
}

function resetArena() {
  arenaHistoryA = [];
  arenaHistoryB = [];
  lastArenaRound = null;
  $('#arena-a-out').textContent = 'Waiting for prompt…';
  $('#arena-b-out').textContent = 'Waiting for prompt…';
  $('#arena-a-stats').textContent = '';
  $('#arena-b-stats').textContent = '';
  $('#arena-vote-bar').style.display = 'none';
}
$('#btn-arena-reset').onclick = () => { resetArena(); showToast('Arena reset'); };
$('#btn-arena-clear-lb').onclick = () => { arenaStats = {}; saveArenaStats(); renderArenaLeaderboard(); showToast('Leaderboard cleared'); };

function voteArena(winner) {
  if (!lastArenaRound) return;
  const { a, b } = lastArenaRound;
  const sa = arenaStats[a] || { wins: 0, ties: 0, losses: 0, tpsSum: 0, tpsN: 0 };
  const sb = arenaStats[b] || { wins: 0, ties: 0, losses: 0, tpsSum: 0, tpsN: 0 };
  if (winner === 'a') { sa.wins++; sb.losses++; }
  else if (winner === 'b') { sb.wins++; sa.losses++; }
  else { sa.ties++; sb.ties++; }
  arenaStats[a] = sa; arenaStats[b] = sb;
  saveArenaStats(); renderArenaLeaderboard();
  $('#arena-vote-bar').style.display = 'none';
  showToast(winner === 'tie' ? 'Recorded tie' : `Voted for ${winner === 'a' ? a : b}`, 'ok');
}
$('#btn-vote-a').onclick = () => voteArena('a');
$('#btn-vote-tie').onclick = () => voteArena('tie');
$('#btn-vote-b').onclick = () => voteArena('b');

$('#btn-arena-run').onclick = async () => {
  const prompt = $('#arena-prompt').value.trim(); if (!prompt) return;
  const mA = $('#arena-a').value, mB = $('#arena-b').value;
  const lblA = $('#arena-a').selectedOptions[0]?.textContent || mA;
  const lblB = $('#arena-b').selectedOptions[0]?.textContent || mB;
  $('#arena-a-title').textContent = lblA;
  $('#arena-b-title').textContent = lblB;
  $('#arena-prompt').value = '';
  $('#arena-vote-bar').style.display = 'none';

  arenaHistoryA.push({ role: 'user', content: prompt });
  arenaHistoryB.push({ role: 'user', content: prompt });

  const btn = $('#btn-arena-run'); btn.disabled = true; btn.textContent = 'Comparing…';
  const runSide = async (model, hist, think, outSel, statSel) => {
    const out = $(outSel), st = $(statSel);
    out.textContent = ''; st.textContent = 'streaming…';
    const res = await streamCompletion({
      model, messages: hist, temperature: 0.3, max_tokens: 0, think,
      onUpdate: ({ content, liveTps }) => { out.textContent = content; st.textContent = liveTps.toFixed(1) + ' tok/s'; }
    });
    hist.push({ role: 'assistant', content: res.content });
    const transcript = hist.map(m => (m.role === 'user' ? `> **Prompt:** ${m.content}` : m.content)).join('\n\n---\n\n');
    renderMarkdownSafe(out, transcript);
    out.scrollTop = out.scrollHeight;
    recordArenaSpeed(mA === model ? lblA : lblB, res.hud.tps);
    return res.hud;
  };
  try {
    const [hudA, hudB] = await Promise.all([
      runSide(mA, arenaHistoryA, $('#arena-a-think').checked, '#arena-a-out', '#arena-a-stats'),
      runSide(mB, arenaHistoryB, $('#arena-b-think').checked, '#arena-b-out', '#arena-b-stats')
    ]);
    const fmt = (h, badge) => `${badge ? badge + ' · ' : ''}${h.tps.toFixed(1)} tok/s · TTFT ${h.ttft ?? '-'}ms · ${h.eval_n} tok`;
    const ratio = hudA.tps > 0 && hudB.tps > 0 ? Math.max(hudA.tps, hudB.tps) / Math.min(hudA.tps, hudB.tps) : 1;
    const badgeA = hudA.tps > hudB.tps * 1.05 ? `🏆 ${ratio.toFixed(1)}× faster` : '';
    const badgeB = hudB.tps > hudA.tps * 1.05 ? `🏆 ${ratio.toFixed(1)}× faster` : '';
    $('#arena-a-stats').textContent = fmt(hudA, badgeA);
    $('#arena-b-stats').textContent = fmt(hudB, badgeB);
    lastArenaRound = { a: lblA, b: lblB };
    $('#arena-vote-bar').style.display = 'block';
  } finally { btn.disabled = false; btn.textContent = 'Compare Live'; refreshStatus(); }
};
$('#arena-prompt').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); if (e.isComposing || e.keyCode === 229) return; $('#btn-arena-run').click(); }
});
renderArenaLeaderboard();

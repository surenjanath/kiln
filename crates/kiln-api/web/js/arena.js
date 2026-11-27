'use strict';

// ============ ARENA SIDE-BY-SIDE COMPARE ============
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
}

$('#btn-arena-run').onclick = async () => {
  const prompt = $('#arena-prompt').value.trim(); if (!prompt) return;
  const mA = $('#arena-a').value, mB = $('#arena-b').value;
  $('#arena-a-title').textContent = $('#arena-a').selectedOptions[0]?.textContent || mA;
  $('#arena-b-title').textContent = $('#arena-b').selectedOptions[0]?.textContent || mB;
  const btn = $('#btn-arena-run'); btn.disabled = true; btn.textContent = 'Comparing…';
  const runSide = async (model, think, outSel, statSel) => {
    const out = $(outSel), st = $(statSel);
    out.textContent = ''; st.textContent = 'streaming…';
    const res = await streamCompletion({
      model, messages: [{ role: 'user', content: prompt }], temperature: 0.3, max_tokens: 0, think,
      onUpdate: ({ content, liveTps }) => { out.textContent = content; st.textContent = liveTps.toFixed(1) + ' tok/s'; }
    });
    renderMarkdownSafe(out, res.content);
    st.textContent = `${res.hud.tps.toFixed(1)} tok/s · TTFT ${res.hud.ttft ?? '-'}ms · ${res.hud.eval_n} tok`;
  };
  try {
    await Promise.all([
      runSide(mA, $('#arena-a-think').checked, '#arena-a-out', '#arena-a-stats'),
      runSide(mB, $('#arena-b-think').checked, '#arena-b-out', '#arena-b-stats')
    ]);
  } finally { btn.disabled = false; btn.textContent = 'Compare Live'; refreshStatus(); }
};
$('#arena-prompt').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') { e.preventDefault(); if (e.isComposing || e.keyCode === 229) return; $('#btn-arena-run').click(); }
});

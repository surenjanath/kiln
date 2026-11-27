/**
 * EmberCloud Interactive Application Logic
 * Zero external dependencies. Handles benchmarks, API playground, pricing, and UI polish.
 */
(function () {
  'use strict';

  // --- Utility: Safe DOM Lookup ---
  const $ = (sel) => document.querySelector(sel);
  const $$ = (sel) => document.querySelectorAll(sel);

  // --- 1. Benchmark Engine ---
  const BENCHMARKS = {
    swarm4: {
      label: 'Swarm-4 Inference',
      desc: 'Distributed batch processing across 4 nodes',
      ember: 1240,
      ollama: 410,
      unit: 'tokens/s'
    },
    loop2x6: {
      label: 'Loop-2x6 Training',
      desc: 'Iterative fine-tuning on 6 GPU cluster',
      ember: 890,
      ollama: 210,
      unit: 'iters/min'
    },
    parallel4: {
      label: 'Parallel-4 Serving',
      desc: 'Concurrent request handling (4-way)',
      ember: 3200,
      ollama: 980,
      unit: 'req/s'
    },
    single: {
      label: 'Single Node Baseline',
      desc: 'Standard local inference on consumer hardware',
      ember: 450,
      ollama: 380,
      unit: 'tokens/s'
    }
  };

  const MAX_VAL = 3500;

  function renderBenchmarks(workloadKey) {
    const container = $('#bench-bars');
    if (!container) return;

    const data = BENCHMARKS[workloadKey];
    if (!data) return;

    const emberPct = Math.min((data.ember / MAX_VAL) * 100, 100);
    const ollamaPct = Math.min((data.ollama / MAX_VAL) * 100, 100);
    const speedup = (data.ember / data.ollama).toFixed(1);

    container.innerHTML = `
      <div class="bench-row">
        <div class="bench-label">
          <span class="bench-name">EmberCloud</span>
          <span class="bench-badge">⚡ ${speedup}x faster</span>
        </div>
        <div class="bench-track">
          <div class="bench-fill ember-fill" style="width: 0%" data-target="${emberPct}"></div>
        </div>
        <div class="bench-value">${data.ember.toLocaleString()} <small>${data.unit}</small></div>
      </div>
      <div class="bench-row">
        <div class="bench-label">
          <span class="bench-name">Ollama Legacy</span>
          <span class="bench-muted">Standard local runtime</span>
        </div>
        <div class="bench-track">
          <div class="bench-fill ollama-fill" style="width: 0%" data-target="${ollamaPct}"></div>
        </div>
        <div class="bench-value">${data.ollama.toLocaleString()} <small>${data.unit}</small></div>
      </div>
      <div class="bench-footer">
        <small>Workload: <strong>${data.label}</strong> — ${data.desc}</small>
      </div>
    `;

    // Animate bars
    requestAnimationFrame(() => {
      const fills = container.querySelectorAll('.bench-fill');
      fills.forEach(fill => {
        const target = fill.getAttribute('data-target');
        fill.style.transition = 'width 1.2s cubic-bezier(0.22, 1, 0.36, 1)';
        fill.style.width = target + '%';
      });
    });
  }

  function initBenchmarks() {
    const select = $('#bench-workload');
    if (!select) return;

    select.addEventListener('change', (e) => {
      renderBenchmarks(e.target.value);
    });

    // Initial render
    renderBenchmarks(select.value);
  }

  // --- 2. API Playground ---
  const API_EXAMPLES = {
    openai: {
      title: 'OpenAI-Compatible API',
      code: `curl http://127.0.0.1:11435/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -d '{
    "model": "ornith:35b",
    "messages": [
      {"role": "user", "content": "Explain edge AI in one sentence"}
    ],
    "stream": true,
    "temperature": 0.7
  }'`
    },
    ollama: {
      title: 'Ollama Native API',
      code: `curl http://127.0.0.1:11435/api/generate \\
  -d '{
    "model": "ornith:35b",
    "prompt": "Explain edge AI in one sentence",
    "stream": true,
    "options": {
      "temperature": 0.7
    }
  }'`
    },
    anthropic: {
      title: 'Anthropic Claude API (via EmberCloud Proxy)',
      code: `curl https://api.anthropic.com/v1/messages \\
  -H "x-api-key: ${'••••••••••••••••••••••••••••••'}" \\
  -H "anthropic-version: 2023-06-01" \\
  -H "Content-Type: application/json" \\
  -d '{
    "model": "claude-3-5-sonnet-20241022",
    "max_tokens": 1024,
    "messages": [
      {"role": "user", "content": "Explain edge AI in one sentence"}
    ]
  }' \\
  # EmberCloud routes to local compute`
    }
  };

  function initPlayground() {
    const tabs = $$('.api-tab');
    const codeBlock = $('#api-code');
    const copyBtn = $('#btn-copy-code');
    const testBtn = $('#btn-test-live');
    const promptInput = $('#live-prompt');
    const output = $('#live-output');

    if (!codeBlock || !copyBtn) return;

    let currentApi = 'openai';

    function switchTab(api) {
      currentApi = api;
      tabs.forEach(tab => {
        tab.classList.toggle('active', tab.dataset.api === api);
      });
      const example = API_EXAMPLES[api];
      if (example) {
        codeBlock.textContent = example.code;
      }
    }

    tabs.forEach(tab => {
      tab.addEventListener('click', () => switchTab(tab.dataset.api));
    });

    // Copy button
    copyBtn.addEventListener('click', async () => {
      const text = codeBlock.textContent;
      if (!text) return;

      try {
        await navigator.clipboard.writeText(text);
        const original = copyBtn.textContent;
        copyBtn.textContent = '✓ Copied!';
        copyBtn.classList.add('copied');
        setTimeout(() => {
          copyBtn.textContent = original;
          copyBtn.classList.remove('copied');
        }, 2000);
      } catch (err) {
        copyBtn.textContent = '✗ Failed';
        setTimeout(() => {
          copyBtn.textContent = 'Copy Code';
        }, 2000);
      }
    });

    // Live test button
    testBtn.addEventListener('click', async () => {
      if (!promptInput || !output) return;

      const prompt = promptInput.value.trim();
      if (!prompt) {
        output.textContent = '// Please enter a prompt...';
        output.classList.add('error');
        setTimeout(() => output.classList.remove('error'), 2000);
        return;
      }

      output.textContent = '// Connecting to EmberCloud Edge...\n// Sending request to http://127.0.0.1:11435/v1/chat/completions';
      output.classList.remove('error');

      const startTime = performance.now();

      try {
        const response = await fetch('http://127.0.0.1:11435/v1/chat/completions', {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json'
          },
          body: JSON.stringify({
            model: 'ornith:35b',
            messages: [
              { role: 'user', content: prompt }
            ],
            stream: false,
            temperature: 0.7
          })
        });

        const elapsed = ((performance.now() - startTime) / 1000).toFixed(2);

        if (!response.ok) {
          throw new Error(`HTTP ${response.status}: ${response.statusText}`);
        }

        const data = await response.json();
        const reply = data.choices?.[0]?.message?.content || 'No response content';

        output.textContent = `// Response received in ${elapsed}s\n// Model: ${data.model || 'ornith:35b'}\n// Tokens: ${data.usage?.total_tokens || 'N/A'}\n\n${reply}`;
      } catch (err) {
        const elapsed = ((performance.now() - startTime) / 1000).toFixed(2);
        output.textContent = `// Request failed after ${elapsed}s\n// Error: ${err.message}\n\n// Make sure EmberCloud is running at http://127.0.0.1:11435`;
        output.classList.add('error');
      }
    });

    // Initialize with first tab
    switchTab('openai');
  }

  // --- 3. Pricing Calculator ---
  function initPricing() {
    const annualCheck = $('#billing-annual');
    const gpuSlider = $('#gpu-slider');
    const gpuCount = $('#gpu-count');
    const pricePro = $('#price-pro');
    const priceCluster = $('#price-cluster');
    const savingsBadge = $('#savings-badge');

    if (!gpuSlider || !gpuCount || !pricePro || !priceCluster) return;

    const PRICING = {
      pro: { base: 49, perGpu: 12 },
      cluster: { base: 199, perGpu: 45 }
    };

    function calculate() {
      const isAnnual = annualCheck?.checked || false;
      const gpus = parseInt(gpuSlider?.value || 4);

      gpuCount.textContent = gpus;

      // Pro pricing
      let proPrice = PRICING.pro.base + (PRICING.pro.perGpu * gpus);
      if (isAnnual) {
        proPrice = Math.round(proPrice * 0.84); // 16% discount
      }

      // Cluster pricing
      let clusterPrice = PRICING.cluster.base + (PRICING.cluster.perGpu * gpus);
      if (isAnnual) {
        clusterPrice = Math.round(clusterPrice * 0.76); // 24% discount
      }

      const savings = clusterPrice - proPrice;

      pricePro.textContent = `$${proPrice}/mo`;
      priceCluster.textContent = `$${clusterPrice}/mo`;

      if (savingsBadge) {
        if (isAnnual) {
          savingsBadge.textContent = `Save 16-24% with annual billing`;
          savingsBadge.classList.add('active');
        } else {
          savingsBadge.textContent = `Switch to annual to save up to 24%`;
          savingsBadge.classList.remove('active');
        }
      }

      // Update slider visual
      if (gpuSlider) {
        const pct = ((gpus - 1) / 15) * 100;
        gpuSlider.style.background = `linear-gradient(to right, #ff6b2b 0%, #ffd166 ${pct}%, #312722 ${pct}%)`;
      }
    }

    if (gpuSlider) {
      gpuSlider.addEventListener('input', calculate);
    }

    if (annualCheck) {
      annualCheck.addEventListener('change', calculate);
    }

    // Initial calculation
    calculate();
  }

  // --- 4. Smooth Scroll & Entrance Reveal ---
  function initSmoothScroll() {
    // Smooth scroll for anchor links
    $$('a[href^="#"]').forEach(link => {
      link.addEventListener('click', (e) => {
        const href = link.getAttribute('href');
        if (href === '#' || href.length === 1) return;

        const target = document.querySelector(href);
        if (target) {
          e.preventDefault();
          target.scrollIntoView({
            behavior: 'smooth',
            block: 'start'
          });

          // Update URL without jump
          history.pushState(null, null, href);
        }
      });
    });
  }

  function initEntranceReveal() {
    const observer = new IntersectionObserver((entries) => {
      entries.forEach(entry => {
        if (entry.isIntersecting) {
          entry.target.classList.add('revealed');
          observer.unobserve(entry.target);
        }
      });
    }, {
      threshold: 0.1,
      rootMargin: '0px 0px -50px 0px'
    });

    // Observe all animated elements
    const elements = $$('.feature-card, .stat-card, .arch-step, .faq-item');
    elements.forEach(el => {
      el.style.opacity = '0';
      el.style.transform = 'translateY(20px)';
      el.style.transition = 'opacity 0.6s ease, transform 0.6s ease';
      observer.observe(el);
    });
  }

  // --- Initialize Everything ---
  function init() {
    initBenchmarks();
    initPlayground();
    initPricing();
    initSmoothScroll();
    initEntranceReveal();
  }

  // Wait for DOM
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();

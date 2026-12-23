// Conn Mintlify adapter: draws each chart placed with <div className="flow-at" data-chart="<path>"></div>.
// Mintlify loads every .js file in docs/ on every page.
// docs/sequence-diagram.js provides window.OrbitSequenceDiagram (generated from tools/sequence-diagram/ at the repository root).
// docs/flows/build.py generates docs/flows-data/*.js. Each script adds its charts and calls mount again.
(() => {
  function chart(api, placed) {
    try {
      return api.createChart(placed.kind, placed.src);
    } catch (error) {
      // The message may repeat chart text, so it is shown as text only.
      const box = document.createElement('div');
      box.className = 'flow-doc flow-error not-prose';
      box.textContent = `Flow ${placed.kind} could not be drawn: ${error.message}`;
      return box;
    }
  }

  function mount() {
    const api = window.OrbitSequenceDiagram;
    const data = window.connFlows;
    if (!api || !data) return;
    for (const at of document.querySelectorAll('.flow-at:not([data-done])')) {
      const placed = data.charts[at.dataset.chart];
      if (!placed) continue;
      at.dataset.done = '1';
      at.append(chart(api, placed));
    }
  }
  window.connMountFlows = mount;
  if (!window.OrbitSequenceDiagram) {
    (window.__orbitSequenceDiagramReady ??= []).push(mount);
  }
  new MutationObserver(mount).observe(document.documentElement, { childList: true, subtree: true });
  document.addEventListener('DOMContentLoaded', mount);
  mount();
})();

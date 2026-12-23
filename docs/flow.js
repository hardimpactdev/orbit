// Orbit Mintlify adapter: draws each chart placed with <div className="flow-at" data-chart="<path>"></div>.
// Mintlify loads every .js file in docs/ on every page.
// docs/sequence-diagram.js provides window.OrbitSequenceDiagram (generated from tools/sequence-diagram/).
// docs/flows/build.py generates docs/flows-data/*.js. Each script adds its charts and calls mount again.
(() => {
  function mount() {
    const api = window.OrbitSequenceDiagram;
    const data = window.orbitFlows;
    if (!api || !data) return;
    for (const at of document.querySelectorAll('.flow-at:not([data-done])')) {
      const placed = data.charts[at.dataset.chart];
      if (!placed) continue;
      at.dataset.done = '1';
      at.append(api.createChart(placed.kind, placed.src));
    }
  }
  window.orbitMountFlows = mount;
  if (!window.OrbitSequenceDiagram) {
    (window.__orbitSequenceDiagramReady ??= []).push(mount);
  }
  new MutationObserver(mount).observe(document.documentElement, { childList: true, subtree: true });
  document.addEventListener('DOMContentLoaded', mount);
  mount();
})();

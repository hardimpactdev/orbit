import { renderSequenceDiagramSvg } from './renderer.ts';
import type { ParseLimits } from './types.ts';

export function createSequenceDiagramElement(
  kind: string,
  src: string,
  doc: Document = document,
  limits?: Partial<ParseLimits>
): HTMLElement {
  const rendered = renderSequenceDiagramSvg(src, limits);
  const el = (tag: string, cls?: string, text?: string | null): HTMLElement => {
    const e = doc.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  // Renders `code` spans in one explanation line.
  const inline = (parent: HTMLElement, line: string): HTMLElement => {
    for (const part of line.split(/(`[^`]+`)/)) {
      parent.append(part.startsWith('`') ? el('code', '', part.substring(1, part.length - 1)) : part);
    }
    return parent;
  };
  // Renders "Heading:" lines, "- " list lines and plain lines of a step explanation.
  const info = (text: string): HTMLElement => {
    const box = el('div', 'flow-panel-info');
    let list: HTMLElement | null = null;
    for (const line of text.split('\n')) {
      if (line.startsWith('- ')) {
        if (!list) box.append((list = el('ul')));
        list.append(inline(el('li'), line.substring(2)));
        continue;
      }
      list = null;
      if (/^[^\s`][^:`]{0,40}:$/.test(line.trim())) {
        box.append(el('div', 'info-head', line.trim().replace(/:$/, '')));
      } else if (line.trim()) {
        box.append(inline(el('p'), line));
      }
    }
    return box;
  };

  const root = el('div', 'flow-doc not-prose');
  root.tabIndex = 0;
  const head = el('div', 'flow-head');
  head.append(el('strong', '', 'Flow'), el('code', '', kind));
  if (rendered.status) head.append(el('span', `flow-status ${rendered.status}`, rendered.status));
  head.append(el('span', 'flow-hint', 'Click a step for details · ↑ ↓ move'));

  const host = el('div', 'flow flow-inline');
  const panel = el('div', 'flow-panel');
  root.append(head, host, panel);
  host.innerHTML = rendered.svg;

  const laneNames = new Map<string, string>(rendered.lanes.map((ln) => [ln.id, ln.title.trim()]));
  const { steps } = rendered;
  let selected: number | null = null;

  const show = (i: number | null): void => {
    selected = i;
    host.querySelectorAll('.step').forEach((g) => {
      const stepIdx = Number((g as HTMLElement).dataset.step);
      g.classList.toggle('selected', stepIdx === i);
    });
    const step = i === null ? null : (steps[i] ?? null);
    if (!step) {
      panel.replaceChildren(
        el(
          'p',
          'flow-muted',
          'Click a step in the chart to see what it does and why. Use the arrow keys to move through the steps.'
        )
      );
      return;
    }
    const who =
      step.kind === 'msg'
        ? `${laneNames.get(step.from!) ?? step.from!} → ${laneNames.get(step.to!) ?? step.to!}`
        : (step.lanes ?? []).map((l) => laneNames.get(l) ?? l).join(', ');
    panel.replaceChildren(
      el('div', 'flow-panel-num', `Step ${step.number ?? step.index + 1} of ${steps.length} · ${who}`),
      el('div', 'flow-panel-title', step.main)
    );
    if (step.detail) panel.append(el('div', 'flow-panel-detail', step.detail));
    panel.append(step.info ? info(step.info) : el('p', 'flow-muted', 'No explanation written for this step yet.'));
  };

  host.addEventListener('click', (e: Event) => {
    const target = e.target as Element | null;
    const g = target?.closest?.('.step') as HTMLElement | null;
    show(g ? Number(g.dataset.step) : null);
  });
  root.addEventListener('keydown', (e: Event) => {
    const ke = e as KeyboardEvent;
    const move = (d: number): void => {
      ke.preventDefault();
      if (!steps.length) return;
      show(selected === null ? 0 : Math.max(0, Math.min(steps.length - 1, selected + d)));
    };
    if (ke.key === 'ArrowDown' || ke.key === 'ArrowRight') move(1);
    if (ke.key === 'ArrowUp' || ke.key === 'ArrowLeft') move(-1);
    if (ke.key === 'Escape') show(null);
  });
  show(null);
  return root;
}

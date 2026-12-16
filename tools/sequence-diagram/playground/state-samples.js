// State diagram samples and diagram-type header detector for the playground.
// Kept separate from samples.js so existing flowchart samples stay untouched.

export const STATE_EXAMPLE = `stateDiagram-v2
  [*] --> Backlog
  Backlog --> Todo : brief approved
  Todo --> Running : slot free
  state Running {
    [*] --> Provisioning
    Provisioning --> Implementing : instance ready
    Implementing --> Implementing : repair
    Implementing --> Published : checks pass
    Published --> [*]
  }
  Running --> Reviewing : pull request opened
  state verdict <<choice>>
  Reviewing --> verdict
  verdict --> Running : changes requested
  verdict --> WaitingForMerge : approved
  WaitingForMerge --> Completed : merged
  Running --> Failed : fails
  Running --> Cancelled : cancelled
  Completed --> [*]
  Failed --> [*]
  Cancelled --> [*]
  note right of Reviewing : Independent review, at most 3 rounds`;

export const STATE_EXAMPLE_LR = STATE_EXAMPLE.replace(
  'stateDiagram-v2\n',
  'stateDiagram-v2\n  direction LR\n'
);

const STATE_DIR_BODY = `  [*] --> Queued
  Queued --> Active : start
  Active --> Completed : ok
  Active --> Failed : fail
  Completed --> [*]
  Failed --> [*]`;

export const STATE_GALLERY = [
  {
    id: 'state-descriptions',
    title: 'Descriptions, Aliases & Front Matter Title',
    description:
      'Covers YAML front matter title:, quoted aliases (state "Description" as id), and multi-line state descriptions (id : line) rendered in the sequence card monospace subtitle style.',
    source: `---
title: Worker lifecycle
---
stateDiagram-v2
  state "Waiting for work" as Idle
  Idle : queue empty
  Idle : poll every 5s
  [*] --> Idle
  Idle --> Active : job arrived
  Active : worker=4
  Active : timeout=120s
  Active --> Failed : error
  Failed : exit code non-zero
  Active --> Completed : ok
  Completed --> [*]`,
  },
  {
    id: 'state-nested-composites',
    title: 'Nested Composites, Inner Direction & Cross-Border Transitions',
    description:
      'Nested state Name { ... } frames with an inner direction LR, plus transitions entering, leaving, and moving between composite states.',
    source: `stateDiagram-v2
  [*] --> Boot
  state Cluster {
    [*] --> Primary
    state Primary {
      direction LR
      [*] --> Syncing
      Syncing --> Ready : caught up
      Ready --> Ready : heartbeat
    }
    Primary --> Standby : failover
    Standby --> Primary : promoted
  }
  state Drain {
    Flushing --> Drained
  }
  Boot --> Syncing : cold start
  Cluster --> Flushing : shutdown
  Drained --> [*]`,
  },
  {
    id: 'state-fork-join',
    title: 'Fork, Join & Choice Pseudo-States',
    description:
      '<<fork>> and <<join>> draw solid neutral bars across the flow direction (horizontal in TB, vertical in LR). <<choice>> draws a small amber diamond.',
    multiDirection: [
      {
        label: 'TB (horizontal bars)',
        source: `stateDiagram-v2
  direction TB
  state split <<fork>>
  state merge <<join>>
  state gate <<choice>>
  [*] --> split
  split --> Build
  split --> Lint
  split --> Test
  Build --> merge
  Lint --> merge
  Test --> merge
  merge --> gate
  gate --> Deploy : checks pass
  gate --> Failed : fails
  Deploy --> [*]
  Failed --> [*]`,
      },
      {
        label: 'LR (vertical bars)',
        source: `stateDiagram-v2
  direction LR
  state split <<fork>>
  state merge <<join>>
  state gate <<choice>>
  [*] --> split
  split --> Build
  split --> Test
  Build --> merge
  Test --> merge
  merge --> gate
  gate --> Deploy : ok
  gate --> Failed : fail
  Deploy --> [*]
  Failed --> [*]`,
      },
    ],
  },
  {
    id: 'state-concurrency',
    title: 'Concurrency Regions (--)',
    description:
      'Orthogonal regions inside a composite state separated by --, laid out independently with a dashed divider line.',
    source: `stateDiagram-v2
  [*] --> Active
  state Active {
    [*] --> NumLockOff
    NumLockOff --> NumLockOn : num pressed
    NumLockOn --> NumLockOff : num pressed
    --
    [*] --> CapsLockOff
    CapsLockOff --> CapsLockOn : caps pressed
    CapsLockOn --> CapsLockOff : caps pressed
    --
    [*] --> ScrollOff
    ScrollOff --> ScrollOn : scroll pressed
  }
  Active --> [*]`,
  },
  {
    id: 'state-notes',
    title: 'Notes on Both Sides (Single-Line, Multi-Line & Composite)',
    description:
      'Sequence-style note cards attached to the requested side by a short dashed connector without overlapping states.',
    source: `stateDiagram-v2
  [*] --> Draft
  Draft --> Review : submit
  state Review {
    [*] --> Automated
    Automated --> Human : checks pass
    Human --> [*]
  }
  Review --> Published : merged
  Published --> [*]
  note left of Draft : Author edits freely
  note right of Review
    Independent review
    at most 3 rounds
  end note
  note left of Published : Artifact tagged`,
  },
  {
    id: 'state-classdef',
    title: 'Comments, classDef, class & :::',
    description:
      'Switch Colour to "From classDef" above to map hex and named colours onto Orbit’s eight tones. In the default "By role" mode, only failure, success, and choice tones apply.',
    source: `%% Comments start with double percent
stateDiagram-v2
  direction LR
  [*] --> Queued:::info
  Queued --> Building:::active : claim
  Building --> Verify:::warn : upload
  Verify --> Completed : pass
  Verify --> Failed : fail
  Completed --> [*]
  Failed --> [*]

  classDef info fill:#3b82f6,stroke:#1d4ed8
  classDef active fill:#8b5cf6,stroke:#6d28d9
  classDef warn fill:#f59e0b,stroke:#b45309
  classDef okTone fill:#22c55e
  classDef errTone fill:#ef4444
  class Completed okTone
  class Failed errTone`,
  },
  {
    id: 'state-directions',
    title: 'All Five Directions (and stateDiagram v1 Header)',
    description:
      'TB, TD, BT, LR, and RL (showing both stateDiagram-v2 and the legacy stateDiagram header).',
    multiDirection: [
      { label: 'stateDiagram-v2 · TB', source: `stateDiagram-v2\n  direction TB\n${STATE_DIR_BODY}` },
      { label: 'stateDiagram (v1) · TD', source: `stateDiagram\n  direction TD\n${STATE_DIR_BODY}` },
      { label: 'stateDiagram-v2 · BT', source: `stateDiagram-v2\n  direction BT\n${STATE_DIR_BODY}` },
      { label: 'stateDiagram-v2 · LR', source: `stateDiagram-v2\n  direction LR\n${STATE_DIR_BODY}` },
      { label: 'stateDiagram-v2 · RL', source: `stateDiagram-v2\n  direction RL\n${STATE_DIR_BODY}` },
    ],
  },
  {
    id: 'state-error-preview',
    title: 'Deliberate Syntax Error (Unclosed Composite State)',
    description:
      'Malformed state diagrams never emit a partial chart; they fail with a line-numbered message while the rest of the page keeps working.',
    expectError: true,
    source: `stateDiagram-v2
  [*] --> Running
  state Running {
    [*] --> Provisioning
    Provisioning --> Implementing`,
  },
];

/**
 * Detects whether Mermaid source is a sequence diagram, state diagram, or flowchart
 * by inspecting the first non-blank, non-comment, non-front-matter header line.
 */
export function detectDiagramType(source) {
  if (typeof source !== 'string') return 'flowchart';
  const lines = source.replace(/^\uFEFF/, '').replaceAll('\r\n', '\n').replaceAll('\r', '\n').split('\n');
  let i = 0;
  while (i < lines.length && lines[i].trim() === '') i++;
  if (i < lines.length && lines[i].trim() === '---') {
    i++;
    while (i < lines.length && lines[i].trim() !== '---') i++;
    if (i < lines.length) i++;
  }
  while (i < lines.length) {
    const t = lines[i].trim();
    i++;
    if (!t || t.startsWith('%%')) continue;
    const head = t.replace(/;+$/, '').trim();
    if (/^stateDiagram(?:-v2)?$/i.test(head) || /^stateDiagram(?:-v2)?\s/i.test(head)) {
      return 'state';
    }
    if (/^sequenceDiagram$/i.test(head) || /^sequenceDiagram\s/i.test(head)) {
      return 'sequence';
    }
    if (/^(?:flowchart|graph)(?:\s|$)/i.test(head)) {
      return 'flowchart';
    }
    break;
  }
  return 'flowchart';
}

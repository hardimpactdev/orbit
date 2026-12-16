export const NICKS_CHART = `flowchart TD
  A["Install or update requested<br/>(manual, converge, nightly maintenance, Orbit.app)"] --> B["Make sure the package manager is ready"]
  B -->|fails| F1["Operation fails<br/>tool.manager_failed"]
  B -->|ok| C{"Manager is vp?"}
  C -->|yes| D["Run the package's install step"]
  D -->|fails| F1
  D -->|ok| E
  C -->|no| E{"CLI manager and<br/>package has a binary?"}
  E -->|no| S1["Succeed, no check"]
  E -->|yes| G["Run main binary with --version<br/>node user, neutral directory, 10 s"]
  G -->|exit 0| S2["Succeed"]
  G -->|"non-zero, timeout or cannot start"| F2["Operation fails<br/>tool.check_failed"]
  F2 --> H["Nightly receipt shows the failed item<br/>next night retries"]`;

const DIRECTION_BODY = `  Req([Request]) --> Check{"Valid token?"}
  Check -->|yes| Run[Run job]
  Check -->|no| Err[Reject 401]
  Run --> Done([Complete])`;

export const SAMPLES = [
  {
    id: 'nick-acceptance',
    title: "Nick's Tool Install & Check Flow (TD)",
    description:
      'Acceptance example: two failure paths, two decision nodes, forward node reference (E), multi-line labels, and a long quoted edge label.',
    source: NICKS_CHART,
  },
  {
    id: 'all-shapes',
    title: 'All 14 Mermaid Node Shapes',
    description:
      'Rectangle, rounded, stadium, subroutine, cylinder, circle, double circle, asymmetric, diamond, hexagon, parallelograms, and trapezoids.',
    source: `flowchart LR
  subgraph row1 ["Core & Terminal Shapes"]
    direction LR
    s1[Rectangle] --> s2(Rounded) --> s3([Stadium]) --> s4[[Subroutine]] --> s5[(Database)]
  end
  subgraph row2 ["Decision & Circular Shapes"]
    direction LR
    s6((Circle)) --> s7(((Double Circle))) --> s8{Decision Diamond} --> s9{{Hexagon}}
  end
  subgraph row3 ["I/O & Special Shapes"]
    direction LR
    s10>Asymmetric Flag] --> s11[/Parallelogram/] --> s12[\\Parallelogram Alt\\] --> s13[/Trapezoid\\] --> s14[\\Trapezoid Alt/]
  end
  row1 ~~~ row2 ~~~ row3`,
  },
  {
    id: 'node-text',
    title: 'Text Wrapping, Line Breaks, Unicode & Reuse',
    description:
      'Quoted labels with punctuation, explicit <br/> line breaks, Unicode & CJK characters, long wrapped text, and forward/repeat node references.',
    source: `flowchart TD
  Start(["Start — Déployer 日本語 ✓"]) --> Long["A deliberately long node description that automatically wraps onto multiple balanced lines without clipping or overflowing its shape border"]
  Long --> Ref
  Ref --> Quoted["Quoted: [brackets], (parens) & 'quotes'<br/>second line via &lt;br/&gt;"]
  Quoted --> Done([Succeed])
  Ref{"Declared after first reference<br/>still gets its diamond shape"} -->|retry| Long`,
  },
  {
    id: 'all-edges',
    title: 'Edge Styles, Heads, Labels, Extra Length, Chains & Fan-out',
    description:
      'Solid, open, dotted, thick, invisible, circle/cross heads, two-way arrows, pipe & inline labels, extra-length arrows, chains, and & fan-out.',
    source: `flowchart LR
  A[Source] -->|pipe label| B[Solid Arrow] --- C[Open Line] -.->|dotted| D[Dotted] ==>|thick| E[Thick]
  B -- inline label --> F[Inline]
  B --o G[Circle Head]
  B --x H[Cross Fail]
  C <--> I[Two-Way]
  D o--o J[Circle-Circle]
  E x--x K[Cross-Cross]
  F ----> L[Long Span]
  L ~~~ Q[Hidden Spacer]
  M[Fan Left 1] & N[Fan Left 2] --> O[Fan Right 1] & P[Fan Right 2]`,
  },
  {
    id: 'subgraphs',
    title: 'Nested Subgraphs, Local Directions & Subgraph Edges',
    description:
      'Titled & nested subgraphs, an inner LR flow inside a TD chart, cross-border edges, and edges targeting a subgraph directly.',
    source: `flowchart TD
  User([Client Request]) --> edge_layer
  subgraph edge_layer ["Edge Ingress"]
    direction LR
    TLS[Terminate TLS] --> Route{Match Route?}
    Route -->|miss| R404[Return 404]
  end
  Route -->|hit| app_cluster
  subgraph app_cluster ["Instance Container"]
    direction TD
    Proxy[FrankenPHP :8080] --> workers
    subgraph workers ["Worker Pool"]
      direction LR
      W1[[Decode]] --> W2[[Execute]] --> DB[(SQLite)]
    end
  end
  W2 --> Reply([HTTP 200 Response])`,
  },
  {
    id: 'cycles-loops',
    title: 'Cycles, Back-Edges, Self-Loops & Parallel Edges',
    description:
      'A step looping back to an earlier stage, a self-loop on a worker, and multiple distinct edges between the same pair of nodes.',
    source: `flowchart TD
  Queue([Job Queued]) --> Fetch[Fetch Artifact]
  Fetch --> Verify{"Checksum valid?"}
  Verify -->|no| Queue
  Verify -->|yes| Apply[Apply Update]
  Apply -->|heartbeat| Apply
  Apply -->|primary stream| Ready([Node Ready])
  Apply -.->|audit trail| Ready`,
  },
  {
    id: 'styling-directives',
    title: 'Comments, classDef, class, :::, style, linkStyle & Inert click/href',
    description:
      'Switch Colour to "From classDef" to see hex/named colors mapped onto Orbit’s 8 tones. style, linkStyle, click and href parse safely and never execute or link.',
    source: `%% Comments are ignored anywhere in the diagram
flowchart LR
  A[Ingest]:::blueTone --> B[Validate]:::amberTone --> C[Store]:::purpleTone
  B -->|error| D[Dead Letter]
  C --> E([Published])

  classDef blueTone fill:#3b82f6,stroke:#1d4ed8
  classDef amberTone fill:#f59e0b,stroke:#b45309
  classDef purpleTone fill:#8b5cf6,stroke:#6d28d9
  classDef danger fill:#ef4444,stroke:#b91c1c
  classDef success fill:#22c55e,stroke:#15803d

  class D danger
  class E success
  style A fill:#ff00ff,stroke-width:8px
  linkStyle 0 stroke:#00ff00
  click A "https://example.invalid/should-not-link" "Inert tooltip" _blank
  href D "javascript:alert(1)"`,
  },
  {
    id: 'escaping-safety',
    title: 'XSS & HTML Escaping Safety',
    description:
      'Script tags, broken quotes, and inline event handlers inside node labels, edge labels, and subgraph titles render strictly as literal visible text.',
    source: `flowchart TD
  subgraph sec ["<script>alert('sg')</script>"]
    A["<script>alert(1)</script>"] -->|"<b>&lt;raw&gt;</b>"| B["><img src=x onerror=1>]
    B --> C["\\"><svg onload=alert(2)>"]
  end`,
  },
  {
    id: 'edge-ids-curves',
    title: 'Named Edge IDs, Per-Edge Curve Routing & Edge Classes',
    description:
      'Edges with IDs (e1@-->), per-edge curve metadata (linear/step/stepBefore/stepAfter vs basis/cardinal/monotoneX), and class styling applied directly to edges.',
    source: `flowchart LR
  A[Client] e1@-->|basis curve| B[Gateway]
  A e2@-->|step ortho| C[Fallback]
  B e3@-->|cardinal| D[Worker]
  C e4@-->|linear| D
  D e5@-->|monotoneX| E([Done])

  e1@{ curve: basis }
  e2@{ curve: stepBefore }
  e3@{ curve: cardinal }
  e4@{ curve: linear }
  e5@{ curve: monotoneX }

  classDef primary stroke:#3b82f6
  classDef warn stroke:#f59e0b
  class e1,e3 primary
  class e2 warn`,
  },
  {
    id: 'markdown-labels',
    title: 'Markdown Strings in Node, Edge & Subgraph Labels',
    description:
      'Backtick-quoted markdown strings with bold, italic, auto-wrapping, real line breaks, preserved snake_case identifiers, and strict HTML escaping.',
    source: `flowchart TD
  subgraph md_sg ["\`**Release** _Pipeline_ (snake_case_ok)\`"]
    A["\`**Build** artifact with *auto-wrapping*
Second real line keeps snake_case_id intact\`"]
    B["\`Run ***full_suite_check*** and verify _tool_version_
Literal <b>HTML</b> is always escaped\`"]
    A -->|"\`**fast** _path_\`"| B
    B -->|"\`exit_code_0 *ok*\`"| C(["\`**Shipped**\`"])
  end`,
  },
  {
    id: 'collapsed-subgraphs',
    title: 'Collapsed Subgraphs (view: collapsed)',
    description:
      'Subgraphs marked with @{ view: collapsed } draw as a single closed card with a collapsed marker; edges targeting internal members attach to the box.',
    source: `flowchart LR
  Req([Incoming Job]) --> A
  subgraph one ["Auth & Policy Checks"]
    A[Verify Token] --> B[Check Quota] --> C[Sign Receipt]
  end
  C --> Run[Execute Task]
  Run --> Done([Complete])
  one@{ view: collapsed }`,
  },
  {
    id: 'frontmatter-ellipse-heads',
    title: 'Front Matter Title & Config, %%{init}%%, Ellipse & Two-Headed Edges',
    description:
      'YAML front matter title above the chart, config.flowchart.curve mapped to curved routing, ignored extra config keys, %%{init}%% directive, (-ellipse-) syntax, and o--o / x--x edges.',
    source: `---
title: Nightly Sync & Health Verification
config:
  theme: neutral
  look: classic
  flowchart:
    curve: basis
    nodeSpacing: 45
---
%%{init: {'themeVariables': {'fontSize': '14px'}}}%%
flowchart LR
  Start(-Schedule Trigger-) o--o Peer(-Peer Node-)
  Peer -->|sync| Store[(State DB)]
  Peer x--x Dead(-Unreachable-)
  Store --> Done(-Finished-)`,
  },
  {
    id: 'directions-suite',
    title: 'All 5 Flow Directions (TD, TB, BT, LR, RL)',
    description: 'The exact same graph rendered in every Mermaid flowchart direction.',
    multiDirection: [
      { label: 'TD (Top → Down)', source: `flowchart TD\n${DIRECTION_BODY}` },
      { label: 'TB (Top → Bottom)', source: `graph TB\n${DIRECTION_BODY}` },
      { label: 'BT (Bottom → Top)', source: `flowchart BT\n${DIRECTION_BODY}` },
      { label: 'LR (Left → Right)', source: `flowchart LR\n${DIRECTION_BODY}` },
      { label: 'RL (Right → Left)', source: `graph RL\n${DIRECTION_BODY}` },
    ],
  },
  {
    id: 'error-preview',
    title: 'Plain-English Parse Error Example',
    description:
      'Unsupported or malformed syntax fails cleanly with a line number and plain-English reason instead of drawing a partial or misleading chart.',
    expectError: true,
    source: `flowchart TD
  A[Start] --> B{unclosed`,
  },
];

export const NAMED_SHAPES_SAMPLES = [
  {
    id: 'named-classic-14',
    title: 'Classic 14 via Named Syntax (Reused Drawings)',
    description:
      'All 14 classic flowchart shapes written with @{ shape: ... } short names; each reuses its classic drawing.',
    source: `flowchart LR
  subgraph ns_core ["Core & Framed"]
    direction LR
    c1@{ shape: rect, label: "rect" } --> c2@{ shape: rounded, label: "rounded" } --> c3@{ shape: stadium, label: "stadium" } --> c4@{ shape: fr-rect, label: "fr-rect" } --> c5@{ shape: cyl, label: "cyl" }
  end
  subgraph ns_dec ["Circles, Decisions & Polygons"]
    direction LR
    c6@{ shape: circle, label: "circle" } --> c7@{ shape: dbl-circ, label: "dbl-circ" } --> c8@{ shape: diam, label: "diam" } --> c9@{ shape: hex, label: "hex" } --> c10@{ shape: odd, label: "odd" }
  end
  subgraph ns_io ["Slanted & Trapezoids"]
    direction LR
    c11@{ shape: lean-r, label: "lean-r" } --> c12@{ shape: lean-l, label: "lean-l" } --> c13@{ shape: trap-b, label: "trap-b" } --> c14@{ shape: trap-t, label: "trap-t" }
  end
  ns_core ~~~ ns_dec ~~~ ns_io`,
  },
  {
    id: 'named-panels-cards',
    title: 'Panels, Process Variants & Cards (11 shapes)',
    description:
      'Notched, divided, window-pane, lined, stacked, tagged, sloped, loop-limit, browser, console, and folder shapes.',
    source: `flowchart LR
  subgraph ns_proc ["Process & Card Shapes"]
    direction LR
    p1@{ shape: notch-rect, label: "notch-rect" } --> p2@{ shape: div-rect, label: "div-rect" } --> p3@{ shape: win-pane, label: "win-pane" } --> p4@{ shape: lin-rect, label: "lin-rect" } --> p5@{ shape: st-rect, label: "st-rect" } --> p6@{ shape: tag-rect, label: "tag-rect" }
  end
  subgraph ns_ui ["Input & Window Shapes"]
    direction LR
    p7@{ shape: sl-rect, label: "sl-rect" } --> p8@{ shape: notch-pent, label: "notch-pent" } --> p9@{ shape: browser, label: "browser" } --> p10@{ shape: console, label: "console" } --> p11@{ shape: folder, label: "folder" }
  end
  ns_proc ~~~ ns_ui`,
  },
  {
    id: 'named-docs-data',
    title: 'Documents, Storage & Timing (12 shapes)',
    description:
      'Documents, stacked documents, paper tape, data store, bucket, horizontal/lined cylinders, stored data, display, and delay.',
    source: `flowchart LR
  subgraph ns_doc ["Document & Tape Shapes"]
    direction LR
    d1@{ shape: doc, label: "doc" } --> d2@{ shape: lin-doc, label: "lin-doc" } --> d3@{ shape: tag-doc, label: "tag-doc" } --> d4@{ shape: docs, label: "docs" } --> d5@{ shape: flag, label: "flag" } --> d6@{ shape: delay, label: "delay" }
  end
  subgraph ns_store ["Storage & Display Shapes"]
    direction LR
    d7@{ shape: datastore, label: "datastore" } --> d8@{ shape: bucket, label: "bucket" } --> d9@{ shape: h-cyl, label: "h-cyl" } --> d10@{ shape: lin-cyl, label: "lin-cyl" } --> d11@{ shape: bow-rect, label: "bow-rect" } --> d12@{ shape: curv-trap, label: "curv-trap" }
  end
  ns_doc ~~~ ns_store`,
  },
  {
    id: 'named-signals-callouts',
    title: 'Signals, Geometry & Callouts (9 shapes)',
    description:
      'Bang starburst, cloud, upward/flipped triangles, person silhouette, curly brace callouts, and plain text block.',
    source: `flowchart LR
  subgraph ns_geo ["Signals & Figures"]
    direction LR
    g1@{ shape: bang, label: "bang" } --> g2@{ shape: cloud, label: "cloud" } --> g3@{ shape: tri, label: "tri" } --> g4@{ shape: flip-tri, label: "flip-tri" } --> g5@{ shape: person, label: "person" }
  end
  subgraph ns_note ["Braces & Text"]
    direction LR
    g6@{ shape: brace, label: "brace" } --> g7@{ shape: brace-r, label: "brace-r" } --> g8@{ shape: braces, label: "braces" } --> g9@{ shape: text, label: "text" }
  end
  ns_geo ~~~ ns_note`,
  },
  {
    id: 'named-markers',
    title: 'Symbolic Markers (7 shapes)',
    description:
      'Small circle, filled junction circle, framed stop circle, crossed summary circle, fork/join bar, collate hourglass, and lightning bolt.',
    source: `flowchart LR
  m1@{ shape: sm-circ, label: "sm-circ" } --> m2@{ shape: f-circ, label: "f-circ" } --> m3@{ shape: fr-circ, label: "fr-circ" } --> m4@{ shape: cross-circ, label: "cross-circ" } --> m5@{ shape: fork, label: "fork" } --> m6@{ shape: hourglass, label: "hourglass" } --> m7@{ shape: bolt, label: "bolt" }`,
  },
];

export const ICONS_IMAGES_ANIMATION_SAMPLES = [
  {
    id: 'media-orbit-icons',
    title: 'Orbit Icon Set (All 10 Mapped Icons)',
    description:
      'Each node requests a mapped icon name and renders the matching Orbit icon from icons.ts in the sequence-card chip style.',
    source: `flowchart TD
  I1@{ icon: "fa:shell", label: "terminal" }
  I2@{ icon: "fa:laptop", label: "desktop" }
  I3@{ icon: "fa:phone", label: "mobile" }
  I4@{ icon: "fa:globe", label: "browser" }
  I5@{ icon: "fa:route", label: "gateway" }
  I6@{ icon: "fa:sitemap", label: "workflow" }
  I7@{ icon: "fa:server", label: "server" }
  I8@{ icon: "fa:database", label: "database" }
  I9@{ icon: "fa:cloud", label: "cloud" }
  I10@{ icon: "fa:code", label: "lsp" }`,
  },
  {
    id: 'media-icon-fallbacks',
    title: 'Unmapped Icons & Inline fa: Tokens',
    description:
      'Unmapped @{ icon } nodes render only the label with no placeholder glyph. Inline fa: tokens are stripped; matches draw the Orbit icon chip beside the remaining text.',
    source: `flowchart LR
  U1@{ icon: "fa:user", form: "circle", label: "User (no match)" } --> U2@{ icon: "fa:rocket", form: "rounded", label: "Rocket (no match)" }
  U2 --> F1["fa:fa-database Primary DB"]
  F1 --> F2["fa:fa-check Verified"]`,
  },
  {
    id: 'media-images',
    title: 'Image Shapes (Framed Placeholder, Never Loaded)',
    description:
      'Accepts @{ img, label, w, h, pos, constraint } and draws a framed placeholder at the requested size; the image URL is discarded at parse time and never emitted.',
    source: `flowchart LR
  Img1@{ img: "https://example.invalid/diagram-thumb.png", label: "Preview (bottom)", w: 100, h: 64, pos: "b", constraint: "on" } --> Img2@{ img: "https://example.invalid/banner.png", label: "Label on top", w: 112, h: 56, pos: "t", constraint: "off" }`,
  },
  {
    id: 'media-animation',
    title: 'Edge Animation & Steps (Static, Step Numbers on Labels)',
    description:
      'Accepts animate: true, animation: fast|slow, step: N, and flowchart.stepNumbers / stepDuration; edges are drawn still and step: N shows the number on the edge label.',
    source: `---
config:
  flowchart:
    stepNumbers: true
    stepDuration: 1200
---
flowchart LR
  A[Trigger] e1@-->|fetch| B[Build]
  B e2@-->|verify| C[Deploy]
  C e3@--> D([Live])

  e1@{ animate: true, step: 1 }
  e2@{ animation: fast, step: 2 }
  e3@{ animation: slow, step: 3 }`,
  },
];

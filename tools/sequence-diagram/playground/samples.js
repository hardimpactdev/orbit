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

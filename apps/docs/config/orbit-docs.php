<?php

declare(strict_types=1);

return [
    'index_path' => env('ORBIT_DOCS_ROOT', base_path('../../docs')).'/generated/context.json',

    'ignored_librarian_rules' => [
        // Orbit's introductory pages use reader-focused headings instead of
        // Librarian's fixed Why / How / What / Boundaries templates.
        'librarian.core_docs_structure',
        // MintlifyLinksRule also handles MDX cards and extensionless page URLs.
        'librarian.links',
    ],

    // Prose rules that do not apply to accepted decision records numbered
    // below decision_records.from_number, because those records are immutable.
    'legacy_decision_rules' => [
        'librarian.requirement_smell',
        'librarian.sentence_case_heading',
        'librarian.long_section_structure',
        'librarian.compound_noun_stack',
        'librarian.table_prose_complexity',
    ],

    // Prose rules that never apply to a decision record: the ADR template opens
    // its sections with bullets and summarises the decision in one sentence.
    'decision_ignored_rules' => [
        'librarian.section_opener_prose',
        'librarian.bullet_complexity',
        'librarian.document_complexity',
    ],

    // A maintained page outside docs/decisions states current behavior, not the
    // work that produced it. These tracker prefixes name that work.
    'issue_key_prefixes' => [
        'NCK',
        'ORB',
    ],

    // Change narration is rejected in every maintained page outside
    // docs/decisions. A page states current behavior; history lives in ADRs.
    'narrative_phrases' => [
        'deprecated',
        'historical',
        'historically',
        'no longer',
        'previously',
        'formerly',
        'retired',
        'pre-rename',
        'transitional',
    ],

    // AI-style puffery, inflated verbs, and filler phrases rejected in every
    // maintained page outside docs/decisions.
    'style_phrases' => [
        'delve',
        'tapestry',
        'game-changer',
        'paradigm shift',
        'pivotal',
        'vibrant',
        'thriving',
        'seamless',
        'seamlessly',
        'nuanced',
        'flywheel',
        'north star',
        'unlock your potential',
        'leverage',
        'leverages',
        'leveraging',
        'utilize',
        'utilizes',
        'utilizing',
        'facilitate',
        'facilitates',
        'due to the fact that',
        'at this point in time',
        "it's worth noting",
        'it is worth noting',
        "it's important to note",
        'it is important to note',
        'functions as',
    ],

    // Vague section headings rejected outside docs/decisions.
    'vague_headings' => [
        'a closer look',
        'why it matters',
        'at a glance',
        'key takeaways',
    ],

    // Architecture decision records numbered at or above `from_number` must
    // follow .agents/skills/writing-documentation/templates/adr.md and
    // avoid the blocked phrases. Earlier accepted records are immutable and
    // exempt. `orbit:issue-lint` applies the same phrases to an issue draft.
    'decision_records' => [
        'from_number' => 20,
        'blocked_phrases' => [
            'appropriate',
            'reasonable',
            'sufficient',
            'proper',
            'relevant',
            'as needed',
            'as necessary',
            'if possible',
            'when possible',
            'where applicable',
            'etc.',
            'and/or',
            'should',
            'might',
            'could',
            'generally',
            'typically',
            'usually',
            'often',
            'some',
            'various',
            'best effort',
            'best-effort',
            'later',
            'future',
            'currently',
            'for now',
            'simple',
            'easy',
            'tbd',
        ],
    ],

    'components' => [
        'apps/agent',
        'apps/cli',
        'apps/docs',
        'apps/gateway',
        'apps/web',
        'packages/php-sdk',
    ],
];

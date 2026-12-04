<?php

declare(strict_types=1);

// The GitHub login whose review Swamp requests in manual mode, and whose approval of the exact head is the manual gate.
return [
    'reviewer' => 'nckrtl',
    // These repositories serialize head changes for the native automatic ready operation.
    'controlled_ready_repositories' => array_values(array_filter(array_map(trim(...),
        explode(',', (string) env('ORBIT_RUST_TASKS_PR_READY_REPOSITORIES', ''))))),
];

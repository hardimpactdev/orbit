<?php

declare(strict_types=1);

return [
    'recipients' => json_decode((string) env('ORBIT_CONN_LAUNCH_RECIPIENTS', '{}'), true) ?? [],
];

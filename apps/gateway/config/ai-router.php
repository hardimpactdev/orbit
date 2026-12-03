<?php

declare(strict_types=1);

return [
    'executor_recipients' => json_decode((string) env('ORBIT_DATABASE_RECIPIENTS', '{}'), true),
];

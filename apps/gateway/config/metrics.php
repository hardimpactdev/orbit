<?php

declare(strict_types=1);

return [
    // Explicitly enrolled X25519 recipients, shared with the executor's database transport.
    'executor_recipients' => json_decode((string) env('ORBIT_DATABASE_RECIPIENTS', '{}'), true),
    'rust_package_versions' => json_decode((string) env('ORBIT_RUST_METRICS_PACKAGE_VERSIONS', '{}'), true),
];

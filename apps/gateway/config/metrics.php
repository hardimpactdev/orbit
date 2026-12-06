<?php

declare(strict_types=1);

return [
    'rust_package_versions' => json_decode((string) env('ORBIT_RUST_METRICS_PACKAGE_VERSIONS', '{}'), true),
];

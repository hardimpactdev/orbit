<?php

declare(strict_types=1);

if (($argv[1] ?? null) !== 'broadcast-config') {
    exit(2);
}

exit(readfile(getenv('PROOF_BASE').'/runtime-state/data/broadcast-projection.json') === false ? 1 : 0);

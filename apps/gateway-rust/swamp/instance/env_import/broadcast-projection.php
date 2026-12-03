<?php

declare(strict_types=1);

if (($argv[1] ?? null) !== 'broadcast-config') {
    exit(2);
}

exit(readfile(__DIR__.'/keys/broadcast-projection') === false ? 1 : 0);

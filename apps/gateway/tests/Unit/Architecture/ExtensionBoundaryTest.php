<?php

declare(strict_types=1);

arch('core App code never uses Orbit\\Extensions')
    ->expect('App')
    ->not->toUse('Orbit\\Extensions');

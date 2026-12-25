<?php

// The bridge collects only in a development environment. The fixture has no .env and no secrets.
return [
    'name' => 'Orbit proof',
    'env' => 'local',
    'debug' => false,
];

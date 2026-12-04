<?php

declare(strict_types=1);

$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$action = $input['action'];
if (! in_array($action, ['rollout', 'reboot', 'cli', 'conn_server', 'set', 'install', 'converge'], true)) {
    exit(1);
}
readfile(getenv('ORBIT_HOME')."/$action.json");

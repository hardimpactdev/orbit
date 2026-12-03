<?php

declare(strict_types=1);

[$script, $phase, $root, $guest] = $argv;
if ($phase === 'key') {
    $pair = sodium_crypto_sign_keypair();
    file_put_contents($root.'/signing', base64_encode(sodium_crypto_sign_secretkey($pair)));
    file_put_contents($root.'/etc/executor/gateway.pub', base64_encode(sodium_crypto_sign_publickey($pair))."\n");
    exit;
}
$name = $argv[4];
$at = ['instance' => ['project' => 'orbit-instances', 'name' => $guest]];
$drop = '/etc/systemd/system/t3.service.d/20-orbit-server.conf';
$bytes = $name === 'running-refused' ? "# must not write\n" : "[Service]\nExecStart=\nExecStart=/usr/bin/true\n";
$digest = hash('sha256', $bytes);
$read = ['project' => 'orbit-instances', 'name' => $guest, 'timeout_seconds' => 5, 'devices' => true];
$settingsPath = '/etc/orbit/php/conf.d/99-orbit-runtime.ini';
$settings = "memory_limit = 1G\nauto_prepend_file = /opt/orbit-runtime/current/php-data-bridge/bridge/prepend.php\nzend.exception_ignore_args = 1\nsession.upload_progress.enabled = 0\n";
$worker = 'orbit-process-881.service';
$observed = static function (string $step) use ($root): array {
    $lines = file($root.'/'.$step.'.receipt', FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
    $receipt = json_decode(end($lines), true, flags: JSON_THROW_ON_ERROR);

    return json_decode(($receipt['first'] ?? $receipt)['stdout'], true, flags: JSON_THROW_ON_ERROR);
};
$revision = static fn (array $seen): array => array_intersect_key($seen, array_flip(['sha256', 'uid', 'gid', 'mode']));
$put = static function (string $content) use ($root): array {
    $sha = hash('sha256', $content);
    file_put_contents($root.'/data/executor/blobs/'.$sha, $content);

    return ['blob' => ['sha256' => $sha]];
};
[$action, $input] = match ($name) {
    'outage-stop' => ['incus.instance.ensure', ['project' => 'orbit-instances', 'name' => $guest, 'state' => 'stopped', 'timeout_seconds' => 12]],
    'outage-stopped', 'outage-ready' => ['incus.instance.read', [...$read, 'ready' => true]],
    'outage-checkout' => ['instance.checkout', [
        'project' => 'orbit-instances', 'name' => $guest, 'instance_id' => (int) substr($guest, strlen('instance-')),
        'workspace' => '/srv/workspace', 'branch' => 'checked-out', 'expected_commit' => trim(file_get_contents($root.'/outage-commit')),
        'environment_file' => '/srv/workspace/.env', 'group' => 33, 'environment' => $put("APP_NAME=Proof\n"),
    ]],
    'outer', 'running' => ['incus.instance.read', $read],
    'pool' => ['incus.pool.read', ['pool' => 'orbit-instances', 'timeout_ms' => 5000]],
    'root-volume' => ['incus.volume.read', ['type' => 'container', 'pool' => 'orbit-instances', 'project' => 'orbit-instances', 'name' => $guest, 'timeout_ms' => 5000]],
    'discard' => ['discard', (object) []],
    'autostart' => ['incus.config.ensure', ['project' => 'orbit-instances', 'instance' => $guest, 'config' => ['boot.autostart' => 'false'], 'timeout_ms' => 5000]],
    'drop-directory' => ['file.ensure', ['at' => $at, 'state' => 'directory', 'path' => dirname($drop), 'require_stopped' => true, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0755']]],
    'drop-in', 'running-refused' => ['file.ensure', ['at' => $at, 'state' => 'file', 'path' => $drop, 'require_stopped' => true, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644'],
        'content' => ['blob' => ['sha256' => $digest]]]],
    'boot' => ['incus.instance.ensure', ['project' => 'orbit-instances', 'name' => $guest, 'state' => 'running', 'timeout_seconds' => 20]],
    'app-group', 'app-group-repeat' => ['account.ensure', ['at' => $at, 'state' => 'member', 'user' => 'agent', 'uid' => 2750, 'group' => 'www-data', 'gid' => 33]],
    'boot-links' => ['file.read', ['at' => $at, 'path' => '/etc/systemd/system/multi-user.target.wants', 'guest_entries' => ['pattern' => 'orbit-process-*.service']]],
    'web', 'enabled' => ['systemd.unit.read', ['at' => $at, 'unit' => $name === 'web' ? 't3.service' : 'orbit-process-881.service', 'budget_ms' => 5000, 'runtime' => true]],
    'php-link' => ['file.ensure', ['at' => $at, 'state' => 'link', 'path' => '/usr/local/bin/php', 'target' => '/usr/bin/true', 'uid' => 0, 'gid' => 0]],
    'read-php-settings' => ['file.read', ['at' => $at, 'path' => $settingsPath]],
    'php-settings' => ['file.ensure', ['at' => $at, 'state' => 'file', 'path' => $settingsPath,
        ...($observed('read-php-settings')['state'] === 'absent' ? ['expect_absent' => true] : ['from_revision' => $revision($observed('read-php-settings'))]),
        'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644'], 'content' => $put($settings)]],
    'active-services' => ['systemd.unit.read', ['at' => $at, 'active_services' => 'orbit-*.service', 'budget_ms' => 5000]],
    'read-worker', 'read-restarted-worker' => ['systemd.unit.read', ['at' => $at, 'unit' => $worker, 'budget_ms' => 5000]],
    'restart-worker' => ['systemd.unit.ensure', ['at' => $at, 'unit' => $worker, 'budget_ms' => 10000, 'enabled' => false,
        'try_restart' => true, 'from_invocation' => $observed('read-worker')['invocation_id']]],
    'read-private-names' => ['file.read', ['at' => $at, 'path' => '/etc/hosts', 'content' => ['offset' => 0, 'length' => 2048]]],
    'private-names' => ['file.ensure', ['at' => $at, 'state' => 'file', 'path' => '/etc/hosts',
        'from_revision' => $revision($hosts = $observed('read-private-names')), 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644'],
        'content' => $put(rtrim(base64_decode($hosts['content']['base64'], true), "\n")."\n# BEGIN Orbit private names\n192.0.2.41 start-private.orbit\n# END Orbit private names\n")]],
    'remove-marker' => ['file.ensure', ['state' => 'absent', 'path' => $root.'/signed.asleep']],
};
$identity = $name === 'discard' ? '71' : '71:'.$name.($argv[5] ?? '');
$target = in_array($name, ['discard', 'outage-checkout'], true) ? substr($guest, strlen('instance-')) : '7';
if (in_array($phase, ['verify', 'export'], true)) {
    $lines = file($root.'/'.$name.'.receipt', FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
    $last = json_decode(end($lines), true, flags: JSON_THROW_ON_ERROR);
    $receipt = $last['first'] ?? $last;
    if ($receipt['action'] !== $action || $receipt['operation'] !== $identity || $receipt['target'] !== $target) {
        throw new RuntimeException('Guest receipt was unbound');
    }
    $status = $receipt['status'];
    $output = $status === 'output' ? json_decode($receipt['stdout'], true, flags: JSON_THROW_ON_ERROR) : [];
    $passed = match ($name) {
        'outage-stopped' => $output['status'] === 'Stopped',
        'outage-ready' => $output['status'] === 'Running',
        'outage-checkout' => $output['commit'] === trim(file_get_contents($root.'/outage-commit')),
        'outer' => $output['status'] === 'Stopped'
            && $output['expanded_config']['boot.autostart'] === 'true'
            && $output['expanded_devices']['eth0']['network'] === 'orbitinst0'
            && $output['expanded_devices']['eth0']['security.acls'] === $guest
            && $output['expanded_devices']['eth0']['security.acls.default.egress.action'] === 'reject'
            && $output['expanded_devices']['root']['pool'] === 'orbit-instances'
            && ! isset($output['expanded_devices']['root']['size']),
        'running' => $output['status'] === 'Running' && $output['expanded_config']['boot.autostart'] === 'false',
        'pool' => $output['driver'] === 'btrfs',
        'root-volume' => is_array($output['config']),
        'discard' => $status === 'done',
        'app-group', 'app-group-repeat' => $status === 'applied' && $receipt['changes'] === ($name === 'app-group' ? 1 : 0),
        'boot-links' => $output === ['state' => 'present', 'names' => ['orbit-process-881.service']],
        'web', 'enabled' => $output['active_state'] === 'active' && $output['job'] === '',
        'read-php-settings' => $output['state'] === 'absent' || $output['type'] === 'file',
        'active-services' => in_array($worker, $output['units'], true) && ! in_array('orbit-process-882.service', $output['units'], true),
        'read-worker' => $output['active_state'] === 'active' && $output['invocation_id'] !== '',
        'read-restarted-worker' => $output['active_state'] === 'active' && $output['invocation_id'] !== $observed('read-worker')['invocation_id'],
        'read-private-names' => $output['type'] === 'file' && $output['size'] === $output['content']['length'],
        'running-refused' => $status === 'failed' && $receipt['code'] === 'file.guest_state_unmet',
        default => $status === 'applied',
    };
    if (! $passed) {
        $code = $receipt['code'] ?? $receipt['reason'] ?? 'unexpected';
        $safe = preg_match('/\A[a-z_.]+\z/', $code) === 1 ? $code : 'invalid';
        file_put_contents($root.'/phase', "signed {$name}: {$safe}\n", FILE_APPEND);
        exit(1);
    }
    if ($phase === 'export') {
        echo json_encode(['executor_receipt' => $receipt], JSON_THROW_ON_ERROR), "\n";
    }
    exit;
}
if (in_array($name, ['drop-in', 'running-refused'], true)) {
    file_put_contents($root.'/data/executor/blobs/'.$digest, $bytes);
}
$key = base64_decode(trim(file_get_contents($root.'/signing')), true);
$payload = json_encode(['action' => $action, 'node' => '7', 'target' => $target, 'operation' => $identity,
    'nonce' => bin2hex(random_bytes(16)), 'expires_ms' => (int) (microtime(true) * 1000) + 10_000, 'input' => $input],
    JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
echo base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $key))."\n";

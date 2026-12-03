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
[$action, $input] = match ($name) {
    'outer', 'running' => ['incus.instance.read', $read],
    'pool' => ['incus.pool.read', ['pool' => 'orbit-instances', 'timeout_ms' => 5000]],
    'root-volume' => ['incus.volume.read', ['type' => 'container', 'pool' => 'orbit-instances', 'project' => 'orbit-instances', 'name' => $guest, 'timeout_ms' => 5000]],
    'discard' => ['discard', (object) []],
    'autostart' => ['incus.config.ensure', ['project' => 'orbit-instances', 'instance' => $guest, 'config' => ['boot.autostart' => 'false'], 'timeout_ms' => 5000]],
    'drop-directory' => ['file.ensure', ['at' => $at, 'state' => 'directory', 'path' => dirname($drop), 'require_stopped' => true, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0755']]],
    'drop-in', 'running-refused' => ['file.ensure', ['at' => $at, 'state' => 'file', 'path' => $drop, 'require_stopped' => true, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644'],
        'content' => ['blob' => ['sha256' => $digest]]]],
    'boot' => ['incus.instance.ensure', ['project' => 'orbit-instances', 'name' => $guest, 'state' => 'running', 'timeout_seconds' => 20]],
    'boot-links' => ['file.read', ['at' => $at, 'path' => '/etc/systemd/system/multi-user.target.wants', 'guest_entries' => ['pattern' => 'orbit-process-*.service']]],
    'web', 'enabled' => ['systemd.unit.read', ['at' => $at, 'unit' => $name === 'web' ? 't3.service' : 'orbit-process-881.service', 'budget_ms' => 5000, 'runtime' => true]],
    'remove-marker' => ['file.ensure', ['state' => 'absent', 'path' => $root.'/signed.asleep']],
};
$identity = $name === 'discard' ? '71' : '71:'.$name.($argv[5] ?? '');
$target = $name === 'discard' ? substr($guest, strlen('instance-')) : '7';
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
        'boot-links' => $output === ['state' => 'present', 'names' => ['orbit-process-881.service']],
        'web', 'enabled' => $output['active_state'] === 'active' && $output['job'] === '',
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

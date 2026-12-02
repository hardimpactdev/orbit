<?php

declare(strict_types=1);

[$script, $case, $root] = $argv;
$receipt = static function (string $file) use ($root): array {
    $lines = file($root.'/'.$file, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
    $last = json_decode(end($lines), true, flags: JSON_THROW_ON_ERROR);

    return $last['first'] ?? $last;
};
$facts = static fn (string $file): array => json_decode($receipt($file)['stdout'], true, flags: JSON_THROW_ON_ERROR);
if ($case === 'key') {
    $pair = sodium_crypto_sign_keypair();
    file_put_contents($root.'/signing', base64_encode(sodium_crypto_sign_secretkey($pair)));
    file_put_contents($root.'/etc/executor/gateway.pub', base64_encode(sodium_crypto_sign_publickey($pair))."\n");
    exit;
}
$before = trim(file_get_contents($root.'/signed-before'));
if ($case === 'check-invocation') {
    exit($argv[3] !== $before && $argv[3] === $facts('restart')['invocation_id'] ? 0 : 1);
}
if ($case === 'verify') {
    $name = $argv[3];
    $line = $receipt($name);
    $expectedAction = match ($name) {
        'unwritten', 'written' => 'file.read',
        'busy', 'idle', 'runtime' => 'systemd.unit.read',
        'restart', 'replay', 'refused' => 'systemd.unit.restart',
        'label' => 'http.probe',
    };
    $identity = '71:'.($name === 'replay' ? 'restart' : $name);
    if ($line['action'] !== $expectedAction || $line['operation'] !== $identity || $line['target'] !== '7') {
        throw new RuntimeException('Guest receipt was unbound');
    }
    if ($name === 'refused') {
        exit(($line['status'] ?? null) === 'failed' && $line['code'] === 'unit.members_changed' ? 0 : 1);
    }
    if (($line['status'] ?? null) !== 'output') {
        $error = $line['code'] ?? $line['reason'] ?? 'unbound';
        throw new RuntimeException('Guest receipt '.(preg_match('/\A[a-z_.]+\z/', $error) === 1 ? $error : 'invalid'));
    }
    $data = $facts($name);
    $expectedHash = hash('sha256', "PRETTY_HOSTNAME=restart.proof\n");
    $ready = static fn (array $value): bool => $value['label'] === 'restart.proof'
        && $value['environmentId'] === trim(file_get_contents($root.'/signed-environment'));
    $ok = match ($name) {
        'runtime' => $data['load_state'] === 'loaded' && $data['active_state'] === 'active'
            && $data['main_pid'] > 0 && $data['main_pid'] === (int) file_get_contents($root.'/host-main-pid')
            && str_ends_with($data['control_group'], '/'.basename($root).'-ssh.service'),
        'unwritten' => is_string($data['sha256']) && $data['sha256'] !== $expectedHash,
        'written' => $data['sha256'] === $expectedHash,
        'busy' => $data['invocation_id'] === $before && in_array('sleep', array_column($data['processes'], 'comm'), true),
        'idle' => $data['invocation_id'] === $before && ! in_array('sleep', array_column($data['processes'], 'comm'), true),
        'restart' => $data['state'] === 'restarted' && $data['invocation_id'] !== $before,
        'replay' => $data === $facts('restart'),
        'label' => $ready(json_decode($data['body'], true, flags: JSON_THROW_ON_ERROR)),
    };
    exit($ok ? 0 : 1);
}
$name = $argv[3];
$at = ['instance' => ['project' => 'orbit-instances', 'name' => $name]];
$unit = ['at' => $at, 'unit' => 't3.service'];
[$action, $input] = match ($case) {
    'unwritten', 'written' => ['file.read', ['path' => '/etc/machine-info', 'at' => $at]],
    'runtime' => ['systemd.unit.read', ['unit' => basename($root).'-ssh.service', 'runtime' => true, 'budget_ms' => 5000]],
    'busy', 'idle' => ['systemd.unit.read', [...$unit, 'processes' => true, 'budget_ms' => 5000]],
    'restart', 'replay', 'refused' => ['systemd.unit.restart', [...$unit, 'budget_ms' => 20_000, 'expect_invocation' => $before,
        'expect_members' => array_column($facts('idle')['processes'], 'pid')]],
    'label' => ['http.probe', ['at' => $at, 'url' => 'http://127.0.0.1:3773/.well-known/t3/environment', 'answer' => 'body', 'budget_ms' => 5000]],
};
$key = base64_decode(trim(file_get_contents($root.'/signing')), true);
$payload = json_encode(['action' => $action, 'node' => '7', 'target' => '7', 'operation' => '71:'.($case === 'replay' ? 'restart' : $case),
    'nonce' => bin2hex(random_bytes(16)), 'expires_ms' => (int) (microtime(true) * 1000) + 5000, 'input' => $input],
    JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
echo base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $key))."\n";

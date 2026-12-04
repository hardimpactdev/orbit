<?php

declare(strict_types=1);

$root = $argv[2];
$keyPath = $root.'/signing';
$signer = static fn (): string => base64_decode(trim(file_get_contents($keyPath)), true);
$write = static function (string $file, array $value): void {
    file_put_contents($file, json_encode($value, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n");
};
$read = static fn (string $file): array => json_decode(file_get_contents($file), true, flags: JSON_THROW_ON_ERROR);

switch ($argv[1]) {
    case 'key':
        $pair = sodium_crypto_sign_keypair();
        file_put_contents($keyPath, base64_encode(sodium_crypto_sign_secretkey($pair)));
        file_put_contents($root.'/etc/executor/gateway.pub', base64_encode(sodium_crypto_sign_publickey($pair))."\n");
        break;

    case 'order':
        $descriptor = $read($root.'/signed/descriptor');
        $stockScopes = $read($root.'/stock/new')['scopes'];
        $public = sodium_crypto_sign_publickey_from_secretkey($signer());
        $recipient = base64_encode(sodium_crypto_sign_ed25519_pk_to_curve25519($public));
        $payload = json_encode([
            'action' => 'conn.guest_session.issue', 'node' => '7', 'target' => '7', 'operation' => '71:issue-session',
            'nonce' => bin2hex(random_bytes(16)), 'expires_ms' => (int) (microtime(true) * 1000) + 5000,
            'input' => [
                'at' => ['instance' => ['project' => 'orbit-instances', 'name' => $argv[3]]],
                'binary' => '/opt/orbit-agent/proof/conn-server', 'home' => '/home/agent/.t3', 'uid' => 2750, 'gid' => 2750,
                'environment_id' => $descriptor['environmentId'],
                'session' => ['label' => 'Orbit Gateway', 'subject' => 'orbit-renew:fixture', 'ttl' => '3650d',
                    'scopes' => $stockScopes, 'seal_to' => $recipient],
            ],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
        echo base64_encode($payload).'.'.base64_encode(sodium_crypto_sign_detached($payload, $signer()))."\n";
        break;

    case 'receipt':
        $loadReceipt = static function (string $name) use ($root): array {
            $lines = file($root.'/signed/'.$name, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
            $last = json_decode(end($lines), true, flags: JSON_THROW_ON_ERROR);
            $line = ($last['status'] ?? null) === 'refused' ? ($last['first'] ?? []) : $last;
            if (($line['status'] ?? null) !== 'output' || ($line['action'] ?? null) !== 'conn.guest_session.issue'
                || ($line['operation'] ?? null) !== '71:issue-session' || ($line['target'] ?? null) !== '7') {
                $code = $line['code'] ?? $last['reason'] ?? 'unbound';
                throw new RuntimeException('Guest receipt: '.(preg_match('/\A[a-z_.]+\z/', $code) === 1 ? $code : 'invalid'));
            }

            return json_decode($line['stdout'], true, flags: JSON_THROW_ON_ERROR);
        };
        $first = $loadReceipt('receipt');
        if ($first !== $loadReceipt('replay') || $first['scopes'] !== $read($root.'/stock/new')['scopes']) {
            throw new RuntimeException('Signed guest replay did not return the same receipt.');
        }
        $key = $signer();
        $pair = sodium_crypto_box_keypair_from_secretkey_and_publickey(sodium_crypto_sign_ed25519_sk_to_curve25519($key),
            sodium_crypto_sign_ed25519_pk_to_curve25519(sodium_crypto_sign_publickey_from_secretkey($key)));
        $plain = sodium_crypto_box_seal_open(base64_decode($first['sealed'], true), $pair);
        $private = json_decode($plain, true, flags: JSON_THROW_ON_ERROR);
        $write($root.'/signed/new', ['sessionId' => $first['session_id'], 'token' => $private['token'], 'expiresAt' => $private['expires_at']]);
        break;

    case 'header':
        $receipt = $read($argv[3]);
        echo 'Authorization: Bearer '.$receipt['token']."\n";
        break;

    case 'verify':
        $leg = $root.'/'.$argv[3];
        $issued = $read($leg.'/new');
        $prior = $read($leg.'/old');
        $session = $read($leg.'/session');
        $revoked = $read($leg.'/revoked-session');
        $rows = $read($leg.'/sessions');
        $matching = array_values(array_filter($rows['sessions'] ?? $rows,
            static fn (array $row): bool => ($row['client']['label'] ?? null) === 'Orbit Gateway'));
        if (($session['authenticated'] ?? null) !== true || ($revoked['authenticated'] ?? null) !== false
            || $prior['sessionId'] === $issued['sessionId']
            || strtotime($issued['expiresAt']) !== strtotime($session['expiresAt'])
            || strtotime($session['expiresAt']) < time() + 3600 * 24 * 3600
            || array_diff(['access:read', 'access:write'], $session['scopes']) !== []
            || array_column($matching, 'sessionId') !== [$issued['sessionId']]) {
            throw new RuntimeException('Guest session, expiry or cleanup does not match issuance.');
        }
        echo json_encode(['leg' => $argv[3], 'authenticated' => true, 'older_session_revoked' => true, 'old_credential_refused' => true, 'remaining_gateway_sessions' => 1], JSON_THROW_ON_ERROR)."\n";
        break;

    case 'verify-cleanup':
        $leg = $root.'/'.$argv[3];
        $session = $read($leg.'/replacement-revoked');
        $rows = $read($leg.'/final-sessions');
        $matching = array_filter($rows['sessions'] ?? $rows,
            static fn (array $row): bool => ($row['client']['label'] ?? null) === 'Orbit Gateway');
        if (($session['authenticated'] ?? null) !== false || $matching !== []) {
            throw new RuntimeException('Guest retained a fixture credential.');
        }
        break;

    default:
        exit(2);
}

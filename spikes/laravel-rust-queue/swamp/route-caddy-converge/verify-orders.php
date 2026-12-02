<?php

declare(strict_types=1);

[, $capture, $publicKey, $id] = $argv;
$key = base64_decode(trim(file_get_contents($publicKey)), true);
$expected = [
    'read-caddy' => ['file.read', 'output'],
    'read-caddy-account' => ['account.read', 'output'],
    'publish-caddy' => ['config.apply', 'applied'],
    'post-check-caddy' => ['file.read', 'output'],
];
$orders = $receipts = [];
$start = 0;
foreach (file($capture, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) as $raw) {
    if (! str_starts_with($raw, '{')) {
        continue; // The tap keeps its startup diagnostics alongside its JSON frames.
    }
    $record = json_decode($raw, true, flags: JSON_THROW_ON_ERROR);
    $body = $record['body'];
    if ($record['subject'] === 'orbit.engine.start' && $record['via'] === 'jetstream' && ($body['operation'] ?? null) === (int) $id) {
        $start++;
    }
    $line = $body['payload'] ?? $body['line'] ?? [];
    if (! str_starts_with($line['operation'] ?? '', "$id:")) {
        continue;
    }
    $step = substr($line['operation'], strlen($id) + 1);
    [$action, $outcome] = $expected[$step] ?? throw new RuntimeException("Unexpected step $step");
    if (($line['action'] ?? '') !== $action || (string) ($line['target'] ?? '') !== '2') {
        throw new RuntimeException("The $step frame has the wrong action or target.");
    }
    if ($record['subject'] === 'orbit.node.2.orders') {
        [$payload, $signature] = explode('.', $record['signed_order'], 2);
        if (! sodium_crypto_sign_verify_detached(base64_decode($signature, true), base64_decode($payload, true), $key)
            || json_decode(base64_decode($payload, true), true, flags: JSON_THROW_ON_ERROR) !== $line) {
            throw new RuntimeException("The $step order does not verify against the executor's pinned public key.");
        }
        $orders[$step][] = $record;
    } elseif ($record['subject'] === 'orbit.receipts.2' && ($body['node'] ?? null) === '2' && $line['status'] === $outcome) {
        $receipts[$step][] = $record;
    }
}
foreach (array_keys($expected) as $step) {
    if (count($orders[$step] ?? []) !== 1 || count($receipts[$step] ?? []) !== 1
        || $orders[$step][0]['msg_id'] !== $receipts[$step][0]['msg_id']) {
        throw new RuntimeException("The $step order/receipt count differs from the approved happy path.");
    }
}
if ($start !== 1) {
    throw new RuntimeException('Expected one stored engine start.');
}
echo 'signed_orders=4 authenticated_receipts=4 stored_starts=1', "\n";

<?php

declare(strict_types=1);

use App\Domain\Executor\ExecutorOrderSigner;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Operation;
use Basis\Nats\Client;
use Basis\Nats\Configuration;

require __DIR__.'/php/apps/gateway/vendor/autoload.php';

[, $directory, $verb] = $argv;
$connect = static fn (): Client => new Client(new Configuration(host: '127.0.0.1', port: 14403, timeout: 1));
$bus = new EngineBus($connect);
if ($verb === 'setup') {
    umask(0077);
    $keys = sodium_crypto_sign_keypair();
    file_put_contents($directory.'/signing', sodium_crypto_sign_secretkey($keys));
    file_put_contents($directory.'/gateway.pub', base64_encode(sodium_crypto_sign_publickey($keys)));
    $bus->setup();
    $bus->ensureNode(2);
    exit;
}
if ($verb === 'capabilities') {
    $has = array_values(array_intersect($bus->nodeActions(2), ['package.ensure', 'package.read']));
    echo json_encode($has)."\n";
    exit($has === ['package.ensure', 'package.read'] ? 0 : 1);
}
[, , , $id, $json] = $argv;
$input = json_decode($json, true, flags: JSON_THROW_ON_ERROR);
$signer = new ExecutorOrderSigner(file_get_contents($directory.'/signing'));
$op = new Operation;
$op->setRawAttributes(['id' => (int) $id, 'node_id' => 2]);
$read = $verb === 'read';
$order = $read ? $signer->signRead(2, 'package.read', '2', $input) : $signer->signStep($op, 2, 'package', 'package.ensure', '2', $input);
[$payload, $signature] = array_map(base64_decode(...), explode('.', $order->wire));
if (! sodium_crypto_sign_verify_detached($signature, $payload, base64_decode(file_get_contents($directory.'/gateway.pub')))) {
    throw new RuntimeException('Invalid fixture order signature');
}
$storedReceipt = null;
if ($read) {
    $reply = $connect()->dispatch('orbit.node.2.reads', $order->wire, 4);
    $line = json_decode((string) $reply, true, flags: JSON_THROW_ON_ERROR);
    if (($line['operation'] ?? null) !== $order->operation || $line['action'] !== 'package.read' || $line['target'] !== '2') {
        throw new RuntimeException('Missing read reply');
    }
} else {
    $client = $connect();
    $queue = $client->subscribe('orbit.receipts.2');
    $client->ping();
    $bus->publishOrder(2, $order);
    $delivery = $queue->next(35);
    $receipt = $delivery->payload;
    $body = json_decode($receipt->body, true, flags: JSON_THROW_ON_ERROR);
    $line = $body['line'];
    if ($body['node'] !== '2' || $receipt->getHeader('Nats-Msg-Id') !== $order->nonce ||
        $line['operation'] !== $order->operation || $line['target'] !== '2' || $line['action'] !== 'package.ensure') {
        throw new RuntimeException('Receipt identity mismatch');
    }
    // Read the message back from JetStream, independently of the live subscription.
    $stored = $client->dispatch('$JS.API.STREAM.MSG.GET.RECEIPTS', ['last_by_subj' => 'orbit.receipts.2']);
    $message = $stored->message;
    $subject = $message->subject;
    $storedBody = base64_decode($message->data, true);
    $header = 'Package-Receipt-Ed25519-V1';
    $storedHeaders = [];
    foreach (explode("\r\n", base64_decode($message->hdrs, true)) as $row) {
        if (str_contains($row, ':')) {
            [$key, $value] = explode(':', $row, 2);
            if (isset($storedHeaders[$key])) {
                throw new RuntimeException('Duplicate stored receipt header');
            }
            $storedHeaders[$key] = trim($value);
        }
    }
    $msgId = $storedHeaders['Nats-Msg-Id'];
    $encoded = $storedHeaders[$header];
    if ($subject !== 'orbit.receipts.2' || $delivery->subject !== $subject || $msgId !== $order->nonce ||
        $storedBody !== $receipt->body || $receipt->getHeader($header) !== $encoded) {
        throw new RuntimeException('Stored receipt differs from delivery');
    }
    $pin = trim(file_get_contents($directory.'/executor.pub'));
    $public = base64_decode($pin, true);
    $gatewayPublic = base64_decode(file_get_contents($directory.'/gateway.pub'), true);
    $sig = base64_decode($encoded, true);
    $verify = static function (string $subject, string $msgId, string $wire, string $body, string $sig, string $key): bool {
        $bytes = implode("\0", ['package-receipt-v1', $subject, $msgId, hash('sha256', $wire), $body]);

        return sodium_crypto_sign_verify_detached($sig, $bytes, $key);
    };
    $wire = $order->wire;
    if (! $verify($subject, $msgId, $wire, $storedBody, $sig, $public)) {
        throw new RuntimeException('Stored receipt failed the target signature check');
    }
    $changed = $body;
    $changed['line']['changes'] = ($line['changes'] ?? 0) + 1;
    $changedSig = $sig;
    $changedSig[0] = chr(ord($sig[0]) ^ 1);
    $rejected = [
        'body' => ! $verify($subject, $msgId, $wire, json_encode($changed), $sig, $public),
        'order' => ! $verify($subject, $msgId, $wire.'x', $storedBody, $sig, $public),
        'subject' => ! $verify('orbit.receipts.3', $msgId, $wire, $storedBody, $sig, $public),
        'message_id' => ! $verify($subject, $msgId.'x', $wire, $storedBody, $sig, $public),
        'signature' => ! $verify($subject, $msgId, $wire, $storedBody, $changedSig, $public),
        'gateway_key' => ! $verify($subject, $msgId, $wire, $storedBody, $sig, $gatewayPublic),
    ];
    if (in_array(false, $rejected, true)) {
        throw new RuntimeException('Tampered receipt accepted');
    }
    $storedReceipt = ['stream' => 'RECEIPTS', 'seq' => $message->seq, 'subject' => $subject,
        'msg_id' => $msgId, 'body_base64' => $message->data, 'headers_base64' => $message->hdrs,
        'executor_public_key' => $pin, 'signature' => $encoded, 'verified' => true, 'tamper_rejected' => $rejected];
}
echo json_encode(['order' => json_decode($payload), 'wire_sha256' => hash('sha256', $order->wire),
    'signed_wire' => $order->wire, 'fixture_public_key' => trim(file_get_contents($directory.'/gateway.pub')),
    'stored_receipt' => $storedReceipt, 'order_signature_verified' => true, 'transport' => $read ? 'core-read' : 'stored-receipt',
    'receipt' => $line, 'result' => isset($line['stdout']) ? json_decode($line['stdout'], true) : null,
], JSON_THROW_ON_ERROR)."\n";

<?php

declare(strict_types=1);

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Executor\ExecutorProofOperation;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Executor\ExecutorWaitStatus;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'seed') {
    [, $key] = explode(' ', trim(file_get_contents($argv[2])), 3);
    $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '=');
    foreach ([1 => RoleName::Gateway, 2 => RoleName::AppDev] as $id => $role) {
        $node = Node::withoutEvents(static fn () => Node::query()->forceCreate([
            'id' => $id,
            'name' => "proof-node-$id",
            'status' => 'active',
            'platform' => 'linux',
            'architecture' => 'x86_64',
            'wireguard_ip' => "127.0.0.$id",
            'public_ssh_host' => "127.0.0.$id",
            'user' => 'orbit',
            'ssh_host_key_type' => 'ssh-ed25519',
            'ssh_host_key' => $key,
            'ssh_host_fingerprint' => $fingerprint,
        ]));
        $node->roles()->create(['role' => $role, 'status' => 'active']);
    }
    exit;
}

$proof = app(ExecutorProofOperation::class);
$node = Node::query()->findOrFail(2);
$phase = 'admit';
try {
    if ($argv[1] === 'php') {
        $operation = $proof->diagnose($node, (string) Str::uuid());
    } else {
        $operation = $proof->startManaged($node, $argv[2]);
        try {
            $phase = 'send';
            $proof->send($operation, ExecutorOrderSigner::fromConfig());
            $phase = 'wait';
            $wait = $proof->wait($operation);
            if ($wait->status !== ExecutorWaitStatus::Done || $wait->acceptedMs === null) {
                throw new RuntimeException('Executor did not accept and finish.');
            }
            $phase = 'finish';
            $proof->finish($operation, $wait);
        } catch (Throwable $exception) {
            $proof->abort($operation);
            throw $exception;
        }
    }

    $phase = 'assert';
    $operation->refresh();
    if ($operation->status->value !== 'succeeded' || $operation->executor_result === null
        || ($operation->result['status'] ?? null) !== 'done'
        || ($operation->result['action'] ?? null) !== 'proof.noop') {
        fwrite(STDERR, 'Operation status='.$operation->status->value.' error='.($operation->error_code ?? 'none')."\n");
        throw new RuntimeException('Unexpected settlement.');
    }
    echo json_encode([
        'owner' => $argv[1],
        'operation' => $operation->id,
        'status' => $operation->status->value,
        'action' => $operation->result['action'],
        'receipt' => $operation->result['status'],
    ], JSON_THROW_ON_ERROR)."\n";
} catch (Throwable $exception) {
    fwrite(STDERR, "Executor proof $phase failed: ".$exception::class.' at '.basename($exception->getFile()).':'.$exception->getLine()."\n");
    exit(1);
}

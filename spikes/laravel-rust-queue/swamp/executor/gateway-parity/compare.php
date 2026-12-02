<?php

declare(strict_types=1);

use App\Domain\Executor\ExecutorProofOperation;
use App\Domain\Executor\RustExecutorProof;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Executor\ExecutorWaitResult;
use App\Infrastructure\Executor\ExecutorWaitStatus;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

/** Compare settlement on synthetic receipts. No sender, signer, target host or waiter is invoked. */
function project(Operation $row, string $action, ExecutorWaitStatus $status, bool $accepted): ExecutorWaitResult
{
    $line = $status === ExecutorWaitStatus::Timeout ? null : [
        'status' => $status->value, 'operation' => (string) $row->id, 'target' => (string) $row->target_id, 'action' => $action,
    ];
    if ($line !== null) {
        $row->update(['executor_result' => $line]);
    }

    return new ExecutorWaitResult($status, $accepted ? 1.0 : null, 2.0, $line);
}

function snapshot(Operation $row): array
{
    $row->refresh();
    $result = $row->result;
    if (isset($result['operation'])) {
        $result['operation'] = $result['operation'] === (string) $row->id;
    }

    return [$row->status->value, $row->error_code, $row->sequence, $row->started_at !== null, $row->finished_at !== null, $result];
}

try {
    $node = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'proof-fixture', 'wireguard_ip' => '127.0.0.2', 'public_ssh_host' => '127.0.0.2', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]));
    $stock = app(ExecutorProofOperation::class);
    $rust = new RustExecutorProof($argv[1]);
    foreach ([
        ['proof.noop', ExecutorWaitStatus::Done, true, 'succeeded', null],
        ['proof.noop', ExecutorWaitStatus::Done, false, 'failed', 'executor.proof_not_accepted'],
        ['proof.noop', ExecutorWaitStatus::Timeout, true, 'failed', 'executor.proof_timeout'],
        ['sleep', ExecutorWaitStatus::Partial, true, 'succeeded', null],
        ['sleep', ExecutorWaitStatus::Timeout, true, 'failed', 'executor.proof_timeout'],
    ] as [$action, $status, $accepted, $expectedStatus, $expectedError]) {
        $power = $action === 'sleep';
        $kind = $power ? 'executor.power_proof' : 'executor.proof';
        $target = $power ? 9001 : $node->id;
        $type = $power ? 'instance' : 'node';
        $create = static fn () => app(OperationStore::class)->create(
            $kind, $type, $target, $node->id, ['action' => $action], ExecutorProofOperation::TriggeredBy, (string) Str::uuid(),
        );
        $php = $create();
        app(OperationStore::class)->change($php, ['status' => App\Domain\Operations\OperationStatus::Running, 'started_at' => now()], onlyWhileOpen: true);
        $stock->finish($php, project($php, $action, $status, $accepted));
        $candidate = DB::transaction(static function () use ($create, $power, $target, $node): Operation {
            $row = $create();
            $state = ['executor_proof_owner' => 'rust'];
            if ($power) {
                $state['executor_power_fixture'] = ['scope' => 'fixture-sleep-one-order', 'instance_id' => $target, 'node_id' => $node->id];
            }
            $row->update(['state' => $state]);

            return $row;
        });
        if (! $rust->start($candidate)) {
            throw new RuntimeException('Candidate start unexpectedly closed.');
        }
        $rust->finish($candidate, project($candidate, $action, $status, $accepted));
        $actual = snapshot($candidate);
        if ($actual !== snapshot($php) || array_slice($actual, 0, 5) !== [$expectedStatus, $expectedError, 3, true, true]) {
            fwrite(STDERR, json_encode([$actual, snapshot($php)], JSON_THROW_ON_ERROR)."\n");
            throw new RuntimeException('Gateway transition parity failed.');
        }
        echo json_encode(['kind' => $kind, 'wait' => $status->value, 'accepted' => $accepted, 'status' => $expectedStatus, 'error_code' => $expectedError], JSON_THROW_ON_ERROR)."\n";
    }
    echo "executor_gateway_component_parity=passed\n";
} catch (Throwable $exception) {
    fwrite(STDERR, get_class($exception)." at ".basename($exception->getFile()).":".$exception->getLine()." (status ".$exception->getCode().") in Gateway transition comparison\n");
    exit(1);
}

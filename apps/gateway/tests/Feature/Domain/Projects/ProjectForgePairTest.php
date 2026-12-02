<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Foundation\Testing\DatabaseTruncation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Illuminate\Support\Str;
use Symfony\Component\Process\Process;
use Tests\Support\HandshakeCountingServe;
use Tests\Support\ProjectWorkerProof;
use Tests\Support\SwampNodeFixture;

if (getenv('PROJECT_PROOF_FORGE') !== false) {
    uses(DatabaseTruncation::class);
    ProjectWorkerProof::useMigratedDatabase();
} else {
    uses(LazilyRefreshDatabase::class);
}

it('compares Project squash projection across a TLS forge', function (string $mode): void {
    $fixture = getenv('PROJECT_PROOF_FORGE');
    $socket = getenv('PROJECT_PROOF_WORKER_SOCKET');
    if ($fixture === false || $socket === false) {
        $this->markTestSkipped('Run this proof with project/run-forge-pair.');
    }

    Queue::fake();
    $gateway = SwampNodeFixture::ensure();
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    $project = Project::query()->create([
        'name' => 'launch', 'slug' => 'launch', 'repository_url' => 'https://github.com/nckrtl/launch.git',
        'default_branch' => 'main', 'source_access' => 'github_app', 'task_check' => 'composer check',
        'review_and_merge' => true, 'merge_check' => 'Required checks',
    ]);
    $key = file_get_contents($fixture.'/forge.key');
    app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'gate', 'gate', 'example', 'organization', 'https://github.com/apps/gate', $key));
    $serve = new HandshakeCountingServe;
    app()->instance(WebSocketClient::class, $serve);
    config(['swamp.address' => '127.0.0.1', 'swamp.ca_path' => $fixture.'/forge.crt',
        'swamp.run_token' => 'fixture-run', 'swamp.read_token' => 'fixture-read']);

    $head = str_repeat('b', 40);
    $sha = str_repeat('c', 40);
    $comparison = [];
    foreach (['stock', 'rust'] as $owner) {
        $ready = $fixture.'/ready-'.$owner;
        $server = new Process(['python3', $fixture.'/forge-fixture.py', $ready,
            '--cert', $fixture.'/forge.crt', '--key', $fixture.'/forge.key', '--mode', $mode]);
        $server->start();
        try {
            for ($attempt = 0; $attempt < 100 && ! is_file($ready) && $server->isRunning(); $attempt++) {
                usleep(10000);
            }
            $port = (int) file_get_contents($ready);
            expect($port)->toBeGreaterThan(0);
            Http::globalOptions(['verify' => $fixture.'/forge.crt', 'proxy' => '',
                'curl' => [CURLOPT_CONNECT_TO => ['api.github.com:443:127.0.0.1:'.$port]]]);
            $proof = $owner === 'rust' ? ProjectWorkerProof::connect($socket, 'project.pr_merge') : null;
            $admission = $this->postJson('/api/v1/projects/'.$project->id.'/pr-merge', [
                'pull_request' => 42, 'head_sha' => $head,
            ], ['Idempotency-Key' => 'forge-'.$owner])->assertAccepted();
            $operation = Operation::query()->findOrFail($admission->json('data.id'));
            $run = (string) Str::uuid();
            $operation->update(['state' => [...$operation->state, 'swamp_run_id' => $run]]);

            $callback = '/api/v1/direct-operations/'.$operation->id.'/github-token';
            $this->postJson($callback, ['run_id' => (string) Str::uuid(), 'purpose' => 'pull_request'])->assertStatus(409);
            $serve->frames = [];
            $serve->answer = null;
            $issued = $this->postJson($callback, ['run_id' => $run, 'purpose' => 'pull_request'])->assertOk();
            $issued->assertJsonPath('data.execution_secrets.write_token', $operation->input['execution_secrets']['write_token']);
            $copy = collect($serve->frames)->sole('type', 'vault.put');
            $write = Http::withToken($copy['payload']['value'])->baseUrl('https://api.github.com');
            $path = '/repos/nckrtl/launch/pulls/42/merge';
            $outputs = ['exitCode' => 124];
            $received = $mode === 'receipt';
            if ($received) {
                $outputs = ['exitCode' => 0, 'stdout' => $write->put($path, ['merge_method' => 'squash', 'sha' => $head])->throw()->body()];
            } else {
                expect(fn () => $write->withOptions(['timeout' => 0.5])->put($path, [
                    'merge_method' => 'squash', 'sha' => $head,
                ]))->toThrow(ConnectionException::class);
            }
            expect($write->delete('/installation/token')->status())->toBe(204)
                ->and($write->get('/installation/repositories')->status())->toBe(401);

            $status = $received ? 'succeeded' : 'failed';
            $now = now()->toISOString();
            $history = ['id' => $run, 'workflowName' => 'operation-task-pr-merge', 'status' => $status,
                'startedAt' => $now, 'completedAt' => $now,
                'inputs' => ['operation_id' => $operation->id, 'node_id' => $operation->node_id, 'kind' => $operation->kind],
                'jobs' => [
                    ['name' => 'merge', 'steps' => [['name' => 'Squash on expected head', 'status' => $status, 'outputs' => $outputs]]],
                    ['name' => 'cleanup', 'steps' => [['name' => 'Clean up the token', 'status' => 'succeeded'],
                        ['name' => 'Confirm the merge', 'status' => $status]]],
                ]];
            $serve->answer = static fn (array $frame): array => ['type' => $frame['type'], 'id' => $frame['id'], 'payload' => ['data' => match ($frame['type']) {
                'workflow.history.get' => $history,
                'workflow.run.search' => ['results' => []],
                default => throw new RuntimeException('Unexpected fixture history request.'),
            }]];
            $selector = app(DirectOperation::class)->definition($operation)['terminal_result'];
            app(SwampCommandStep::class)->projectTerminal($operation, ['id' => $run, 'status' => $status], $selector);
            if ($proof !== null) {
                if ($mode === 'timeout-open') {
                    $proof->assertNoStart();
                } else {
                    $proof->deliverStart($operation);
                }
            }

            $public = $this->getJson('/api/v1/operations/'.$operation->id)->assertOk();
            $comparison[$owner] = [$public->json('data.status'), $public->json('data.result'), $operation->fresh()->error_code];
            $events = array_map(static fn (string $line): string => json_decode($line, true, flags: JSON_THROW_ON_ERROR)['event'],
                explode("\n", trim($server->getOutput())));
            expect(array_values(array_intersect($events, ['write_issue', 'scope_read', 'expected_head_put', 'write_revoke'])))
                ->toBe(['write_issue', 'scope_read', 'expected_head_put', 'write_revoke']);
            expect(count(array_filter($events, static fn (string $event): bool => $event === 'merge_pr_read')))
                ->toBe($received ? 1 : 2);
            if (! $received) {
                expect(array_search('write_revoke', $events, true))->toBeLessThan(array_keys($events, 'merge_pr_read', true)[1]);
            }
        } finally {
            $server->stop(1);
            @unlink($ready);
        }
    }

    expect($comparison['rust'])->toBe($comparison['stock']);
    if ($mode === 'timeout-open') {
        expect($comparison['stock'])->toBe(['failed', ['error_code' => 'tasks_pr.merge_refused'], 'tasks_pr.merge_refused']);
    } else {
        expect($comparison['stock'])->toBe(['succeeded', [
            'pull_request_number' => 42, 'head_sha' => $head, 'merged' => true, 'merge_sha' => $sha,
        ], null]);
    }
})->with(['receipt', 'timeout-merged', 'timeout-open']);

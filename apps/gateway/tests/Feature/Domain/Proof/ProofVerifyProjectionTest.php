<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Proof\ProofVerifyProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Proof\RustProofVerify;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Infrastructure\Swamp\SwampTerminalReadUnavailable;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

const VERIFY_RUN_ID = '0f6a3a2e-5b0c-4b51-93a4-6f1d6c9d0a11';
// Every batch's setup names the executor it installed and verified (ProofVerdictLines::executor).
const VERIFY_AGENT = '{"batch": "fresh-fleet", "agent": {"commit": "cccccccccccccccccccccccccccccccccccccccc", "version": "0.57.0", "source": "build", "executor_sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"}}';
const VERIFY_PASSED = '{"id": "main", "verdict": "passed", "secs": 9.5}'."\n".VERIFY_AGENT;
const VERIFY_FAILED = '{"id": "deny", "verdict": "failed", "cause": "assertion", "secs": 4, "failed": ["ufw"]}';
const VERIFY_UNRUN = '{"id": "late", "verdict": "unrun", "cause": "infrastructure", "secs": 0, "failed": ["run stopped: the fleet or the batch setup did not succeed"]}';

/** The `proof.verify` Operation as the Gateway records it at admission, with its run bound. */
function verifyOperation(): Operation
{
    $guest = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'tvm-700', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'public_ssh_host' => '10.44.0.150', 'wireguard_ip' => '10.44.0.150', 'user' => 'orbit']));
    $project = Project::query()->create(['name' => 'orbit', 'slug' => 'orbit', 'repository_url' => 'https://github.com/hardimpactdev/orbit.git', 'default_branch' => 'main', 'root' => 'public']);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Work', 'brief' => 'Brief', 'status' => 'running']);

    return Operation::query()->create(['kind' => 'proof.verify', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => $guest->id,
        'status' => OperationStatus::Running, 'state' => ['swamp_run_id' => VERIFY_RUN_ID], 'input' => [
            'group_id' => $group->id, 'instance_id' => 1, 'node_id' => $guest->id, 'command' => 'firewall:allow', 'file' => 'swamp/proof/firewall/allow.cases.yaml',
            'checkout_path' => '/home/orbit/apps/orbit/workspace', 'ssh_execution' => ['target' => ['node_id' => $guest->id]],
            'restore_first' => true, 'final_restore' => true, 'execution_secrets' => [],
        ]]);
}

/** The terminal event as SwampCommandStep reads it: the native result of the run, whose step stdout is cut at 4 KB, and the full `report` capture. */
function verifyEnded(string $status, string $report = ''): array
{
    $steps = $report === '' ? [] : [['name' => 'report', 'status' => 'succeeded', 'outputs' => ['stdout' => $report]]];
    $native = (new NativeRunResult)->fromRun(['status' => $status, 'jobs' => [['name' => 'report', 'steps' => $steps]]]);

    return ['run_id' => VERIFY_RUN_ID, 'status' => $status, 'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => [...$native, ...($report === '' ? [] : ['report' => $report])]];
}

/**
 * @param  array<string,mixed>  $data
 * @return array<string,mixed>
 */
function verifyBoundEvent(Operation $operation, array $data): array
{
    return [...$data, 'native_run' => [
        'id' => VERIFY_RUN_ID,
        'workflowName' => 'proof-fleet-verify',
        'status' => $data['status'],
        'inputs' => ['operation_id' => $operation->id, 'node_id' => $operation->node_id, 'kind' => 'proof.verify'],
    ]];
}

it('evaluates the full report on the stored executable before the PHP write and skips terminal replay', function (): void {
    $path = tempnam(sys_get_temp_dir(), 'proof-verify-');
    expect($path)->toBeString();
    file_put_contents($path, '#!'.PHP_BINARY."\n".<<<'PHP'
<?php
$request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$report = base64_decode($request['report_base64'], true);
if ($argv[1] !== 'proof:verify-report' || strlen($report) <= 4096 || ! str_ends_with($report, 'last-case')) {
    exit(1);
}
echo json_encode(['operation' => $request['operation'], 'run' => $request['run'], 'verdict' => [
    'status' => 'interrupted', 'error_code' => null, 'executor' => null, 'executor_error' => 'unknown',
    'cases' => [['program' => $request['file'].'#last', 'command' => $request['command'], 'case' => 'last', 'verdict' => 'failed', 'seconds' => 1,
        'calls' => [['run' => 'node:list', 'exit' => 1, 'code' => null, 'stderr' => 'ordinary failure tail']]]],
    'batches' => [['batch' => 'base', 'reset_seconds' => 2]],
]], JSON_THROW_ON_ERROR);
PHP);
    chmod($path, 0700);
    try {
        $operation = verifyOperation();
        $operation->forceFill(['operation_version' => 1, 'started_at' => now()->subMinute(),
            'state' => [...$operation->state, RustProofVerify::StateKey => ['rust-v1' => $path]]])->save();
        config(['proof.verify_evaluator' => '/ignored-after-admission']);
        $ended = verifyBoundEvent($operation, [...verifyEnded('interrupted', str_repeat(' ', 4300).'last-case'), 'error_code' => 'operation.native_failed']);
        $projection = app(ProofVerifyProjection::class);
        $first = $projection->apply($operation, $ended);
        expect($first->status)->toBe(OperationStatus::Interrupted)->and($first->error_code)->toBe('operation.native_failed')
            ->and($first->result['cases'][0]['calls'][0]['stderr'])->toBe('ordinary failure tail')
            ->and($first->result['batches'])->toBe([['batch' => 'base', 'reset_seconds' => 2]]);
        unlink($path);

        expect($projection->apply($operation, $ended)->result)->toBe($first->result);
    } finally {
        if (is_file($path)) {
            unlink($path);
        }
    }
});

it('keeps a bound proof open for reconciliation on invalid native identity or an unavailable evaluator', function (): void {
    $operation = verifyOperation();
    $operation->forceFill(['operation_version' => 1, 'started_at' => now()->subMinute(),
        'state' => [...$operation->state, RustProofVerify::StateKey => ['rust-v1' => '/missing-fixture/verify']]])->save();
    $ended = verifyBoundEvent($operation, verifyEnded('succeeded', VERIFY_PASSED));
    $projection = app(ProofVerifyProjection::class);
    $foreign = $ended;
    $foreign['native_run']['inputs']['node_id'] = $operation->node_id + 1;
    expect(fn () => $projection->apply($operation, $foreign))->toThrow(SwampTerminalReadUnavailable::class);
    expect(fn () => $projection->apply($operation, $ended))->toThrow(ResourceOperationException::class, 'The bound proof evaluator could not evaluate the native report.');
    expect($operation->refresh()->status)->toBe(OperationStatus::Running)->and($operation->result)->toBeNull();
});

describe('the inputs of the run', function (): void {
    it('hands the admitted intent to the workflow, with no execution secrets', function (): void {
        $operation = verifyOperation();

        $input = app(ProofVerifyProjection::class)->input($operation);

        expect($input['execution_secrets'])->toBe([])
            ->and($input['intent'])->toMatchArray(['command' => 'firewall:allow', 'file' => 'swamp/proof/firewall/allow.cases.yaml', 'restore_first' => true, 'final_restore' => true])
            ->and($input['intent'])->not->toHaveKey('execution_secrets');
    });
});

describe('the record of the run', function (): void {
    it('records a pass as succeeded, with one row for each case', function (): void {
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', VERIFY_PASSED));

        expect($projected->status)->toBe(OperationStatus::Succeeded)->and($projected->error_code)->toBeNull()
            ->and($projected->result)->toMatchArray(['command' => 'firewall:allow', 'file' => 'swamp/proof/firewall/allow.cases.yaml', 'outcome' => 'passed'])
            ->and($projected->result['cases'])->toHaveCount(1)
            ->and($projected->result['cases'][0])->toMatchArray(['program' => 'swamp/proof/firewall/allow.cases.yaml#main', 'command' => 'firewall:allow', 'case' => 'main', 'verdict' => 'passed']);
    });

    it('records a failed case as proof.cases_failed, with the rows of every case', function (): void {
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', VERIFY_PASSED."\n".VERIFY_FAILED));

        expect($projected->status)->toBe(OperationStatus::Failed)->and($projected->error_code)->toBe('proof.cases_failed')
            ->and(array_column($projected->result['cases'], 'verdict'))->toBe(['passed', 'failed'])
            ->and($projected->result['cases'][1])->toMatchArray(['case' => 'deny', 'cause' => 'assertion', 'failed' => ['ufw']]);
    });

    it('records a run whose cases all passed but whose last restore failed as proof.restore_failed, and keeps the verdicts', function (): void {
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('failed', VERIFY_PASSED));

        expect($projected->status)->toBe(OperationStatus::Failed)->and($projected->error_code)->toBe('proof.restore_failed')
            ->and($projected->result['outcome'])->toBe('failed')
            ->and(array_column($projected->result['cases'], 'verdict'))->toBe(['passed']);
    });

    it('records a run that stopped before its cases as proof.run_failed, with the unrun rows', function (): void {
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('failed', VERIFY_UNRUN));

        expect($projected->error_code)->toBe('proof.run_failed')->and(array_column($projected->result['cases'], 'verdict'))->toBe(['unrun']);
    });

    it('records a run that printed no report as one unrun row', function (): void {
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('failed'));

        expect($projected->error_code)->toBe('proof.run_failed')
            ->and($projected->result['cases'])->toBe([['program' => 'swamp/proof/firewall/allow.cases.yaml', 'command' => 'firewall:allow', 'verdict' => 'unrun', 'seconds' => 0]]);
    });

    it('answers a repeat of the terminal event with what it recorded', function (): void {
        $operation = verifyOperation();
        $first = app(ProofVerifyProjection::class)->apply($operation, verifyEnded('succeeded', VERIFY_PASSED));

        $again = app(ProofVerifyProjection::class)->apply($operation, verifyEnded('succeeded', VERIFY_PASSED));

        expect($again->status)->toBe(OperationStatus::Succeeded)->and($again->result)->toBe($first->result);
    });
});

it('exposes batch reset seconds as evidence without changing the verdict', function (): void {
    $timings = '{"batch":"fresh-fleet","reset":{"reset_seconds":70.2}}';
    $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', VERIFY_PASSED."\n".$timings));

    expect($projected->status)->toBe(OperationStatus::Succeeded)
        ->and($projected->result['cases'])->toHaveCount(1)
        ->and($projected->result['batches'])->toBe([['batch' => 'fresh-fleet', 'reset_seconds' => 70.2]]);
});

it('names the executor commit that the nested Nodes ran', function (): void {
    $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', VERIFY_PASSED));

    expect($projected->status)->toBe(OperationStatus::Succeeded)
        ->and($projected->result['executor'])->toBe(['commit' => str_repeat('c', 40), 'version' => '0.57.0', 'source' => 'build', 'executor_sha256' => str_repeat('d', 64)])
        ->and($projected->result['executor_error'])->toBeNull();
});

it('fails passed cases whose executor is absent, unknown or conflicting', function (string $lines, string $error): void {
    $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', '{"id": "main", "verdict": "passed", "secs": 9.5}'.$lines));

    expect($projected->status)->toBe(OperationStatus::Failed)
        ->and($projected->error_code)->toBe(ProofVerifyProjection::ExecutorUnknown)
        ->and($projected->result['executor'])->toBeNull()
        ->and($projected->result['executor_error'])->toBe($error);
})->with([
    'absent' => ['', 'absent'],
    'unknown' => ["\n".'{"batch": "fresh-fleet", "agent": null}', 'unknown'],
    'conflicting' => ["\n".VERIFY_AGENT."\n".str_replace('cccc', 'eeee', VERIFY_AGENT), 'conflicting'],
]);

it('keeps the run failure of a run whose cases never ran, with no executor', function (): void {
    $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('failed', VERIFY_UNRUN));

    expect($projected->error_code)->toBe('proof.run_failed')->and($projected->result['executor_error'])->toBe('absent');
});

describe('a report longer than the native step summary', function (): void {
    it('keeps every case of a 4,701-byte single-batch report with 82 passing cases, and passes', function (): void {
        $cases = array_map(static fn (int $index): string => sprintf('{"id": "case-%02d", "verdict": "passed", "secs": 9.5}', $index), range(1, 82));
        $report = VERIFY_AGENT."\n".implode("\n", $cases);
        $report .= str_repeat(' ', 4701 - strlen($report));
        expect(strlen($report))->toBe(4701);

        $ended = verifyEnded('succeeded', $report);
        expect(strlen($ended['result']['steps']['report']['stdout']))->toBe(NativeRunResult::MaximumStdoutBytes);
        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), $ended);

        expect($projected->status)->toBe(OperationStatus::Succeeded)->and($projected->error_code)->toBeNull()
            ->and($projected->result['cases'])->toHaveCount(82)
            ->and(array_unique(array_column($projected->result['cases'], 'verdict')))->toBe(['passed'])
            ->and($projected->result['cases'][81]['case'])->toBe('case-82');
    });

    it('fails a two-batch report whose second batch names an unknown executor after byte 4,096 as proof.executor_unknown', function (): void {
        $first = array_map(static fn (int $index): string => sprintf('{"id": "first-%02d", "verdict": "passed", "secs": 9.5}', $index), range(1, 80));
        $report = VERIFY_AGENT."\n".implode("\n", $first)."\n".'{"id": "second", "verdict": "passed", "secs": 3}';
        $unknown = '{"batch": "second-fleet", "agent": null}';
        $report .= "\n".$unknown;
        expect(strpos($report, $unknown))->toBeGreaterThan(NativeRunResult::MaximumStdoutBytes);

        $projected = app(ProofVerifyProjection::class)->apply(verifyOperation(), verifyEnded('succeeded', $report));

        expect($projected->status)->toBe(OperationStatus::Failed)
            ->and($projected->error_code)->toBe(ProofVerifyProjection::ExecutorUnknown)
            ->and($projected->result['executor'])->toBeNull()
            ->and($projected->result['executor_error'])->toBe('unknown')
            ->and($projected->result['cases'])->toHaveCount(81);
    });
});

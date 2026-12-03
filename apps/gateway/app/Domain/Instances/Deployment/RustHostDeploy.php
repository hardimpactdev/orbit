<?php

declare(strict_types=1);

namespace App\Domain\Instances\Deployment;

use App\Domain\Engine\MachineBus;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\Instances\InstanceGitHubReadTokens;
use App\Domain\Operations\OperationKinds;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\StartSwampRun;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Binds the private source and single Swamp script transport for a Rust-owned host deploy. */
final readonly class RustHostDeploy
{
    private const string Workflow = 'instance-deploy-project-script';

    private const string Step = 'project-script';

    public function __construct(
        private RustReceiptPlan $receipts,
        private MachineBus $bus,
        private DevelopmentDeployInput $development,
        private DevelopmentDeploySteps $steps,
        private SwampCommandStep $commands,
        private StartSwampRun $swamp,
    ) {}

    public function available(int $node): bool
    {
        return $this->receipts->available(OperationKinds::InstanceDeploy, $node, [
            'account.read', 'git.checkout', 'git.cleanup_entry', 'git.fetch', 'git.history.read', 'git.tree.read', 'git.worktree.read',
        ], [
            'git.host_account', 'git.checkout.recreate', 'git.checkout.lock_worktree', 'git.checkout.guard_head',
            'git.worktree.others_page', 'git.worktree.lossy_names', 'git.worktree.heads_bound', 'git.worktree.counts_only',
        ]);
    }

    /** @param array<string,mixed> $input */
    public function eligible(array $input): bool
    {
        $deployment = ValidatedData::object($input['deployment'] ?? []);
        $steps = $deployment['steps'] ?? null;

        return ! array_key_exists('origin', $input)
            && ! array_key_exists('commit', $input) && ($deployment['variant'] ?? null) === 'development'
            && ($deployment['needs_vp'] ?? null) === false
            && is_array($steps) && array_is_list($steps) && count($steps) === 1
            && ($steps[0]['required'] ?? null) === true
            && is_string($deployment['repository'] ?? null)
            && GitHubRepository::fromOrigin($deployment['repository']) !== null;
    }

    public function prepare(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->value !== 'queued' || $current->cancel_requested_at !== null
                || ! RustReceiptPlan::owns($current)
                || isset($current->state['engine']['receipt_plan']['intent'])
                || now()->getTimestampMs() >= $current->state['engine']['deadline_ms']) {
                return;
            }
            $state = $current->state ?? [];
            try {
                $instance = $this->development->owner($current);
                $origin = $instance->project->repositoryUrl();
                $admitted = $current->input['deployment'];
                $repository = GitHubRepository::fromOrigin($origin);
                if (! $this->eligible($current->input) || $repository === null || $admitted['branch'] !== $instance->project->default_branch
                    || $this->steps->capture($instance->project) !== $admitted['steps']) {
                    throw $this->changed();
                }
                $credential = app(InstanceGitHubReadTokens::class)->hostDeploymentLine($origin);
                $material = ['url' => 'https://github.com/'.$repository->owner.'/'.$repository->name.'.git'];
                if ($credential !== '') {
                    $material['credential'] = $this->bus->putContent((int) $current->node_id, $credential);
                }
                $state['engine']['receipt_plan']['intent'] = ['host_deploy' => $material];
            } catch (ResourceOperationException $exception) {
                $now = now()->getTimestampMs();
                $state['engine']['started_ms'] = $now;
                $state['engine']['finished_ms'] = $now;
                $state['engine']['start_pending'] = false;
                $state['engine']['receipt_outcome'] = ['status' => 'failed', 'error_code' => $exception->errorCode];
            }
            $current->forceFill(['state' => $state])->save();
        });
    }

    public function pump(int $operation): void
    {
        $work = $this->claim($operation);
        if ($work === null) {
            return;
        }
        [$op, $binding, $submit] = $work;
        $input = ValidatedData::object($op->state['engine']['receipt_plan']['steps'][self::Step]['input']);
        $identity = ['operation_id' => (string) $op->id, 'node_id' => (string) $op->node_id,
            'kind' => $op->kind, 'repository_commit' => ValidatedData::string($input['repository_commit'])];

        try {
            if ($submit) {
                $this->submit($op, $binding, $identity, $input);

                return;
            }
            $id = $binding['run_id'] ?? $this->commands->findClaimedStep(self::Workflow, $binding['key'], $identity);
            if ($id === null) {
                if (now()->getTimestampMs() >= $op->state['engine']['deadline_ms'] + 120_000) {
                    $this->save($op, $binding, ['exit_code' => 125]);
                }

                return;
            }
            $this->save($op, $binding, ['run_id' => $id]);
            $exit = $this->commands->claimedStepExit($id, $identity, self::Step, 'run-script');
            if ($exit !== null) {
                $this->save($op, $binding, [...$exit, 'run_id' => $id]);
            }
        } catch (ResourceOperationException) {
            // A claimed start may already have run. The next delivery searches by its exact inputs and tag.
        }
    }

    /** @return array{Operation, array{key:string, step_id:int, run_id?:string}, bool}|null */
    private function claim(int $operation): ?array
    {
        return DB::transaction(function () use ($operation): ?array {
            $op = Operation::query()->lockForUpdate()->findOrFail($operation);
            if ($op->status->terminal() || ! RustReceiptPlan::owns($op) || $op->current_step !== self::Step) {
                return null;
            }
            $step = OperationEngineStep::query()->where('operation_id', $op->id)->where('name', self::Step)
                ->where('status', 'sent')->where('node_id', $op->node_id)->where('action', 'instance.deploy.project_script')->first();
            if ($step === null) {
                return null;
            }
            $state = $op->state ?? [];
            $held = $state['engine']['project_script'] ?? null;
            if ($held !== null) {
                return isset($held['exit_code']) || $held['step_id'] !== $step->id ? null : [$op, $held, false];
            }
            $landing = ['key' => 'operation:'.$op->id.':project-script', 'step_id' => $step->id];
            if ($op->cancel_requested_at !== null || now()->getTimestampMs() >= $state['engine']['deadline_ms']) {
                $state['engine']['project_script'] = [...$landing, 'exit_code' => 125];
                $op->forceFill(['state' => $state])->save();

                return null;
            }
            $state['engine']['project_script'] = $landing;
            $op->forceFill(['state' => $state])->save();

            return [$op, $landing, true];
        });
    }

    /** @param array{key:string, step_id:int, run_id?:string} $binding
     * @param  array<string,string>  $identity
     * @param  array<string,mixed>  $input
     */
    private function submit(Operation $op, array $binding, array $identity, array $input): void
    {
        try {
            $instance = $this->development->owner($op);
            $deploy = ValidatedData::object($op->input['deployment']);
            $account = ValidatedData::object($input['account']);
            $ssh = app(SwampSshExecutionInput::class)->forNode($instance->node);
            if ($account['name'] !== $deploy['node_user'] || $deploy['home'] !== $input['worktree']
                || $ssh !== ($op->input['development_runtime']['ssh_execution'] ?? null)
                || $deploy['steps'][0]['timeout_seconds'] !== $input['timeout_seconds']) {
                throw $this->changed();
            }
        } catch (ResourceOperationException) {
            $this->save($op, $binding, ['exit_code' => 125]);

            return;
        }
        try {
            $run = app(SwampDispatch::class)->shared(function () use ($op, $binding, $identity, $input, $instance, $deploy, $ssh): ?string {
                $scripts = $this->steps->copies($op, $instance->project, $deploy['steps']);
                $latest = $op->fresh();
                if ($latest === null || $latest->status->terminal() || $latest->cancel_requested_at !== null
                    || now()->getTimestampMs() >= $latest->state['engine']['deadline_ms']) {
                    return null;
                }

                return $this->swamp->submitClaimedStep(self::Workflow, [...$identity,
                    'worktree' => $input['worktree'], 'account' => $input['account'], 'branch' => $input['branch'],
                    'timeout_seconds' => $input['timeout_seconds'], 'ssh_execution' => $ssh, 'script' => $scripts['step_0'],
                ], $binding['key']);
            });
        } catch (ResourceOperationException) {
            // The request may have been accepted before the local confirmation was lost.
            return;
        }
        $this->save($op, $binding, $run === null ? ['exit_code' => 125] : ['run_id' => $run]);
    }

    /** @param array{key:string, step_id:int, run_id?:string} $binding
     * @param  array{run_id?:string, exit_code?:int}  $result
     */
    private function save(Operation $operation, array $binding, array $result): void
    {
        if (isset($result['exit_code'])) {
            $this->steps->forget($operation, 0);
        }
        DB::transaction(function () use ($operation, $binding, $result): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $state = $current->state ?? [];
            $held = $state['engine']['project_script'] ?? null;
            if ($current->status->terminal() || ! is_array($held) || $held['step_id'] !== $binding['step_id']
                || $held['key'] !== $binding['key'] || isset($held['exit_code'])
                || (isset($held['run_id'], $result['run_id']) && $held['run_id'] !== $result['run_id'])) {
                return;
            }
            $state['engine']['project_script'] = [...$held, ...$result];
            $current->forceFill(['state' => $state])->save();
        });
    }

    private function changed(): ResourceOperationException
    {
        return new ResourceOperationException('operation.execution_forbidden', 'The development deployment no longer matches its admitted owner.', 403);
    }
}

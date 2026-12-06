<?php

declare(strict_types=1);

namespace App\Actions\Processes;

use App\Data\Processes\AddProcessData;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessSpecification;
use App\Domain\Processes\ProcessTarget;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Processes\ProcessTargetType;
use App\Infrastructure\Processes\SshProcessUserResolver;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class CreateProcessAction
{
    private ProcessSpecification $specifications;

    public function __construct(
        private ProcessTargetResolver $targets,
        private ProcessRuntimeManager $runtime,
        ?ProcessSpecification $specifications = null,
    ) {
        $this->specifications = $specifications ?? new ProcessSpecification;
    }

    /**
     * @return array{process: Process, created: bool, attributes: array{runtime: ProcessRuntime, working_directory: ?string, runtime_config: array<string, mixed>, restart_policy: string, keep_alive: bool, restart_on_deploy: bool}}
     */
    private function reserveAdmission(#[SensitiveParameter] AddProcessData $data): array
    {
        $target = match ($data->targetType) {
            ProcessTargetType::Instance => $this->targets->forAdmission(
                Instance::query()
                    ->with('node')
                    ->lockForUpdate()
                    ->findOrFail($data->targetId),
            ),
            ProcessTargetType::Node => $this->targets->forNodeAdmission(
                Node::query()
                    ->lockForUpdate()
                    ->findOrFail($data->targetId),
            ),
        };
        if ($data->user !== null) {
            $target = new ProcessTarget(
                node: $target->node,
                user: $data->user,
                checkoutPath: app(SshProcessUserResolver::class)->home($target->node, $data->user),
            );
        }
        $records = app(RecordProcessIntentAction::class);
        $admission = $records->prepare($data, $target);
        $this->runtime->assertCanStart($admission['process']);

        return $records->persist($admission);
    }

    public function admit(#[SensitiveParameter] AddProcessData $data, ?Node $caller = null, ?string $requestId = null): Operation
    {
        $this->specifications->assertOptions($data);
        $this->targets->resolve($data->targetType, $data->targetId);

        return DB::transaction(function () use ($data, $caller, $requestId): Operation {
            $admission = $this->reserveAdmission($data);
            $process = $admission['process'];
            $process->fill($admission['attributes'])->save();

            return app(ProcessOperationAdmission::class)->execute($process, 'create', $admission['created'], caller: $caller, requestId: $requestId);
        });
    }
}

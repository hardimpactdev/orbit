<?php

declare(strict_types=1);

namespace App\Jobs\Instances;

use App\Actions\Instances\StartInstanceDeployAction;
use App\Domain\Gateway\GatewayQueue;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceAgentInstructions;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\PhpSymbolIndexRefresh;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Queue\ShouldBeUnique;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Foundation\Queue\Queueable;
use Illuminate\Support\Arr;

/**
 * A change to a Project's agent instructions reaches its container default, whose seed every new copy inherits
 * (docs/reference/development-containers.md#agent-instructions). The Documents change dispatches it; it compares the agent folder
 * that the Project's instructions render with the one the default's last seed placed, and deploys the default again at its seed's
 * commit when they differ. That deployment places the folder and retakes the seed. A busy default is tried again later.
 */
final class RefreshDefaultAgentInstructions implements ShouldBeUnique, ShouldQueue
{
    use Queueable;

    /** The deployment's `triggered_by`. */
    public const string Trigger = 'agent-instructions';

    /** A default that is busy with another lifecycle run waits for it: at most an hour, in steps of two minutes. */
    public int $tries = 30;

    public int $uniqueFor = 120;

    public function __construct(public readonly int $projectId)
    {
        $this->onConnection(GatewayQueue::Connection)->onQueue(GatewayQueue::Operations->value);
        $this->afterCommit();
    }

    public function uniqueId(): string
    {
        return (string) $this->projectId;
    }

    public function handle(InstanceContainer $containers, StartInstanceDeployAction $deploy): void
    {
        $project = Project::query()->find($this->projectId);
        $default = $project === null ? null : Instance::query()->where('project_id', $project->id)->where('name', DefaultInstanceName::Name)->first();
        $commit = $default?->runtime()->value('seed_commit');
        if ($project === null || ! $default instanceof Instance || ! is_string($commit)) {
            return;
        }
        // Instructions that cannot be read leave the default's folder as it is (InstanceContainer::seedAgentFolder).
        $folder = $containers->seedAgentFolder($project);
        if ($folder === [] || $folder[0] === self::seeded($default)) {
            return;
        }
        try {
            $deploy->pinned($default, self::Trigger, null, $commit);
        } catch (ResourceOperationException $refused) {
            if ($refused->status !== 409) {
                throw $refused;
            }
            $this->release(120);
        }
    }

    /**
     * The agent folder item that the default's newest finished seed run placed: a deployment, or a PHP index run, that succeeded.
     *
     * @return array<mixed>|null
     */
    public static function seeded(Instance $default): ?array
    {
        $run = Operation::query()->where('target_type', 'instance')->where('target_id', $default->id)
            ->whereIn('kind', [OperationKinds::InstanceDeploy, PhpSymbolIndexRefresh::Kind])->where('status', OperationStatus::Succeeded->value)
            ->orderByDesc('id')->first();
        $items = $run === null ? null : Arr::get($run->input, $run->kind === PhpSymbolIndexRefresh::Kind ? 'container.seed_files' : 'deployment.container.seed_files');
        foreach (is_array($items) ? $items : [] as $item) {
            if (is_array($item) && is_array($item['folder'] ?? null) && ($item['folder']['path'] ?? null) === InstanceAgentInstructions::Folder) {
                return $item;
            }
        }

        return null;
    }
}

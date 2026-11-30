<?php

declare(strict_types=1);

namespace App\Jobs\Instances;

use App\Domain\Gateway\GatewayQueue;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceAgentInstructions;
use App\Domain\Instances\PhpSymbolIndexRefresh;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Project;
use App\Support\ValidatedData;
use DateTimeInterface;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Foundation\Queue\Queueable;
use Throwable;

/**
 * Brings a Project's container default's seed to its current agent instructions, which every new copy inherits
 * (docs/reference/development-containers.md#agent-instructions). A Documents change, a Documents removal, the extension's switch, a
 * first seed and the scheduler's sweep dispatch it. It converges: it compares the folder and links that the instructions render with
 * the digest that the default's current seed snapshot holds (`seed_agent_digest`, recorded by the run that took it), and is done only
 * when they are equal. Otherwise it starts the seed refresh (PhpSymbolIndexRefresh with `seedRefresh`: no fetch, checkout, clean or
 * deploy step, at the seed's commit) and checks again after it. A busy default, a failed refresh and a read that failed for a while
 * are tried again later; instructions that break a limit keep the last good seed. Every dispatch runs: none is dropped as a duplicate,
 * so an edit after a run's read always gets its own pass.
 */
final class RefreshDefaultAgentInstructions implements ShouldQueue
{
    use Queueable;

    /** How long a pass waits before it checks again: for a busy default, a running refresh or a failed read. */
    public const int RecheckSeconds = 60;

    public function __construct(public readonly int $projectId)
    {
        $this->onConnection(GatewayQueue::Connection)->onQueue(GatewayQueue::Operations->value);
        $this->afterCommit();
    }

    public function retryUntil(): DateTimeInterface
    {
        return now()->addHours(6);
    }

    /** @return list<int> */
    public function backoff(): array
    {
        return [self::RecheckSeconds, 2 * self::RecheckSeconds, 5 * self::RecheckSeconds];
    }

    public function handle(InstanceAgentInstructions $instructions, PhpSymbolIndexRefresh $refresh): void
    {
        $project = Project::query()->find($this->projectId);
        $default = $project === null ? null : Instance::query()->where('project_id', $project->id)->where('name', DefaultInstanceName::Name)->first();
        $runtime = $default?->runtime()->first();
        if ($project === null || ! $default instanceof Instance || $runtime === null) {
            return;
        }
        try {
            $wanted = self::digest(self::items($instructions->intent($project, $instructions->read($project))));
        } catch (ResourceOperationException $refused) {
            // Instructions over a limit, or not text: the last good seed stays until the Documents are fixed, which dispatches again.
            if (in_array($refused->errorCode, ['projects.agent_instructions_too_large', 'projects.agent_instructions_invalid'], true)) {
                return;
            }
            $this->release(self::RecheckSeconds);

            return;
        } catch (Throwable) {
            // The store did not answer: the edit stays committed and reaches the seed once it does.
            $this->release(self::RecheckSeconds);

            return;
        }
        if ($runtime->seed_commit !== null && $runtime->seed_agent_digest === $wanted) {
            return;
        }
        // A default without a seed yet, or one busy with another lifecycle run: check again after it settles.
        if ($runtime->seed_commit === null || Operation::query()->where('target_type', 'instance')->where('target_id', $default->id)
            ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            $this->release(self::RecheckSeconds);

            return;
        }
        try {
            $refresh->start($default, self::Trigger, null, seedRefresh: true);
        } catch (ResourceOperationException $refused) {
            if ($refused->status !== 409) {
                throw $refused;
            }
        }
        // Done only when the seed holds the render: check again after the refresh settles, failed or not.
        $this->release(self::RecheckSeconds);
    }

    /**
     * One pass for every Project with a container default: an extension switch can add or withdraw an instruction source, and the
     * scheduler's sweep finds seeds taken before or without the folder.
     */
    public static function dispatchAll(): void
    {
        foreach (Instance::query()->where('name', DefaultInstanceName::Name)->whereHas('runtime')->pluck('project_id') as $projectId) {
            self::dispatch(ValidatedData::integer($projectId));
        }
    }

    /** The refresh's `triggered_by`. */
    public const string Trigger = 'agent-instructions';

    /**
     * The digest of the agent folder and its four links in a seed's files (InstanceContainer::seedFiles), or null when they hold no
     * folder. The seed placement writes exactly these items before the snapshot, so the run that took the snapshot records it.
     *
     * @param  mixed  $seedFiles
     */
    public static function digest($seedFiles): ?string
    {
        $folder = null;
        $links = [];
        $paths = array_column(InstanceAgentInstructions::links(), 'target', 'path');
        foreach (is_array($seedFiles) ? $seedFiles : [] as $item) {
            if (! is_array($item)) {
                continue;
            }
            if (is_array($item['folder'] ?? null) && ($item['folder']['path'] ?? null) === InstanceAgentInstructions::Folder) {
                $folder = ['path' => $item['folder']['path'], 'files' => $item['folder']['files'] ?? []];
            }
            $path = is_array($item['link'] ?? null) ? ($item['link']['path'] ?? null) : null;
            if (is_string($path) && isset($paths[$path])) {
                $links[$path] = $item['link']['target'] ?? null;
            }
        }
        if ($folder === null) {
            return null;
        }
        ksort($links, SORT_STRING);

        return hash('sha256', json_encode(['folder' => $folder, 'links' => $links], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
    }

    /**
     * The seed items of a rendered folder (InstanceAgentInstructions::intent) with the four links, as InstanceContainer::seedFiles
     * places them.
     *
     * @param  array{folder: string, files: list<array{path: string, content: string}>}  $intent
     * @return list<array<string, mixed>>
     */
    public static function items(array $intent): array
    {
        return [['folder' => ['path' => $intent['folder'], 'files' => $intent['files']]],
            ...array_map(static fn (array $link): array => ['link' => $link], InstanceAgentInstructions::links())];
    }
}

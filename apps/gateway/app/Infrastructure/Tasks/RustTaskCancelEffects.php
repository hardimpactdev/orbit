<?php

declare(strict_types=1);

namespace App\Infrastructure\Tasks;

use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskInsightObserver;
use App\Domain\Tasks\TaskWorkspaceWaiting;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustTaskCancelEffects
{
    public function __construct(private TaskExecutionLock $execution) {}

    public function relay(): void
    {
        foreach (DB::table('rust_task_cancel_effects')->orderBy('operation_id')->limit(16)->get() as $batch) {
            try {
                $this->execution->synchronized((int) $batch->group_id,
                    fn () => $this->claim((int) $batch->group_id, (int) $batch->operation_id), wait: false);
            } catch (TaskWorkspaceWaiting) {
                // A live request or another relay holds custody of the batch.
            } catch (Throwable $exception) {
                // One batch that fails stays for the next tick; it must not stop the other batches or the engine tick.
                report($exception);
            }
        }
    }

    /**
     * Takes custody of one committed cancel batch: its Task effects run once. Its two Operation notices stay in the durable relay,
     * which skips notices a batch still holds; the claim releases them, and the engine subscriber's own relay sends them on its next
     * tick, deleting each only after both the machine bus and the serving Reverb took it.
     */
    public function claim(int $group, int $operation): void
    {
        $claimed = DB::transaction(static function () use ($group, $operation): bool {
            return DB::table('rust_task_cancel_effects')->where('operation_id', $operation)->where('group_id', $group)->delete() !== 0;
        });
        if (! $claimed) {
            return;
        }

        app(TaskInsightObserver::class)->record($group);
        $tasks = app(TaskBroadcasts::class);
        $tasks->groupChanged($group);
        $tasks->flush();
    }
}

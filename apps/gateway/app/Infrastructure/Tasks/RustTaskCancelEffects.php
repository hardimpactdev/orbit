<?php

declare(strict_types=1);

namespace App\Infrastructure\Tasks;

use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskInsightObserver;
use App\Domain\Tasks\TaskWorkspaceWaiting;
use App\Infrastructure\Engine\RustFirewallNotices;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustTaskCancelEffects
{
    public function __construct(private TaskExecutionLock $execution, private RecordEventBroadcaster $broadcaster) {}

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
     * which the claim releases (the relay skips notices a batch still holds) and runs at once: it deletes each notice only after the
     * serving Reverb took it, so a failed broadcast is sent again instead of lost.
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
        $this->broadcaster->afterCommit(static function (): void {
            app(RustFirewallNotices::class)->relay();
        });
        $tasks = app(TaskBroadcasts::class);
        $tasks->groupChanged($group);
        $tasks->flush();
    }
}

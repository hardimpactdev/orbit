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
            }
        }
    }

    public function claim(int $group, int $operation): void
    {
        $notices = DB::transaction(static function () use ($group, $operation): array {
            $batch = DB::table('rust_task_cancel_effects')->where('operation_id', $operation)->where('group_id', $group)->first();
            if ($batch === null) {
                return [];
            }
            $ids = [(int) $batch->created_notice_id, (int) $batch->updated_notice_id];
            $notices = DB::table('rust_firewall_notices')->whereIn('id', $ids)->orderBy('id')->get()->all();
            DB::table('rust_firewall_notices')->whereIn('id', $ids)->delete();
            DB::table('rust_task_cancel_effects')->where('operation_id', $operation)->delete();

            return $notices;
        });
        if ($notices === []) {
            return;
        }

        app(TaskInsightObserver::class)->record($group);
        $this->broadcaster->afterCommit(function () use ($notices): void {
            foreach ($notices as $notice) {
                app(RustFirewallNotices::class)->deliver((string) $notice->type, (string) $notice->notice, (string) $notice->created_at, (bool) $notice->fleet);
            }
        });
        $tasks = app(TaskBroadcasts::class);
        $tasks->groupChanged($group);
        $tasks->flush();
    }
}

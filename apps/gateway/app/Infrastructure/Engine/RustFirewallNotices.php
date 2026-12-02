<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationBroadcaster;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskInsightObserver;
use App\Domain\Tasks\TaskWorkspaceWaiting;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use stdClass;

final readonly class RustFirewallNotices
{
    public function __construct(private RecordEventBroadcaster $broadcaster) {}

    /** Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. */
    public function relay(): void
    {
        foreach (DB::table('rust_firewall_notices as notice')->whereNotExists(static fn ($effects) => $effects
            ->selectRaw('1')->from('rust_task_cancel_effects')->whereColumn('created_notice_id', 'notice.id')
            ->orWhereColumn('updated_notice_id', 'notice.id'))->orderBy('id')->limit(16)->get() as $row) {
            // Match stock best-effort delivery. Claim each snapshot before network I/O so a restart never replays it.
            if (DB::table('rust_firewall_notices')->where('id', $row->id)->delete() !== 0) {
                $this->send($row);
            }
        }
        foreach (DB::table('rust_task_cancel_effects')->orderBy('operation_id')->limit(16)->get() as $effect) {
            $groupId = ValidatedData::integer($effect->group_id);
            try {
                app(TaskExecutionLock::class)->synchronized($groupId,
                    fn () => $this->taskCancel(ValidatedData::integer($effect->operation_id), $groupId, live: false), wait: false);
            } catch (TaskWorkspaceWaiting) {
                // The live HTTP admission or another task writer still owns this group.
            }
        }
    }

    /** Both the live request and the idle consumer hold the task execution lock here. */
    public function taskCancel(int $operationId, int $groupId, bool $live): void
    {
        $pending = DB::table('rust_task_cancel_effects')->where('operation_id', $operationId)->where('group_id', $groupId);
        $effect = $pending->first();
        if ($effect === null) {
            return;
        }

        $snapshots = DB::transaction(static function () use ($pending, $effect) {
            $ids = [ValidatedData::integer($effect->created_notice_id), ValidatedData::integer($effect->updated_notice_id)];
            if ($pending->delete() === 0) {
                return collect();
            }
            $rows = DB::table('rust_firewall_notices')->whereIn('id', $ids);
            $snapshots = $rows->orderBy('id')->get();
            $rows->delete();

            return $snapshots;
        });
        if ($snapshots->isEmpty()) {
            return;
        }

        app(TaskInsightObserver::class)->recordGroup($groupId);
        foreach ($snapshots as $snapshot) {
            $this->broadcaster->afterCommit(fn () => $this->send($snapshot));
        }
        $board = app(TaskBroadcasts::class);
        $board->groupChanged($groupId);
        if (! $live) {
            $board->flush();
        }
    }

    private function send(stdClass $row): void
    {
        $type = RecordEventType::from((string) $row->type);
        $notice = ValidatedData::object(json_decode((string) $row->notice, true, flags: JSON_THROW_ON_ERROR));
        $id = ValidatedData::integer($notice['id']);
        $at = Carbon::parse((string) $row->created_at, 'UTC');
        $context = ['type' => $type->value, 'id' => $id];
        if ($type === RecordEventType::OperationUpdated) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at), $context);
        }
        if ($row->fleet) {
            $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, 'orbit', $at), $context);
        }
    }
}

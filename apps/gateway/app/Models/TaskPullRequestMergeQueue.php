<?php

declare(strict_types=1);

namespace App\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\BelongsTo;
use Illuminate\Support\Carbon;

/**
 * Durable record of an admitted merge-queue enqueue for a pull request.
 * Survives lost enqueue responses and Gateway restarts so reconciliation can
 * distinguish still queued, removed unmerged, moved head and confirmed merge.
 *
 * @property int $id
 * @property int $operation_id
 * @property int $project_id
 * @property int|null $task_id
 * @property string $repository
 * @property int $pr_number
 * @property string $head_sha
 * @property string $base_ref
 * @property string $status
 * @property string|null $queue_entry_id
 * @property string|null $merge_sha
 * @property Carbon|null $reconciled_at
 * @property Carbon|null $created_at
 * @property Carbon|null $updated_at
 * @property-read Operation $operation
 * @property-read Project $project
 * @property-read Task|null $task
 */
final class TaskPullRequestMergeQueue extends Model
{
    public const string Pending = 'pending';

    public const string Merged = 'merged';

    public const string Removed = 'removed';

    public const string HeadMoved = 'head_moved';

    public const string Closed = 'closed';

    public const string Cancelled = 'cancelled';

    /** @var list<string> */
    #[\Override]
    protected $fillable = [
        'operation_id',
        'project_id',
        'task_id',
        'repository',
        'pr_number',
        'head_sha',
        'base_ref',
        'status',
        'queue_entry_id',
        'merge_sha',
        'reconciled_at',
    ];

    /** @return BelongsTo<Operation, $this> */
    public function operation(): BelongsTo
    {
        return $this->belongsTo(Operation::class);
    }

    /** @return BelongsTo<Project, $this> */
    public function project(): BelongsTo
    {
        return $this->belongsTo(Project::class);
    }

    /** @return BelongsTo<Task, $this> */
    public function task(): BelongsTo
    {
        return $this->belongsTo(Task::class);
    }

    /** @return array<string, string> */
    #[\Override]
    protected function casts(): array
    {
        return [
            'pr_number' => 'integer',
            'reconciled_at' => 'datetime',
        ];
    }
}

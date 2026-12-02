<?php

declare(strict_types=1);

namespace App\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\BelongsTo;

/**
 * @property int $id
 * @property string $idempotency_key
 * @property int|null $task_id
 * @property int|null $node_id
 * @property int|null $request_node_id
 * @property int|null $request_project_id
 * @property string $status
 * @property string|null $reason
 * @property-read Task|null $task
 * @property-read Node|null $node
 */
final class TaskDriveClaim extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $fillable = [
        'idempotency_key',
        'task_id',
        'node_id',
        'request_node_id',
        'request_project_id',
        'status',
        'reason',
    ];

    /** @return BelongsTo<Task, $this> */
    public function task(): BelongsTo
    {
        return $this->belongsTo(Task::class, 'task_id')->withoutGlobalScopes();
    }

    /** @return BelongsTo<Node, $this> */
    public function node(): BelongsTo
    {
        return $this->belongsTo(Node::class, 'node_id');
    }
}

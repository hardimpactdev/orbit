<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Actions\Operations\CancelOperationAction;
use App\Domain\Operations\DirectOperation;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Console\Command;

/** Local credential-worker subprocess. The caller has already checked the public request. */
final class CancelPhpTaskOperationCommand extends Command
{
    protected $signature = 'operations:cancel-php-task-owner {operation} {group} {--subtask=}';

    protected $description = 'Ask the PHP owner to stop an existing Operation on a Task group.';

    public function handle(CancelOperationAction $cancel): int
    {
        $id = filter_var($this->argument('operation'), FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        $group = filter_var($this->argument('group'), FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        $subtaskOption = $this->option('subtask');
        $subtask = $subtaskOption === null ? null : filter_var($subtaskOption, FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);
        if ($id === false || $group === false || $subtask === false) {
            return self::INVALID;
        }

        $operation = Operation::query()->whereKey($id)->exceptCancelWait()
            ->where('target_type', 'task_group')->where('target_id', $group)->publiclyVisible()
            ->when($subtask !== null, static fn ($query) => $query->where('input->subtask', $subtask))->first();
        if ($operation === null || app(DirectOperation::class)->definition($operation) === null
            || ($subtask !== null && ! Task::query()->whereKey($subtask)->where('parent_id', $group)->exists())) {
            $this->line(json_encode(['status' => 404, 'error' => [
                'code' => 'operation.not_found', 'message' => 'The Operation was not found.', 'details' => [],
            ]], JSON_THROW_ON_ERROR));

            return self::SUCCESS;
        }

        try {
            $operation = $cancel->execute($operation, targetEnding: $subtask === null, phpOwnerOnly: true);
        } catch (ResourceOperationException $error) {
            $this->line(json_encode(['status' => $error->status, 'error' => [
                'code' => $error->errorCode, 'message' => $error->getMessage(), 'details' => $error->details,
            ]], JSON_THROW_ON_ERROR));

            return self::SUCCESS;
        }
        $this->line(json_encode(['status' => 200, 'terminal' => $operation->status->terminal()], JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }
}

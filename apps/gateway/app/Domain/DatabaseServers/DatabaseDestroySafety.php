<?php

declare(strict_types=1);

namespace App\Domain\DatabaseServers;

use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Operation;
use Illuminate\Support\Arr;

final readonly class DatabaseDestroySafety
{
    private const array SYSTEM_DATABASES = ['mysql', 'sys', 'performance_schema', 'information_schema', 'postgres'];

    /** @param list<string> $names
     * @param  list<string>  $prefixes
     */
    public function assertNames(array $names, array $prefixes = []): void
    {
        foreach ($names as $name) {
            $name = strtolower($name);
            if (in_array($name, self::SYSTEM_DATABASES, true) || str_starts_with($name, 'template')) {
                $this->refuseSystemDatabase();
            }
        }
        foreach ($prefixes as $prefix) {
            $prefix = strtolower($prefix);
            foreach ([...self::SYSTEM_DATABASES, 'template'] as $system) {
                if (str_starts_with($system, $prefix) || str_starts_with($prefix, 'template')) {
                    $this->refuseSystemDatabase();
                }
            }
        }
    }

    public function assertAcceptsCreates(DatabaseServer $server): void
    {
        $this->assertNoRustMutation($server->id);
        $operations = Operation::query()->whereIn('kind', ['database.destroy', 'instance.destroy'])
            ->whereNotIn('status', OperationStatus::terminalValues())->get();
        foreach ($operations as $operation) {
            $direct = $operation->target_type === 'database_server' && $operation->target_id === $server->id;
            $servers = $operation->kind === 'instance.destroy' ? Arr::get($operation->input, 'direct_destroy.database.servers', []) : [];
            $owned = is_array($servers) && array_any($servers, static fn (mixed $entry): bool => is_array($entry) && ($entry['server_id'] ?? null) === $server->id);
            if ($direct || $owned) {
                throw new ResourceOperationException('database.server_in_use', 'Database removal is unfinished on this server.', 409);
            }
        }
    }

    public function assertNoRustMutation(int $server): void
    {
        if (Operation::query()->whereIn('kind', ['database.create', 'database.destroy', 'database.import'])
            ->where('lock_key', OperationStore::lockKey('database_server', $server))
            ->where('state->engine->owner', 'rust')
            ->where(static fn ($query) => $query->whereIn('status', OperationStatus::openValues())
                ->orWhere('state->engine->hold_resource', true))->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
        }
    }

    public function assertAcceptsRemoval(DatabaseServer $server): void
    {
        $this->assertNoRustMutation($server->id);
        if (Operation::query()->whereIn('kind', ['database.create', 'database_user.create'])
            ->where('target_type', 'database_server')->where('target_id', $server->id)
            ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            throw new ResourceOperationException('database.server_in_use', 'Database creation is unfinished on this server.', 409);
        }
    }

    public function assertOwnsConnection(DatabaseConnection $connection): void
    {
        $lastOwnershipResult = Operation::query()->where('kind', 'database.create')
            ->where('target_type', 'database_server')->where('target_id', $connection->database_server_id)
            ->where('input->connection_id', $connection->id)
            ->where(static fn ($query) => $query->where('status', OperationStatus::Succeeded->value)
                ->orWhere(static fn ($failed) => $failed->where('status', OperationStatus::Failed->value)
                    ->where('error_code', 'database.name_conflict')))
            ->latest('id')->first(['status']);
        if ($lastOwnershipResult?->status === OperationStatus::Failed) {
            throw new ResourceOperationException('database.ownership_unproven', 'The Database connection has no exclusive recorded owner.', 409);
        }
    }

    private function refuseSystemDatabase(): never
    {
        throw new ResourceOperationException('database.system_database', 'System databases and prefixes cannot be removed.', 422);
    }
}

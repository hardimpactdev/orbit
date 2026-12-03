<?php

declare(strict_types=1);

namespace App\Domain\DatabaseConnections;

use App\Domain\Processes\ProcessRuntime;
use App\Domain\Shared\LifecycleStatus;
use App\Models\DatabaseConnection;
use Illuminate\Routing\Route;

final class RustDatabaseScope
{
    /** @return array<never, never>|null */
    public static function input(Route $route): ?array
    {
        if (! $route->named('database:destroy')) {
            return null;
        }
        $connection = $route->parameter('database_connection');
        if (is_string($connection)) {
            $connection = DatabaseConnection::query()->where('slug', $connection)->first();
        }
        $server = $connection instanceof DatabaseConnection ? $connection->server : null;
        if (! $connection instanceof DatabaseConnection || $connection->driver !== DatabaseDriver::Pgsql
            || $connection->owner_instance_id !== null || $server?->driver !== DatabaseDriver::Pgsql
            || $server->status !== LifecycleStatus::Active || $server->process?->runtime !== ProcessRuntime::Docker
            || $connection->test_database !== null || $connection->test_processes !== null
            || $connection->targets()->exists()) {
            return null;
        }

        return [];
    }
}

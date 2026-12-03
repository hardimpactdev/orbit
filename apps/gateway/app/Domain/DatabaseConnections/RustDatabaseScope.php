<?php

declare(strict_types=1);

namespace App\Domain\DatabaseConnections;

use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Shared\LifecycleStatus;
use App\Http\Requests\DatabaseConnections\ImportDatabaseConnectionRequest;
use App\Http\Requests\DatabaseConnections\QueryDatabaseConnectionRequest;
use App\Http\Requests\DatabaseConnections\UpdateDatabaseConnectionRequest;
use App\Models\DatabaseConnection;
use App\Models\Node;
use Illuminate\Routing\Route;

final class RustDatabaseScope
{
    /**
     * Null leaves admission with PHP. A selected request may supply normalized listener input.
     *
     * @return array<string, string|bool>|null
     */
    public static function input(Route $route): ?array
    {
        $connection = $route->parameter('database_connection');
        if (is_string($connection)) {
            $connection = DatabaseConnection::query()->where('slug', $connection)->first();
        }
        if (! $connection instanceof DatabaseConnection || ! self::managed($connection, $route)) {
            return null;
        }

        return match ($route->getName()) {
            'database:tables', 'database:destroy' => [],
            'database:update' => self::index($connection),
            'database:query' => self::assignment(),
            'database:import' => self::dump(),
            default => null,
        };
    }

    private static function managed(DatabaseConnection $connection, Route $route): bool
    {
        $driver = $route->named('database:update') ? DatabaseDriver::Redis : DatabaseDriver::Pgsql;
        $server = $connection->server;
        $process = $server?->process;
        if ($connection->driver !== $driver || $connection->owner_instance_id !== null
            || $server === null || $server->driver !== $driver || $server->status !== LifecycleStatus::Active
            || $process === null || $process->runtime !== ProcessRuntime::Docker) {
            return false;
        }

        if ($route->named('database:import', 'database:destroy')) {
            return $connection->test_database === null && $connection->test_processes === null
                && ! $connection->targets()->exists();
        }

        $image = $process->runtime_config['image'] ?? null;

        return $server->node->status === LifecycleStatus::Active
            && $process->owner_type === Node::class && $process->owner_id === $server->node_id
            && $process->status === LifecycleStatus::Active && $process->desired_state === DesiredProcessState::Running
            && preg_match('/\A[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\z/D', $process->name) === 1
            && is_string($image) && $image !== ''
            && $connection->database !== null && $connection->database !== ''
            && ($driver !== DatabaseDriver::Pgsql || ($connection->username !== null && $connection->username !== ''
                && $connection->getRawOriginal('password') !== null));
    }

    /** @return array{database:string}|null */
    private static function index(DatabaseConnection $connection): ?array
    {
        $data = app(UpdateDatabaseConnectionRequest::class)->validated();
        $index = $data['database'] ?? null;

        return array_keys($data) === ['database'] && is_string($index)
            && preg_match('/\A[0-9]{1,3}\z/D', $index) === 1 && (int) $index !== (int) $connection->database
            ? ['database' => $index] : null;
    }

    /** @return array{sql:string,write:true}|null */
    private static function assignment(): ?array
    {
        $request = app(QueryDatabaseConnectionRequest::class);
        $sql = trim($request->sql());
        // Match the narrow update shape admitted by the Rust listener. The executor verifies its catalog and effects.
        $identifier = '([a-z_][a-z0-9_]{0,62})';
        $pattern = '/\Aupdate[ \t\r\n]+'.$identifier.'\.'.$identifier
            .'[ \t\r\n]+set[ \t\r\n]+'.$identifier.'[ \t\r\n]*=[ \t\r\n]*([+-]?[0-9]+)'
            .'[ \t\r\n]+where[ \t\r\n]+'.$identifier.'[ \t\r\n]*=[ \t\r\n]*([+-]?[0-9]+)[ \t\r\n]*;?\z/iD';
        if (! $request->write() || preg_match($pattern, $sql, $parts) !== 1 || strcasecmp($parts[3], $parts[5]) === 0) {
            return null;
        }

        foreach ([$parts[4], $parts[6]] as $value) {
            $digits = ltrim($value, '+-0');
            $limit = str_starts_with($value, '-') ? '9223372036854775808' : '9223372036854775807';
            if (strlen($digits) > strlen($limit) || (strlen($digits) === strlen($limit) && strcmp($digits, $limit) > 0)) {
                return null;
            }
        }

        return ['sql' => $sql, 'write' => true];
    }

    /** @return array{file:string}|null */
    private static function dump(): ?array
    {
        $file = app(ImportDatabaseConnectionRequest::class)->dumpFile();

        return str_ends_with($file, '.sql') ? ['file' => $file] : null;
    }
}

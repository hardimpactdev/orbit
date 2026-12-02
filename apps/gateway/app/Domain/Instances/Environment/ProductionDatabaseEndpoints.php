<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Domain\DatabaseConnections\DatabaseConnectionEnvProjection;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseConnections\DockerPublishedPort;
use App\Domain\Processes\DesiredProcessState;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\DatabaseConnectionTarget;
use App\Models\Instance;
use App\Models\Node;

/** Each attached SQL login or managed Valkey user reaches its recorded private listener through this guest's loopback only. */
final class ProductionDatabaseEndpoints
{
    /** With `$release`, the members (`target:connection`) that a release served with, only those Valkey attachments
     * route; each other one drops its keys, which `omitted` names so every rendered file drops them too.
     *
     * @param  array<string,string>  $values
     * @param  list<string>|null  $release
     * @return array{values:array<string,string>,sql:list<array<string,int|string|null>>,omitted:list<string>}
     */
    public function project(int $instanceId, array $values, ?array $release = null): array
    {
        $instance = Instance::query()->with('node')->findOrFail($instanceId);
        $targets = DatabaseConnectionTarget::query()->where('instance_id', $instanceId)
            ->with('databaseConnection.server.node', 'databaseConnection.server.process')->orderBy('id')->get();
        $rows = $prefixes = $listeners = $redis = $omitted = [];
        foreach ($targets as $target) {
            $connection = $target->databaseConnection;
            if ($connection->driver === DatabaseDriver::Sqlite) {
                continue;
            }
            if (! in_array($connection->driver, [DatabaseDriver::Mysql, DatabaseDriver::Pgsql, DatabaseDriver::Redis], true)) {
                $this->unavailable();
            }
            $isRedis = $connection->driver === DatabaseDriver::Redis;
            if ($isRedis && $release !== null && ! in_array(self::member($target), $release, true)) {
                foreach (app(DatabaseConnectionEnvProjection::class)->managedKeys($target->prefix) as $key) {
                    unset($values[$key]);
                    $omitted[] = $key;
                }

                continue;
            }
            $server = $connection->server;
            $port = $connection->port;
            if ($server === null || $server->driver !== $connection->driver || $server->status !== LifecycleStatus::Active
                || $server->node->status !== LifecycleStatus::Active || $port === null || $server->port !== $port
                || $server->process?->runtime !== ProcessRuntime::Docker || $server->process->owner_type !== Node::class
                || $server->process->owner_id !== $server->node_id
                || $isRedis && ($server->process->status !== LifecycleStatus::Active || $server->process->desired_state !== DesiredProcessState::Running)) {
                $this->unavailable();
            }
            try {
                $projected = app(DatabaseConnectionEnvProjection::class)->project($connection, $target->prefix, $target->network, $instance->node)['values'];
            } catch (ResourceOperationException $failure) {
                $isRedis ? $this->unavailable() : throw $failure; // A Valkey LAN attachment whose Node lost its private address.
            }
            $address = $target->network === 'lan' ? $server->node->lan_ip : $server->node->wireguard_ip;
            $native = $connection->driver->defaultPort();
            $ports = $server->process->runtime_config['ports'] ?? [];
            if (! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
                || ! preg_match('/^(?:10[.]|192[.]168[.]|172[.](?:1[6-9]|2[0-9]|3[01])[.])/', $address)
                || ! is_array($ports) || ! array_any($ports, static function (mixed $spec) use ($address, $port, $native): bool {
                    $published = is_string($spec) && ! str_ends_with($spec, '/udp') ? DockerPublishedPort::parse($spec) : null;

                    return $published !== null && $published->bindAddress === $address && $published->publishedPort === $port && $published->containerPort === $native;
                })) {
                $this->unavailable();
            }
            $prefix = $target->prefix;
            $host = $projected[$prefix.'_HOST'];
            if ($host !== $address && ! ($server->node_id === $instance->node_id && in_array($host, ['localhost', '127.0.0.1'], true))) {
                $this->unavailable();
            }
            $listen = self::listener($target->id);
            foreach ($projected as $key => $value) {
                if ($key === $prefix.'_HOST' && ($values[$key] ?? null) === $listen) {
                    continue; // An env:import from this release may already contain its own listener.
                }
                if (($values[$key] ?? null) !== $value) {
                    $this->unavailable();
                }
            }
            if (isset($prefixes[$prefix]) || ! $this->login($connection->driver, $connection->database, $connection->username, $connection->password)) {
                $this->unavailable();
            }
            if (isset($listeners[$listen.':'.$port])) {
                $this->unavailable();
            }
            $listeners[$listen.':'.$port] = $prefixes[$prefix] = true;
            $values[$prefix.'_HOST'] = $listen;
            $values[$prefix.'_PORT'] = (string) $port;
            if ($isRedis) {
                $redis[$prefix] = true;
            }
            $rows[] = ['target_id' => $target->id, 'connection_id' => $connection->id, 'prefix' => $prefix, 'driver' => $connection->driver->value,
                'host' => $address, 'port' => $port, 'listen' => $listen, 'database' => $connection->database,
                'username' => $connection->username, 'password' => $connection->password];
        }

        // A URL or Unix socket can override even a correctly attached host and its credentials.
        foreach ($values as $key => $value) {
            if ($value === '') {
                continue;
            }
            if (in_array($key, ['DATABASE_URL', 'DB_URL', 'DB_SOCKET'], true)
                || preg_match('/^(.+)_(?:URL|SOCKET)$/D', $key, $m) && isset($prefixes[$m[1]])
                || preg_match('/^(.+)_CONNECTION$/D', $key, $m) && in_array($value, ['pgsql', 'mysql', 'mariadb', 'sqlsrv'], true) && ! isset($prefixes[$m[1]])
                || str_starts_with($key, 'DB_') && ! isset($prefixes['DB']) && ($values['DB_CONNECTION'] ?? null) !== 'sqlite'
                    && ! array_any(array_keys($redis), static fn (string $prefix): bool => str_starts_with($key, $prefix.'_'))) {
                $this->unavailable();
            }
        }

        return ['values' => $values, 'sql' => $rows, 'omitted' => $omitted];
    }

    /** Refuses, before a value is mapped, a URL or socket for an attached Valkey prefix that would bypass its listener.
     *
     * @param  array<array-key,mixed>  $environment
     */
    public function refuseValkeyOverrides(int $instanceId, array $environment): void
    {
        foreach ($this->valkeyTargets($instanceId) as $target) {
            foreach (['URL', 'SOCKET'] as $suffix) {
                $value = $environment[$target->prefix.'_'.$suffix] ?? '';
                if (is_string($value) && $value !== '') {
                    $this->unavailable();
                }
            }
        }
    }

    /** A Process environment overrides `.env`, so it must keep the selected container's routes:
     * - no non-empty URL or socket for any attached Valkey prefix, served or not;
     * - for a Valkey attachment the container does not serve (`$members` names those it does; null serves every one), none of its
     *   managed keys: a Process control refuses its host or port, and every placement drops the rest, as the rollback's `.env` does;
     * - for a served one, a host and port, even an empty one, only as its listener;
     * - and no value naming an Orbit listener address that the container does not route, such as one of a detached attachment.
     *
     * @param  array<array-key,mixed>  $environment
     * @param  list<string>|null  $members
     * @return array<array-key,mixed>
     */
    public function valkeyProcessEnvironment(int $instanceId, array $environment, ?array $members, bool $omitUnserved = false): array
    {
        $routed = [];
        foreach (DatabaseConnectionTarget::query()->where('instance_id', $instanceId)->with('databaseConnection')->orderBy('id')->get() as $target) {
            $driver = $target->databaseConnection->driver;
            if ($driver === DatabaseDriver::Mysql || $driver === DatabaseDriver::Pgsql) {
                $routed[self::listener($target->id)] = true;
            }
            if ($driver !== DatabaseDriver::Redis) {
                continue;
            }
            foreach (['URL', 'SOCKET'] as $suffix) {
                $value = $environment[$target->prefix.'_'.$suffix] ?? '';
                if (! is_string($value) || $value !== '') {
                    $this->unavailable();
                }
            }
            $listen = self::listener($target->id);
            $route = ['HOST' => $listen, 'PORT' => (string) $target->databaseConnection->port];
            if ($members !== null && ! in_array(self::member($target), $members, true)) {
                foreach ([...DatabaseConnectionEnvProjection::Suffixes, 'URL', 'SOCKET'] as $suffix) {
                    $key = $target->prefix.'_'.$suffix;
                    if (isset($route[$suffix]) && array_key_exists($key, $environment) && ! $omitUnserved) {
                        $this->unavailable();
                    }
                    unset($environment[$key]);
                }

                continue;
            }
            $routed[$listen] = true;
            foreach ($route as $suffix => $only) {
                $key = $target->prefix.'_'.$suffix;
                if (array_key_exists($key, $environment) && $environment[$key] !== $only) {
                    $this->unavailable();
                }
            }
        }
        foreach ($environment as $value) {
            preg_match_all('/(?<![0-9.])127[.]([0-9]{1,3})[.][0-9]{1,3}[.][0-9]{1,3}(?![0-9])/', is_scalar($value) ? (string) $value : '', $found, PREG_SET_ORDER);
            foreach ($found as [$address, $second]) {
                if ((int) $second >= 64 && ! isset($routed[$address])) {
                    $this->unavailable(); // Only an Orbit listener lives in 127.64.0.0 and above; this one is not routed here.
                }
            }
        }

        return $environment;
    }

    /** @return iterable<DatabaseConnectionTarget> */
    private function valkeyTargets(int $instanceId): iterable
    {
        return DatabaseConnectionTarget::query()->where('instance_id', $instanceId)->with('databaseConnection')->orderBy('id')->get()
            ->filter(static fn (DatabaseConnectionTarget $target): bool => $target->databaseConnection->driver === DatabaseDriver::Redis);
    }

    /** The guest loopback address of one attachment, derived from its ID alone. */
    public static function listener(int $targetId): string
    {
        return (string) long2ip(0x7F000000 | ((0x400000 + $targetId) & 0xFFFFFF));
    }

    /** The release membership of one routed attachment: a replaced connection under the same target is another member. */
    public static function member(DatabaseConnectionTarget $target): string
    {
        return $target->id.':'.$target->database_connection_id;
    }

    /** Credentials are already bound by the rendered environment digest. Keep the route digest independent of them.
     * @param  list<array<string,int|string|null>>  $rows
     */
    public static function routeDigest(array $rows): string
    {
        $routes = array_map(static fn (array $row): array => array_intersect_key($row, array_flip([
            'target_id', 'host', 'port', 'listen', 'driver', 'prefix',
        ])), $rows);

        return hash('sha256', json_encode($routes, JSON_THROW_ON_ERROR));
    }

    /** SQL needs a named database and a full login; a Valkey user may omit its index (decimal, as the registry stores it) and credentials. */
    private function login(DatabaseDriver $driver, ?string $database, ?string $username, ?string $password): bool
    {
        if ($driver === DatabaseDriver::Redis) {
            return ($database === null || preg_match('/\A[0-9]{0,3}\z/D', $database) === 1)
                && $username !== '' && $password !== '';
        }

        return is_string($database) && preg_match('/\A[a-zA-Z0-9_$.-]{1,128}\z/D', $database) === 1
            && is_string($username) && $username !== '' && is_string($password) && $password !== '';
    }

    private function unavailable(): never
    {
        throw new ResourceOperationException('deployment.database_endpoint_unconfirmed', 'The production Instance needs an attached SQL login or managed Valkey user with a verified private server endpoint.', 409);
    }
}

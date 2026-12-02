<?php

declare(strict_types=1);

use Illuminate\Contracts\Events\Dispatcher;
use Illuminate\Database\Connection;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Database\SQLiteConnection;
use App\Actions\WebSocket\ChangeWebSocketRegistryAction;
use App\Actions\WebSocket\StartRustWebSocketOperationAction;

if (($_SERVER['REQUEST_METHOD'] ?? null) !== 'POST'
    || ! preg_match('#\A/api/v1/websocket-apps/[a-z0-9-]+/rotate\z#D', $_SERVER['REQUEST_URI'] ?? '')) {
    return;
}

require_once dirname($_SERVER['SCRIPT_FILENAME'], 2).'/vendor/autoload.php';

$requestId = $_SERVER['HTTP_X_ORBIT_REQUEST_ID'] ?? '';
if (! preg_match('/\A[0-9a-f-]{36}\z/D', $requestId)) {
    return;
}

Connection::resolverFor('sqlite', static function ($pdo, $database, $prefix, $config) use ($requestId): SQLiteConnection {
    return new class($pdo, $database, $prefix, $config, $requestId) extends SQLiteConnection
    {
        public function __construct($pdo, $database, $prefix, $config, private readonly string $requestId)
        {
            parent::__construct($pdo, $database, $prefix, $config);
        }

        public function setEventDispatcher(Dispatcher $events)
        {
            $events->listen(QueryExecuted::class, function (QueryExecuted $query): void {
                $sql = strtolower(ltrim($query->sql));
                $app = str_contains($sql, 'websocket_apps');
                $targets = str_contains($sql, 'websocket_app_targets');
                $admitting = false;
                if ($app || $targets) {
                    $admitting = array_any(debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS), static fn (array $frame): bool =>
                        in_array($frame['class'] ?? null, [ChangeWebSocketRegistryAction::class, StartRustWebSocketOperationAction::class], true));
                }
                $category = match (true) {
                    str_starts_with($sql, 'select') && $admitting && $app && $targets => 'app+target',
                    str_starts_with($sql, 'select') && $admitting && $app => 'app',
                    str_starts_with($sql, 'select') && $admitting && $targets => 'target',
                    str_starts_with($sql, 'select') && ($app || $targets) => 'non-admission-app-read',
                    str_starts_with($sql, 'select') && (str_contains($sql, 'sqlite_master') || str_contains($sql, 'sqlite_schema')) => 'schema-readiness',
                    str_starts_with($sql, 'pragma foreign_keys') => 'foreign-key-readiness',
                    str_starts_with($sql, 'select') && str_contains($sql, 'websocket_registry_operations') => 'registry-receipt-read',
                    str_starts_with($sql, 'select') && str_contains($sql, 'idempotency') => 'generic-replay-read',
                    str_starts_with($sql, 'select') && str_contains($sql, 'websocket_registry') => 'revision-read',
                    str_starts_with($sql, 'update') && $app => 'replacement-write',
                    str_starts_with($sql, 'update') && str_contains($sql, 'websocket_registry') && str_contains($sql, '+ 1') => 'revision-write',
                    str_starts_with($sql, 'update') && str_contains($sql, 'websocket_registry') => 'registry-writer',
                    str_starts_with($sql, 'insert') && str_contains($sql, 'websocket_registry_operations') => 'registry-receipt-write',
                    str_starts_with($sql, 'insert') && str_contains($sql, '"operations"') => 'operation-write',
                    default => null,
                };
                if ($category !== null) {
                    file_put_contents(getenv('ORBIT_HOME').'/php-rotate-sql', $this->requestId.' '.$category."\n", FILE_APPEND | LOCK_EX);
                }
            });

            return parent::setEventDispatcher($events);
        }
    };
});

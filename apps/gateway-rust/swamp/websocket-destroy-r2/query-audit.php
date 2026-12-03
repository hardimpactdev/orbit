<?php

declare(strict_types=1);

use Illuminate\Database\Connection;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Database\SQLiteConnection;
use Illuminate\Contracts\Events\Dispatcher;

if (($_SERVER['REQUEST_METHOD'] ?? null) !== 'DELETE' || ! str_starts_with($_SERVER['REQUEST_URI'] ?? '', '/api/v1/websocket-apps/')) {
    return;
}

require_once dirname($_SERVER['SCRIPT_FILENAME'], 2).'/vendor/autoload.php';

$requestId = $_SERVER['HTTP_X_ORBIT_REQUEST_ID'] ?? '';
if (! preg_match('/\A[0-9a-f-]{36}\z/D', $requestId)) {
    return;
}

// Laravel sets its own dispatcher on the connection. Add a scoped listener to that dispatcher.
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
                if (str_starts_with(strtolower($query->sql), 'select') && str_contains($query->sql, 'websocket_app_targets')) {
                    file_put_contents(getenv('ORBIT_HOME').'/php-attachment-selects', $this->requestId."\n", FILE_APPEND | LOCK_EX);
                }
            });

            return parent::setEventDispatcher($events);
        }
    };
});

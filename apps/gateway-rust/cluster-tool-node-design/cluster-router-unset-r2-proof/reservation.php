<?php

declare(strict_types=1);

use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Infrastructure\Clusters\NativeClusterRouterOperationLock;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

function check(bool $condition, string $reason): void
{
    if (! $condition) {
        throw new RuntimeException($reason);
    }
}

$gateway = getenv('UNSET_GATEWAY');
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

/** @var NativeClusterRouterOperationLock $lock */
$lock = app(ClusterRouterOperationLock::class);
$database = getenv('DB_DATABASE');
$stat = stat($database);
$socketPath = getenv('ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET');
$stream = $lock->run(1, static function () use ($lock, $socketPath, $stat) {
    $stream = stream_socket_client('unix://'.$socketPath);
    check(is_resource($stream), 'connect');
    stream_set_timeout($stream, 15);
    $socket = socket_import_stream($stream);
    check(socket_sendmsg($socket, [
        'iov' => ['L'],
        'control' => [['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$lock->share(1)]]],
    ], MSG_NOSIGNAL) === 1, 'descriptor transfer');
    $frame = json_encode([
        'cluster_id' => 1, 'assignment_id' => 4, 'request_id' => 'f36336a8-2e96-41da-be23-7ad0114b59f6',
        'key' => 'reservation-no-write', 'fingerprint' => str_repeat('0', 64),
        'store' => ['device' => (string) $stat['dev'], 'inode' => (string) $stat['ino']],
    ], JSON_THROW_ON_ERROR)."\n";
    check(fwrite($stream, $frame) === strlen($frame), 'prepare');
    check(json_decode((string) fgets($stream), true) === ['outcome' => 'ready'], 'writer reserved');

    return $stream;
});

$contender = fopen(getenv('ORBIT_HOME').'/locks/cluster-router/cluster-1.lock', 'r+');
check(! flock($contender, LOCK_EX | LOCK_NB), 'PHP close released the receiver flock');
$pdo = DB::connection()->getPdo();
$pdo->exec('PRAGMA query_only=ON');
$pdo->exec('BEGIN DEFERRED');
check((int) $pdo->query("SELECT count(*) FROM node_roles WHERE id=4 AND role='router'")->fetchColumn() === 1, 'stock row visible in WAL snapshot');
$pdo->exec('ROLLBACK');
$pdo->exec('PRAGMA query_only=OFF');

$other = new PDO('sqlite:'.$database);
$other->exec('PRAGMA busy_timeout=0');
try {
    $other->exec('BEGIN IMMEDIATE');
    throw new RuntimeException('Competing SQLite writer was admitted');
} catch (PDOException $error) {
    check(($error->errorInfo[1] ?? null) === 5, 'competing writer was rejected for a different reason');
}
if ($argv[1] === 'disconnect') {
    // Drop the transport without sending an apply or abort.
    fclose($stream);
} else {
    check(json_decode((string) fgets($stream), true) === ['outcome' => 'writer_unavailable'], 'apply deadline');
    fclose($stream);
}
$deadline = microtime(true) + 2;
while (! flock($contender, LOCK_EX | LOCK_NB) && microtime(true) < $deadline) {
    usleep(1000);
}
check(flock($contender, LOCK_EX | LOCK_NB), 'lock did not release after rollback');
$other->exec('BEGIN IMMEDIATE');
check((int) $other->query("SELECT count(*) FROM operations WHERE kind='cluster.router_unset'")->fetchColumn() === 0, 'abandoned reservation wrote an operation');
check((int) $other->query('SELECT count(*) FROM node_roles WHERE id=4')->fetchColumn() === 1, 'abandoned reservation deleted the role');
$other->exec('ROLLBACK');
fclose($contender);
echo json_encode(['case' => $argv[1], 'ready' => true, 'php_wal_snapshot' => true, 'competing_sqlite_writer_blocked' => true,
    'php_close_only_retained_flock' => true, 'settled_rollback' => true], JSON_THROW_ON_ERROR)."\n";

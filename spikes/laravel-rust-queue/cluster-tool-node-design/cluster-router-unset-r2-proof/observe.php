<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel as HttpKernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Http\Request;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('UNSET_GATEWAY').'/vendor/autoload.php';

final class RouterUnsetProbe extends ServiceProvider
{
    /** @param array<string,mixed> $fields */
    private static function observe(string $stream, array $fields): void
    {
        $fields['request_id'] = request()->headers->get('X-Orbit-Request-Id');
        file_put_contents(getenv('UNSET_EVIDENCE')."/{$stream}.jsonl", json_encode($fields, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
    }

    public function boot(): void
    {
        $events = $this->app->make('events');
        $events->listen(RecordBroadcast::class, static fn (RecordBroadcast $notice) => self::observe('notices',
            ['channel' => $notice->channel, 'notice' => $notice->broadcastWith()]));
        $events->listen(RequestSending::class, static fn () => self::observe('outbound', ['transport' => 'http']));
        $events->listen(JobQueueing::class, static fn () => self::observe('outbound', ['transport' => 'queue']));
        $events->listen(QueryExecuted::class, static function (QueryExecuted $query): void {
            if (preg_match('/^\s*(insert|delete|update)\b/i', $query->sql) === 1) {
                self::observe('php-writes', ['sql' => $query->sql]);
            }
        });
    }
}

if (realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getenv('UNSET_GATEWAY').'/bootstrap/app.php';

if ($argv[1] === 'request') {
    $app->register(RouterUnsetProbe::class);
    $kernel = $app->make(HttpKernel::class);
    $request = Request::create('/api/v1/clusters/1/router', 'DELETE', [], [], [], [
        'REMOTE_ADDR' => '10.247.45.2',
        'HTTP_ACCEPT' => 'application/json',
        'CONTENT_TYPE' => 'application/json',
        'HTTP_IDEMPOTENCY_KEY' => 'ordinary-router-unset-r2',
        'HTTP_X_ORBIT_REQUEST_ID' => $argv[2],
    ], $argv[3]);
    $response = $kernel->handle($request);
    $kernel->terminate($request, $response);
    echo json_encode(['status' => $response->getStatusCode(), 'body' => json_decode((string) $response->getContent(), true)], JSON_THROW_ON_ERROR)."\n";

    return;
}

$app->make(ConsoleKernel::class)->bootstrap();
$keys = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
DB::transaction(static function () use ($keys): void {
    DB::table('clusters')->insert([
        ['id' => 1, 'name' => 'dormant-router', 'state' => 'inactive', 'tld' => null],
        ['id' => 2, 'name' => 'neighbor-router', 'state' => 'inactive', 'tld' => null],
    ]);
    foreach (['gateway' => [1, null], 'router' => [2, 1], 'neighbor' => [3, 2]] as $name => [$id, $cluster]) {
        [$type, $key] = explode(' ', $keys[$name]['host_key'], 3);
        DB::table('nodes')->insert([
            'id' => $id, 'name' => $name, 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
            'cluster_id' => $cluster, 'wireguard_ip' => "10.247.45.{$id}", 'public_ssh_host' => "10.247.45.{$id}",
            'user' => 'orbit', 'wireguard_public_key' => $keys[$name]['wireguard'], 'ssh_host_fingerprint' => $keys[$name]['fingerprint'],
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
        ]);
    }
    foreach (['gateway', 'vpn', 'swamp'] as $name) {
        DB::table('node_roles')->insert(['node_id' => 1, 'role' => $name, 'status' => 'active']);
    }
    DB::table('node_roles')->insert([
        ['id' => 4, 'node_id' => 2, 'cluster_id' => 1, 'role' => 'router', 'status' => 'active'],
        ['id' => 5, 'node_id' => 3, 'cluster_id' => 2, 'role' => 'router', 'status' => 'active'],
    ]);
    Node::query()->findOrFail(2)->accessibleNodes()->attach(1);
});

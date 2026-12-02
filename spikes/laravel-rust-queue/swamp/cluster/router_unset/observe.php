<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Events\RequestSending;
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
        if (PHP_SAPI === 'cli-server' && getenv('UNSET_OWNER') === 'rust') {
            // Simulate losing the request process after the public response and before its notice relay.
            $this->app->terminating(static fn () => exit);
        }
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

$app->make(ConsoleKernel::class)->bootstrap();
if (($argv[1] ?? null) === 'bus') {
    $base = dirname(getenv('UNSET_EVIDENCE'), 2);
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    file_put_contents("$base/nats.seed", GatewayBus::seed());
    file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", GatewayBus::config()));

    return;
}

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

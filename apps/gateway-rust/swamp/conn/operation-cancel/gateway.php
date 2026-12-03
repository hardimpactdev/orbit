<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Extensions\ExtensionStore;
use App\Models\Activity;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(ConsoleKernel::class)->bootstrap();
set_exception_handler(static function (Throwable $error): never {
    fwrite(STDERR, $error->getMessage().PHP_EOL);
    exit(1);
});
$scenario = $argv[1];

if ($scenario === 'seed') {
    $nodes = [];
    foreach (['device', 'elsewhere', 'serving'] as $index => $name) {
        $ip = '127.0.0.'.($index + 2);
        $nodes[$name] = Node::withoutEvents(fn () => Node::query()->create(['name' => $name, 'platform' => 'linux', 'status' => 'active',
            'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit']));
    }
    $nodes['device']->accessibleNodes()->attach($nodes['elsewhere']->id);
    Operation::withoutEvents(fn () => Operation::query()->forceCreate(['kind' => 'conn.pairing_create', 'target_type' => 'conn_pairing',
        'target_id' => 7, 'node_id' => $nodes['serving']->id, 'input' => ['caller_node_id' => $nodes['device']->id],
        'status' => 'queued', 'sequence' => 1, 'attempts' => 0, 'lock_key' => 'pairing:7', 'created_at' => '2026-01-01 00:00:00']));
    exit;
}

app(ExtensionStore::class)->set('conn', $scenario !== 'disabled');
$operation = Operation::query()->sole();
$path = '/api/v1/operations/'.$operation->id.'/cancel';
$index = array_search($scenario, ['disabled', 'cancel', 'repeat'], true);
$requestId = 'c0d0a646-6bad-4ff9-95b3-32844b7d850'.$index;
$request = Request::create($path, 'POST', server: ['REMOTE_ADDR' => '127.0.0.2', 'HTTP_ACCEPT' => 'application/json',
    'CONTENT_TYPE' => 'application/json', 'HTTP_X_ORBIT_REQUEST_ID' => $requestId], content: '{}');
$events = [];
Event::listen(RecordBroadcast::class, function (RecordBroadcast $event) use (&$events): void {
    $events[] = [$event->broadcastAs(), $event->channel, array_values($event->data)];
});
$cursor = DB::table('rust_broadcast_outbox')->max('id') ?? 0;
$kernel = $app->make(Kernel::class);
$response = $kernel->handle($request);
$kernel->terminate($request, $response);
$status = $response->getStatusCode();
$body = json_decode($response->getContent(), false, flags: JSON_THROW_ON_ERROR);
$operation->refresh();
$disabled = $scenario === 'disabled';
if ($status !== ($disabled ? 409 : 200) || $response->headers->get('X-Orbit-Request-Id') !== $requestId
    || ($disabled ? ($body->error->code ?? null) !== 'extension.disabled' : ($body->data->status ?? null) !== 'cancelled')
    || $operation->sequence !== ($disabled ? 1 : 2) || ($operation->lock_key === null) === $disabled) {
    throw new RuntimeException("Unexpected $scenario response ($status) or Operation transition.");
}
if (! $disabled) {
    new DateTimeImmutable($body->data->finished_at);
    unset($body->data->finished_at);
}
$activity = Activity::query()->where('request_id', $requestId)->sole();
foreach (DB::table('rust_broadcast_outbox')->where('id', '>', $cursor)->orderBy('id')->get() as $row) {
    $events[] = [$row->event, $row->channel, json_decode($row->snapshot, true, flags: JSON_THROW_ON_ERROR)];
}
foreach ($events as &$event) {
    if (str_starts_with($event[0], 'activity.')) {
        // The two clocks and request durations differ between legs.
        $event[2] = array_slice($event[2], 0, 7);
    }
}
unset($event);
$expected = ['activity.created', ...($scenario === 'cancel' ? ['operation.updated', 'operation.updated'] : []), 'activity.updated'];
if (array_column($events, 0) !== $expected) {
    throw new RuntimeException('Unexpected record events: '.json_encode(array_column($events, 0)));
}
echo json_encode(['path' => $path, 'status' => $status, 'body' => $body, 'events' => $events,
    'activity' => $activity->only(['command', 'status', 'caller_node_id', 'target_node_id', 'error_code', 'subject_type', 'subject_id'])], JSON_THROW_ON_ERROR);

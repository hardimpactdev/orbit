<?php

declare(strict_types=1);

use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Models\Node;
use App\Models\WebSocketApp;
use App\Models\WebSocketRuntime;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$node = Node::findOrFail(1);
$node->roles()->create(['role' => 'websocket', 'status' => 'active']);
(new WebSocketDnsTarget)->markServing($node->id);
$issued = (new WebSocketAppIssuer)->issue(WebSocketApp::GatewayName);
WebSocketRuntime::create([
    'id' => (string) Str::uuid(), 'node_id' => $node->id, 'slot' => 'default',
    'registry_token' => Str::random(64), 'required' => true, 'boot_id' => (string) Str::uuid(),
    'epoch' => (new WebSocketRegistry)->version()['epoch'], 'applied_revision' => 1,
    'state' => 'serving', 'reported_at' => now(),
]);
file_put_contents($argv[1], "REVERB_APP_ID={$issued->app_id}\nREVERB_APP_KEY={$issued->key}\nREVERB_APP_SECRET={$issued->secret}\n");

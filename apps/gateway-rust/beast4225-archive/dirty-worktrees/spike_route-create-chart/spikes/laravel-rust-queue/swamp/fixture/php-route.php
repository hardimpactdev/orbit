<?php
// The PHP Gateway's own public route, run in-process against a fixture's database, for parity evidence. It changes no PHP
// code: it boots apps/gateway as it is, hands one HTTP request to its HTTP kernel (routes, middleware, request validation,
// controller, action, Engine::start), and then builds and signs the engine step's order exactly as
// Engine::sendFencedOrder does (the kind's EngineDefinition::input, EngineContent::upload, ExecutorOrderSigner::signStep).
// The one substitution is the bus: the order is printed for the fixture to publish (`fx publish`, subject
// orbit.node.N.orders, Nats-Msg-Id = nonce, as EngineBus::publishOrder), because the PHP client reaches the bus only at
// the Gateway Node's WireGuard address. It decides nothing.
//
//   GATEWAY_ROOT=<apps/gateway> DB_DATABASE=<sqlite copy> ... php php-route.php METHOD PATH PEER [BODY] [IDEMPOTENCY_KEY]
//
// Prints one JSON object: {"status", "body", "order": null | {"reference", "node", "action", "target", "nonce",
// "expires_ms", "input", "wire"}}.
[, $method, $path, $peer] = $argv;
$body = $argv[4] ?? '';
$key = $argv[5] ?? '';
$root = getenv('GATEWAY_ROOT') ?: exit("GATEWAY_ROOT is required\n");
require $root.'/vendor/autoload.php';
$app = require $root.'/bootstrap/app.php';
$kernel = $app->make(Illuminate\Contracts\Http\Kernel::class);
$server = ['REMOTE_ADDR' => $peer, 'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'];
if ($key !== '') {
    $server['HTTP_IDEMPOTENCY_KEY'] = $key;
}
$request = Illuminate\Http\Request::create($path, $method, [], [], [], $server, $body);
$response = $kernel->handle($request);
$decoded = json_decode((string) $response->getContent(), true);
$order = null;
$id = $decoded['data']['id'] ?? null;
if ($response->getStatusCode() === 202 && is_int($id)) {
    $operation = App\Models\Operation::query()->findOrFail($id);
    $definition = app(App\Domain\Engine\EngineKinds::class)->definition($operation->kind);
    $step = App\Models\OperationEngineStep::query()->where('operation_id', $id)->orderBy('id')->firstOrFail();
    $run = new App\Domain\Engine\EngineRun($operation->id, [$step->name => $step], 0, null);
    $input = $definition->input($operation, $step->name, $run);
    $input = App\Domain\Engine\EngineContent::upload(app(App\Domain\Engine\MachineBus::class), $step->node_id, $input);
    $signed = App\Domain\Executor\ExecutorOrderSigner::fromConfig()->signStep($operation, $step->node_id, $step->name, $step->action, $step->target, $input);
    $order = ['reference' => $signed->operation, 'node' => $step->node_id, 'action' => $step->action, 'target' => $step->target,
        'nonce' => $signed->nonce, 'expires_ms' => $signed->expiresMs, 'input' => $input, 'wire' => $signed->wire];
}
$kernel->terminate($request, $response);
echo json_encode(['status' => $response->getStatusCode(), 'body' => $decoded, 'order' => $order], JSON_UNESCAPED_SLASHES), "\n";

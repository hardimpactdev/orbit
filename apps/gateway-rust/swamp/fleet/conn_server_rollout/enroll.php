<?php

declare(strict_types=1);

use App\Actions\Tools\StartToolOperationAction;
use App\Domain\ConnServer\ConnServerRollout;
use App\Models\ConnServerNode;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $phase, $base, $nodeId, $root, $unit, $port] = $argv;
$node = Node::query()->findOrFail((int) $nodeId);
$version = trim(file_get_contents("$base/version"));
$pin = app(ConnServerRollout::class)->releasePin($version);
$server = ConnServerNode::query()->where('node_id', $node->id);
if ($phase === 'enroll') {
    if ($node->platform !== 'linux' || $node->architecture !== 'x86_64' || $server->exists()
        || hash_file('sha256', "$base/conn-server.tar.gz") !== $pin->linux->digest) {
        throw new RuntimeException('Unexpected fixture Node or release archive.');
    }
    ConnServerNode::query()->create(['node_id' => $node->id, 'platform' => 'linux', 'path' => "$root/current",
        'service' => $unit, 'port' => (int) $port, 'user' => $node->user, 'canary' => false, 'notify_before_restart' => false]);
    app(StartToolOperationAction::class)->execute('install', $node->id, 'conn-server', 'conn-server', null, version: $version);
}
$tool = $server->sole()->managedTool;
if ($tool === null || $tool->desired_version !== $version || $node->id !== $tool->node_id) {
    throw new RuntimeException('The fixture has no matching Tool membership.');
}
if ($phase === 'enroll') {
    if ($tool->installed_version !== null) {
        throw new RuntimeException('The fixture already records an observation.');
    }

    return;
}

$operation = Operation::query()->findOrFail((int) trim(file_get_contents("$base/operation")));
$owner = trim(file_get_contents("$base/owner"));
$actualOwner = $operation->state['engine']['owner'] ?? 'php';
if ($actualOwner !== $owner || $operation->kind !== ConnServerRollout::Kind
    || $operation->input['intent']['linux']['sha256'] !== $pin->linux->digest
    || array_column($operation->input['intent']['nodes'], 'node_id') !== [$node->id]
    || array_column($operation->input['intent']['nodes'], 'tool_id') !== [$tool->id]
    || $operation->result['version'] !== $version || $operation->result['dry_run'] !== true
    || $operation->result['error_code'] !== null || count($operation->result['nodes']) !== 1
    || $operation->result['nodes'][0]['node_id'] !== $node->id
    || $operation->result['nodes'][0]['outcome'] !== 'checked'
    || $operation->result['nodes'][0]['observed_version'] !== $version
    || $tool->installed_version !== $version) {
    throw new RuntimeException('The rollout result or Tool observation differs.');
}

$steps = OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()->keyBy('name');
if ($owner === 'rust') {
    foreach (['current', 'stage-before', 'stage', 'download', 'unit', 'archive', 'health', 'remove-archive', 'remove-stage', 'verify-absence'] as $name) {
        $step = $steps->get($node->id.'-'.$name);
        if ($step?->node_id !== $node->id || $step->status !== 'done'
            || (in_array($name, ['stage', 'download', 'remove-archive', 'remove-stage'], true) && $step->first_order_expires_ms === null)) {
            throw new RuntimeException('The expected Node receipt is absent.');
        }
    }
} elseif ($steps->isNotEmpty()) {
    throw new RuntimeException('Stock rollout unexpectedly dispatched executor steps.');
}

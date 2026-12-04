<?php

declare(strict_types=1);

use App\Actions\Analytics\RecordAnalyticsIntentAction;
use App\Actions\Analytics\StartRustAnalyticsDisableAction;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationPrivateBindings;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationVersions;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require dirname(__DIR__).'/vendor/autoload.php';

$app = require dirname(__DIR__).'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$db = DB::connection();
if ($db->getDriverName() !== 'sqlite' || realpath($db->getDatabaseName()) !== $request['database']) {
    echo '{"decision":"stock"}';
    exit;
}

// Rust holds the SQLite writer until the admission commits. The planner uses a second,
// read-only connection to the same file, so both site reads see the guarded state.
$db->statement('PRAGMA query_only = ON');

$kind = StartRustAnalyticsDisableAction::Kind;
$plan = static function () use ($request, $kind): array {
    if (($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
        return ['decision' => 'replay', 'id' => $existing->id];
    }

    $instance = Instance::query()->find($request['instance_id']);
    if ($instance === null || $instance->node_id !== $request['instance_node_id']) {
        throw new ResourceOperationException('analytics.tracking_changed', 'The admitted tracking ownership or placement changed.', 409);
    }
    $binding = app(SettingRepository::class)->get(new SettingScope(SettingScopeType::Gateway), 'analytics.site.'.$instance->id);
    $plan = $binding === null ? null : app(RecordAnalyticsIntentAction::class)->captureRecordOnlyDisable($instance, $binding);
    if ($plan === null) {
        return ['decision' => 'stock'];
    }

    $input = $plan['input'];
    $node = $plan['node_id'];
    $direct = app(DirectOperation::class);
    $direct->writer($kind);
    OperationKinds::executor($kind);
    $beside = app(NodeWorkAdmission::class)->check($kind, $node, $input);
    $version = OperationVersions::admit($kind);
    $definition = $direct->definition($kind, $version)
        ?? throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
    $fields = array_values(array_unique([...array_keys($definition['private_material'] ?? []), ...array_keys($definition['secret_outputs'] ?? [])]));
    app(DirectOperationPrivateBindings::class)->assertAdmission($input, $fields, $node);
    if ($version !== 1 || $direct->childVersions($kind, $version) !== []) {
        return ['decision' => 'stock'];
    }

    return ['decision' => 'admit', 'node_id' => $node, 'version' => $version, 'input' => $input,
        'result' => RecordAnalyticsIntentAction::detachResult($input),
        'state' => $beside === [] ? [] : ['admitted_beside' => $beside], 'at' => now()->toDateTimeString()];
};

try {
    $outcome = $request['key'] === null ? $plan() : app(OperationIdempotency::class)->under($kind, $request['key'], $request['fingerprint'], $plan);
} catch (ResourceOperationException $error) {
    $outcome = ['decision' => 'refuse', 'status' => $error->status, 'error' => [
        'code' => $error->errorCode, 'message' => $error->getMessage(), 'details' => $error->details,
    ]];
}

echo json_encode($outcome, JSON_THROW_ON_ERROR);

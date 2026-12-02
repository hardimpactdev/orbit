<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationStatus;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\Conn\Actions\AdmitConnCleanupAction;
use Orbit\Extensions\Conn\Actions\AdmitConnSessionHoldAction;
use Orbit\Extensions\Conn\Actions\IssueConnPairingAction;
use Orbit\Extensions\Conn\Actions\RevokeConnPairingsAction;
use Orbit\Extensions\Conn\Domain\RustConnOperations;
use Orbit\Extensions\Conn\Jobs\RunRustConnOperation;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

/** Fail without emitting a credential or provider response. */
function check(bool $passed, string $step): void
{
    if (! $passed) {
        throw new RuntimeException($step);
    }
}

try {
    Queue::fake();
    app(ExtensionStore::class)->set('conn', true);
    $node = Node::withoutEvents(static fn () => Node::query()->create([
        'name' => 'conn-fixture', 'wireguard_ip' => '127.0.0.2', 'public_ssh_host' => '127.0.0.2', 'status' => 'active',
        'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $project = Project::query()->create(['name' => 'Conn proof', 'slug' => 'conn-proof', 'repository_url' => 'https://example.test/fixture', 'default_branch' => 'main', 'root' => '.']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'conn-fixture',
        'checkout_path' => '/fixture/never-used', 'status' => InstanceState::Active]);
    $environment = ConnEnvironment::query()->create(['environment_id' => 'conn-fixture', 'label' => 'fixture', 'url' => $argv[1],
        'node_id' => $node->id, 'admin_session' => 'fixture-admin-token', 'admin_session_expires_at' => now()->addHour(), 'registered_at' => now()]);
    $environment->forceFill(['instance_id' => $instance->id])->save();
    $worker = app(RustConnOperations::class);
    $run = static function (Operation $operation) use ($worker): Operation {
        Queue::assertPushed(RunRustConnOperation::class, static fn (RunRustConnOperation $job): bool => $job->operationId === $operation->id);
        check(RustConnOperations::owns($operation) && ! isset($operation->state['swamp_start']), $operation->kind.' admission');
        $worker->run($operation->id);
        $operation->refresh();
        check($operation->status === OperationStatus::Succeeded, $operation->kind.' terminal '.($operation->error_code ?? ''));
        check(! array_key_exists('conn_admin_snapshot', $operation->state['engine']) && ! array_key_exists('conn_attempts', $operation->state['engine']), $operation->kind.' retirement');
        $worker->run($operation->id);
        echo $operation->kind."=succeeded\n";

        return $operation;
    };

    $issued = $run(app(IssueConnPairingAction::class)->admit($node, $environment));
    $pairing = ConnPairing::query()->findOrFail($issued->target_id);
    check($pairing->credential === 'fixture-link-credential' && ! isset($issued->result['private_result']), 'pairing credential custody');

    $held = $run(app(AdmitConnSessionHoldAction::class)->hold($node, $environment));
    check(ConnPairing::query()->findOrFail($held->target_id)->session === 'fixture-held-session'
        && ! isset($held->result['private_result']), 'held credential custody');

    $revoke = $run(app(RevokeConnPairingsAction::class)->execute($node, $environment, $node, $pairing->id));
    check($revoke->result['revoked_sessions'] === 1 && $pairing->refresh()->revoked_at !== null && $pairing->credential === null, 'pairing revocation');

    $environment->forceFill(['cleanup_version' => 1])->save();
    $cleanup = $run(app(AdmitConnCleanupAction::class)->execute($environment, $node));
    check($cleanup->result['revoked_sessions'] === 1 && $environment->refresh()->cleanup_completed_version === 1, 'cleanup revision');
    $counts = Http::withoutRedirecting()->withOptions(['proxy' => ''])->withToken('fixture-admin-token')->get($argv[1].'/counts')->json();
    check($counts === ['issue' => 2, 'redeem' => 1, 'session' => 2, 'link' => 1, 'inventory' => 2], 'provider call counts');
    echo "conn_gateway_component=passed\n";
} catch (Throwable $e) {
    $message = get_class($e) === RuntimeException::class ? $e->getMessage() : get_class($e);
    fwrite(STDERR, $message.' at '.basename($e->getFile()).':'.$e->getLine().' (status '.$e->getCode().")\n");
    exit(1);
}

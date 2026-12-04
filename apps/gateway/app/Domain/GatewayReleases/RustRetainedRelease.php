<?php

declare(strict_types=1);

namespace App\Domain\GatewayReleases;

use App\Domain\Engine\EngineRun;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class RustRetainedRelease
{
    private const string Kind = 'gateway.release';

    private const string Journal = '/var/lib/orbit/gateway-release-switch/';

    private const string Inventory = '/home/orbit/.orbit/gateway-containers.json';

    public function __construct(
        private RustReceiptPlan $worker,
        private GatewayReleaseLayout $layout,
        private SshExecutor $ssh,
        private SshKeyProvider $keys,
        private KnownHostsStore $knownHosts,
    ) {}

    /** @return array{live:string,inventory:string,node:int} */
    public function qualify(string $sha, string $previous, Node $host): array
    {
        $bytes = @file_get_contents($this->layout->containerInventoryPath(), length: 4097);
        $inventory = is_string($bytes) ? json_decode($bytes, true) : null;
        $live = is_array($inventory) ? ($inventory['live'] ?? null) : null;
        if (! is_string($bytes) || strlen($bytes) > 4096 || ! is_array($inventory) || ! is_string($live) || ! GatewayReleaseCommit::isSha($live)
            || GatewayReleaseCommit::id($live) !== $previous || ($inventory['old'] ?? null) !== $sha
            || ($inventory['pending'] ?? null) !== null || ($inventory['earlier'] ?? null) !== null
            || ! $this->worker->available(self::Kind, $host->id, ['file.read', 'incus.instance.read', 'git.blob.read', 'http.probe'],
                ['http.probe.body', 'http.probe.expect'], revision: 2)) {
            throw new GatewayReleaseException('prepare', 'gateway.release_prepare_failed', 'The retained refusal worker or its bound release generation is unavailable.', 503);
        }

        return ['live' => $live, 'inventory' => hash('sha256', $bytes), 'node' => $host->id];
    }

    public static function owns(Operation $operation): bool
    {
        return $operation->kind === self::Kind && RustReceiptPlan::owns($operation);
    }

    public function bind(Operation $operation): void
    {
        $intent = ValidatedData::object($operation->input['retained_refusal'] ?? null);
        $live = ValidatedData::string($intent['live'] ?? null);
        $sha = ValidatedData::string($operation->input['sha'] ?? null);
        $inventory = ValidatedData::string($intent['inventory'] ?? null);
        $lease = implode(' ', ['r2', $operation->id, $operation->target_id, $live, $sha, $inventory])."\n";
        $file = static fn (string $path, array $expect): array => ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => $expect];
        $container = static fn (string $name, array $expect): array => ['action' => 'incus.instance.read',
            'input' => ['project' => 'orbit-releases', 'name' => $name, 'timeout_seconds' => 3],
            'expect' => $expect, 'capture' => true];
        $blob = static fn (string $path, int $offset = 0): array => ['action' => 'git.blob.read',
            'input' => ['repository' => '/home/orbit/shared/orbit.git', 'commit' => $sha, 'path' => $path, 'offset' => $offset, 'max_bytes' => 4096, 'budget_ms' => 3000],
            'expect' => [], 'capture' => true];
        $http = static fn (string $path): array => ['action' => 'http.probe', 'input' => [
            'url' => 'https://gateway.orbit'.$path, 'budget_ms' => 3000, 'answer' => 'body',
            'ca' => '/etc/caddy/orbit-cert-current/root-ca.pem',
        ], 'expect' => [], 'capture' => true];
        $leaseRead = $file(self::Journal.'retained-refusal', ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $lease)]);
        $inventoryRead = $file(self::Inventory, ['state' => 'present', 'type' => 'file', 'sha256' => $inventory]);
        $steps = ['lease' => $leaseRead, 'inventory' => $inventoryRead];
        foreach (['operation', 'operation.next', 'rollback', 'rollback.next', 'prep-owed', 'reconcile', 'publication'] as $marker) {
            $steps['journal-'.$marker] = $file(self::Journal.$marker, ['state' => 'absent']);
        }
        $steps['old'] = $container('gateway-'.GatewayReleaseCommit::id($sha), ['state' => 'present', 'status' => 'Stopped']);
        $steps['live'] = $container('gateway-'.GatewayReleaseCommit::id($live), ['state' => 'present', 'status' => 'Running']);
        $steps['preparation'] = $container('prepare-gateway', []);
        $steps['controller'] = $blob('swamp/scripts/gateway-release-container.sh');
        for ($offset = 0; $offset < 16_384; $offset += 4096) {
            $steps['activation-workflow-'.$offset] = $blob('swamp/workflows/workflow-production-release-activate.yaml', $offset);
        }
        $steps['public-up'] = $http('/up');
        $steps['public-status'] = $http('/api/v1/gateway/status');
        $steps['inventory-final'] = $inventoryRead;
        $steps['lease-final'] = $leaseRead;
        $this->worker->bind($operation, $steps);
    }

    public function acquire(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            // Reserve SQLite's writer before contacting the host so concurrent deliveries
            // cannot recreate a lease after settlement has released it.
            DB::table('operations')->where('id', $operation->id)->update(['id' => $operation->id]);
            $current = Operation::query()->findOrFail($operation->id);
            $state = $current->state ?? [];
            if ($current->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($state['engine'] ?? []);
            if ($engine['retained_lease_acquired'] ?? false) {
                return;
            }
            $this->lease($current, 'retained-refusal-acquire');
            $state['engine'] = [...$engine, 'retained_lease_acquired' => true];
            $current->forceFill(['state' => $state])->save();
        });
    }

    public function settle(int $id): void
    {
        $operation = Operation::query()->findOrFail($id);
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = $engine['receipt_outcome'] ?? null;
        if (! is_array($outcome)) {
            return;
        }

        if (! $operation->status->terminal()) {
            $confirmed = ($outcome['retained_refusal'] ?? null) === true;
            $status = ValidatedData::string($outcome['status'] ?? null);
            $finished = $engine['finished_ms'] ?? null;
            $code = match (true) {
                $confirmed => 'gateway.release_recovery_incompatible',
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                $status === 'cancelled' => 'operation.cancelled',
                default => 'gateway.release_prepare_failed',
            };
            app(GatewayReleaseRunProjection::class)->apply($operation, [
                ...(new EngineRun($id, [], ValidatedData::integer($engine['started_ms'] ?? null),
                    $finished === null ? null : ValidatedData::integer($finished)))->times(),
                'status' => $status,
                'error_code' => $code,
                ...($confirmed ? ['failure' => [
                    'failed_step' => 'Build the release',
                    'stderr_recorded' => false,
                    'detail' => $code.': the retained revision lacks the required recovery protocol',
                ]] : []),
            ]);
        }
        $this->lease($operation, 'retained-refusal-release');
    }

    private function lease(Operation $operation, string $phase): void
    {
        $node = Node::query()->findOrFail($operation->node_id);
        $intent = ValidatedData::object($operation->input['retained_refusal'] ?? null);
        $result = $this->ssh->execute(new SshConnection(
            host: ValidatedData::string($node->wireguard_ip),
            user: $node->user,
            port: 22,
            identityFile: $this->keys->privateKeyPath(),
            knownHostsFile: $this->knownHosts->path(),
            connectTimeout: 3,
            shareConnection: false,
        ), new RemoteCommand([
            'sudo', '-n', '/usr/bin/timeout', '8', '/usr/local/libexec/orbit-gateway-release-phase',
            $phase, ValidatedData::string($operation->input['sha'] ?? null), (string) $operation->id, (string) $operation->target_id,
            ValidatedData::string($intent['live'] ?? null),
        ], maxOutputBytes: 4096, timeout: 12));
        if (! $result->succeeded()) {
            throw new RuntimeException('gateway.release_host_lease_unconfirmed');
        }
    }
}

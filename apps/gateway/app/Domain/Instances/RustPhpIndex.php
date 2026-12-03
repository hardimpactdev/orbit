<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Log;
use RuntimeException;

final readonly class RustPhpIndex
{
    public const string Plan = 'instance.php_index.r1';

    private const array Actions = ['file.ensure', 'file.read', 'file.stat', 'git.worktree.read', 'incus.instance.read',
        'incus.snapshot.ensure', 'incus.snapshot.rename', 'json.ensure', 'phpactor.index.ensure', 'systemd.unit.ensure'];

    private const array Features = ['file.ensure.guest_move', 'file.read.guest_entries', 'file.stat.guest_revision',
        'file.stat.guest_permissions', 'git.worktree.index_flags', 'git.worktree.excludes_file',
        'incus.snapshot.ensure_created_at', 'json.ensure_at', 'systemd.unit.ensure_activity_at'];

    public function __construct(private RustReceiptPlan $plans, private RustInstanceAdmission $admission) {}

    /** @param array<string, mixed> $container
     * @return array{runtime_id: int, seed_taken_at: int, container: array<string, mixed>, target: array<string, mixed>}|null
     */
    public function prepare(Instance $instance, InstanceRuntime $runtime, array $container): ?array
    {
        if ($runtime->incus_project !== 'orbit-instances' || $runtime->power_state !== InstanceRuntimePowerState::Running
            || $runtime->seed_commit === null || $runtime->seed_taken_at === null || ! is_array($container['php_index'] ?? null)
            || ! is_string($php = $container['php'] ?? null) || ($container['processes'] ?? null) !== []
            || ($container['mail_units'] ?? null) !== []) {
            Log::debug('php_index.rust_qualification', ['phase' => 'scope']);

            return null;
        }
        if (! $this->plans->available(PhpSymbolIndexRefresh::Kind, $instance->node_id, self::Actions, self::Features)) {
            Log::debug('php_index.rust_qualification', ['phase' => 'worker_or_capabilities']);

            return null;
        }
        try {
            $ca = app(LeafCertificateSigner::class)->rootCertificate();
        } catch (RuntimeException) {
            Log::debug('php_index.rust_qualification', ['phase' => 'root_certificate']);

            return null;
        }
        $cert = openssl_x509_parse($ca);
        if (! is_array($cert) || ! is_string($cert['hash'] ?? null)) {
            return null;
        }
        $at = ['instance' => ['project' => $runtime->incus_project, 'name' => $runtime->container_name]];
        $runtimePath = ValidatedData::string($container['php_index']['runtime'] ?? null);
        $environment = ValidatedData::stringList($container['environment'] ?? null);
        $search = collect($environment)->first(static fn (string $var): bool => str_starts_with($var, 'PATH='));
        if (! is_string($search)) {
            return null;
        }
        $units = array_map(static fn (mixed $unit): string => ValidatedData::string(ValidatedData::object($unit)['name'] ?? null),
            is_array($container['units'] ?? null) ? $container['units'] : []);
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(60)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
                ->acceptJson()->post('http://127.0.0.1/engine/instance-php-index/qualify', [
                    'id' => $instance->id, 'node' => $instance->node_id, 'runtime_id' => $runtime->id, 'seed_commit' => $runtime->seed_commit,
                    'container' => $container, 'ca' => $ca, 'ca_subject_hash' => $cert['hash'],
                ]);
        } catch (ConnectionException) {
            Log::debug('php_index.rust_qualification', ['phase' => 'private_connection']);

            return null;
        }
        $prepared = $reply->ok() ? $reply->json() : null;
        if (! is_array($prepared) || ! is_array($prepared['manifest'] ?? null) || ! is_string($prepared['manifest_sha256'] ?? null)) {
            $phase = $reply->json('phase');
            $known = ['input', 'target', 'manifest', 'effects', 'node_store', 'node_root_ca', 'seed_files', 'instruction_folder', 'instruction_links', 'guest_trust', 'guest_nss', 'seed_units', 'snapshots', 'budget'];
            Log::debug('php_index.rust_qualification', ['phase' => in_array($phase, $known, true) ? $phase : 'private_response', 'status' => $reply->status()]);

            return null;
        }

        return [
            'runtime_id' => $runtime->id, 'seed_taken_at' => $runtime->seed_taken_at->getTimestampMs(),
            'container' => $container, 'target' => [
                'at' => $at, 'units' => $units, 'seed_commit' => $runtime->seed_commit,
                'git_read' => ['at' => [...$at, 'user' => 'agent'], 'worktree' => $container['workspace'],
                    'counts_only' => true, 'index_flags' => true, 'excludes_file' => '/home/agent/.config/git/ignore'],
                'build' => ['at' => $at, 'user' => 'agent', 'uid' => InstanceHostIntent::AgentUid, 'gid' => InstanceHostIntent::AgentUid, 'home' => '/home/agent',
                    'checkout' => $container['php_index']['root'], 'php' => $php, 'phpactor' => $runtimePath.'/bin/phpactor',
                    'phpactor_part' => $runtimePath.'/phpactor', 'search_path' => explode(':', substr($search, 5)), 'seconds' => $container['php_index']['seconds']],
                ...$prepared,
            ],
        ];
    }

    /** @param array<string, mixed> $input
     * @param  array{runtime_id: int, seed_taken_at: int, container: array<string, mixed>, target: array<string, mixed>}|null  $prepared
     */
    public function admit(Instance $instance, InstanceRuntime $runtime, array $input, ?array $prepared, ?string $caller, ?string $requestId): ?Operation
    {
        if ($prepared === null || $prepared['runtime_id'] !== $runtime->id || $prepared['seed_taken_at'] !== $runtime->seed_taken_at?->getTimestampMs()
            || self::seedIntent($prepared['container']) !== self::seedIntent(ValidatedData::object($input['container']))
            || ($prepared['target']['seed_commit'] ?? null) !== $runtime->seed_commit) {
            if ($prepared !== null) {
                Log::debug('php_index.rust_qualification', ['phase' => 'admission_changed']);
            }

            return null;
        }
        $op = app(StartOperationAction::class)->execute(PhpSymbolIndexRefresh::Kind, 'instance', $instance->id, $instance->node_id,
            [...$input, 'instance_id' => $instance->id, 'node_id' => $instance->node_id, 'rust_index' => $prepared['target']], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->admission->bind($op, ['instance_plan' => self::Plan, 'receipt_plan' => ['kind' => PhpSymbolIndexRefresh::Kind]]);

        return $op;
    }

    /** @param array<string, mixed> $container */
    private static function seedIntent(array $container): string
    {
        // The bridge timestamp changes at every render. Index and seed never act on the bridge.
        unset($container['bridge_admitted_at']);

        return json_encode($container, JSON_THROW_ON_ERROR);
    }

    public static function owns(Operation $operation): bool
    {
        return $operation->kind === PhpSymbolIndexRefresh::Kind && $operation->operation_version === 1 && $operation->parent_operation_id === null
            && $operation->target_type === 'instance' && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id)
            && data_get($operation->state, 'engine.owner') === 'rust' && data_get($operation->state, 'engine.instance_plan') === self::Plan
            && ($operation->input['instance_id'] ?? null) === $operation->target_id && ($operation->input['node_id'] ?? null) === $operation->node_id;
    }

    public static function unclaimed(Operation $operation): bool
    {
        return self::owns($operation) && $operation->started_at === null
            && data_get($operation->state, 'engine.start_pending') === true;
    }
}

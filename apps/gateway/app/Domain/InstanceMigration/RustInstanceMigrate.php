<?php

declare(strict_types=1);

namespace App\Domain\InstanceMigration;

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Routes\RoutePublication;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Qualifies and binds the same-Node migration before the reserved guest is created. */
final readonly class RustInstanceMigrate
{
    private const string Candidate = 'rust_migrate_publication';

    public function __construct(
        private RustEngineWorker $worker,
        private RustReceiptPlan $receipts,
        private EngineBus $bus,
        private LeafCertificateSigner $ca,
        private InstanceContainer $containers,
    ) {}

    public function selected(Instance $instance, ?Route $route, bool $hadReservation): bool
    {
        return ! $hadReservation && $instance->name === 'default' && $instance->source_layout === 'checkout'
            && $instance->source_is_laravel === false && $route?->publication === RoutePublication::Private
            && RustInstanceAdmission::selected('instance:migrate')
            && in_array(InstanceMigration::Kind, config()->array('orbit.rust_receipt_plans'), true)
            && $this->worker->supportsLocalPlan(InstanceMigration::Kind.'.r1');
    }

    /** @param array{before:string,after:string} $caddy */
    public function stagePublication(Operation $operation, array $caddy): void
    {
        app(OperationStore::class)->change($operation, ['state' => [...($operation->state ?? []), self::Candidate => $caddy]]);
    }

    public static function pending(Operation $operation): bool
    {
        return isset($operation->state[self::Candidate]);
    }

    public function promote(Operation $operation): bool
    {
        return DB::transaction(function () use ($operation): bool {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status !== OperationStatus::Queued || isset($current->state['swamp_run_id'])) {
                return true;
            }

            return $this->tryBind($current);
        });
    }

    public function tryBind(Operation $operation): bool
    {
        $state = $operation->state ?? [];
        $caddy = ValidatedData::object($state[self::Candidate]);
        unset($state[self::Candidate]);
        app(OperationStore::class)->change($operation, ['state' => $state]);
        try {
            return DB::transaction(fn (): bool => $this->bind($operation, $caddy));
        } catch (RuntimeException $error) {
            if ($error->getMessage() !== 'instance.migrate_checkout_binding_invalid') {
                throw $error;
            }

            return false;
        }
    }

    /** @param array<string,mixed> $caddy */
    private function bind(Operation $operation, array $caddy): bool
    {
        $node = Node::query()->findOrFail(ValidatedData::integer($operation->node_id));
        $route = Route::query()->findOrFail(ValidatedData::integer($operation->input['route_id']));
        $container = ValidatedData::object($operation->input['container']);
        if (($operation->input['sqlite_connection_ids'] ?? null) !== [] || data_get($operation->input, 'migrate.schedules') !== []
            || data_get($operation->input, 'migrate.databases') !== [] || ($container['firewall'] ?? null) !== []
            || isset($container['inner_volume']) || isset($container['seed_base']) || isset($container['seed_hold'])
            || ! is_string($node->wireguard_ip)) {
            return false;
        }
        $reads = $this->receipts->read($node->id, [
            'pool' => ['incus.pool.read', ['pool' => $container['root_disk_pool'], 'timeout_ms' => 3_000]],
            'account' => ['account.read', ['user' => $node->user]],
        ]);
        $uid = $reads['account']['uid'] ?? null;
        $gid = $reads['account']['gid'] ?? null;
        $driver = $reads['pool']['driver'] ?? null;
        if (($reads['account']['state'] ?? null) !== 'present' || ($reads['account']['user'] ?? null) !== $node->user
            || ! is_int($uid) || ! is_int($gid) || ! is_string($driver)) {
            return false;
        }
        $folders = InstanceFolderPlan::for($this->containers->folders(), InstanceFolderPlan::shift($node));
        $home = data_get($folders, 'runtime.vite_plus.home');
        if (! is_string($home)) {
            return false;
        }

        $retained = ValidatedData::string(data_get($operation->input, 'migrate.checkout')).'.orbit-retired-git';
        $checkout = RustInstanceMigrateCheckout::phases($operation, $retained, $driver === 'btrfs',
            InstanceHostIntent::AgentUid, InstanceHostIntent::AppGid, $uid, $gid);
        $runtime = RustInstanceMigrateRuntime::steps($operation, $this->ca->rootCertificate(), $home.'/js_runtime');
        $workload = RustInstanceMigrateCheckout::workload($operation);
        $publication = RustInstanceMigrateCheckout::publication($operation, $node->wireguard_ip, $route->domain,
            ValidatedData::string($caddy['before']), ValidatedData::string($caddy['after']));
        $seedAt = (int) array_search('create-first-seed', array_keys($workload['seed']), true);
        $steps = [
            ...$publication['preflight'], ...$workload['preflight'], ...$checkout['prepare'],
            ...$runtime['stopped'], ...$checkout['boot'], ...$runtime['running'],
            ...$workload['quiesce'], ...$checkout['archive'], ...$workload['guest'],
            ...array_slice($workload['seed'], 0, $seedAt), ...$runtime['seed'], ...array_slice($workload['seed'], $seedAt),
            ...$publication['forward'], ...$checkout['retire'], ...$workload['retire'],
            ...$publication['restore_route'], ...$workload['recovery'], ...$publication['restore_guest'], ...$checkout['cleanup'],
        ];
        $actions = [];
        foreach ($steps as $step) {
            if ($step['node'] === $node->id) {
                $actions[ValidatedData::string($step['action'])] = true;
            }
        }
        if (! $this->bus->supportsNodePlan($node->id, array_keys($actions), [
            'config.caddy_staged_publication', 'http.probe.request', 'systemd.unit.strict', 'systemd.unit.strict_parity',
            'file.ensure.link_at', 'file.ensure.private_at', 'file.read_entries_at', 'ca.trust.ensure_guest_bundle',
            'ca.trust.ensure_guest_nss', 'hostname.ensure_at', 'systemd.unit.ensure_at', 'systemd.manager.ensure_force',
            'archive.pack.source_identity',
            'archive.unpack.new.at', 'archive.unpack.new.replace_empty', 'git.at_safe_directory',
            UnitStability::Feature, UnitStability::GuestFeature,
        ])) {
            return false;
        }

        $operation->forceFill(['input' => [...$operation->input, 'rust_migrate_retained_checkout' => $retained]])->save();
        $this->receipts->bind($operation, $steps, promoted: ! $operation->wasRecentlyCreated);

        return true;
    }
}

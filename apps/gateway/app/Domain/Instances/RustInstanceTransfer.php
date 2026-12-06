<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use RuntimeException;

/** Qualifies a complete scoped Transfer before binding the Rust owner. */
final readonly class RustInstanceTransfer
{
    public const string Kind = 'instance.transfer';

    public function __construct(private RustEngineWorker $worker, private EngineBus $bus, private RustReceiptPlan $receipts,
        private RustInstanceTransferPublication $publication, private RustInstanceTransferEnvironment $environment,
        private RustInstanceTransferProcesses $processes) {}

    /** @param array<string,mixed> $input */
    public function selected(Instance $instance, array $input): bool
    {
        return RustInstanceAdmission::selected('instance:transfer')
            && in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            && $this->worker->supportsLocalPlan(self::Kind.'.r1')
            && $instance->source_is_laravel === false && ($input['source_layout'] ?? null) === 'checkout'
            && ($input['initial_cutover'] ?? null) === false
            && data_get($input, 'direct_transfer.setup') === []
            && ! Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)->exists();
    }

    public function bind(Operation $operation, Instance $instance): void
    {
        $source = ValidatedData::integer($operation->node_id);
        $destination = ValidatedData::integer(data_get($operation->input, 'direct_transfer.destination_node_id'));
        $accounts = [];
        foreach (['source' => $source, 'destination' => $destination] as $side => $node) {
            $user = ValidatedData::string(data_get($operation->input, "direct_transfer.{$side}.user"));
            $account = $this->receipts->read($node, ['account' => ['account.read', ['user' => $user]]])['account'] ?? [];
            if (($account['user'] ?? null) !== $user || ($account['state'] ?? null) !== 'present'
                || ! is_int($account['uid'] ?? null) || $account['uid'] <= 0) {
                throw new RuntimeException('instance.transfer_process_plan_unsupported');
            }
            $accounts[$node] = new ManagedUserAccount($user, ValidatedData::string($account['group']), ValidatedData::string($account['home']));
        }

        $members = $this->processes->render($operation, $accounts);
        $cutover = RustInstanceTransferPublication::Cutover;
        $processes = RustInstanceTransferProcesses::steps($members, $cutover);
        $caddy = RustInstanceTransferPublication::caddySteps($this->publication->caddy($operation), $cutover);
        if ($caddy['forward'] === []) {
            throw new RuntimeException('instance.transfer_publication_plan_unsupported');
        }
        $archive = RustInstanceTransferArchive::steps($operation, $accounts[$destination]->group);
        $archives = array_intersect_key($archive, array_flip(['drop-source-archive-stage', 'drop-destination-archive-stage']));
        $environmentDigest = $this->environment->digest($operation, $instance);
        $sites = $this->publication->preparation($operation);
        $preparation = $this->prepare($sites);
        $sourcePath = ValidatedData::string(data_get($operation->input, 'direct_transfer.source.source'));
        $destinationPath = ValidatedData::string(data_get($operation->input, 'direct_transfer.destination.destination'));

        $steps = [
            ...$caddy['preflight'], ...$processes['preflight'], ...$processes['quiesce'], ...array_diff_key($archive, $archives),
            ...RustInstanceTransferEnvironment::steps($operation, $environmentDigest),
            ...$preparation, ...$processes['install'], ...$caddy['forward'],
            ...RustInstanceTransferPublication::destinationProbe($operation), ...$processes['remove'],
            'retire-source-checkout' => self::discard($operation, $source, $sourcePath, 'read-checkout'),
            ...$caddy['reverse'], ...$processes['recovery'],
            'discard-destination-checkout' => [
                ...self::discard($operation, $destination, $destinationPath, 'unpack-checkout'),
                'cleanup_after' => 'unpack-checkout', 'before_cutover' => $cutover, 'requires_route_restore' => true,
            ],
            ...$archives,
        ];
        $this->qualify($steps);
        $this->environment->publish($operation, $instance, $environmentDigest);
        foreach ($members['destination'] as $member) {
            $this->bus->putContent($destination, $member['unit']);
        }
        $operation->forceFill(['input' => [...$operation->input, 'rust_transfer_preparation' => (object) $sites]])->save();
        $this->receipts->bind($operation, $steps, promoted: ! $operation->wasRecentlyCreated);
    }

    public function tryBind(Operation $operation, Instance $instance): bool
    {
        try {
            DB::transaction(fn () => $this->bind($operation, $instance));
        } catch (RuntimeException $error) {
            if (! in_array($error->getMessage(), [
                'instance.transfer_process_plan_unsupported',
                'instance.transfer_publication_plan_unsupported',
                'instance.transfer_executor_unavailable',
            ], true)) {
                throw $error;
            }

            return false;
        }

        return true;
    }

    public function promote(Operation $operation): bool
    {
        return DB::transaction(function () use ($operation): bool {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status !== OperationStatus::Queued || isset($current->state['swamp_run_id'])) {
                return true;
            }

            return $this->tryBind($current, Instance::query()->lockForUpdate()->findOrFail($current->target_id));
        });
    }

    /** @param array<int,array<string,mixed>> $sites
     * @return array<string,array<string,mixed>>
     */
    private function prepare(array $sites): array
    {
        $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(5)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
            ->acceptJson()->post('http://127.0.0.1/engine/instance-transfer-preparation', (object) $sites);
        if (! $reply->ok() || ! is_array($rows = $reply->json('steps')) || $rows === []) {
            throw new RuntimeException('instance.transfer_publication_plan_unsupported');
        }
        $steps = [];
        foreach ($rows as $row) {
            $row = ValidatedData::object($row);
            $name = ValidatedData::string($row['name']);
            $steps[$name] = [...$row, 'input' => (object) []];
        }

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    private function qualify(array $steps): void
    {
        $actions = $features = [];
        foreach ($steps as $spec) {
            $node = ValidatedData::integer($spec['node']);
            if ($node === 0) {
                continue;
            }
            $action = ValidatedData::string($spec['action']);
            $actions[$node][] = $action;
            $needed = match ($action) {
                'archive.pack' => ['archive.pack.checkout'],
                'account.ensure' => ['account.ensure_assigned'],
                'config.apply' => ($spec['transfer'] ?? null) === 'caddy' ? ['config.caddy_staged_publication'] : [],
                'http.probe' => ['http.probe.request'],
                'systemd.unit.ensure' => ['systemd.unit.strict', 'systemd.unit.strict_parity'],
                'systemd.manager.ensure' => ['systemd.manager.ensure_force'],
                'systemd.unit.read' => UnitStability::features($spec),
                default => [],
            };
            $features[$node] = [...($features[$node] ?? []), ...$needed];
        }
        foreach ($actions as $node => $required) {
            if (! $this->bus->supportsNodePlan($node, array_values(array_unique($required)), array_values(array_unique($features[$node])))) {
                throw new RuntimeException('instance.transfer_executor_unavailable');
            }
        }
    }

    /** @return array<string,mixed> */
    private static function discard(Operation $operation, int $node, string $path, string $read): array
    {
        return ['node' => $node, 'action' => 'directory.discard', 'transfer' => 'discard', 'identity_from' => $read,
            'input' => ['path' => $path, 'staging' => $path.'.transfer-discard-'.$operation->id]];
    }
}

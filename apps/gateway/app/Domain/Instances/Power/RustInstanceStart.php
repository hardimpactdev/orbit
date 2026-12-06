<?php

declare(strict_types=1);

namespace App\Domain\Instances\Power;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\InstanceFleetEngineFlow;
use App\Domain\Instances\InstanceImage;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\NestedFleetClubKey;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class RustInstanceStart
{
    private const string ServerDropIn = '/etc/systemd/system/t3.service.d/20-orbit-server.conf';

    public function __construct(
        private RustReceiptPlan $receipts,
        private StartOperationAction $operations,
        private MachineBus $bus,
    ) {}

    /** @param array<string,mixed> $input */
    public function admit(Instance $instance, InstanceRuntime $runtime, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        $node = (int) $instance->node_id;
        if ($runtime->power_state !== InstanceRuntimePowerState::Stopped
            || ($input[ExecutorPowerIntent::Managed] ?? false) !== true
            || ($input[ExecutorPowerIntent::LifecyclePhase] ?? null) !== 'boot'
            || ! $this->receipts->available(InstanceStart::Kind, $node, [
                'account.ensure', 'file.ensure', 'file.read', 'http.probe', 'incus.config.ensure',
                'incus.device.ensure', 'incus.instance.ensure', 'incus.instance.read', 'incus.pool.read',
                'incus.volume.read', 'instance.club_key', 'nft.chain.read', 'systemd.manager.ensure',
                'systemd.unit.ensure', 'systemd.unit.read', 'systemd.unit.restart',
            ], [
                'account.ensure_guest_member', 'discard.fenced', 'file.ensure.guest_stopped', 'file.ensure.guest_link',
                'file.ensure.guest_path_guard', 'file.read_at', 'file.read_content',
                'file.read_guest_entries', 'http.probe.at', 'http.probe.body', 'http.probe.prefix',
                'http.probe.request', 'incus.device.grow_only', 'incus.instance.read_devices',
                'incus.instance.read_expanded', 'incus.instance.read_last_used_at', 'incus.instance.read_ready', 'incus.socket_root',
                'systemd.manager.ensure_environment_at', 'systemd.unit.ensure_try_restart_at',
                'systemd.unit.read_at', 'systemd.unit.read_guest_active_services', 'systemd.unit.read_guest_runtime',
                'systemd.unit.restart_at', 'systemd.unit.restart_reset_failed', UnitStability::GuestFeature,
            ]) || ! in_array('discard', $this->bus->nodeActions($node), true)) {
            return null;
        }

        $at = ['project' => $runtime->incus_project, 'name' => $runtime->container_name];
        $unit = InstanceFleetEngineFlow::TunnelUnit;
        $facts = $this->receipts->read($node, [
            'guest' => ['incus.instance.read', [...$at, 'timeout_seconds' => 5]],
            'link' => ['file.read', ['path' => "/etc/systemd/system/multi-user.target.wants/{$unit}", 'at' => ['instance' => $at]]],
            'unit' => ['file.read', ['path' => "/etc/systemd/system/{$unit}", 'at' => ['instance' => $at], 'content' => ['offset' => 0, 'length' => 3072]]],
            'firewall' => ['file.read', ['path' => '/etc/nftables.conf', 'at' => ['instance' => $at], 'content' => ['offset' => 0, 'length' => 3072]]],
        ]);
        $encoded = data_get($facts, 'unit.content.base64');
        $bytes = is_string($encoded) ? base64_decode($encoded, true) : false;
        if (($facts['guest']['status'] ?? null) !== 'Stopped'
            || ($facts['link']['type'] ?? null) !== 'symlink'
            || ($facts['unit']['type'] ?? null) !== 'file'
            || ! is_string($bytes) || ! str_contains($bytes, InstanceFleetEngineFlow::Marker)
            || ! self::hasCurrentFirewall($facts['firewall'] ?? [])) {
            return null;
        }

        $operation = $this->operations->execute(InstanceStart::Kind, 'instance', $instance->id, $node, $input,
            $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->receipts->bind($operation, [], dynamic: true);

        return $operation;
    }

    /** Read the shared key at run start and bind its Node-scoped content reference before any order. */
    public function prepare(Operation $operation): bool
    {
        return DB::transaction(function () use ($operation): bool {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal()) {
                return false;
            }
            $state = $current->state ?? [];
            $engine = ValidatedData::object($state['engine'] ?? []);
            $plan = ValidatedData::object($engine['receipt_plan'] ?? []);
            $deadline = ValidatedData::integer($engine['deadline_ms'] ?? 0);
            if ($current->status !== OperationStatus::Queued || $current->cancel_requested_at !== null
                || isset($plan['intent']) || now()->getTimestampMs() >= $deadline) {
                return true;
            }

            $container = ValidatedData::object($current->input['container']);
            $key = NestedFleetClubKey::value();
            if ($key === null) {
                $now = now();
                app(InstanceStart::class)->apply($current, [
                    'status' => OperationStatus::Failed->value, 'error_code' => 'instance.nested_club_key_missing',
                    'started_at' => $now, 'finished_at' => $now,
                ]);

                return false;
            }

            $node = ValidatedData::integer($current->node_id);
            $club = ValidatedData::object($container['club_key']);
            $dropIn = self::serverDropIn($container);
            $plan['intent'] = ['rust_start' => [
                'target' => (string) $current->target_id, 'club_target' => (string) $node,
                'app_guard' => InstanceImage::NestedAppGuard,
                // The planner reads each started guest unit twice, 10 s apart (UnitStability); older Operations lack the marker.
                'stability' => true,
                'bridge_admitted_at' => gmdate('Y-m-d\TH:i:s', intdiv(ValidatedData::integer($container['bridge_admitted_at']), 1_000_000)),
                'club' => [
                    'project' => $container['project'], 'name' => $container['name'],
                    ...$club,
                    'key' => ['blob' => $this->bus->putContent($node, $key)],
                ],
                ...($dropIn === null ? [] : ['drop_in' => $dropIn]),
            ]];
            $engine['receipt_plan'] = $plan;
            $state['engine'] = $engine;
            app(OperationStore::class)->change($current, ['state' => $state]);

            return true;
        });
    }

    /** @param array<string,mixed> $fact */
    private static function hasCurrentFirewall(array $fact): bool
    {
        $encoded = data_get($fact, 'content.base64');
        $text = is_string($encoded) ? base64_decode($encoded, true) : false;
        if (($fact['type'] ?? null) !== 'file' || ! is_string($text)
            || strlen($text) !== ($fact['size'] ?? null) || preg_match('/^\h*flush\h+ruleset\b/m', $text) !== 0) {
            return false;
        }

        return str_contains($text, InstanceImage::NestedAppGuard);
    }

    /** @param array<string,mixed> $container
     * @return array<string,mixed>|null
     */
    private static function serverDropIn(array $container): ?array
    {
        $clone = ValidatedData::object($container['clone'] ?? []);
        $files = $clone['files'] ?? [];
        foreach (is_array($files) ? $files : [] as $file) {
            $file = ValidatedData::object($file);
            if (($file['path'] ?? null) === self::ServerDropIn) {
                return ['path' => self::ServerDropIn, 'mode' => ValidatedData::string($file['mode']),
                    'content' => ['blob' => ['content' => ValidatedData::string($file['content'])]]];
            }
        }

        return null;
    }
}

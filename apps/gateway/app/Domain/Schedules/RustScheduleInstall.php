<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Operation;
use Illuminate\Support\Str;

final readonly class RustScheduleInstall
{
    public const string Kind = 'schedule.install_instance_definitions';

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param list<array{id:string,input:array<string,mixed>}> $members
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(Instance $instance, array $members): ?array
    {
        $previouslyOwned = $members !== [] && Operation::query()->where('kind', self::Kind)
            ->where('target_type', 'instance')->where('target_id', $instance->id)
            ->where('state->engine->owner', 'rust')->whereRaw(
                "exists (select 1 from json_each(operations.input, '$.members') where json_extract(value, '$.id') in (select value from json_each(?)))",
                [json_encode(array_column($members, 'id'), JSON_THROW_ON_ERROR)],
            )->exists();
        if (! $instance->placedOnAppProd() || $instance->runtime()->exists()
            || $instance->production_release_started_at !== null || $instance->production_release !== null
            || ! $this->worker->available(self::Kind, $instance->node_id,
                ['file.read', 'file.ensure', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'],
                ['file.ensure.path_guard', 'systemd.manager.ensure_files', 'systemd.unit.strict', 'systemd.unit.strict_parity', 'systemd.unit.ensure_reset_failed'])) {
            return self::outsideScope($previouslyOwned);
        }
        $plans = [];
        foreach ($members as $member) {
            $input = $member['input'];
            if (isset($input['container']) || isset($input['production_control']) || ($input['desired'] ?? null) !== 'disabled'
                || ! is_string($calendar = $input['calendar'] ?? null) || ScheduleTrigger::forCalendar($calendar) !== ScheduleTrigger::Node
                || ($units = ScheduleInstallUnits::render($input)) === null) {
                return self::outsideScope($previouslyOwned);
            }
            $plans[] = [$member['id'], $units];
        }

        $steps = [];
        foreach ($plans as $index => [$id, $units]) {
            $this->fence($instance, $id);
            foreach ($this->memberSteps($instance->node_id, $id, $units) as $name => $step) {
                $steps['member-'.$index.'-'.$name] = $step;
            }
        }

        return $steps;
    }

    private static function outsideScope(bool $previouslyOwned): null
    {
        if ($previouslyOwned) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule installation owner is unavailable for retry.', 409);
        }

        return null;
    }

    private function fence(Instance $instance, string $id): void
    {
        EngineTargetFence::free(EngineTargetFence::scheduleKey($id));
        if (Operation::query()->where('target_type', 'instance_schedules')->where('target_id', $instance->id)
            ->where('kind', 'like', 'schedule.%')->where('input->id', $id)
            ->whereIn('status', OperationStatus::openValues())->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation acts on a Schedule in this plan.', 409);
        }
    }

    /** @param array{service:string,timer:string} $units
     * @return array<string,array<string,mixed>>
     */
    private function memberSteps(int $node, string $id, array $units): array
    {
        $service = 'orbit-schedule-'.$id.'.service';
        $timer = 'orbit-schedule-'.$id.'.timer';
        $paths = [
            'service' => '/etc/systemd/system/'.$service,
            'timer' => '/etc/systemd/system/'.$timer,
            'script' => '/etc/orbit/schedules/'.$id.'.sh',
            'callback' => '/etc/orbit/schedules/'.$id.'.complete',
        ];
        $observed = $this->worker->read($node, array_map(static fn (string $path): array => ['file.read', ['path' => $path]], $paths));
        if ($observed === null) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The Schedule unit paths could not be verified.', 409);
        }

        $steps = $expected = [];
        $absent = ['state' => 'absent'];
        foreach ($paths as $part => $path) {
            if (! isset($units[$part])) {
                // Initial and exact-repeat installations may have no obsolete files. Existing arbitrary files have no
                // persisted ownership witness, including an observed digest alone.
                if ($observed[$part] !== $absent) {
                    throw self::conflict();
                }
                $expected[$part] = $absent;

                continue;
            }

            $bytes = $units[$part];
            $desired = ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $bytes), 'uid' => 0, 'gid' => 0, 'mode' => '0644'];
            if ($observed[$part] !== $absent && ! self::matches($observed[$part], $desired)) {
                throw self::conflict();
            }
            $expected[$part] = $desired;
            $steps['apply-'.$part] = ['action' => 'file.ensure', 'input' => [
                'state' => 'file', 'path' => $path, 'expect_absent' => true,
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
                'content' => ['blob' => ['base64' => base64_encode($bytes)]],
            ]];
        }

        $steps['reload'] = ['action' => 'systemd.manager.ensure', 'input' => [
            'reloaded' => true, 'budget_ms' => 3000, 'files' => [
                'nonce' => str_replace('-', '', (string) Str::uuid()),
                'marker' => '/var/lib/orbit/executor/schedule-install-'.$id.'.reload',
                'units' => [$service, $timer],
            ],
        ]];
        $timerState = ['load_state' => 'loaded', 'active_state' => 'inactive', 'unit_file_state' => 'disabled'];
        $steps['stop-timer'] = ['action' => 'systemd.unit.ensure', 'input' => [
            'unit' => $timer, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 3000,
            'strict' => true, 'report' => true, 'reset_failed' => true,
        ], 'receipt_expect' => $timerState];
        foreach ($paths as $part => $path) {
            $steps['check-'.$part] = ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => $expected[$part]];
        }
        $steps['check-timer-state'] = ['action' => 'systemd.unit.read', 'input' => ['unit' => $timer, 'budget_ms' => 3000], 'expect' => $timerState];

        return $steps;
    }

    /** @param array<string,mixed> $live
     * @param  array<string,mixed>  $expected
     */
    private static function matches(array $live, array $expected): bool
    {
        foreach ($expected as $key => $value) {
            if (($live[$key] ?? null) !== $value) {
                return false;
            }
        }

        return true;
    }

    private static function conflict(): ResourceOperationException
    {
        return new ResourceOperationException('owned_revision_conflict', 'A Schedule unit path holds an unowned revision.', 409);
    }
}

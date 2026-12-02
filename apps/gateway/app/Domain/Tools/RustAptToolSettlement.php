<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Domain\Operations\DirectOperation;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Tool;
use App\Support\ValidatedData;

final readonly class RustAptToolSettlement
{
    public function __construct(private DirectOperation $direct, private ToolIntentProjection $intent, private ToolConvergeProjection $converge) {}

    /** @param array<string, mixed> $data */
    public function apply(Operation $operation, array $data, bool $timedOut, bool $published): void
    {
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->get()->keyBy('name');
        if ($operation->kind === 'tool.converge') {
            $tools = [];
            $changed = 0;
            $intent = ValidatedData::object($operation->input['intent']);
            $members = is_array($intent['tools'] ?? null) ? $intent['tools'] : [];
            foreach ($members as $member) {
                $tool = ValidatedData::object($member);
                $id = ValidatedData::integer($tool['id']);
                $prefix = $id.'-';
                $verify = $steps->get($prefix.'verify');
                $after = self::observation($verify);
                $changed += (int) ($steps->get($prefix.'apply')?->output === '1');
                if ($after === null && $verify?->status !== 'failed') {
                    continue;
                }
                $installed = $after !== null && $after['coordinate'] === $tool['desired_version'];
                $tools[] = ['id' => $id, 'status' => $installed ? 'installed' : 'failed',
                    'installed_version' => $installed ? $after['coordinate'] : null];
            }
            if ($timedOut) {
                $this->converge->late($operation, 'failed', ['tools' => $tools], []);
                $this->direct->project($operation, [...$data, 'error_code' => 'operation.timed_out'],
                    ['error_code' => 'operation.timed_out']);

                return;
            }
            $complete = count($tools) === count($members);
            $this->converge->apply($operation, [...$data,
                'status' => $complete && $data['status'] !== 'cancelled' ? 'succeeded' : $data['status'],
                'result' => ['succeeded' => $complete, 'cleanup_complete' => $complete, 'changed' => $changed, 'tools' => $tools],
            ]);

            return;
        }

        $remove = $operation->kind === 'tool.remove';
        $manager = $steps->get('manager');
        $prior = self::observation($steps->get('prior'));
        $after = self::observation($steps->get('verify'));
        $apply = $steps->get('apply');
        $desired = $remove ? null : $operation->input['desired_version'];
        $verified = $after !== null && $after['coordinate'] === $desired;
        $ready = $prior !== null && ($steps->get('candidate')->status ?? 'done') === 'done';
        if (($timedOut || $data['status'] === 'cancelled') && $published && $after === null && $remove && $apply?->status === 'sent') {
            $ended = $this->direct->project($operation, [...$data, 'error_code' => $timedOut ? 'operation.timed_out' : null], []);
            $tool = Tool::query()->find(ValidatedData::integer($operation->input['tool_id']));
            $tool?->suspend($ended->id, ['status' => ToolStatus::Failed, 'failed_operation' => ToolOperation::Remove,
                'error_code' => 'operation.timed_out']);

            return;
        }
        $status = $data['status'];
        if ($status === 'succeeded' && ! $verified) {
            $status = 'failed';
        }
        $result = ['decision' => [
            'ready' => $ready, 'inventory_read' => $prior !== null && ! $remove,
            'manager_version' => self::output($manager)['version'] ?? null,
            ...($remove ? ['remove' => $apply !== null] : [
                'mutate' => $apply?->output === '1',
                'installed_version' => $prior === null ? $operation->input['installed_version'] : $prior['coordinate'],
            ]),
            ...($timedOut ? ['error_code' => 'operation.timed_out'] : []),
        ], 'steps' => []];
        if ($apply?->error_code === 'engine.order_not_run') {
            $result['steps'][$remove ? 'Remove the package' : 'Apply the package'] = ['status' => 'skipped'];
        } elseif (in_array($apply?->status, ['done', 'failed'], true)) {
            $result['steps'][$remove ? 'Remove the package' : 'Apply the package'] = ['status' => $apply->status === 'done' ? 'succeeded' : 'failed'];
        }
        if ($after !== null) {
            $result['observation'] = ['installed_version' => $after['coordinate'], 'present' => $after['present'],
                'absent' => ! $after['present'], 'compliant' => $verified];
            $result['steps']['Decode package state'] = ['status' => 'succeeded'];
        }
        if ($verified) {
            $result['steps']['Assert package state'] = ['status' => 'succeeded'];
        }
        $this->intent->apply($operation, [...$data, 'status' => $status, 'result' => $result]);
    }

    /** @return array<string, mixed> */
    private static function output(?OperationEngineStep $step): array
    {
        return $step?->status === 'done' && is_array($value = json_decode($step->output ?? '', true)) ? $value : [];
    }

    /** @return array{coordinate: ?string, present: bool}|null */
    private static function observation(?OperationEngineStep $step): ?array
    {
        $value = self::output($step);
        $coordinate = $value['coordinate'] ?? null;

        return array_key_exists('coordinate', $value) && ($coordinate === null || is_string($coordinate))
            && ($value['present'] ?? null) === ($coordinate !== null)
            ? ['coordinate' => $coordinate, 'present' => $value['present']] : null;
    }
}

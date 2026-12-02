<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;
use RuntimeException;

/**
 * Records a T3 restart for the machine name from the run's one report: `restarted`, `skipped` when the container stopped or froze after
 * the Gateway's read or holds no name yet, `busy` when T3's service runs a terminal or a turn's command (the run's last guard), or `failed` with the `conn.*` code of a T3 that did not come back. Nothing is retried.
 */
final readonly class ConnEnvironmentRestartProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function input(Operation $operation): array
    {
        $node = Node::query()->findOrFail($operation->node_id);

        // No secret goes in; the dispatcher sends an empty map as `{}`.
        return ['intent' => [...ValidatedData::object($operation->input['intent']), 'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($node)],
            'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = ValidatedData::string($data['status']);
        $raw = is_array($data['result'] ?? null) ? $data['result'] : [];
        $result = [];
        if ($status === 'succeeded') {
            $answer = $raw['answer'] ?? null;
            $reason = $raw['reason'] ?? null;
            $result = match (true) {
                $answer === 'restarted' => ['answer' => 'restarted', ...self::window($operation, $raw['restart_at'] ?? null)],
                $answer === 'skipped' && in_array($reason, ['frozen', 'stopped', 'name_not_written'], true) => ['answer' => 'skipped', 'reason' => $reason],
                $answer === 'busy' && $reason === 'processes_unreadable' => ['answer' => 'busy', 'reason' => 'processes_unreadable'],
                $answer === 'busy' && $reason === 'processes' && is_int($raw['terminals'] ?? null) && is_int($raw['commands'] ?? null) => ['answer' => 'busy', 'reason' => 'processes', 'terminals' => $raw['terminals'], 'commands' => $raw['commands']],
                default => throw new ResourceOperationException('operation.result_invalid', 'The restart report names no answer.', 422),
            };
        } elseif (in_array($status, ['failed', 'interrupted'], true)) {
            $code = $raw['error_code'] ?? null;
            $code = is_string($code) && preg_match('/\Aconn\.[a-z0-9_]{1,80}\z/D', $code) === 1 ? $code : 'conn.t3_restart_failed';
            $data['error_code'] = $code;
            $result = ['answer' => 'failed', 'error_code' => $code];
        }

        return $this->direct->project($operation, $data, $result);
    }

    public function applyReceipt(Operation $operation): void
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        $status = ValidatedData::string($outcome['status'] ?? null);
        if (! RustReceiptPlan::owns($operation) || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('conn.restart_receipt_invalid');
        }
        $data = [...(new EngineRun($operation->id, [],
            ValidatedData::integer($engine['started_ms'] ?? null), ValidatedData::integer($engine['finished_ms'] ?? null)))->times(),
            'status' => $status];
        $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->get()->keyBy('name');
        $result = [];
        if ($status === 'succeeded') {
            $result = ValidatedData::object($engine['restart_result'] ?? []);
            if ($result === []) {
                $restart = $steps->get('restart');
                if ($steps->get('label')?->status !== 'done' || $restart?->status !== 'done'
                    || $restart->first_order_expires_ms === null || $restart->first_sent_ms === null) {
                    throw new RuntimeException('conn.restart_receipt_invalid');
                }
                $result = ['answer' => 'restarted',
                    'restart_at' => CarbonImmutable::createFromTimestampMsUTC($restart->first_sent_ms)->format('Y-m-d\TH:i:s.v\Z')];
            }
        } elseif ($status === 'failed') {
            $failedStep = $outcome['failed_step'] ?? null;
            $code = $steps->get(is_string($failedStep) ? $failedStep : '')?->error_code;
            $result = ['error_code' => in_array($code, ['conn.t3_unready', 'conn.t3_label_mismatch'], true) ? $code : 'conn.t3_restart_failed'];
        }
        $this->apply($operation, [...$data, 'result' => $result]);
    }

    /**
     * The window from the Gateway's thread read to the try-restart (docs/reference/development-containers.md#the-restart-window).
     *
     * @return array{read_at: string, restart_at: string, window_ms: int}
     */
    private static function window(Operation $operation, mixed $restartAt): array
    {
        $readAt = ValidatedData::string(ValidatedData::object($operation->input['intent'])['read_at']);
        if (! is_string($restartAt) || preg_match('/\A\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\z/D', $restartAt) !== 1) {
            throw new ResourceOperationException('operation.result_invalid', 'The restart report has no restart time.', 422);
        }

        return ['read_at' => $readAt, 'restart_at' => $restartAt,
            'window_ms' => (int) round(CarbonImmutable::parse($readAt)->diffInMilliseconds(CarbonImmutable::parse($restartAt), false))];
    }
}

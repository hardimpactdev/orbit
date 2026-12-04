<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Infrastructure\Swamp\SwampVaultExecutionCopy;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Actions\AdmitConnCleanupAction;
use Orbit\Extensions\Conn\Actions\IssueConnPairingAction;
use Orbit\Extensions\Conn\Actions\RegisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnOwedGatewayRevoke;
use RuntimeException;
use SensitiveParameter;
use Throwable;

/**
 * Records a renewal of a container server's Gateway session from the run's one public report. A success stores the new session,
 * which the run proved with one authenticated read, and only then admits the cleanup that revokes the older `Orbit Gateway`
 * sessions. A refusal keeps the old session and records its `conn.*` code on the server, where the next sweep reads it.
 */
final readonly class ConnRenewalProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    /** The vault key the `renew` step of `@nckrtl/instance-t3` writes for one Instance. */
    public const string SessionKey = '^nckrtl-instance-t3-[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}-renew-session-gateway-[1-9][0-9]*-token$';

    public function __construct(private DirectOperation $direct, private SwampVaultExecutionCopy $vault, private SwampScheduleWorkflows $mutations) {}

    public function input(Operation $operation): array
    {
        // No secret goes in; the dispatcher sends an empty map as `{}`.
        return ['intent' => ValidatedData::object($operation->input['intent']), 'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        if (RustReceiptPlan::owns($operation)) {
            throw new ResourceOperationException('operation.executor_forbidden', 'This renewal uses its signed guest receipt.', 403);
        }
        $status = ValidatedData::string($data['status']);
        $raw = ValidatedData::object($data['result'] ?? []);
        $session = null;
        $reference = null;
        $result = [];
        if ($status === 'succeeded') {
            $reference = $this->reference($operation, $raw);
            // The vault read is network I/O, so it stays outside the result transaction.
            $session = $this->vault->readSecret('orbit-control-inputs', $reference);
            if ($session === '') {
                throw new ResourceOperationException('operation.result_invalid', 'The renewed session is missing from the vault.', 422);
            }
            $result = ['environment_id' => ValidatedData::string($raw['environment_id']), 'admin_session_expires_at' => Carbon::parse(ValidatedData::string($raw['expires_at']))->toIso8601String()];
        } elseif (in_array($status, ['failed', 'interrupted'], true)) {
            $code = $raw['error_code'] ?? null;
            $code = is_string($code) && preg_match('/\Aconn\.[a-z_]{1,80}\z/D', $code) === 1 ? $code : 'conn.renewal_failed';
            $data['error_code'] = $code;
            $result = ['error_code' => $code];
        }

        return $this->record($operation, $data, $result, $raw, $session, $reference);
    }

    public function applyReceipt(Operation $operation): void
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        $status = ValidatedData::string($outcome['status'] ?? null);
        if (! RustReceiptPlan::owns($operation) || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('conn.renewal_receipt_invalid');
        }
        $data = [...(new EngineRun($operation->id, [],
            ValidatedData::integer($engine['started_ms'] ?? null), ValidatedData::integer($engine['finished_ms'] ?? null)))->times(),
            'status' => $status];
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', ConnRenewalPlan::Step)->sole();
        $session = null;
        $result = [];
        $raw = [];
        $validationError = null;
        if ($step->status === 'done' || $status === 'succeeded') {
            try {
                [$session, $raw] = $this->validateReceipt($operation, $step);
            } catch (T3ServerException $error) {
                $validationError = $error->errorCode;
            } catch (\InvalidArgumentException|\JsonException|RuntimeException) {
                $validationError = 'conn.renewal_receipt_invalid';
            }
        }
        if ($status === 'succeeded') {
            if ($raw === []) {
                $data['error_code'] = $validationError ?? 'conn.renewal_receipt_invalid';
            } else {
                $result = ['environment_id' => $raw['environment_id'], 'admin_session_expires_at' => Carbon::parse($raw['expires_at'])->toIso8601String()];
            }
        } elseif ($status === 'failed') {
            $data['error_code'] = ($outcome['timed_out'] ?? false) === true ? 'operation.timed_out'
                : (in_array($step->error_code, ['conn.issue_outcome_unknown', 'conn.session_issued', 'conn.environment_changed', 'conn.binary_untrusted'], true)
                    ? $step->error_code : 'conn.session_issue_failed');
        }
        if (isset($data['error_code'])) {
            $data['status'] = 'failed';
            $result = ['error_code' => $data['error_code']];
        }
        $this->record($operation, $data, $result, $raw, $session, null, $step);
    }

    /** @return array{string, array{environment_id:string, expires_at:string, server_version:string}} */
    private function validateReceipt(Operation $operation, OperationEngineStep $step): array
    {
        if ($step->status !== 'done' || $step->action !== ConnRenewalPlan::Action || $step->node_id !== $operation->node_id
            || $step->first_order_expires_ms === null || $step->target !== (string) $operation->node_id) {
            throw new RuntimeException('conn.renewal_receipt_invalid');
        }
        $receipt = ValidatedData::object(json_decode(ValidatedData::string($step->output), true, flags: JSON_THROW_ON_ERROR));
        if (! is_string($receipt['session_id'] ?? null) || ! Str::isUuid($receipt['session_id'])
            || ($receipt['scopes'] ?? null) !== IssueConnPairingAction::Scopes) {
            throw new RuntimeException('conn.renewal_receipt_invalid');
        }
        $private = ValidatedData::object(json_decode(ExecutorOrderSigner::fromConfig()->open(
            ValidatedData::string($receipt['sealed'] ?? null)), true, flags: JSON_THROW_ON_ERROR));
        $token = ValidatedData::string($private['token'] ?? null);
        $expires = ValidatedData::string($private['expires_at'] ?? null);
        if ($token === '' || strlen($token) > 4096 || preg_match('/[\x00-\x1f\x7f]/', $token) === 1
            || preg_match('/\A\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\z/D', $expires) !== 1) {
            throw new RuntimeException('conn.renewal_receipt_invalid');
        }
        $intent = ValidatedData::object($operation->input['intent']);
        $url = ValidatedData::string($intent['url']);
        $server = app(T3ServerClient::class);
        $descriptor = $server->describe($url);
        if ($descriptor->environmentId !== $intent['environment_id']) {
            throw new T3ServerException('conn.environment_mismatch', 'The server no longer serves the admitted environment.', 409);
        }
        $verified = $server->session($url, $token);
        // Conn reports effective access. The sealed issuance receipt separately proves the requested scope list.
        if (array_diff(RegisterConnEnvironmentAction::REQUIRED_SCOPES, $verified->scopes) !== [] || ! $verified->expiresAt->isFuture()
            || ! $verified->expiresAt->equalTo(Carbon::parse($expires))) {
            throw new T3ServerException('conn.renewal_receipt_invalid', 'The renewed session does not match the signed receipt.', 422);
        }

        return [$token, ['environment_id' => $descriptor->environmentId, 'expires_at' => $expires, 'server_version' => $descriptor->serverVersion]];
    }

    /** @param array<string,mixed> $data
     * @param  array<string,mixed>  $result
     * @param  array<string,mixed>  $raw
     */
    private function record(Operation $operation, array $data, array $result, array $raw, #[SensitiveParameter] ?string $session, ?string $reference, ?OperationEngineStep $step = null): Operation
    {
        $recorded = null;
        $projected = DB::transaction(function () use ($operation, $data, $result, $raw, $session, $step, &$recorded): Operation {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            $this->direct->assertRun($operation, ValidatedData::string($data['run_id']));
            $wasTerminal = $operation->status->terminal();
            $environment = ConnEnvironment::query()->lockForUpdate()->find($operation->target_id);
            $matches = $environment !== null && $environment->instance_id === $operation->input['instance_id'];
            if ($step !== null) {
                if ($wasTerminal) {
                    return $operation;
                }
                $intent = ValidatedData::object($operation->input['intent']);
                $matches = $matches && $environment->environment_id === $intent['environment_id']
                    && $environment->url === $intent['url'] && $environment->cleanup_version === $operation->input['cleanup_version'];
                if (! $matches && $data['status'] === 'succeeded') {
                    $data['status'] = 'failed';
                    $data['error_code'] = 'conn.environment_changed';
                    $result = ['error_code' => 'conn.environment_changed'];
                }
                if ($session !== null && $data['status'] !== 'succeeded') {
                    ConnOwedGatewayRevoke::query()->create([
                        'environment_id' => $raw['environment_id'], 'url' => ValidatedData::string($intent['url']),
                        'admin_session' => $session, 'admin_session_expires_at' => Carbon::parse(ValidatedData::string($raw['expires_at'])),
                    ]);
                }
                $step->forceFill(['output' => null])->save();
            }
            $projected = $this->direct->project($operation, [...$data, 'result' => $result], $result);
            if ($wasTerminal || $environment === null || ! $matches) {
                return $projected;
            }
            if ($session !== null && $data['status'] === 'succeeded') {
                $environment->fill(['admin_session' => $session, 'admin_session_expires_at' => Carbon::parse(ValidatedData::string($raw['expires_at'])),
                    'server_version' => ValidatedData::string($raw['server_version']), 'registered_at' => Carbon::now(),
                    'cleanup_version' => $environment->cleanup_version + 1, 'renewal_error_code' => null, 'renewal_checked_at' => Carbon::now()])->save();
                $recorded = $environment;
            } elseif (isset($result['error_code'])) {
                $environment->fill(['renewal_error_code' => $result['error_code'], 'renewal_checked_at' => Carbon::now()])->save();
            }

            return $projected;
        });

        if ($reference !== null) {
            try {
                $this->mutations->deleteSecret('orbit-control-inputs', $reference);
            } catch (Throwable $error) {
                Log::warning('conn.renewal_vault_cleanup_failed', ['operation_id' => $operation->id, 'exception' => $error::class]);
            }
        }
        if ($recorded instanceof ConnEnvironment) {
            try {
                app(AdmitConnCleanupAction::class)->execute($recorded, Node::query()->findOrFail($recorded->node_id));
            } catch (ResourceOperationException $error) {
                // A pairing that still uses the old session holds the cleanup; that pairing's end admits it (/reference/conn#owed-work).
                Log::info('conn.cleanup_deferred', ['environment_id' => $recorded->environment_id, 'error_code' => $error->errorCode]);
            }
            // Held sessions that waited on this Gateway session renew now (/reference/conn#held-sessions).
            app(ConnHeldSessions::class)->renewDue($recorded);
        }

        return $projected;
    }

    /** @param array<string,mixed> $raw */
    private function reference(Operation $operation, array $raw): string
    {
        $intent = ValidatedData::object($operation->input['intent']);
        $session = $raw['gateway_session'] ?? null;
        $key = is_array($session) ? ($session['key'] ?? null) : null;
        $expires = $raw['expires_at'] ?? null;
        if (($raw['outcome'] ?? null) !== 'succeeded' || ! is_array($session) || ($session['vault'] ?? null) !== 'orbit-control-inputs' || ! is_string($key)
            || preg_match('/'.self::SessionKey.'/D', $key) !== 1 || ! str_ends_with($key, '-gateway-'.ValidatedData::integer($intent['instance_id']).'-token')
            || ($raw['environment_id'] ?? null) !== $intent['environment_id'] || ! is_string($raw['server_version'] ?? null)
            || ! is_string($expires) || preg_match('/\A\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\z/D', $expires) !== 1) {
            throw new ResourceOperationException('operation.result_invalid', 'The renewal report does not match its intent.', 422);
        }

        return $key;
    }
}

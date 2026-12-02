<?php

declare(strict_types=1);

namespace App\Infrastructure\Executor;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\Node;
use App\Models\Operation;
use JsonException;
use RuntimeException;

/**
 * Reads what a Node's executor did with one signed power order, from its journal, when the Gateway heard no result by the deadline
 * (ADR 0266, "Reconcile by the journal"). It only reads: it sends no order and cannot act. The executor writes the order's `seen`
 * record when it accepts the order, before it waits for the target's lock, then `open` before its action and `done` after it; an
 * order that expired while it waited ends `done` with `executor.order_expired` and never acts. So once the Node's own clock is past
 * the order's expiry the journal's answer is final: a done record is the order's result, and no record means the Node never acted
 * and never will. An executor that predates the accept record leaves no marker file; its journal proves absence only for an order
 * that expired before the running executor process started: the process that held it in memory is gone, and a new process refuses
 * it as expired. So an order stranded under an old executor settles once the executor restarts, as the rollout of a new build does.
 * No journal can prove absence once it may have compacted the order's done record away.
 */
final readonly class ExecutorJournalLookup
{
    public const string Path = '/var/lib/orbit/executor/journal';

    /** The executor creates this file at start when it writes the accept record before the target's lock. */
    public const string AcceptMarker = '/var/lib/orbit/executor/journal.accepts';

    public const string Unit = 'orbit-executor.service';

    /** The executor keeps done records this long (DONE_RETENTION_MS); an older order's absence proves nothing. */
    public const int RetentionMs = 86_400_000;

    /** The Node has not finished the order yet, or its clock has not passed the order's expiry: ask again later. */
    public const string Open = 'open';

    /** The Node's journal has no record of the order, and the order has expired there: the Node never acted. */
    public const string Absent = 'absent';

    private const float TimeoutSeconds = 5.0;

    private const int ConnectTimeoutSeconds = 2;

    public function __construct(private SshExecutor $ssh, private SshKeyProvider $keys, private KnownHostsStore $knownHosts) {}

    /**
     * The order's result line as the executor would have sent it, or Open, or Absent. `$publishedAtMs` bounds the order's expiry from
     * above; `$signedSinceMs`, when the signing time is known only to lie between two bounds, bounds its age from below for retention.
     *
     * @return array<string, mixed>|self::Open|self::Absent
     *
     * @throws RuntimeException when the Node cannot be read.
     */
    public function find(Operation $operation, string $action, int $publishedAtMs, ?int $signedSinceMs = null): array|string
    {
        return $this->lookup($operation, $action, (string) $operation->id, $publishedAtMs + ExecutorOrderSigner::ExpiresAfterMs, $signedSinceMs ?? $publishedAtMs);
    }

    /**
     * Reads one issued engine step by its exact order identity and expiry.
     *
     * @return array<string, mixed>|self::Open|self::Absent
     */
    public function findStep(Operation $operation, string $action, string $step, string $nonce, int $expiresMs, int $signedMs): array|string
    {
        return $this->lookup($operation, $action, "{$operation->id}:{$step}", $expiresMs, $signedMs, $nonce);
    }

    /** @return array<string, mixed>|self::Open|self::Absent */
    private function lookup(Operation $operation, string $action, string $identity, int $expiresAt, int $signedMs, ?string $nonce = null): array|string
    {
        $node = $operation->node_id === null ? null : Node::query()->find($operation->node_id);
        if ($node === null || ! is_string($node->wireguard_ip) || $node->wireguard_ip === '') {
            throw new RuntimeException('The Operation has no reachable Node.');
        }
        $key = sprintf('"operation":"%s","action":"%s","target":"%s"', $identity, $action, $operation->target_id);
        $result = $this->ssh->execute(new SshConnection($node->wireguard_ip, $node->user, 22, $this->keys->privateKeyPath(), $this->knownHosts->path(),
            connectTimeout: self::ConnectTimeoutSeconds),
            new RemoteCommand(['sudo', '-n', 'sh', '-c', 'date +%s%3N && { test -e "$3" && echo accepts || echo legacy; }'
                    .' && { s=$(systemctl show -p ExecMainStartTimestamp --value "$4"); [ -n "$s" ] && [ "$(systemctl show -p MainPID --value "$4")" != 0 ]'
                    .' && date -d "$s" +%s%3N || echo 0; } && { grep -F -- "$1" "$2" || [ $? -eq 1 ]; }',
                'orbit-executor-journal', $key, self::Path, self::AcceptMarker, self::Unit],
                maxOutputBytes: 262_144, timeout: self::TimeoutSeconds));
        if (! $result->succeeded() || $result->truncated) {
            throw new RuntimeException('The Node executor journal could not be read.');
        }
        $lines = explode("\n", trim($result->stdout));
        $nodeNow = (string) array_shift($lines);
        $marker = array_shift($lines);
        // When the running executor process started, by the Node's clock (second precision, rounded down); 0 when it does not run.
        $startedAt = (string) array_shift($lines);
        if (preg_match('/\A[0-9]{13}\z/D', $nodeNow) !== 1 || ! in_array($marker, ['accepts', 'legacy'], true)
            || preg_match('/\A(0|[0-9]{13})\z/D', $startedAt) !== 1) {
            throw new RuntimeException('The Node did not report its clock.');
        }
        $open = false;
        foreach ($lines as $line) {
            try {
                $record = json_decode($line, true, flags: JSON_THROW_ON_ERROR);
            } catch (JsonException) {
                if ($nonce !== null && $line !== '') {
                    throw new RuntimeException('The Node returned an unreadable executor journal record.');
                }

                continue;
            }
            if (! is_array($record) || ($record['operation'] ?? null) !== $identity || ($record['action'] ?? null) !== $action
                || ($record['target'] ?? null) !== (string) $operation->target_id) {
                continue;
            }
            if ($nonce !== null && ($record['nonce'] ?? null) !== $nonce) {
                throw new RuntimeException('The Node returned an executor journal record for a different order.');
            }
            if (($record['record'] ?? null) === 'done' && is_array($outcome = $record['outcome'] ?? null)) {
                return self::reply($record, $outcome);
            }
            if ($nonce !== null && ! in_array($record['record'] ?? null, ['seen', 'open', 'note'], true)) {
                throw new RuntimeException('The Node returned an invalid executor journal record.');
            }
            $open = $open || $nonce !== null || in_array($record['record'] ?? null, ['seen', 'open'], true);
        }
        if ($open || (int) $nodeNow <= $expiresAt) {
            return self::Open;
        }
        $outlived = (int) $startedAt > $expiresAt;
        if (! ($marker === 'accepts' || $outlived) || (int) $nodeNow - $signedMs >= self::RetentionMs) {
            throw new RuntimeException('The Node executor journal cannot prove that the order never acted.');
        }

        return self::Absent;
    }

    /**
     * The executor's own reply for a done record: the outcome beside the order's key, `slept` reported as `done`.
     *
     * @param  array<string, mixed>  $record
     * @param  array<mixed>  $outcome
     * @return array<string, mixed>
     */
    private static function reply(array $record, array $outcome): array
    {
        $status = ($outcome['status'] ?? null) === 'slept' ? 'done' : ($outcome['status'] ?? null);

        return [...$outcome, 'operation' => $record['operation'], 'action' => $record['action'], 'target' => $record['target'],
            'status' => $status, 'repeat' => true];
    }
}

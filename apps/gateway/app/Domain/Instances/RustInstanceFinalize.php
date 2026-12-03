<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Str;
use RuntimeException;

/** Binds the reserved checkout and projects the receipt result through ordinary Finalize. */
final readonly class RustInstanceFinalize
{
    private const array Actions = ['git.checkout', 'git.worktree.read', 'incus.instance.read', 'hostname.ensure',
        'file.read', 'file.ensure', 'systemd.unit.signal', 'systemd.unit.restart', 'http.probe'];

    private const array Features = ['git.checkout.guarded_rename', 'git.worktree.counts_only',
        'hostname.ensure_at', 'file.read_at', 'file.read_content', 'systemd.unit.signal_at',
        'systemd.unit.restart_at', 'http.probe.at', 'http.probe.body', 'http.probe.guest_exec'];

    public function __construct(private RustReceiptPlan $receipts, private MachineBus $bus) {}

    /** @param array<string, mixed> $input
     * @return array{commit: string, branch: string, steps: array<string, array<string, mixed>>}|null
     */
    public function prepare(int $node, array $input): ?array
    {
        $branch = ValidatedData::object($input['branch']);
        $runtime = ValidatedData::object($input['container']);
        $machine = ValidatedData::object($input['machine_name']);
        $instance = ValidatedData::integer($input['instance_id']);
        if (($branch['mode'] ?? null) !== 'rename'
            || ($runtime['project'] ?? null) !== 'orbit-instances'
            || ($runtime['name'] ?? null) !== 'instance-'.$instance
            || ! $this->receipts->available(InstanceFinalize::Kind, $node, self::Actions, self::Features)) {
            return null;
        }
        $container = ['project' => $runtime['project'], 'name' => $runtime['name']];
        $at = ['instance' => $container];
        $git = [...$at, 'user' => 'agent'];
        $hostsRead = ['path' => '/etc/hosts', 'at' => $at];
        $facts = $this->receipts->read($node, [
            'checkout' => ['git.worktree.read', ['at' => $git, 'worktree' => $runtime['workspace'], 'counts_only' => true]],
            'guest' => ['incus.instance.read', [...$container, 'timeout_seconds' => 3]],
            'hosts' => ['file.read', [...$hostsRead, 'content' => ['offset' => 0, 'length' => 32768]]],
        ]);
        $guestConfig = ValidatedData::object($facts['guest']['config'] ?? []);
        if ($facts === null || ($facts['checkout']['state'] ?? null) !== 'present'
            || ($facts['checkout']['branch_exists'] ?? false) !== true
            || ($facts['checkout']['branch'] ?? null) !== $branch['from']
            || ($facts['checkout']['toplevel'] ?? null) !== $runtime['workspace']
            || ! is_string($commit = $facts['checkout']['head'] ?? null) || preg_match('/^[a-f0-9]{40}$/D', $commit) !== 1
            || ($facts['guest']['status'] ?? null) !== 'Running'
            || ! is_string($uuid = ($guestConfig['volatile.uuid'] ?? null))
            || ! Str::isUuid($uuid)
            || ($facts['hosts']['type'] ?? null) !== 'file'
            || ! is_string($hostsHash = $facts['hosts']['sha256'] ?? null)
            || ! is_int($size = $facts['hosts']['size'] ?? null)
            || ! is_string($encoded = data_get($facts['hosts'], 'content.base64'))
            || ($contents = base64_decode($encoded, true)) === false || strlen($contents) !== $size) {
            return null;
        }
        $hostname = ValidatedData::string($machine['hostname']);
        $pretty = ValidatedData::string($machine['pretty']);
        $destination = ValidatedData::string($branch['to']);
        $source = ValidatedData::string($branch['from']);
        $hosts = self::hosts($contents, $hostname, $container['name']);
        $probe = ['at' => $at, 'guest_exec' => true, 'url' => 'http://127.0.0.1:'.InstanceHostIntent::T3Port.'/.well-known/t3/environment',
            'budget_ms' => 1_500, 'answer' => 'body'];
        $unit = ['at' => $at, 'unit' => InstanceContainer::T3Unit];

        return ['commit' => $commit, 'branch' => $destination, 'steps' => [
            'rename-branch' => ['action' => 'git.checkout',
                'input' => ['at' => $git, 'worktree' => $runtime['workspace'], 'branch' => $destination,
                    'guarded_rename' => ['source' => $source, 'expected_commit' => $commit,
                        'instance_uuid' => $uuid, 'transaction' => Str::uuid()->toString()]],
                'receipt_expect' => ['head' => $commit, 'branch' => $destination]],
            'hostname' => ['action' => 'hostname.ensure', 'input' => ['at' => $at, 'hostname' => $hostname]],
            'check-hosts' => ['action' => 'file.read', 'input' => $hostsRead,
                'expect' => ['state' => 'present', 'type' => 'file', 'sha256' => $hostsHash]],
            ...($hosts === $contents ? [] : ['hosts' => self::file($at, '/etc/hosts', $hosts)]),
            'machine-info' => self::file($at, '/etc/machine-info', InstanceMachineName::machineInfo($pretty)),
            'instance-file' => self::file($at, InstanceContainer::InstanceFile, ValidatedData::string($input['instance_file'])),
            'signal-reload' => ['action' => 'systemd.unit.signal', 'input' => [...$unit, 'budget_ms' => 2_000, 'signal' => 'SIGHUP'],
                'receipt_expect' => ['state' => 'delivered', 'signal' => 'SIGHUP'], 'optional' => true],
            'verify-reload' => ['action' => 'http.probe', 'input' => $probe, 'expect' => ['finalize_label' => $pretty], 'optional' => true],
            'restart' => ['action' => 'systemd.unit.restart', 'input' => [...$unit, 'budget_ms' => 25_000],
                'receipt_expect' => ['state' => 'restarted']],
            'verify-restart' => ['action' => 'http.probe', 'input' => $probe, 'expect' => ['finalize_label' => $pretty]],
        ]];
    }

    /** @param array<string, array<string, mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->receipts->bind($operation, $steps);
    }

    public function nudge(int $id): void
    {
        $this->bus->publishStart($id);
    }

    public function settle(Operation $operation): void
    {
        if ($operation->kind !== InstanceFinalize::Kind || $operation->status->terminal() || ! RustReceiptPlan::owns($operation)) {
            return;
        }
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
        if ($outcome === []) {
            return;
        }
        $status = ValidatedData::string($outcome['status']);
        if ($operation->lock_key !== OperationStore::lockKey('instance', $operation->target_id)
            || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
            throw new RuntimeException('engine.finalize_outcome_invalid');
        }
        $step = ValidatedData::nullableString($outcome['failed_step'] ?? null);
        $finalize = app(InstanceFinalize::class);
        if ($status !== 'succeeded') {
            $code = match (true) {
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                $status === 'cancelled' => 'operation.cancelled',
                $step === 'rename-branch' => 'instance.container_checkout_failed',
                default => 'instance.names_failed',
            };
            $finalize->close($operation, null, $code, 'names');

            return;
        }
        $rename = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'rename-branch')
            ->where('action', 'git.checkout')->where('status', 'done')->sole();
        $checkout = ValidatedData::object(json_decode($rename->output ?? '', true));
        $label = ValidatedData::object($engine['finalize_result'] ?? []);
        $intent = ValidatedData::object($operation->input['rust_checkout'] ?? []);
        if (($checkout['branch'] ?? null) !== ($intent['branch'] ?? null) || ($checkout['head'] ?? null) !== ($intent['commit'] ?? null)
            || ! is_string($checkout['branch'] ?? null) || ! is_string($checkout['head'] ?? null)
            || ! is_int($label['restart_ms'] ?? null) || ! is_bool($label['reloaded'] ?? null)) {
            throw new RuntimeException('engine.finalize_outcome_invalid');
        }
        $finalize->close($operation, ['branch' => $checkout['branch'], 'commit' => $checkout['head'], ...$label], null, null);
    }

    /** @param array{instance: array{project: string, name: string}} $at
     * @return array<string, mixed>
     */
    private static function file(array $at, string $path, string $content): array
    {
        return ['action' => 'file.ensure', 'input' => ['at' => $at, 'state' => 'file', 'path' => $path,
            'content' => ['blob' => ['base64' => base64_encode($content)]], 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644']]];
    }

    /** Change the first machine line while retaining the guest's other host entries. */
    public static function hosts(string $current, string $hostname, string $container): string
    {
        $first = explode('.', $hostname, 2)[0];
        $machine = '127.0.1.1'."\t".implode(' ', array_unique([$hostname, $first, $container]));
        $lines = $current === '' ? [] : explode("\n", str_ends_with($current, "\n") ? substr($current, 0, -1) : $current);
        foreach ($lines as $offset => $line) {
            if (preg_match('/^\s*127\.0\.1\.1(?:\s|$)/D', $line) === 1) {
                $lines[$offset] = $machine;

                return implode("\n", $lines)."\n";
            }
        }

        return implode("\n", [$machine, ...$lines])."\n";
    }
}

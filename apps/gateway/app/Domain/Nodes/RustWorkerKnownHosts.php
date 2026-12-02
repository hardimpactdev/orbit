<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\Engine;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Illuminate\Container\Attributes\Scoped;
use LogicException;

/**
 * The owner of a single, isolated first-pin publication bound by the ordinary Node update observer.
 *
 * @phpstan-type PublicationPlan array{worker_id:int,group:string,uid:int,gid:int,previous_digest:string,signer_sha256:string,expires_ms:int}
 */
#[Scoped]
final class RustWorkerKnownHosts
{
    public const string Kind = 'node.worker_known_hosts';

    public const string Plan = 'worker_known_hosts.first_pin.v1';

    private const string Path = '/home/orbit/.ssh/known_hosts';

    private const array Writers = [self::Kind, 'node.add'];

    private ?Node $pinNode = null;

    /** @var PublicationPlan|null */
    private ?array $plan = null;

    private bool $bound = false;

    public function __construct(
        private readonly ManagedNodeEligibility $managed,
        private readonly NodeReadBus $bus,
        private readonly RustEngineWorker $worker,
        private readonly Engine $engine,
    ) {}

    /** @param array<string, string> $pin */
    public function update(Node $node, array $pin, ?Node $caller): void
    {
        if ($caller === null || $node->id !== config()->integer('orbit.rust_worker_known_hosts.pin_node_id')
            || $caller->id !== config()->integer('orbit.rust_worker_known_hosts.caller_node_id')) {
            $node->update($pin);

            return;
        }

        $this->plan = $this->qualify($node, $caller);
        $this->pinNode = $node;
        try {
            $node->update($pin);
            if (! $this->bound) {
                throw new LogicException('The first-pin observer did not bind its publication.');
            }
        } finally {
            $this->pinNode = null;
            $this->plan = null;
            $this->bound = false;
        }
    }

    /** @param array{control_node_id:int,known_hosts_content:string,digest:string} $intent */
    public function bind(?Node $changed, array $intent, OperationStore $store): ?Operation
    {
        if ($changed === null || $changed !== $this->pinNode || $this->plan === null) {
            return null;
        }
        $worker = $intent['control_node_id'];
        if ($this->bound || $worker !== $this->plan['worker_id'] || strlen($intent['known_hosts_content']) > 1_000_000) {
            throw self::ineligible();
        }
        $operation = $store->create(self::Kind, 'node', $worker, $worker, ['intent' => $intent, 'worker_known_hosts' => $this->plan],
            'node-pins', null, lockKey: self::hold($worker), prepareNativeStart: false);
        $this->engine->bindRustReceiptPlan($operation, self::Plan, [
            new StepSpec('write-known-hosts', $worker, 'file.ensure', (string) $worker, resendMs: 10_000, success: 'applied'),
            new StepSpec('verify-known-hosts', $worker, 'file.read', (string) $worker, ['write-known-hosts'], resendMs: 10_000, success: 'output'),
        ], $this->plan['expires_ms']);
        $this->bound = true;

        return $operation;
    }

    public static function hold(int $worker): string
    {
        return OperationStore::lockKey('worker_known_hosts', $worker);
    }

    /** @return PublicationPlan */
    private function qualify(Node $pin, Node $caller): array
    {
        // The private runner supplies this evidence after independently inspecting the worker file and settling
        // all native writers. Its exclusive mutation window must continue through terminal proof.
        $path = config()->string('orbit.rust_worker_known_hosts.scope_file');
        $mode = $path !== '' && ! is_link($path) && is_file($path) ? fileperms($path) : false;
        $raw = $mode !== false && ($mode & 0077) === 0 ? @file_get_contents($path, length: 4097) : false;
        $scope = is_string($raw) && strlen($raw) <= 4096 ? json_decode($raw, true) : null;
        $now = Engine::nowMs();
        if (! is_array($scope) || ($scope['scope'] ?? null) !== self::Plan || ($scope['pin_node_id'] ?? null) !== $pin->id
            || ($scope['caller_node_id'] ?? null) !== $caller->id || ! is_int($scope['worker_id'] ?? null)
            || $pin->id === $caller->id || OperationVersions::admit(self::Kind) !== 1
            || ($scope['path'] ?? null) !== self::Path || ($scope['account'] ?? null) !== 'orbit'
            || ($scope['file_identity_verified'] ?? null) !== true || ($scope['native_writers_settled'] ?? null) !== true
            || ($scope['exclusive_worker_and_repo'] ?? null) !== true
            || ! is_int($scope['swamp_role_id'] ?? null) || ! is_int($scope['host_role_id'] ?? null)
            || ! is_string($scope['worker_ip'] ?? null) || ! is_string($scope['worker_fingerprint'] ?? null)
            || ! is_int($scope['writer_watermark'] ?? null) || $scope['writer_watermark'] < 0
            || ! is_int($scope['expires_ms'] ?? null) || $scope['expires_ms'] < $now + 10_000 || $scope['expires_ms'] > $now + 600_000
            || ! is_string($scope['group'] ?? null) || ! LinuxUserName::isValid($scope['group'])
            || ! self::accountId($scope['uid'] ?? null) || ! self::accountId($scope['gid'] ?? null)
            || ! self::digest($scope['previous_digest'] ?? null) || ! self::digest($scope['signer_sha256'] ?? null)) {
            throw self::ineligible();
        }
        $worker = Node::query()->find($scope['worker_id']);
        $roles = $worker?->roles()->get()->keyBy('id');
        $swamp = $roles?->get($scope['swamp_role_id']);
        $host = $roles?->get($scope['host_role_id']);
        if ($worker === null || ! $this->managed->convergeable($worker) || $worker->user !== 'orbit'
            || $worker->wireguard_ip !== $scope['worker_ip'] || $worker->ssh_host_fingerprint !== $scope['worker_fingerprint']
            || SwampNode::idOrNull() !== $worker->id || $swamp?->role !== RoleName::Swamp || $swamp->status !== LifecycleStatus::Active
            || $host === null || $host->status !== LifecycleStatus::Active
            || ! in_array('host', NodeExecutorInput::RoleFamilies[$host->role->value] ?? [], true)
            || NodeRole::query()->where('role', RoleName::Swamp)->whereIn('status', [LifecycleStatus::Active, LifecycleStatus::Provisioning])->count() !== 1
            || ReconcileSwampOperations::open(self::Writers, includeReleasedTimeouts: true)->exists()
            || Operation::query()->whereIn('kind', self::Writers)->where('id', '>', $scope['writer_watermark'])->exists()
            || ! $this->worker->supportsReceiptPlan(self::Plan, $scope['signer_sha256'])) {
            throw self::ineligible();
        }
        $actions = $this->bus->capabilities($worker->id, hrtime(true) / 1e9 + 1)['actions'];
        if (! in_array('file.ensure', $actions, true) || ! in_array('file.read', $actions, true) || Engine::nowMs() + 10_000 > $scope['expires_ms']) {
            throw self::ineligible();
        }

        return ['worker_id' => $worker->id, 'group' => $scope['group'], 'uid' => $scope['uid'], 'gid' => $scope['gid'],
            'previous_digest' => $scope['previous_digest'], 'signer_sha256' => $scope['signer_sha256'], 'expires_ms' => $scope['expires_ms']];
    }

    /** @phpstan-assert-if-true int $value */
    private static function accountId(mixed $value): bool
    {
        return is_int($value) && $value > 0 && $value < 4_294_967_295;
    }

    /** @phpstan-assert-if-true string $value */
    private static function digest(mixed $value): bool
    {
        return is_string($value) && preg_match('/\A[0-9a-f]{64}\z/D', $value) === 1;
    }

    private static function ineligible(): ResourceOperationException
    {
        return new ResourceOperationException('node.worker_known_hosts_ineligible', 'The isolated worker known-hosts publication scope is unavailable.', 409);
    }
}

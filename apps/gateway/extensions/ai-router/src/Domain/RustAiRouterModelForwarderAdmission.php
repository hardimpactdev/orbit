<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Routes\RouteHostSteps;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;

final readonly class RustAiRouterModelForwarderAdmission
{
    private const array Files = [
        'forwarder-unit' => '/etc/systemd/system/'.AiRouterModelForwarder::Unit,
        'table-unit' => '/etc/systemd/system/'.AiRouterModelForwarder::TableUnit,
        'caddyfile' => AiRouterModelForwarder::Directory.'/Caddyfile',
        'ruleset' => AiRouterModelForwarder::Directory.'/forwarder.nft',
    ];

    private const array Directories = [
        'configuration' => AiRouterModelForwarder::Directory,
        'service-state' => '/var/lib/orbit-ai-router-forwarder',
    ];

    public function __construct(private RustReceiptPlan $worker, private ManagedNodeEligibility $eligibility, private AiRouterModelForwarder $forwarder) {}

    /**
     * The guard-off withdrawal only needs the router's listener read. The forwarder worker advertisement gates admission.
     *
     * @param  array<string,mixed>  $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(Node $router, Node $node, array $intent): ?array
    {
        if (($intent['state'] ?? null) !== 'absent' || data_get($intent, 'forwarder.state') !== 'absent'
            || ! $this->eligibility->allows($router) || ! $this->eligibility->allows($node)
            || ! $this->worker->available(AiRouterModelForwarder::Kind, $router->id, ['tcp.listen.read'], [])
            || ! $this->worker->available(AiRouterModelForwarder::Kind, $node->id, [
                'account.ensure', 'account.read', 'file.ensure', 'file.read', 'nft.table.ensure', 'systemd.manager.ensure',
                'systemd.unit.ensure', 'tcp.connect.read', 'tcp.listen.read', 'ufw.ensure_rule',
            ], ['file.ensure.path_guard', 'systemd.manager.ensure_force', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced'])) {
            return null;
        }

        $routerLive = $this->worker->read($router->id, ['guard' => ['tcp.listen.read', ['port' => AiRouterTaskGuard::Port]]]);
        if (($routerLive['guard']['state'] ?? null) !== 'idle') {
            return null;
        }

        $reads = ['account' => ['account.read', ['user' => AiRouterModelForwarder::User]]];
        foreach (self::Files + self::Directories as $name => $path) {
            $reads[$name] = ['file.read', ['path' => $path]];
        }
        $live = $this->worker->read($node->id, $reads);

        return $live === null ? null : $this->withdrawal($router, $node, $intent, $live);
    }

    /**
     * Freeze guarded file revisions and the Node that supplies each observation before binding the withdrawal.
     *
     * @param  array<string,mixed>  $intent
     * @param  array<string,mixed>  $live
     * @return array<string,array<string,mixed>>|null
     */
    public function withdrawal(Node $router, Node $node, array $intent, array $live): ?array
    {
        $bridge = data_get($intent, 'forwarder.bridge');
        $address = data_get($intent, 'forwarder.address');
        $source = $node->wireguard_ip;
        $guard = $router->wireguard_ip;
        if (($intent['state'] ?? null) !== 'absent' || data_get($intent, 'forwarder.state') !== 'absent'
            || $router->id === $node->id || ! is_string($bridge) || preg_match('/\A[A-Za-z0-9][A-Za-z0-9_.-]{0,14}\z/D', $bridge) !== 1
            || ! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || ! is_string($source) || filter_var($source, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || ! is_string($guard) || filter_var($guard, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || $source === $guard) {
            return null;
        }

        $user = AiRouterModelForwarder::User;
        $account = $live['account'] ?? null;
        if (! is_array($account)) {
            return null;
        }
        $uid = is_int($account['uid'] ?? null) && $account['uid'] > 0 ? $account['uid'] : null;
        if ($account !== ['state' => 'absent'] && (($account['state'] ?? null) !== 'present'
            || ($account['user'] ?? null) !== $user || ($account['group'] ?? null) !== $user || $uid === null)) {
            return null;
        }
        $accountPresent = ($account['state'] ?? null) === 'present';
        $remove = [];
        $verifyAbsent = [];
        foreach (self::Files as $name => $path) {
            $file = $live[$name] ?? [];
            $verifyAbsent['verify-'.$name] = $this->absentPath($node->id, $path);
            if ($file === ['state' => 'absent']) {
                continue;
            }
            if (! is_array($file) || ($file['state'] ?? null) !== 'present' || ($file['type'] ?? null) !== 'file'
                || ($file['uid'] ?? null) !== 0 || ($file['gid'] ?? null) !== 0 || ($file['mode'] ?? null) !== '0644'
                || ! is_string($sha = $file['sha256'] ?? null) || preg_match('/\A[0-9a-f]{64}\z/D', $sha) !== 1) {
                return null;
            }
            $remove['remove-'.$name] = ['node' => $node->id, 'action' => 'file.ensure',
                'input' => [...RouteHostSteps::absent($path), 'from_revision' => ['sha256' => $sha, 'uid' => 0, 'gid' => 0, 'mode' => '0644']]];
        }
        foreach (self::Directories as $name => $path) {
            $directory = $live[$name] ?? [];
            $verifyAbsent['verify-'.$name] = $this->absentPath($node->id, $path);
            if ($directory === ['state' => 'absent']) {
                continue;
            }
            $owner = $name === 'configuration' ? 0 : $uid;
            if ($owner === null || ! is_array($directory) || ($directory['state'] ?? null) !== 'present'
                || ($directory['type'] ?? null) !== 'directory' || ($directory['uid'] ?? null) !== $owner) {
                return null;
            }
            $remove['remove-'.$name] = ['node' => $node->id, 'action' => 'file.ensure',
                'input' => [...RouteHostSteps::absent($path), 'recursive' => $name === 'service-state']];
        }

        $rule = $this->forwarder->rule($bridge, $address)->shape;
        $ssh = $this->connection($node->id, $source, $guard.':22', ['connected']);

        return [
            'guard-port-idle' => ['node' => $router->id, 'action' => 'tcp.listen.read',
                'input' => ['port' => AiRouterTaskGuard::Port], 'expect' => ['state' => 'idle']],
            'router-ssh-before' => $ssh,
            'withdraw-forwarder-rule' => ['node' => $node->id, 'action' => 'ufw.ensure_rule', 'input' => [
                'route' => false, 'action' => $rule->action, 'source' => $rule->source, 'destination' => $rule->destination,
                'port' => $rule->port, 'protocol' => $rule->protocol, 'comment' => $rule->comment, 'interface_in' => $bridge, 'ensure' => 'absent',
            ]],
            'stop-forwarder' => $this->stop($node->id, AiRouterModelForwarder::Unit),
            'stop-table-unit' => $this->stop($node->id, AiRouterModelForwarder::TableUnit),
            'withdraw-table' => ['node' => $node->id, 'target' => $node->id.':'.AiRouterModelForwarder::TableScope,
                'action' => 'nft.table.ensure', 'input' => ['family' => 'inet', 'table' => AiRouterModelForwarder::Table, 'state' => 'absent']],
            ...$remove,
            'reload-unit-manager' => ['node' => $node->id, 'action' => 'systemd.manager.ensure', 'input' => [
                'reloaded' => true, 'force' => true, 'budget_ms' => 30_000,
            ]],
            ...($accountPresent ? ['remove-forwarder-account' => ['node' => $node->id, 'action' => 'account.ensure',
                'input' => ['state' => 'absent', 'user' => $user, 'group' => $user]]] : []),
            ...$verifyAbsent,
            'verify-forwarder-account' => ['node' => $node->id, 'action' => 'account.read', 'input' => ['user' => $user],
                'expect' => ['state' => 'absent']],
            'verify-forwarder-idle' => ['node' => $node->id, 'action' => 'tcp.listen.read',
                'input' => ['address' => $address.':'.AiRouterModelForwarder::Port], 'expect' => ['state' => 'idle']],
            'router-ssh-after' => $ssh,
            'guard-refused-after' => $this->connection($node->id, $source, $guard.':'.AiRouterTaskGuard::Port, ['timed_out', 'refused']),
        ];
    }

    /** @param list<string> $states
     * @return array<string,mixed>
     */
    private function connection(int $node, string $source, string $destination, array $states): array
    {
        return ['node' => $node, 'action' => 'tcp.connect.read', 'input' => [
            'source' => $source, 'destination' => $destination, 'budget_ms' => 5000,
        ], 'expect' => [], 'expect_one_of' => ['state' => $states]];
    }

    /** @return array<string,mixed> */
    private function stop(int $node, string $unit): array
    {
        return ['node' => $node, 'action' => 'systemd.unit.ensure', 'input' => [
            'unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 30_000,
        ]];
    }

    /** @return array<string,mixed> */
    private function absentPath(int $node, string $path): array
    {
        return ['node' => $node, 'action' => 'file.read', 'input' => ['path' => $path], 'expect' => ['state' => 'absent']];
    }
}

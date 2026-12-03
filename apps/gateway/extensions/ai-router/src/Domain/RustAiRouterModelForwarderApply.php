<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\SwampNode;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\WireGuard\Ipv4Subnet;
use App\Domain\WireGuard\WireGuardAddressAllocator;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Firewall\UfwRuleShape;
use App\Infrastructure\Nodes\NodeAgentFootprint;
use App\Models\Node;
use App\Support\ValidatedData;

final readonly class RustAiRouterModelForwarderApply
{
    private const string ProbeAddress = '169.254.254.2';

    public function __construct(
        private RustReceiptPlan $worker,
        private ManagedNodeEligibility $eligibility,
        private AiRouterTaskGuard $guard,
        private AiRouterModelForwarder $forwarder,
        private AiRouterSecrets $secrets,
        private AiRouterState $state,
    ) {}

    /**
     * Admit the first forwarder only against the exact currently applied guard generation.
     *
     * @param  array<string,mixed>  $intent
     * @return array{witness:int,steps:array<string,array<string,mixed>>}|null
     */
    public function plan(Node $router, Node $node, array $intent): ?array
    {
        $bridge = data_get($intent, 'forwarder.bridge');
        $address = data_get($intent, 'forwarder.address');
        $source = $node->wireguard_ip;
        $guard = $router->wireguard_ip;
        $witnessId = SwampNode::idOrNull();
        $witness = $witnessId === null ? null : Node::query()->find($witnessId);
        if ($witness === null || $witness->status !== LifecycleStatus::Active) {
            return null;
        }
        $witnessIp = $witness->wireguard_ip;
        if (($intent['state'] ?? null) !== 'present' || data_get($intent, 'forwarder.state') !== 'present'
            || ! is_string($bridge) || preg_match('/\A[A-Za-z][A-Za-z0-9_.-]{0,14}\z/D', $bridge) !== 1
            || ! $this->ipv4($address) || ! $this->ipv4($source) || ! $this->ipv4($guard) || ! $this->ipv4($witnessIp)
            || $source === $guard || $source === $witnessIp || $guard === $witnessIp
            || in_array(self::ProbeAddress, [$address, $source, $guard, $witnessIp], true)
            || count(array_unique([$router->id, $node->id, $witness->id])) !== 3
            || Ipv4Subnet::from(WireGuardAddressAllocator::ReservedRange)->contains($witnessIp)
            || ! $this->eligibility->allows($router) || ! $this->eligibility->allows($node) || ! $this->eligibility->allows($witness)
            || $this->guard->forwarders($router) !== [] || ! $this->available($router, $node, $witness)) {
            return null;
        }

        $prior = $this->guard->intent($router, [], false);
        if ($this->guard->appliedDigest($router) !== $this->guard->digest($prior)) {
            return null;
        }
        $guardSha = hash('sha256', ValidatedData::string($prior['caddyfile'] ?? null));
        $credentials = [
            'task-key' => ['path' => AiRouterTaskGuard::Directory.'/task.key', 'sha256' => hash('sha256', $this->secrets->task())],
            'anchor-key' => ['path' => AiRouterTaskGuard::Directory.'/anchor.key',
                'sha256' => hash('sha256', $this->secrets->anchor(rtrim((string) $this->state->routerUrl(), '/')))],
        ];
        $guardConfig = $this->worker->read($router->id, [
            'guard' => ['file.read', ['path' => AiRouterTaskGuard::Directory.'/Caddyfile']],
            'unit' => ['systemd.unit.read', ['unit' => AiRouterTaskGuard::Unit, 'budget_ms' => 1500]],
            'forwarders' => ['ufw.rule.list', ['comment_prefix' => AiRouterTaskGuard::AllowComment.'-node-']],
            ...array_map(static fn (array $input): array => ['file.private.match', $input], $credentials),
        ]);
        if (($guardConfig['guard']['state'] ?? null) !== 'present' || ($guardConfig['guard']['type'] ?? null) !== 'file'
            || ($guardConfig['guard']['sha256'] ?? null) !== $guardSha || ($guardConfig['guard']['uid'] ?? null) !== 0
            || ($guardConfig['unit']['active_state'] ?? null) !== 'active' || ($guardConfig['forwarders']['rules'] ?? null) !== []
            || ($guardConfig['task-key']['matches'] ?? null) !== true || ($guardConfig['anchor-key']['matches'] ?? null) !== true) {
            return null;
        }

        $reads = [
            'bridge' => ['bridge.link.read', ['interface' => $bridge, 'address' => $address]],
            'account' => ['account.read', ['user' => AiRouterModelForwarder::User]],
            'certificate' => ['file.read', ['path' => NodeAgentFootprint::CertificatePath]],
            'config' => ['file.read', ['path' => AiRouterModelForwarder::Directory]],
            'table-unit' => ['file.read', ['path' => '/etc/systemd/system/'.AiRouterModelForwarder::TableUnit]],
            'forwarder-unit' => ['file.read', ['path' => '/etc/systemd/system/'.AiRouterModelForwarder::Unit]],
            'listener' => ['tcp.listen.read', ['address' => $address.':'.AiRouterModelForwarder::Port]],
        ];
        $live = $this->worker->read($node->id, $reads);
        $ifindex = $live['bridge']['ifindex'] ?? null;
        if (($live['bridge']['interface'] ?? null) !== $bridge || ($live['bridge']['address'] ?? null) !== $address
            || ! is_int($ifindex) || $ifindex < 1
            || ($live['certificate']['state'] ?? null) !== 'present' || ($live['certificate']['type'] ?? null) !== 'file'
            || ($live['account']['state'] ?? null) !== 'absent' || ($live['config']['state'] ?? null) !== 'absent'
            || ($live['table-unit']['state'] ?? null) !== 'absent' || ($live['forwarder-unit']['state'] ?? null) !== 'absent'
            || ($live['listener']['state'] ?? null) !== 'idle') {
            return null;
        }

        return ['witness' => $witness->id, 'steps' => $this->steps($router, $node, $witness, $intent, $guardSha, $ifindex, $credentials)];
    }

    private function available(Node $router, Node $node, Node $witness): bool
    {
        $kind = AiRouterModelForwarder::Kind;

        return $this->worker->available($kind, $router->id, ['config.apply', 'file.private.match', 'file.read', 'http.local_bearer.read', 'systemd.unit.read', 'ufw.ensure_rule', 'ufw.rule.list'],
            ['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'ufw.ensure_rule_placed'])
            && $this->worker->available($kind, $witness->id, ['tcp.connect.read'], [])
            && $this->worker->available($kind, $node->id, [
                'account.ensure', 'account.read', 'bridge.link.read', 'config.apply', 'file.create_if_absent', 'file.ensure', 'file.read',
                'http.probe', 'ipv4.address.ensure', 'ipv4.route.ensure', 'netns.ensure', 'nft.counter.read', 'nft.table.ensure',
                'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read', 'tcp.connect.read', 'tcp.listen.read', 'ufw.ensure_rule',
                'veth.pair.ensure',
            ], [
                'account.ensure_assigned', 'http.probe.expect', 'http.probe.namespace', 'http.probe.request',
                'systemd.manager.ensure_force', 'tcp.connect.read_namespace', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced',
            ]);
    }

    /**
     * @param  array<string,mixed>  $intent
     * @param  array<string,array{path:string,sha256:string}>  $credentials
     * @return array<string,array<string,mixed>>
     */
    public function steps(Node $router, Node $node, Node $witness, array $intent, string $guardSha, int $ifindex, array $credentials): array
    {
        $forwarder = ValidatedData::object($intent['forwarder'] ?? null);
        $bridge = [
            'interface' => ValidatedData::string($forwarder['bridge'] ?? null),
            'address' => ValidatedData::string($forwarder['address'] ?? null),
        ];
        $routerIp = $this->guard->address($router);
        $witnessIp = $this->guard->address($witness);
        $directory = AiRouterModelForwarder::Directory;
        $unit = AiRouterModelForwarder::Unit;
        $tableUnit = AiRouterModelForwarder::TableUnit;
        $user = AiRouterModelForwarder::User;
        $guardConfig = AiRouterTaskGuard::Directory.'/Caddyfile';
        $guard = $routerIp.':'.AiRouterTaskGuard::Port;
        $listener = $bridge['address'].':'.AiRouterModelForwarder::Port;
        $scope = ['node' => $node->id, 'target' => $node->id.':'.AiRouterModelForwarder::TableScope];
        $table = ['family' => 'inet', 'table' => AiRouterModelForwarder::Table];
        $credentialProbe = ['node' => $router->id, 'action' => 'http.local_bearer.read', 'input' => [
            'destination' => $guard, 'path' => '/v1/responses', 'credential_path' => AiRouterTaskGuard::Directory.'/task.key', 'budget_ms' => 5000,
        ], 'expect' => ['status' => 403]];
        $running = ['load_state' => 'loaded', 'active_state' => 'active', 'unit_file_state' => 'enabled'];

        return [
            'bridge-identity' => [...$this->step($node->id, 'bridge.link.read', [...$bridge, 'ifindex' => $ifindex], [...$bridge, 'ifindex' => $ifindex]),
                'capture' => true],
            'verify-guard-task-slot' => $this->step($router->id, 'file.private.match', $credentials['task-key'], ['matches' => true]),
            'verify-guard-anchor-slot' => $this->step($router->id, 'file.private.match', $credentials['anchor-key'], ['matches' => true]),
            'guard-current' => $credentialProbe,
            'witness-ssh' => $this->connect($witness->id, $witnessIp, $routerIp.':22', 'connected'),
            'witness-guard-before' => $this->connect($witness->id, $witnessIp, $guard, 'timed_out'),
            'create-account' => $this->step($node->id, 'account.ensure', [
                'state' => 'present', 'user' => $user, 'group' => $user, 'home' => '/nonexistent',
                'shell' => '/usr/sbin/nologin', 'assign' => true,
            ]),
            'create-config-directory' => $this->step($node->id, 'file.ensure', RouteHostSteps::directory($directory, 'root', 'root', '0755')),
            'install-ruleset' => ['node' => $node->id, ...RustReceiptPlan::createFile($directory.'/forwarder.nft', ValidatedData::string($forwarder['ruleset'] ?? null))],
            'install-table-unit' => ['node' => $node->id, ...RustReceiptPlan::createFile('/etc/systemd/system/'.$tableUnit, $this->unit('model-forwarder-table.service'))],
            'load-forwarder-protection' => [...$scope, 'action' => 'nft.table.ensure', 'input' => [
                ...$table, 'state' => 'present', 'chains' => $this->chains($routerIp, $bridge['interface'], $bridge['address']),
            ]],
            'install-forwarder-config' => $this->step($node->id, 'config.apply', RouteHostSteps::apply('/etc/orbit/.ai-router-forwarder.lock', 'ai-router-forwarder',
                [RouteHostSteps::file($directory.'/Caddyfile', ValidatedData::string($forwarder['caddyfile'] ?? null), null, 'root', 'root', '0644')],
                [['kind' => 'caddy', 'config' => $directory.'/Caddyfile', 'user' => $user]])),
            'install-forwarder-unit' => ['node' => $node->id, ...RustReceiptPlan::createFile('/etc/systemd/system/'.$unit, $this->unit('model-forwarder.service'))],
            'reload-service-manager' => $this->step($node->id, 'systemd.manager.ensure', ['reloaded' => true, 'force' => true, 'budget_ms' => 30_000]),
            'start-table-unit' => $this->step($node->id, 'systemd.unit.ensure', [...RouteHostSteps::running($tableUnit), 'strict' => true]),
            'verify-table-unit' => $this->step($node->id, 'systemd.unit.read', ['unit' => $tableUnit, 'budget_ms' => 1500], $running),
            'start-forwarder' => $this->step($node->id, 'systemd.unit.ensure', [...RouteHostSteps::running($unit), 'strict' => true]),
            'verify-forwarder-unit' => $this->step($node->id, 'systemd.unit.read', ['unit' => $unit, 'budget_ms' => 1500], $running),
            'verify-forwarder-listener' => $this->step($node->id, 'tcp.listen.read', ['address' => $listener], ['state' => 'listening']),
            'allow-forwarder-listener' => $this->rule($node->id, $this->forwarder->rule($bridge['interface'], $bridge['address'])->shape),
            'apply-guard-sources' => $this->step($router->id, 'config.apply', RouteHostSteps::apply('/etc/orbit/.ai-router-guard.lock', 'ai-router-guard',
                [RouteHostSteps::file($guardConfig, ValidatedData::string($intent['caddyfile'] ?? null), $guardSha, 'root', 'root', '0644')],
                [['kind' => 'caddy', 'config' => $guardConfig, 'user' => 'root']],
                [['unit' => AiRouterTaskGuard::Unit, 'load' => 'restart']])),
            'allow-forwarder-at-guard' => $this->rule($router->id, $this->guard->forwarderRule($router, $node)->shape, top: true),
            'guard-retains-credential-policy' => $credentialProbe,
            'witness-guard-after' => $this->connect($witness->id, $witnessIp, $guard, 'timed_out'),
            ...$this->witnessSteps($node, $router, $bridge),
        ];
    }

    /**
     * @param  array{interface:string,address:string}  $bridge
     * @return array<string,array<string,mixed>>
     */
    private function witnessSteps(Node $node, Node $router, array $bridge): array
    {
        $owner = bin2hex(random_bytes(32));
        $suffix = substr($owner, 0, 10);
        $path = '/run/airp-'.$suffix.'/pin';
        $namespace = ['path' => $path, 'owner' => $owner];
        $veth = ['host' => 'ah'.$suffix, 'peer' => 'ap'.$suffix, 'bridge' => $bridge, 'namespace' => $namespace];
        $peerTarget = ['interface' => $veth['peer'], 'namespace' => $namespace];
        $namespaceFrom = ['namespace_from' => 'create-probe-namespace'];
        $bridgeFrom = ['bridge_from' => 'bridge-identity'];
        $pairFrom = ['pair_from' => 'create-probe-pair'];
        $peerBindings = [...$namespaceFrom, ...$pairFrom];
        $probeAddress = ['target' => $peerTarget, 'address' => self::ProbeAddress];
        $direct = ['target' => ['kind' => 'namespace_veth', ...$peerTarget], 'owner' => $owner, 'destination' => $bridge['address']];
        $default = ['target' => ['kind' => 'namespace_veth', ...$peerTarget], 'owner' => $owner, 'gateway' => $bridge['address']];
        $return = ['target' => ['kind' => 'bridge', ...$bridge], 'owner' => $owner, 'destination' => self::ProbeAddress];
        $id = $node->id;
        $routerIp = $this->guard->address($router);
        $source = $this->guard->address($node);
        $guard = $routerIp.':'.AiRouterTaskGuard::Port;
        $listener = $bridge['address'].':'.AiRouterModelForwarder::Port;

        return [
            'create-probe-namespace' => $this->step($id, 'netns.ensure', [...$namespace, 'state' => 'present']),
            'create-probe-pair' => [...$this->step($id, 'veth.pair.ensure', [...$veth, 'state' => 'present']), ...$namespaceFrom, ...$bridgeFrom],
            'assign-probe-address' => [...$this->step($id, 'ipv4.address.ensure', [...$probeAddress, 'state' => 'present']), ...$peerBindings],
            'route-probe-to-bridge' => [...$this->step($id, 'ipv4.route.ensure', [...$direct, 'state' => 'present']), ...$peerBindings],
            'route-probe-default' => [...$this->step($id, 'ipv4.route.ensure', [...$default, 'state' => 'present']), ...$peerBindings],
            'route-probe-return' => [...$this->step($id, 'ipv4.route.ensure', [...$return, 'state' => 'present']), ...$bridgeFrom],
            'probe-relayed-http' => [...$this->step($id, 'http.probe', [
                'url' => $this->forwarder->origin($bridge['address']).'/v1/responses', 'method' => 'POST', 'status' => 401, 'budget_ms' => 8000, 'namespace' => $namespace,
            ]), ...$namespaceFrom],
            'read-forward-drop-counter' => $this->counter($id, 'forward'),
            'probe-direct-refusal' => [...$this->step($id, 'tcp.connect.read', [
                'source' => self::ProbeAddress, 'destination' => $guard, 'budget_ms' => 4000, 'connect_ms' => 1500, 'namespace' => $namespace,
            ], ['state' => 'timed_out']), ...$namespaceFrom],
            'verify-forward-drop' => $this->counter($id, 'forward', 'read-forward-drop-counter'),
            'probe-host-ssh' => $this->connect($id, $source, $routerIp.':22', 'connected'),
            'read-output-reset-counter' => $this->counter($id, 'output'),
            'probe-root-guard-refusal' => $this->connect($id, $source, $guard, 'refused'),
            'verify-output-reset' => $this->counter($id, 'output', 'read-output-reset-counter'),
            'read-input-reset-counter' => $this->counter($id, 'input'),
            'probe-root-forwarder-refusal' => $this->connect($id, $bridge['address'], $listener, 'refused'),
            'verify-input-reset' => $this->counter($id, 'input', 'read-input-reset-counter'),
            'remove-probe-return-route' => [...$this->step($id, 'ipv4.route.ensure', [...$return, 'state' => 'absent']), ...$bridgeFrom,
                'cleanup_after' => 'route-probe-return', 'cleanup_if_published' => 'route-probe-return'],
            'remove-probe-default-route' => [...$this->step($id, 'ipv4.route.ensure', [...$default, 'state' => 'absent']), ...$peerBindings, 'cleanup_after' => 'route-probe-default'],
            'remove-probe-bridge-route' => [...$this->step($id, 'ipv4.route.ensure', [...$direct, 'state' => 'absent']), ...$peerBindings, 'cleanup_after' => 'route-probe-to-bridge'],
            'remove-probe-address' => [...$this->step($id, 'ipv4.address.ensure', [...$probeAddress, 'state' => 'absent']), ...$peerBindings, 'cleanup_after' => 'assign-probe-address'],
            'remove-probe-pair' => [...$this->step($id, 'veth.pair.ensure', [...$veth, 'state' => 'absent']), ...$namespaceFrom, ...$bridgeFrom, ...$pairFrom, 'cleanup_after' => 'create-probe-pair'],
            'remove-probe-namespace' => [...$this->step($id, 'netns.ensure', [...$namespace, 'state' => 'absent']), ...$namespaceFrom,
                'cleanup_after' => 'create-probe-namespace', 'cleanup_if_published' => 'create-probe-namespace'],
        ];
    }

    /** @return list<array<string,mixed>> */
    private function chains(string $guard, string $bridge, string $address): array
    {
        $chain = static function (string $name, string $ip, int $port, array $qualifier, array|string $statement): array {
            return ['name' => $name, 'type' => 'filter', 'hook' => $name, 'priority' => ['base' => 'filter', 'offset' => -10], 'policy' => 'accept',
                'rules' => [[
                    'match' => [['ip' => ['daddr' => ['address' => $ip]]], ['tcp' => ['dport' => $port]], ...$qualifier],
                    'counter' => true, 'statement' => $statement,
                ]]];
        };

        return [
            $chain('input', $address, AiRouterModelForwarder::Port, [['iifname' => ['op' => '!=', 'name' => $bridge]]], ['reject' => 'tcp reset']),
            $chain('forward', $guard, AiRouterTaskGuard::Port, [], 'drop'),
            $chain('output', $guard, AiRouterTaskGuard::Port, [['meta' => ['skuid' => ['op' => '!=', 'user' => AiRouterModelForwarder::User]]]], ['reject' => 'tcp reset']),
        ];
    }

    private function unit(string $name): string
    {
        return strtr((string) file_get_contents(__DIR__.'/../../resources/'.$name), [
            '@TABLE_UNIT@' => AiRouterModelForwarder::TableUnit, '@UNIT@' => AiRouterModelForwarder::Unit,
            '@DIRECTORY@' => AiRouterModelForwarder::Directory, '@TABLE@' => AiRouterModelForwarder::Table, '@USER@' => AiRouterModelForwarder::User,
        ]);
    }

    /** @return array<string,mixed> */
    private function counter(int $node, string $chain, ?string $before = null): array
    {
        return ['node' => $node, 'target' => $node.':'.AiRouterModelForwarder::TableScope, 'action' => 'nft.counter.read',
            'input' => ['family' => 'inet', 'table' => AiRouterModelForwarder::Table], 'expect' => [],
            ...($before === null
                ? ['counter_required' => ['chain' => $chain, 'rule' => 0], 'capture' => true]
                : ['counter_from' => ['step' => $before, 'chain' => $chain, 'rule' => 0]])];
    }

    /** @return array<string,mixed> */
    private function rule(int $node, UfwRuleShape $rule, bool $top = false): array
    {
        return $this->step($node, 'ufw.ensure_rule', [
            'route' => false, 'action' => $rule->action, 'source' => $rule->source, 'destination' => $rule->destination,
            'port' => $rule->port, 'protocol' => $rule->protocol, 'comment' => $rule->comment, 'interface_in' => $rule->inInterface,
            'ensure' => 'present', ...($top ? ['position' => 1] : []),
        ]);
    }

    /** @return array<string,mixed> */
    private function connect(int $node, string $source, string $destination, string $state): array
    {
        return $this->step($node, 'tcp.connect.read', ['source' => $source, 'destination' => $destination, 'budget_ms' => 1500], ['state' => $state]);
    }

    /**
     * @param  array<string,mixed>  $input
     * @param  array<string,mixed>  $expect
     * @return array<string,mixed>
     */
    private function step(int $node, string $action, array $input, array $expect = []): array
    {
        $receipt = match ($action) {
            'netns.ensure', 'veth.pair.ensure' => ['state' => $input['state']],
            'ipv4.address.ensure' => ['state' => $input['state'], 'address' => $input['address']],
            'ipv4.route.ensure' => ['state' => $input['state'], 'destination' => isset($input['destination']) ? ValidatedData::string($input['destination']).'/32' : '0.0.0.0/0'],
            default => [],
        };

        return ['node' => $node, 'action' => $action, 'input' => $input, ...($expect === [] ? [] : ['expect' => $expect]),
            ...($receipt === [] ? [] : ['receipt_expect' => $receipt])];
    }

    /** @phpstan-assert-if-true string $value */
    private function ipv4(mixed $value): bool
    {
        return is_string($value) && filter_var($value, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false;
    }
}

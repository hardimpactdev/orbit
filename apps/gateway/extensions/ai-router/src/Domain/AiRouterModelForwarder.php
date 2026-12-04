<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Domain\Instances\InstanceGitHubKey;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Tasks\TaskKey;
use App\Infrastructure\Firewall\UfwManagedRule;
use App\Infrastructure\Firewall\UfwRuleShape;
use App\Infrastructure\Nodes\NodeAgentFootprint;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;

/**
 * The container model forwarder ([ADR 0252](/decisions/0252-reach-the-model-router-from-containers-through-a-node-forwarder)): its own
 * Caddy on an agent Node's container bridge address at port 8319, which proxies every request to the task VM guard with only Caddy's
 * `X-Forwarded-*` headers added. It holds no key and has no rule of its own; the guard admits the Node's WireGuard address and still
 * demands the placeholder. The forwarder's own nftables table makes it the only way from the Node to the guard.
 */
final readonly class AiRouterModelForwarder
{
    public const string Kind = 'ai_router.model_forwarder';

    public const int Port = 8319;

    public const string Directory = '/etc/orbit/ai-router-forwarder';

    public const string Unit = 'orbit-ai-router-forwarder.service';

    public const string Comment = 'orbit:ai-router-forwarder';

    /** The fixed system user the forwarder runs as; the output rule names it. */
    public const string User = 'orbit-ai-router-forwarder';

    public const string Table = 'orbit_ai_router_forwarder';

    /** The Node-part target scope that may sign {@see Table}. */
    public const string TableScope = 'ai-router-forwarder';

    /** The oneshot unit that loads the table early at boot, before WireGuard, Docker and Incus; stopping it deletes the table. */
    public const string TableUnit = 'orbit-ai-router-forwarder-table.service';

    /** The Orbit routes of a task copy, under {@see TaskKey::Path}: each one exact path, sent to `/api/v1/copy/<route>`. */
    public const array OrbitRoutes = ['whoami', 'pull-request', 'handoff'];

    /** The origin containers on the Node call. */
    public function origin(string $address): string
    {
        return 'http://'.$address.':'.self::Port;
    }

    /**
     * Every path goes to the guard, but the Orbit routes of a task copy (/reference/ai-router#orbit-routes-for-task-copies) and every
     * container's GitHub token route: each exact path goes to its one fixed Gateway path, over HTTPS to the Gateway's WireGuard address,
     * trusting only the Orbit root certificate the Node agent holds. No other path of the Gateway API is reachable. The copy's own key,
     * or the container's GitHub key, decides at the Gateway.
     */
    public function caddyfile(string $address, string $guardOrigin, string $gatewayAddress): string
    {
        $port = self::Port;
        // Each task copy route, and every container's public GitHub read token route (/reference/development-containers#github-read-token).
        $paths = [...array_combine(array_map(static fn (string $route): string => TaskKey::Path.'/'.$route, self::OrbitRoutes),
            array_map(static fn (string $route): string => '/api/v1/copy/'.$route, self::OrbitRoutes)),
            InstanceGitHubKey::Path.'/token' => '/api/v1/github/token'];
        $routes = '';
        foreach ($paths as $path => $target) {
            $routes .= "\thandle {$path} {\n\t\trewrite * {$target}\n"
                ."\t\treverse_proxy https://{$gatewayAddress} {\n\t\t\theader_up Host {$gatewayAddress}\n"
                ."\t\t\ttransport http {\n\t\t\t\ttls_trust_pool file ".NodeAgentFootprint::CertificatePath."\n\t\t\t}\n\t\t}\n\t}\n";
        }

        return <<<CADDY
            # Managed by Orbit: the ai-router container model forwarder (/reference/ai-router#container-model-forwarder). No key: the guard decides,
            # and for the two Orbit routes of a task copy the Gateway does.
            {
            	admin off
            	persist_config off
            	auto_https off
            }

            http://:{$port} {
            	bind {$address}
            {$routes}	handle {
            		reverse_proxy {$guardOrigin}
            	}
            }

            CADDY;
    }

    /** Port 8319 in on the container bridge only. */
    public function rule(string $bridge, string $address): UfwManagedRule
    {
        $port = (string) self::Port;

        return new UfwManagedRule(new UfwRuleShape(self::Comment, 'allow', 'in', 'any', $address, $port, 'tcp', $bridge, null, 'v4'),
            ['sudo', 'ufw', 'allow', 'in', 'on', $bridge, 'proto', 'tcp', 'from', 'any', 'to', $address, 'port', $port, 'comment', self::Comment]);
    }

    /**
     * The forwarder's own nftables table: traffic from the Node to the guard leaves from the Node's WireGuard address, which the guard
     * admits, so only containers on the bridge, through the forwarder, may send it. Each chain runs before the `filter` priority, where
     * Docker's `FORWARD` accept and UFW's chains (its loopback accept included) sit, and a drop or reject in any base chain is final.
     * - The input chain resets every connection to the forwarder that does not come in on the bridge: a process on the Node itself
     *   reaches the bridge address over `lo`, so without it the forwarder would relay root, `orbit` and every app process.
     * - The forward chain drops every forwarded packet to the guard: a container on any bridge, an Incus or a Docker one.
     * - The output chain resets every connection of the Node's own processes to the guard but the forwarder's user's.
     * The file replaces the table whole and atomically, so loading it again leaves no moment without it.
     */
    public function ruleset(string $guardAddress, string $bridge, string $address): string
    {
        $table = self::Table;
        $user = self::User;
        $port = AiRouterTaskGuard::Port;
        $forwarder = self::Port;

        return <<<NFT
            # Managed by Orbit: the ai-router container model forwarder (/reference/ai-router#container-model-forwarder).
            table inet {$table}
            delete table inet {$table}
            table inet {$table} {
            	chain input {
            		type filter hook input priority filter - 10; policy accept;
            		ip daddr {$address} tcp dport {$forwarder} iifname != "{$bridge}" counter reject with tcp reset
            	}
            	chain forward {
            		type filter hook forward priority filter - 10; policy accept;
            		ip daddr {$guardAddress} tcp dport {$port} counter drop
            	}
            	chain output {
            		type filter hook output priority filter - 10; policy accept;
            		ip daddr {$guardAddress} tcp dport {$port} meta skuid != "{$user}" counter reject with tcp reset
            	}
            }

            NFT;
    }

    /**
     * The forwarder part of each Node whose last succeeded run on the router's guard left a forwarder in place, keyed and ordered by
     * Node ID.
     *
     * @return array<int, array{node: Node, bridge: string, address: string, caddyfile: string}>
     */
    public function present(Node $router): array
    {
        $present = [];
        foreach ($this->latest($router, succeeded: true) as $nodeId => $forwarder) {
            $node = Node::query()->find($nodeId);
            // A Node that went away or lost its address drops out; the next guard run removes its allow.
            if ($node !== null && $node->status === LifecycleStatus::Active && $forwarder['state'] === 'present'
                && is_string($node->wireguard_ip) && filter_var($node->wireguard_ip, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false) {
                $present[$nodeId] = ['node' => $node, 'bridge' => $forwarder['bridge'], 'address' => $forwarder['address'], 'caddyfile' => $forwarder['caddyfile']];
            }
        }

        ksort($present);

        return $present;
    }

    /**
     * The bridge and address of the Node's last forwarder run of any status, so a removal also clears a run that failed halfway.
     *
     * @return array{bridge: string, address: string}|null
     */
    public function last(Node $router, Node $node): ?array
    {
        $forwarder = $this->latest($router, succeeded: false)[$node->id] ?? null;

        return $forwarder === null ? null : ['bridge' => $forwarder['bridge'], 'address' => $forwarder['address']];
    }

    /** @return array<int, array{state: string, bridge: string, address: string, caddyfile: string}> */
    private function latest(Node $router, bool $succeeded): array
    {
        $latest = [];
        $runs = Operation::query()->where('kind', self::Kind)->where('node_id', $router->id)
            ->when($succeeded, static fn ($query) => $query->where('status', OperationStatus::Succeeded))->orderByDesc('id')->get();
        foreach ($runs as $run) {
            $forwarder = ValidatedData::object(ValidatedData::object($run->input['intent'])['forwarder']);
            $latest[$run->target_id] ??= ['state' => ValidatedData::string($forwarder['state']),
                'bridge' => ValidatedData::string($forwarder['bridge']), 'address' => ValidatedData::string($forwarder['address']),
                'caddyfile' => ValidatedData::string($forwarder['caddyfile'])];
        }

        return $latest;
    }
}

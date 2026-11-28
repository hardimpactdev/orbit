<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\EngineUnsupported;
use App\Support\ValidatedData;
use LogicException;

/**
 * A private Route withdrawal as the Gateway rendered it at admission, which [RouteWithdrawalSteps] composes from host primitives:
 * the withdrawn names, each VPN Node's records and catalog, each serving Node's Caddyfile, shared pools and leaves after it, the
 * account each serves the sites as, and the digests of the whole files it was rendered from (RouteFileGuards::capture).
 * route.destroy reads it from its removal plan, instance.destroy from its clone's Route withdrawal.
 */
final readonly class RouteWithdrawal
{
    /**
     * @param  list<string>  $domains
     * @param  list<array{node: int, records: string, catalog: string}>  $dns
     * @param  list<int>  $nodes  The Nodes that serve the Route and leave it.
     * @param  array<int, string>  $caddy  Each serving Node's Caddyfile without the Route.
     * @param  array<int, list<array{version: string, user: ?string, content: string}>>  $pools  Each serving Node's pools without the Route.
     * @param  array<int, list<array{scope: string, user: ?string}>>  $leaves  Each serving Node's leaf scopes of the Route.
     * @param  array<int, mixed>  $accounts  Each serving Node's account, checked against the executor's shape when a step needs it.
     * @param  array<array-key, mixed>  $guards  The capture's digests, keyed by Node.
     */
    public function __construct(public int $operationId, public array $domains, public array $dns, public array $nodes,
        private array $caddy, private array $pools, private array $leaves, private array $accounts, private array $guards) {}

    /**
     * The VPN Nodes, in the order of their `dns-<i>` steps.
     *
     * @return list<int>
     */
    public function vpns(): array
    {
        return array_map(static fn (array $row): int => $row['node'], $this->dns);
    }

    /** @return array{node: int, records: string, catalog: string} */
    public function dnsRow(int $index): array
    {
        return $this->dns[$index] ?? throw new LogicException("No DNS row {$index}.");
    }

    /** The Caddyfile the Node serves once the Route is gone, as the Gateway rendered it. */
    public function caddy(int $node): string
    {
        return $this->caddy[$node] ?? throw new EngineUnsupported("Node {$node} has no rendered Caddyfile to withdraw from.");
    }

    /**
     * The digests of the whole files the Gateway rendered from at admission.
     *
     * @return array<string, mixed>
     */
    public function guard(int $node): array
    {
        return is_array($this->guards[$node] ?? null) ? ValidatedData::object($this->guards[$node]) : throw new EngineUnsupported("Node {$node} has no captured file digests.");
    }

    /** The account the Node serves the Route's sites as, in the executor's shape. */
    public function account(int $node): string
    {
        $account = $this->accounts[$node] ?? null;

        return is_string($account) && preg_match(RouteEngineFlow::Name, $account) === 1 ? $account : throw new EngineUnsupported("Node {$node} has no account in the executor's shape.");
    }

    /**
     * The Node's PHP-FPM pools without the Route, as the Gateway rendered them, each with the shared pool's render at admission
     * (`php:<version>`) when it has one.
     *
     * @return list<array{version: string, user: ?string, path: string, content: string, from: ?string}>
     */
    public function pools(int $node): array
    {
        $guard = ($this->pools[$node] ?? []) === [] ? [] : $this->guard($node);

        return array_map(static function (array $pool) use ($guard): array {
            $version = $pool['version'];
            $user = $pool['user'];
            $from = $user === null && is_string($guard['php:'.$version] ?? null) ? $guard['php:'.$version] : null;

            return ['version' => $version, 'user' => $user, 'path' => $user === null ? "/etc/php/{$version}/fpm/pool.d/orbit-scopes.conf" : "/etc/orbit/php-fpm/{$user}/generated/pool.conf",
                'content' => $pool['content'], 'from' => $from];
        }, $this->pools[$node] ?? []);
    }

    /**
     * The Route's leaf scopes on this Node, each of the Node's account (a leaf that names none takes it).
     *
     * @return list<string>
     */
    public function leaves(int $node): array
    {
        $leaves = [];
        foreach ($this->leaves[$node] ?? [] as $leaf) {
            $scope = $leaf['scope'];
            if (($leaf['user'] !== null && $leaf['user'] !== $this->account($node)) || preg_match(RouteEngineFlow::Scope, $scope) !== 1 || str_contains($scope, '..')) {
                throw new EngineUnsupported('A leaf outside the account or scope shape runs on Swamp.');
            }
            $leaves[] = $scope;
        }

        return array_values(array_unique($leaves));
    }
}

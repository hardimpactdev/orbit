<?php

declare(strict_types=1);

namespace App\Infrastructure\Caddy\Build;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\RustGatewayRouting;
use App\Infrastructure\Routes\RustCaddyBuild;
use App\Models\Node;

/**
 * Admits one Node's whole-Caddyfile publication (`route.caddy_converge`) and answers its Operation. The Rust plan
 * (staged `config.apply` on the executor) runs only when the Route family routes to Rust and the worker has its Caddy
 * capture (`SPIKE_ROUTE_CADDY_CAPTURE`); otherwise the native Route publication runs. A refusal is a
 * ResourceOperationException from either path, before anything changed on the Node.
 */
final readonly class NodeCaddyPublicationAdmission
{
    public function __construct(private StartOperationAction $operations, private RustCaddyBuild $rust) {}

    public static function rust(): bool
    {
        return RustGatewayRouting::socket('route') !== '' && config()->string('orbit.rust_caddy_capture') !== '';
    }

    public function admit(Node $node, string $reason, ?string $caller = null): int
    {
        return self::rust()
            ? $this->rust->admit($node)
            : $this->operations->execute('route.caddy_converge', 'node_route_projection', $node->id, $node->id, ['reason' => $reason], $caller, null)->id;
    }
}

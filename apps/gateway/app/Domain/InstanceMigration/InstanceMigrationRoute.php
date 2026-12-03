<?php

declare(strict_types=1);

namespace App\Domain\InstanceMigration;

use App\Domain\Routes\NativeRouteMutationInput;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RouteExecutionProof;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Route;
use App\Models\RouteTarget;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Collection;

/**
 * The Route publication of a move: the checkout's site and PHP-FPM pool before, the container's site after, with the restore side
 * that puts the checkout's back. The Route keeps its domain, its Node and its certificate, so the publication signs nothing and
 * writes no `.env`: the move copies the checkout's own.
 *
 * @phpstan-import-type CapturedRoute from NativeRouteMutationInput
 */
final readonly class InstanceMigrationRoute
{
    public function __construct(private NativeRouteMutationInput $mutations, private DevelopmentSiteRepository $sites) {}

    /**
     * The Node's sites and the Route as they serve the checkout. Read before the runtime row exists, which turns the site.
     *
     * @return array{sites: Collection<int, DevelopmentSite>, route: CapturedRoute}
     */
    public function before(Route $route): array
    {
        return ['sites' => $this->sites->all(), 'route' => $this->withoutCertificates($this->mutations->route($this->loaded($route), environment: false))];
    }

    /**
     * @param  array{sites: Collection<int, DevelopmentSite>, route: CapturedRoute}  $before
     * @return array{route_mutations: array<string, mixed>, participant_node_ids: list<int>, execution_secrets: array<string, array{vault: string, key: string}>, rust_caddy?: array{before:string,after:string}}
     */
    public function capture(Instance $instance, Route $route, InstanceRuntime $runtime, array $before, bool $rustCandidate = false): array
    {
        $moving = clone $instance;
        $moving->setRelation('runtime', $runtime);
        $candidate = clone $this->loaded($route);
        $candidate->setRelation('targets', $candidate->targets->map(static function (RouteTarget $row) use ($moving): RouteTarget {
            $target = clone $row;

            return $target->instance_id === $moving->id ? $target->setRelation('instance', $moving) : $target;
        }));
        $desired = [$this->withoutCertificates($this->mutations->route($candidate, [$route->id => $candidate], environment: false))];
        // The new site is staged as it will serve: the Node and the domain stay, so no DNS record is withdrawn between the two.
        $capture = $this->mutations->capture([$before['route']], $desired, $desired, [$before['route']], $before['sites'], $before['sites'],
            [$instance->node_id], static fn (Closure $render): array => $render());

        $result = ['route_mutations' => $capture['route_mutations'], 'participant_node_ids' => $capture['participant_node_ids'],
            'execution_secrets' => $capture['execution_secrets']];
        if ($rustCandidate) {
            $forward = ValidatedData::object($capture['route_mutations']['forward']);
            $participants = RouteExecutionProof::objects($forward['publications']);
            $participant = $participants[0] ?? [];
            $prior = ValidatedData::object($participant['before'] ?? []);
            $next = ValidatedData::object($participant['after'] ?? []);
            if (count($participants) === 1 && ($participant['node_id'] ?? null) === $instance->node_id
                && ($participant['serves_routes'] ?? false) === true && $capture['execution_secrets'] === []
                && $forward['certificates'] === [] && $forward['url_writes'] === []
                && $forward['lan'] === [] && $forward['ingress'] === []
                && ($prior['php'] ?? null) === ($next['php'] ?? null) && ($prior['dns'] ?? null) === ($next['dns'] ?? null)) {
                $render = app(NativeRoutePublicationInput::class)->snapshot($instance->node, $before['sites'], true);
                $from = data_get($render, 'caddy.content');
                $to = data_get($capture['renders'], "{$instance->node_id}.caddy");
                if (is_string($from) && is_string($to) && $from !== $to) {
                    $result['rust_caddy'] = ['before' => $from, 'after' => $to];
                }
            }
        }

        return $result;
    }

    private function loaded(Route $route): Route
    {
        return $route->loadMissing(['targets.instance.node', 'targets.instance.project', 'cluster.routerAssignment.node', 'cluster.ingressAssignment.node']);
    }

    /**
     * @param  CapturedRoute  $captured
     * @return CapturedRoute
     */
    private function withoutCertificates(array $captured): array
    {
        $captured['intent']['certificates'] = [];

        return $captured;
    }
}

<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Operations\OperationStatus;
use App\Domain\Routes\NativeRouteUpdateInput;
use App\Domain\Routes\ReservedPrivateHostname;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Shared\StoredInteger;
use App\Domain\WebSocket\WebSocketRouteSelection;
use App\Http\Requests\Routes\UpdateRouteRequest;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Route;
use App\Models\RouteTarget;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Read-only publication input for the selected, in-TLD private hostname change. */
final readonly class RustRouteUpdatePlan
{
    /** @return array<string,mixed>|null Null leaves selection with PHP. */
    public function capture(UpdateRouteRequest $request, int $id): ?array
    {
        $data = $request->payload();

        return DB::transaction(function () use ($data, $id, $request): ?array {
            $route = Route::query()->with(['targets.instance.node', 'targets.instance.project'])->findOrFail($id);
            if ($route->replaced_by_route_id !== null) {
                return $this->retry($request, $route);
            }
            if ($route->targets->count() !== 1) {
                return null;
            }
            $instance = $route->targets->sole()->instance;
            $node = $instance->node;
            if ($data->domain === null || $data->domain === $route->domain || $data->publicationProvided || $data->webRootProvided
                || ! $route->isApp() || ! $route->sites_published || $route->publication !== RoutePublication::Private || $route->status !== RouteStatus::Active
                || $route->provenance !== RouteProvenance::Explicit || $route->hasWebRoot() || $route->cluster_id !== null
                || $node->cluster_id !== null || ! $instance->placedOnAppDev() || ! is_string($node->tld)
                || ! str_ends_with($route->domain, '.'.$node->tld) || ! str_ends_with($data->domain, '.'.$node->tld)) {
                return null;
            }
            app(ReservedPrivateHostname::class)->assertAvailable($data->domain);
            RouteUpdateEngineFlow::assertNotFenced($route);
            WebSocketRouteSelection::assertMutable($route);

            $prior = app(NodeCaddyfileRenderer::class)->render($node);
            if (! $prior->buildable()) {
                return null;
            }

            // A prospective identity lets the stock planner render without a database write.
            // Rust verifies the allocated ID still matches inside its transaction.
            $next = max(StoredInteger::fromOrZero(DB::table('sqlite_sequence')->where('name', 'routes')->value('seq')),
                StoredInteger::fromOrZero(Route::query()->max('id'))) + 1;
            $candidate = $route->replicate();
            $candidate->forceFill(['id' => $next, 'domain' => $data->domain, 'status' => RouteStatus::Pending, 'sites_published' => false,
                'replaces_route_id' => $route->id, 'replaced_by_route_id' => null, 'replacement_step' => RouteReplacementStep::Reserved]);
            $candidate->setRelation('targets', $route->targets->map(static function (RouteTarget $target) use ($next): RouteTarget {
                $prospective = clone $target;
                $prospective->route_id = $next;

                return $prospective;
            }));

            $intent = ['route_id' => $route->id, 'candidate_route_id' => $next, 'mode' => 'replace_domain', 'domain' => $data->domain,
                'publication' => 'private', 'web_root' => null, 'previous_web_root' => null, 'previous_publication' => 'private', 'allow_generated' => false,
                'node_ids' => [$node->id], 'access_node_ids' => [$node->id], 'target_instance_ids' => [$instance->id],
                'previous_target_instance_ids' => [$instance->id], 'removed_instance_ids' => [], 'public_process' => false,
                'instance_placements' => [['instance_id' => $instance->id, 'node_id' => $node->id, 'production' => false]]];
            $captured = app(NativeRouteUpdateInput::class)->capture($route, $intent, $candidate);
            $update = ValidatedData::object($captured['intent']);
            $plan = ValidatedData::object($update['plan']);
            if ($captured['execution_secrets'] !== [] || $update['analytics_changes'] !== []
                || ! self::privateSitePlan($plan, $node->id)) {
                return null;
            }
            $plan['r3'] = ['prior_sha256' => hash('sha256', $prior->content), 'resume' => false];

            return [
                'route_id' => $route->id, 'node_id' => $node->id, 'updated_at' => $route->getRawOriginal('updated_at'),
                'plan' => [...$intent, 'route_update' => [...$update, 'plan' => $plan], 'certificates' => $captured['certificates'],
                    'participant_node_ids' => $captured['participant_node_ids'], 'execution_secrets' => []],
            ];
        });
    }

    /** @param array<string,mixed> $plan */
    private static function privateSitePlan(array $plan, int $node): bool
    {
        foreach (['dns', 'grace', 'ingress', 'ingress_ports', 'edge_nodes', 'lan_absent'] as $name) {
            if ($plan[$name] !== []) {
                return false;
            }
        }
        $phases = [];
        foreach (['publish', 'app_url', 'retire'] as $phase) {
            $phases[$phase] = ValidatedData::object($plan[$phase]);
            foreach (['url_lines', 'env_files', 'lan', 'acl'] as $name) {
                if ($phases[$phase][$name] !== []) {
                    return false;
                }
            }
        }

        return $phases['publish']['site_nodes'] === [$node] && $phases['retire']['site_nodes'] === [$node];
    }

    /** @return array<string,mixed>|null */
    private function retry(UpdateRouteRequest $request, Route $route): ?array
    {
        $replacement = Route::query()->findOrFail($route->replaced_by_route_id);
        $attempts = Operation::query()->where('kind', 'route.update')->where('target_type', 'route')
            ->where('target_id', $route->id)->where('input->route_update->result_route_id', $replacement->id)
            ->orderBy('id')->get();
        if ($attempts->every(static fn (Operation $attempt): bool => ! RustEngineWorker::owns($attempt))) {
            return null;
        }
        $latest = $attempts->last();
        $data = $request->payload();
        if ($latest === null || $data->domain !== $replacement->domain || $data->publicationProvided || $data->webRootProvided
            || $replacement->replaces_route_id !== $route->id || $route->node_id === null) {
            throw self::unresolvedChain();
        }

        $plan = $latest->input;
        $r3 = self::routePlan($plan)['r3'] ?? null;
        if (! is_array($r3) || $attempts->contains(static fn (Operation $attempt): bool => ! RustEngineWorker::owns($attempt)
            || $attempt->status !== OperationStatus::Failed || ! is_array(self::routePlan($attempt->input)['r3'] ?? null))) {
            throw self::unresolvedChain();
        }
        $byId = $attempts->keyBy('id');
        $steps = OperationEngineStep::query()->whereIn('operation_id', $byId->keys())->get()->groupBy('operation_id');
        $cutover = null;
        $promoted = ['site' => false, 'final' => false];
        foreach ($attempts as $attempt) {
            $run = ($steps[$attempt->id] ?? collect())->keyBy('name');
            if ($run->get('cutover')?->status === 'done') {
                if ($cutover !== null || $run->get("site-{$route->node_id}-caddy")?->status !== 'done') {
                    throw self::unresolvedChain();
                }
                $cutover = $attempt;
            }
            foreach (['site', 'final', 'withdraw'] as $phase) {
                $step = $run->get("{$phase}-{$route->node_id}-caddy");
                if ($step === null || $step->sends === 0) {
                    continue;
                }
                if ($step->status === 'done' || ($step->status === 'failed' && $step->error_code === 'config.load_failed')) {
                    if ($phase !== 'withdraw') {
                        $promoted[$phase] = true;
                    }
                } elseif ($step->status !== 'failed' || ! in_array($step->error_code, ['config.validate_failed', 'owned_revision_conflict'], true)) {
                    // A missing or ambiguous terminal receipt cannot establish which bytes reached the path.
                    throw self::unresolvedChain();
                }
            }
        }

        $resume = $cutover !== null;
        if ($resume ? ($route->status !== RouteStatus::Retiring || $replacement->status !== RouteStatus::Active)
            : ($route->status !== RouteStatus::Active || ! in_array($replacement->status, [RouteStatus::Failed, RouteStatus::Pending], true))) {
            throw self::unresolvedChain();
        }
        $signatures = [];
        if ($cutover !== null) {
            $plan = $cutover->input;
            $run = ($steps[$cutover->id] ?? collect())->keyBy('name');
            foreach (RouteExecutionProof::objects(self::routePlan($plan)['leaves']) as $i => $leaf) {
                $sign = $run->get("sign-{$i}");
                if ($sign?->status !== 'done' || ! is_string($sign->output) || ! str_starts_with($sign->output, '-----BEGIN CERTIFICATE-----')) {
                    throw self::unresolvedChain();
                }
                $signatures[] = $sign->output;
            }
        }

        unset($plan['operation_id']);
        $update = ValidatedData::object($plan['route_update']);
        $routePlan = self::routePlan($plan);
        $routePlan['r3'] = ['prior_sha256' => $r3['prior_sha256'], 'resume' => $resume,
            'site_promoted' => $promoted['site'], 'final_promoted' => $promoted['final'], 'signatures' => $signatures];
        $plan['route_update'] = [...$update, 'plan' => $routePlan];

        return [
            'route_id' => $route->id, 'node_id' => $route->node_id, 'updated_at' => $route->getRawOriginal('updated_at'),
            'retry_of' => $latest->id, 'plan' => $plan,
        ];
    }

    /** @param array<string,mixed> $input
     * @return array<string,mixed>
     */
    private static function routePlan(array $input): array
    {
        $update = ValidatedData::object($input['route_update'] ?? []);

        return ValidatedData::object($update['plan'] ?? []);
    }

    public static function assertPhpOwner(Route $source): void
    {
        if ($source->replaced_by_route_id !== null && Operation::query()->where('kind', 'route.update')->where('target_type', 'route')
            ->where('target_id', $source->id)->where('input->route_update->result_route_id', $source->replaced_by_route_id)
            ->where('state->engine->owner', 'rust')->exists()) {
            throw self::unresolvedChain();
        }
    }

    private static function unresolvedChain(): ResourceOperationException
    {
        return new ResourceOperationException('route.update_engine_chain', 'The existing Rust update chain cannot safely resume from its recorded phase and revision.', 409);
    }
}

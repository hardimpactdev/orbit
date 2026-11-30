<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Console;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\RoutedClients\RoutedClientApply;
use App\Domain\RoutedClients\RoutedClientOutcome;
use App\Domain\RoutedClients\RoutedClientTools;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Console\Command;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Throwable;

/**
 * The client-profile converge of every active agent Node (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r7-trigger).
 * With `--changed` it runs only when the snapshot's routed providers or their models changed since the last pass that reached every
 * agent Node, or when that pass is a day old: the daily pass is the backstop. A Node that fails is reported, the others still
 * converge, and the next tick tries again.
 */
final class ConvergeRoutedClientsCommand extends Command
{
    /** The Gateway setting that holds the routing digest and the time of the last pass that reached every agent Node. */
    public const string LastPass = 'ai_router.routed_clients_pass';

    /** The backstop: a pass at least this often, changed or not. */
    public const int BackstopSeconds = 86400;

    protected $signature = 'ai-router:client-converge {--changed : Run only when the routed providers or models changed}';

    protected $description = 'Converge the routed Conn clients of every agent Node to the AI router snapshot.';

    public function handle(AiRouterState $state, RoutedAgentClients $clients, RoutedClientApply $apply, SettingRepository $settings, RoutedClientTools $tools, ExtensionStore $extensions): int
    {
        if (! $extensions->enabled('ai-router') || ! $state->enabled()) {
            $this->line('ai-router disabled: nothing to converge.');

            return self::SUCCESS;
        }
        $scope = new SettingScope(SettingScopeType::Gateway);
        $nodes = $this->nodes();
        // What the pass converges from: the routing of the snapshot, the router's direct-client key, and each agent Node with the CLIs
        // its role selects and its host Conn Server registrations, so a new Node, a changed selection, a rotated key or a new
        // registration starts a pass as a router change does.
        // The key the instances carry belongs to it too, as its digest: a rotated key reaches every Node on the next tick.
        $key = $clients->clientKey();
        $digest = hash('sha256', $clients->routingDigest().'|'.($key === null ? '' : hash('sha256', $key)).json_encode(array_map(static fn (Node $node): array => [$node->id,
            $clients->selected($node), $apply->registration($node)], $nodes), JSON_THROW_ON_ERROR));
        $last = json_decode($settings->get($scope, self::LastPass) ?? 'null', true);
        if ($this->option('changed') && is_array($last) && ($last['digest'] ?? null) === $digest
            && is_int($last['at'] ?? null) && time() - $last['at'] < self::BackstopSeconds) {
            return self::SUCCESS;
        }
        $failed = false;
        $pending = false;
        foreach ($nodes as $node) {
            try {
                $outcome = $this->converge($node, $clients, $apply, $tools);
                $pending = $pending || $outcome['pending'];
                $this->line("{$node->name}: {$outcome['line']}");
            } catch (Throwable $error) {
                // One Node's failure is its own: the others still converge, and the next tick tries it again.
                $failed = true;
                $this->error("{$node->name}: failed: ".class_basename($error).' '.$error->getMessage());
            }
        }
        if (! $failed && ! $pending) {
            $settings->put($scope, self::LastPass, json_encode(['digest' => $digest, 'at' => time()], JSON_THROW_ON_ERROR));
        }

        return $failed ? self::FAILURE : self::SUCCESS;
    }

    /**
     * One Node, each gate before the writes it guards: the profile, which refuses a missing or unreadable snapshot; then whether its
     * registered host Conn Server takes the live apply, before any Tool or instance write; then the CLIs, which must be installed
     * before the instances name them.
     *
     * @return array{line: string, pending: bool}
     */
    private function converge(Node $node, RoutedAgentClients $clients, RoutedClientApply $apply, RoutedClientTools $tools): array
    {
        $profile = $clients->profile($node);
        $skips = [...$profile->skipped, ...array_map(static fn (string $provider, string $reason): string => "{$provider}: {$reason}",
            array_keys($profile->unavailable), $profile->unavailable)];
        $skipped = $skips === [] ? '' : ' (skipped: '.implode(', ', $skips).')';
        // The Node's host Conn Server must already run, registered, and answer its authenticated read: v1 installs none.
        // The instances carry the router's direct-client key: without one, nothing is written.
        $key = $clients->clientKey();
        if ($key === null) {
            return ['line' => 'router_client_key_missing'.$skipped, 'pending' => true];
        }
        $ready = $apply->ready($node);
        if ($ready !== null) {
            return ['line' => $ready->value.$skipped, 'pending' => $ready !== RoutedClientOutcome::ConnNotRegistered];
        }
        $cli = $tools->converge($node, $profile);
        // The file catalog names another version of a CLI than the recipe pins: nothing changes until the catalog is fixed.
        if ($cli['conflicts'] !== []) {
            return ['line' => 'cli_policy_conflict ('.implode(', ', $cli['conflicts']).')'.$skipped, 'pending' => true];
        }
        if ($cli['started'] !== [] || $cli['busy'] !== [] || $cli['waiting'] !== []) {
            return ['line' => 'clis_installing ('.implode(', ', [...$cli['started'], ...$cli['busy'], ...$cli['waiting']]).')'.$skipped, 'pending' => true];
        }

        $outcome = $apply->apply($node, $profile, $key);

        // A profile instance a user's own instances keep out is not converged: the Node stays pending, so the pass is not recorded.
        return ['line' => $outcome->value.$skipped, 'pending' => $outcome === RoutedClientOutcome::InstanceConflict];
    }

    /** @return list<Node> */
    private function nodes(): array
    {
        $ids = NodeRole::query()->where('role', RoleName::Agent->value)->where('status', LifecycleStatus::Active->value)->pluck('node_id');

        // v1 converges Linux agent Nodes only.
        return array_values(Node::query()->whereIn('id', $ids)->where('status', LifecycleStatus::Active->value)->where('platform', 'linux')->orderBy('id')->get()->all());
    }
}

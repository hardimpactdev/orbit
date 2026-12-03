<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Routes\NativeRouteCreatePlan;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RouteExecutionProof;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use RuntimeException;

/** Freezes complete Caddy renders for each participant that changes during Transfer. */
final readonly class RustInstanceTransferPublication
{
    public const string Cutover = 'confirm-forward-publication';

    public const string Probe = 'check-destination';

    public function __construct(private DevelopmentSiteRepository $sites, private NativeRoutePublicationInput $renderer,
        private NativeRouteCreatePlan $routeCreates) {}

    /**
     * Normalize each independent certificate and web-root preparation using the Route engine's plan.
     * The whole forward and reverse publications still use the captured participant renders.
     *
     * @return array<int,array<string,mixed>>
     */
    public function preparation(Operation $operation): array
    {
        $publication = ValidatedData::object($operation->input['route_publication']);
        $mutation = ValidatedData::object($publication['route_mutations']);
        $forward = ValidatedData::object($mutation['forward']);
        $route = Route::query()->findOrFail(ValidatedData::integer(data_get($operation->input, 'route_transfer.destination_route_id')));
        $workloads = array_map(static fn (array $row): array => ['node_id' => $row['node_id'], 'selected' => $row['plan']],
            RouteExecutionProof::objects($publication['workloads']));
        $plan = $this->routeCreates->build($route, ['effectful' => true, 'public_activated' => false,
            'route_mutations' => $mutation, 'renders' => $publication['renders'], 'workloads' => $workloads,
            'preparation' => ['certificates' => $forward['prepare_certificates'], 'lan' => []]]);
        foreach (['lan', 'ingress_ports', 'php_files', 'php_tests', 'php_reloads', 'env_files', 'ingress', 'dns'] as $key) {
            if ($plan[$key] !== []) {
                throw new RuntimeException('instance.transfer_publication_plan_unsupported');
            }
        }

        $preparation = [];
        foreach (ValidatedData::integerList($plan['site_nodes']) as $node) {
            $site = [...$plan, 'site_nodes' => [$node], 'probes' => []];
            foreach (['acl', 'links', 'leaves', 'caddy', 'url_lines'] as $key) {
                $site[$key] = array_values(array_filter(RouteExecutionProof::objects($plan[$key]),
                    static fn (array $row): bool => $row['node_id'] === $node));
            }
            if ($site['leaves'] === [] && $site['acl'] === [] && $site['links'] === [] && $site['url_lines'] === []) {
                continue;
            }
            if (count($site['leaves']) !== 1) {
                throw new RuntimeException('instance.transfer_publication_plan_unsupported');
            }
            $site['trust'] = [$node];
            $site['caddy'] = [['node_id' => $node, 'content' => ValidatedData::string(data_get($publication, "renders.{$node}.caddy"))]];
            $preparation[$node] = $site;
        }

        return $preparation;
    }

    /**
     * The caller still needs to qualify certificate, PHP and DNS actions before binding the combined graph.
     *
     * @return array<int,array{before:string,after:string}>
     */
    public function caddy(Operation $operation): array
    {
        $publication = ValidatedData::object($operation->input['route_publication']);
        $renders = $publication['renders'];
        if (! is_array($renders)) {
            throw new RuntimeException('instance.transfer_publication_binding_invalid');
        }
        $participants = ValidatedData::integerList($publication['participant_node_ids']);
        $sites = $this->sites->all();
        $out = [];
        foreach ($renders as $id => $render) {
            $id = (int) $id;
            if ($id < 1 || ! in_array($id, $participants, true)) {
                throw new RuntimeException('instance.transfer_publication_binding_invalid');
            }
            $node = Node::query()->findOrFail($id);
            $prior = $this->renderer->snapshot($node, $sites, true);
            $before = ValidatedData::string(data_get($prior, 'caddy.content'));
            $after = ValidatedData::string(data_get($render, 'caddy'));
            if ($before !== $after) {
                $out[$id] = ['before' => $before, 'after' => $after];
            }
        }

        return $out;
    }

    /**
     * @param  array<int,array{before:string,after:string}>  $caddy
     * @return array{
     *     preflight:array<string,array<string,mixed>>,
     *     forward:array<string,array<string,mixed>>,
     *     reverse:array<string,array<string,mixed>>
     * }
     */
    public static function caddySteps(array $caddy, string $cutover): array
    {
        $preflight = $forward = $reverse = [];
        foreach ($caddy as $node => $render) {
            $read = "observe-caddy-{$node}";
            $publish = "publish-caddy-{$node}";
            $preflight[$read] = [
                'node' => $node, 'action' => 'file.read',
                'input' => ['path' => '/etc/caddy/Caddyfile', 'link_revision' => true],
                'expect' => ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $render['before'])],
            ];
            $forward[$publish] = self::order($node, $render['before'], $render['after']);
            $forward["verify-caddy-{$node}"] = [
                'node' => $node, 'action' => 'file.read',
                'input' => ['path' => '/etc/caddy/Caddyfile', 'link_revision' => true],
                'expect' => ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $render['after'])],
            ];
            $reverse["restore-caddy-{$node}"] = [
                ...self::order($node, $render['after'], $render['before']),
                'cleanup_after' => $publish, 'before_cutover' => $cutover,
            ];
        }

        if ($forward !== []) {
            $forward[$cutover] = [
                'node' => 0, 'target' => 'gateway', 'action' => 'route.transfer.confirm',
                'transfer' => 'confirm-publication', 'input' => (object) [],
            ];
        }

        return ['preflight' => $preflight, 'forward' => $forward, 'reverse' => array_reverse($reverse, true)];
    }

    /** @return array<string,array<string,mixed>> */
    public static function destinationProbe(Operation $operation): array
    {
        $intent = ValidatedData::object($operation->input['direct_transfer']);
        $destination = ValidatedData::object($intent['destination']);
        $node = ValidatedData::integer($intent['destination_node_id']);
        $domain = ValidatedData::string($destination['domain']);
        $address = ValidatedData::string(data_get($destination, 'ssh_execution.target.host'));
        if (filter_var($domain, FILTER_VALIDATE_DOMAIN, FILTER_FLAG_HOSTNAME) === false
            || filter_var($address, FILTER_VALIDATE_IP) === false) {
            throw new RuntimeException('instance.transfer_publication_binding_invalid');
        }
        $resolve = str_contains($address, ':') ? "[{$address}]" : $address;

        return [self::Probe => [
            'node' => $node, 'action' => 'http.probe', 'transfer' => 'destination-probe',
            'input' => ['url' => "https://{$domain}/", 'budget_ms' => 3_000,
                'ca' => InstanceHostIntent::TrustFile, 'resolve' => "{$domain}:443:{$resolve}",
                'headers' => [['name' => RuntimeHibernation::ProbeHeader, 'value' => '1']]],
            'expect' => ['status' => 'applied', 'changes' => 0],
        ]];
    }

    /** @return array<string,mixed> */
    private static function order(int $node, string $expected, string $content): array
    {
        return [
            'node' => $node, 'action' => 'config.apply', 'transfer' => 'caddy',
            'budget_ms' => 210_000, 'resend_ms' => 195_000,
            'input' => ['content' => $content, 'prior_sha256' => hash('sha256', $expected)],
        ];
    }
}

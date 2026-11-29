<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteWithdrawalSteps;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

const GroupsHeader = "# Managed by Orbit: Node Caddy build\n{\n\tadmin localhost:2019\n}\n";

const GroupsShop = "# orbit: app-dev shop\nshop.orbit {\n\treverse_proxy 10.44.0.7:80\n}\n";

const GroupsOther = "# orbit: app-dev other\nother.orbit {\n\treverse_proxy 10.44.0.8:80\n}\n";

beforeEach(function (): void {
    foreach ([1 => RoleName::Vpn, 3 => RoleName::AppDev] as $id => $role) {
        Node::withoutEvents(fn (): Node => Node::query()->forceCreate(['id' => $id, 'name' => "node-{$id}", 'status' => 'active', 'platform' => 'linux',
            'wireguard_ip' => "10.44.0.{$id}", 'public_ssh_host' => "10.44.0.{$id}", 'user' => 'orbit']))->roles()->create(['role' => $role, 'status' => 'active']);
    }
});

/** A Caddyfile as the Node renderer writes one: the global options, then each group, a blank line between them. */
function groupsCaddyfile(string ...$groups): string
{
    return GroupsHeader.($groups === [] ? '' : "\n".implode("\n", $groups));
}

/** The groups Swamp's merge publish of another Route (Route 1525) puts at the end: big enough that the read takes ranges. */
function groupsTaskRoute(): string
{
    return "# orbit: app-dev app-instance-1525\ntask.orbit {\n".str_repeat("\t# a long site body\n\treverse_proxy 10.44.0.9:80\n", 1600)."}\n\n"
        ."# orbit: app-dev app-instance-1525-dev\ndev.task.orbit {\n\treverse_proxy 10.44.0.9:5173\n}\n";
}

/** An admitted route.destroy of shop.orbit on Node 3, its Caddyfile rendered by the Gateway at admission with and without it. */
function groupsOperation(): Operation
{
    $empty = ['acl' => [], 'url_lines' => [], 'env_files' => [], 'links' => [], 'lan' => []];
    $before = groupsCaddyfile(GroupsShop, GroupsOther);

    return (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'node_id' => 3, 'input' => [
        'route_id' => 9, 'offline' => false, 'route_private_development' => true,
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]], 'dns_node_ids' => [],
            'nodes' => [['node_id' => 3, 'production_instance_ids' => []]]],
        'route_lifecycle' => ['plan' => [
            'offline' => false, 'nodes' => ['3' => ['account' => 'orbit']], 'answer_nodes' => [], 'dns' => [], 'grace' => [],
            'retire' => [...$empty, 'caddy' => [['node_id' => 3, 'content' => groupsCaddyfile(GroupsOther)]], 'site_nodes' => [3]],
            'cleanup' => [], 'lan_absent' => [], 'retire_nodes' => [3],
            'pools' => [...$empty, 'php_files' => [], 'php_tests' => [], 'php_reloads' => [], 'site_nodes' => []],
            'lan_remove' => [], 'ingress_close' => [], 'firewall_nodes' => [], 'check_nodes' => [3],
        ]],
        'route_guards' => ['3' => ['caddy' => hash('sha256', $before), 'caddy_content' => $before, 'php_versions' => '8.4', 'php_versions_after' => '8.4']],
    ]]);
}

/**
 * The Node's executor: it reports `$features`, and answers each signed `file.read` range from the next file of `$files` that a
 * range asks of (`$swaps` maps a range's number to the file that replaced the Caddyfile before it was read).
 *
 * @param  list<string>  $features
 * @param  array<int, string>  $swaps
 */
function groupsNode(array $features, string $file, array $swaps = []): object
{
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair))]);
    $node = new class($features, $file, $swaps) implements MachineBus, NodeReadBus
    {
        /** @var list<array<string, mixed>> */
        public array $ranges = [];

        public function __construct(private array $features, public string $file, private array $swaps) {}

        public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
        {
            $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
            $this->file = $this->swaps[count($this->ranges)] ?? $this->file;
            $this->ranges[] = $payload['input'];
            ['offset' => $offset, 'length' => $length] = $payload['input']['content'];

            return ['status' => 'output', 'action' => 'file.read', 'stdout' => json_encode(['state' => 'present', 'type' => 'file',
                'sha256' => hash('sha256', $this->file), 'size' => strlen($this->file), 'uid' => 0, 'gid' => 0, 'mode' => '0640',
                'content' => ['offset' => $offset, 'length' => strlen(substr($this->file, $offset, $length)), 'base64' => base64_encode(substr($this->file, $offset, $length))]])];
        }

        public function nodeFeatures(int $node): array
        {
            return $this->features;
        }

        public function actions(int $node, float $deadline): array
        {
            return [];
        }

        public function content(int $node, string $content, float $deadline): ?array
        {
            return null;
        }

        public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void {}

        public function publishStart(int $operation): void {}

        public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

        public function nudge(int $operation, string $id): void {}

        public function putContent(int $node, string $content): array
        {
            return ['sha256' => hash('sha256', $content)];
        }

        public function nodeActions(int $node): array
        {
            return [];
        }

        public function nodeTargetActions(int $node): array
        {
            return [];
        }

        public function nodeClock(int $node): ?bool
        {
            return true;
        }
    };
    app()->instance(MachineBus::class, $node);
    app()->instance(NodeReadBus::class, $node);

    return $node;
}

/** The run once `caddyread-3` read `$file`, and once the guard recorded its output. */
function groupsRun(string $file, ?string $guard = null): EngineRun
{
    $steps = ['caddyread-3' => (new OperationEngineStep)->forceFill(['name' => 'caddyread-3', 'status' => 'done', 'output' => json_encode(
        ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $file), 'uid' => 0, 'gid' => 0, 'mode' => '0640'])])];
    if ($guard !== null) {
        $steps['guard-3'] = (new OperationEngineStep)->forceFill(['name' => 'guard-3', 'status' => 'done', 'output' => $guard]);
    }

    return new EngineRun(51, $steps, 0, null);
}

/** The Caddyfile `withdraw-3` writes and the digest it is guarded by, after the guard ran on the Node's `$file`. */
function groupsWithdraw(string $file): array
{
    $flow = app(RouteDestroyEngineFlow::class);
    $guard = $flow->local(groupsOperation(), 'guard-3', groupsRun($file));
    $write = $flow->input(groupsOperation(), 'withdraw-3', groupsRun($file, $guard))['files'][0];

    return [$write['content']['blob']['content'], $write['from_sha256']];
}

it('withdraws the Route after Swamp\'s merge publish of another Route, keeping that Route\'s groups byte for byte (instance:destroy 2243)', function (): void {
    // Swamp's merge mode put Route 1525's groups at the end of what the Node held: the file is no Gateway render.
    $live = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    $node = groupsNode(['file.read_content'], $live);

    [$written, $from] = groupsWithdraw($live);

    expect($written)->toBe(groupsCaddyfile(GroupsOther, groupsTaskRoute()))
        ->and($written)->toContain(groupsTaskRoute())
        ->and($from)->toBe(hash('sha256', $live))
        // The 72 KiB file came in 32 KiB ranges, each asked from where the last ended.
        ->and(array_column(array_column($node->ranges, 'content'), 'offset'))->toBe([0, 32_768, 65_536])
        ->and($node->ranges[0])->toBe(['path' => '/etc/caddy/Caddyfile', 'content' => ['offset' => 0, 'length' => 32_768]]);
});

it('refuses the same file on a Node that reads no content, as before: its guard compares whole renders', function (): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    $node = groupsNode([], $live);

    expect(fn () => app(RouteDestroyEngineFlow::class)->local(groupsOperation(), 'guard-3', groupsRun($live)))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict'))
        ->and($node->ranges)->toBe([])
        ->and(app(RouteDestroyEngineFlow::class)->input(groupsOperation(), 'withdraw-3', groupsRun(groupsCaddyfile(GroupsShop, GroupsOther), 'the Caddyfile holds the render it was captured from'))['files'][0]['content']['blob']['content'])
        ->toBe(groupsCaddyfile(GroupsOther));
});

it('keeps the groups in the order another writer put them, and its global options when the withdrawal leaves them alone', function (): void {
    $options = "# Managed by Orbit: Node Caddy build\n{\n\tadmin localhost:2019\n\temail ops@example.test\n}\n";
    $live = $options."\n".implode("\n", [GroupsOther, groupsTaskRoute(), GroupsShop]);
    groupsNode(['file.read_content'], $live);

    expect(groupsWithdraw($live)[0])->toBe($options."\n".implode("\n", [GroupsOther, groupsTaskRoute()]));
});

it('still refuses a foreign edit to the Route\'s own groups, with the guard\'s code', function (): void {
    $edited = str_replace('10.44.0.7:80', '10.44.0.66:80', GroupsShop);
    $live = groupsCaddyfile($edited, GroupsOther, groupsTaskRoute());
    groupsNode(['file.read_content'], $live);

    expect(fn () => app(RouteDestroyEngineFlow::class)->local(groupsOperation(), 'guard-3', groupsRun($live)))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict')
            ->and($refusal->getMessage())->toContain('app-dev shop'))
        // The failed step and the Route's code stay as they were.
        ->and(RouteWithdrawalSteps::mainCode('guard-3', 'owned_revision_conflict'))->toBe('owned_revision_conflict')
        ->and(RouteDestroyEngineFlow::chartStep('guard-3'))->toBe('Withdraw site, remove cert-3');
});

it('reads the file again from its start when a writer replaced it between two ranges, and guards the write by the newer digest', function (): void {
    $first = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    // Swamp published again between the first and the second range.
    $newer = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute(), "# orbit: app-dev app-instance-1526\nnext.orbit {\n}\n");
    $node = groupsNode(['file.read_content'], $first, [1 => $newer]);

    [$written, $from] = groupsWithdraw($first);

    expect($from)->toBe(hash('sha256', $newer))
        ->and($written)->toBe(groupsCaddyfile(GroupsOther, groupsTaskRoute(), "# orbit: app-dev app-instance-1526\nnext.orbit {\n}\n"))
        ->and(array_column(array_column($node->ranges, 'content'), 'offset'))->toBe([0, 32_768, 0, 32_768, 65_536]);
});

it('sends the same write on a retry, from the bytes the guard recorded, and keeps the steps', function (): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    groupsNode(['file.read_content'], $live);
    $flow = app(RouteDestroyEngineFlow::class);
    $guard = $flow->local(groupsOperation(), 'guard-3', groupsRun($live));

    expect(json_encode($flow->input(groupsOperation(), 'withdraw-3', groupsRun($live, $guard))))
        ->toBe(json_encode($flow->input(groupsOperation(), 'withdraw-3', groupsRun($live, $guard))))
        ->and(array_map(static fn ($step): string => $step->name, $flow->steps(groupsOperation())))
        ->toBe(['caddyread-3', 'guard-3', 'caddyunlink-3', 'withdraw-3', 'poll-3', 'sibling-3']);
});

it('guards the write by the bytes the guard read, so a publish after that read refuses and is never overwritten', function (): void {
    $read = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    groupsNode(['file.read_content'], $read);
    [$written, $from] = groupsWithdraw($read);
    // Swamp publishes Route 1526 between `guard-3` and `withdraw-3`.
    $newer = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute(), "# orbit: app-dev app-instance-1526\nnext.orbit {\n}\n");
    // config.apply writes only over a file that holds `from_sha256` or already the content (config_apply_refuses_a_file_that_holds_neither_digest).
    $applies = static fn (string $live): bool => $live === $written || hash('sha256', $live) === $from;

    expect($applies($read))->toBeTrue()
        ->and($applies($newer))->toBeFalse()
        // The refusal keeps the guard's code, at the same chart step, as on a Node that reads no content.
        ->and(RouteWithdrawalSteps::mainCode('withdraw-3', 'owned_revision_conflict'))->toBe('owned_revision_conflict')
        ->and(RouteDestroyEngineFlow::chartStep('withdraw-3'))->toBe('Withdraw site, remove cert-3');
});

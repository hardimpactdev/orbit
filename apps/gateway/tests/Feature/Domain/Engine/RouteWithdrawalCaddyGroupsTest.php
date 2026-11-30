<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Domain\Routes\CaddyfileContentRead;
use App\Domain\Routes\CaddyfileGroups;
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
function groupsOperation(?string $before = null, ?string $after = null): Operation
{
    $empty = ['acl' => [], 'url_lines' => [], 'env_files' => [], 'links' => [], 'lan' => []];
    $before ??= groupsCaddyfile(GroupsShop, GroupsOther);

    return (new Operation)->forceFill(['id' => 51, 'kind' => 'route.destroy', 'node_id' => 3, 'input' => [
        'route_id' => 9, 'offline' => false, 'route_private_development' => true,
        'route_removal' => ['routes' => [['route_id' => 9, 'domain' => 'shop.orbit', 'replacement_of' => null]], 'dns_node_ids' => [],
            'nodes' => [['node_id' => 3, 'production_instance_ids' => []]]],
        'route_lifecycle' => ['plan' => [
            'offline' => false, 'nodes' => ['3' => ['account' => 'orbit']], 'answer_nodes' => [], 'dns' => [], 'grace' => [],
            'retire' => [...$empty, 'caddy' => [['node_id' => 3, 'content' => $after ?? groupsCaddyfile(GroupsOther)]], 'site_nodes' => [3]],
            'cleanup' => [], 'lan_absent' => [], 'retire_nodes' => [3],
            'pools' => [...$empty, 'php_files' => [], 'php_tests' => [], 'php_reloads' => [], 'site_nodes' => []],
            'lan_remove' => [], 'ingress_close' => [], 'firewall_nodes' => [], 'check_nodes' => [3],
        ]],
        'route_guards' => ['3' => ['caddy' => hash('sha256', $before), 'caddy_content' => $before, 'php_versions' => '8.4', 'php_versions_after' => '8.4']],
    ]]);
}

/**
 * The Node's executor: it reports `$features` on a read of its own, after `$unreadable` reads its report did not answer, and
 * answers each signed `file.read` range from the next file of `$files` that a range asks of (`$swaps` maps a range's number to the
 * file that replaced the Caddyfile before it was read). The engine process's shared connection answers no features, as a closed
 * one did in instance:destroy 2243's guard.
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

        /** @var list<int> how long each signed range order lives, in ms */
        public array $lifetimes = [];

        /** What is at the path: a plain `file`, `absent`, or another kind (`symlink`), whose content the executor fails to read. */
        public string $kind = 'file';

        /** The code a failed range answers, as the executor reports it. */
        public string $code = 'file.read_failed';

        /** Whether no range is ever answered, as a Node that does not reply. */
        public bool $silent = false;

        /** How many reads of the executor's report answer nothing before one answers it. */
        public int $unreadable = 0;

        /** @var list<float> each read of the report, by the seconds it was given */
        public array $reports = [];

        public function __construct(private array $features, public string $file, private array $swaps) {}

        public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
        {
            $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
            $this->file = $this->swaps[count($this->ranges)] ?? $this->file;
            $this->ranges[] = $payload['input'];
            $this->lifetimes[] = $payload['expires_ms'] - (int) now()->getTimestampMs();
            if ($this->silent) {
                return null;
            }
            // As apps/agent/crates/host/src/read.rs answers: a range is exactly `offset` and a `length` of 1 to 32768, read by name.
            $range = $payload['input']['content'] ?? null;
            if (! is_array($range) || array_keys($range) !== ['offset', 'length'] || ! is_int($range['offset']) || $range['offset'] < 0
                || ! is_int($range['length']) || $range['length'] < 1 || $range['length'] > 32_768) {
                return ['status' => 'failed', 'action' => 'file.read', 'code' => 'host.input_invalid'];
            }
            if ($this->kind === 'absent') {
                return ['status' => 'output', 'action' => 'file.read', 'stdout' => json_encode(['state' => 'absent'])];
            }
            if ($this->kind !== 'file') {
                return ['status' => 'failed', 'action' => 'file.read', 'code' => $this->code];
            }
            $bytes = substr($this->file, $range['offset'], $range['length']);

            return ['status' => 'output', 'action' => 'file.read', 'stdout' => json_encode(['state' => 'present', 'type' => 'file',
                'sha256' => hash('sha256', $this->file), 'uid' => 0, 'gid' => 0, 'mode' => '0640',
                'content' => ['offset' => $range['offset'], 'length' => strlen($bytes), 'base64' => base64_encode($bytes)], 'size' => strlen($this->file)])];
        }

        public function nodeFeatures(int $node): array
        {
            return [];
        }

        public function capabilities(int $node, float $deadline): array
        {
            return ['actions' => [], 'features' => []];
        }

        public function readAll(int $node, array $orders, float $deadline): array
        {
            return array_map(fn (SignedExecutorOrder $order): ?array => $this->read($node, $order, $deadline), $orders);
        }

        public function features(int $node, float $deadline): ?array
        {
            $this->reports[] = $deadline - hrtime(true) / 1e9;

            return count($this->reports) <= $this->unreadable ? null : $this->features;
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
function groupsWithdraw(string $file, ?Operation $operation = null): array
{
    $flow = app(RouteDestroyEngineFlow::class);
    $operation ??= groupsOperation();
    $guard = $flow->local($operation, 'guard-3', groupsRun($file));
    $write = $flow->input($operation, 'withdraw-3', groupsRun($file, $guard))['files'][0];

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
        ->and($node->ranges[0])->toBe(['path' => '/etc/caddy/Caddyfile', 'content' => ['offset' => 0, 'length' => 32_768]])
        // Each range order lives as long as its own request, within the executor's 10 s ceiling with room for a Node's clock.
        ->and(max($node->lifetimes))->toBeLessThanOrEqual(4_000);
});

it('waits for a report its read did not answer, then withdraws from the live bytes instead of refusing (instance:destroy 2243, Op 38284)', function (): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    $node = groupsNode(['file.read_content'], $live);
    $node->unreadable = 2;

    [$written, $from] = groupsWithdraw($live);

    expect($written)->toBe(groupsCaddyfile(GroupsOther, groupsTaskRoute()))
        ->and($from)->toBe(hash('sha256', $live))
        ->and($node->reports)->toHaveCount(3)
        ->and(max($node->reports))->toBeLessThanOrEqual(4.0);
});

it('refuses a guard whose report stays unreadable as an unread Caddyfile, never as a conflict, and records why', function (): void {
    $node = groupsNode(['file.read_content'], groupsCaddyfile(GroupsShop, GroupsOther));
    $node->unreadable = PHP_INT_MAX;
    $started = hrtime(true) / 1e9;

    expect(fn () => app(CaddyfileContentRead::class)->available(3, $started + 1.2))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect([$refusal->errorCode, $refusal->getMessage()])
            ->toBe(['route.withdraw_failed', 'The executor report of Node 3 could not be read.']))
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(1.5)
        ->and(count($node->reports))->toBeGreaterThan(1)
        ->and($node->ranges)->toBe([]);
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

/** A clone's main Route and its web-root Route, both under the clone's own marker. */
const GroupsMain = "# orbit: app-dev app-instance-7\nclone.orbit {\n\treverse_proxy 10.44.0.7:80\n}\n";

const GroupsWebRoot = "# orbit: app-dev app-instance-7\ntests.clone.orbit {\n\troot * /srv/workspace/tests\n}\n";

it('withdraws a web-root Route beside its clone\'s main Route under one marker, and keeps a sibling published after admission', function (): void {
    $before = groupsCaddyfile(GroupsOther, GroupsMain, GroupsWebRoot);
    $operation = groupsOperation($before, groupsCaddyfile(GroupsOther, GroupsMain));
    $late = "# orbit: app-dev app-instance-7\nlate.clone.orbit {\n\troot * /srv/workspace/late\n}\n";
    $node = groupsNode(['file.read_content'], $before);
    $exact = groupsWithdraw($before, $operation)[0];
    $node->file = $live = groupsCaddyfile(GroupsOther, GroupsMain, GroupsWebRoot, $late);

    expect($exact)->toBe(groupsCaddyfile(GroupsOther, GroupsMain))
        ->and(groupsWithdraw($live, $operation)[0])->toBe(groupsCaddyfile(GroupsOther, GroupsMain, $late));
});

it('cuts the Route\'s blocks out of the live bytes, keeping every other block, its place and its blank lines', function (): void {
    // Swamp's merge publish keeps the Node's blocks where they stood: another Instance's two Routes in A, B, A order, odd blank lines.
    $a = "# orbit: app-dev app-instance-2\na.orbit {\n}\n";
    $b = "# orbit: app-dev app-instance-3\nb.orbit {\n}\n";
    $a2 = "# orbit: app-dev app-instance-2\ntests.a.orbit {\n}\n";
    $live = GroupsHeader."\n\n".$a."\n".GroupsShop."\n\n\n".$b."\n".$a2."\n".GroupsOther;

    expect(CaddyfileGroups::withdraw(groupsCaddyfile(GroupsShop, GroupsOther), groupsCaddyfile(GroupsOther), $live, 3))
        ->toBe(GroupsHeader."\n\n".$a."\n\n\n".$b."\n".$a2."\n".GroupsOther)
        // The last block goes with the separator before it.
        ->and(CaddyfileGroups::withdraw(groupsCaddyfile(GroupsOther, GroupsShop), groupsCaddyfile(GroupsOther), groupsCaddyfile($a, GroupsOther, GroupsShop), 3))
        ->toBe(groupsCaddyfile($a, GroupsOther));
});

it('passes a block already withdrawn, and refuses one still served under an edited, renamed or removed marker', function (string $live, bool $refused): void {
    $withdraw = fn () => CaddyfileGroups::withdraw(groupsCaddyfile(GroupsShop, GroupsOther), groupsCaddyfile(GroupsOther), $live, 3);

    if ($refused) {
        expect($withdraw)->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict')
            ->and($refusal->getMessage())->toContain('shop.orbit'));
    } else {
        expect($withdraw())->toBe(groupsCaddyfile(GroupsOther));
    }
})->with([
    'already withdrawn' => [groupsCaddyfile(GroupsOther), false],
    'renamed marker' => [groupsCaddyfile(str_replace('app-dev shop', 'app-dev shop-renamed', GroupsShop), GroupsOther), true],
    'an uncaptured -dev marker' => [groupsCaddyfile(str_replace('app-dev shop', 'app-dev shop-dev', GroupsShop), GroupsOther), true],
    'a -dev-bridge marker' => [groupsCaddyfile(str_replace('app-dev shop', 'app-dev shop-dev-bridge', GroupsShop), GroupsOther), true],
    'marker removed' => [groupsCaddyfile(GroupsOther, str_replace("# orbit: app-dev shop\n", '', GroupsShop)), true],
    'edited body' => [groupsCaddyfile(str_replace('10.44.0.7', '10.44.0.66', GroupsShop), GroupsOther), true],
]);

it('places a block the desired render adds after the last live block of its marker, or at the end', function (): void {
    $redirect = "# orbit: app-dev other\nwww.other.orbit {\n\tredir https://other.orbit\n}\n";
    $added = "# orbit: app-dev added\nadded.orbit {\n}\n";
    $after = groupsCaddyfile(GroupsOther, $redirect, $added);

    expect(CaddyfileGroups::withdraw(groupsCaddyfile(GroupsShop, GroupsOther), $after, groupsCaddyfile(GroupsOther, groupsTaskRoute(), GroupsShop), 3))
        ->toBe(groupsCaddyfile(GroupsOther, $redirect, groupsTaskRoute(), $added));
});

it('answers what the executor answers when the Caddyfile is gone or another kind took its place', function (string $kind, string $code): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther);
    $node = groupsNode(['file.read_content'], $live);
    $node->kind = $kind;

    expect(fn () => app(RouteDestroyEngineFlow::class)->local(groupsOperation(), 'guard-3', groupsRun($live)))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe($code))
        ->and($node->ranges)->toHaveCount(1);
})->with([
    // A missing Caddyfile refuses as the digest read's absent answer does.
    'absent' => ['absent', 'owned_revision_conflict'],
    // Content of a link, folder or FIFO fails file.read_failed: main's withdrawal failed to read the site.
    'a link' => ['symlink', 'route.withdraw_failed'],
]);

it('asks each range in the shape the executor admits', function (): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther, groupsTaskRoute());
    $node = groupsNode(['file.read_content'], $live);
    groupsWithdraw($live);

    expect(array_unique(array_map(static fn (array $input): string => json_encode(array_keys($input['content'])), $node->ranges)))->toBe(['["offset","length"]'])
        ->and(array_unique(array_column(array_column($node->ranges, 'content'), 'length')))->toBe([32_768]);
});

/** The recorded format (Op 38031): the departing web-root Route first, its address with a scheme, a nested block in the body. */
const GroupsOwned = "# orbit: app-dev app-instance-16\nhttps://owned-95efde14.proof.test {\n\tlog {\n\t\toutput discard\n\t}\n\treverse_proxy 10.44.0.16:80\n}\n";

const GroupsOwnedDev = "# orbit: app-dev app-instance-16-dev\nhttps://owned-95efde14.proof.test:444 {\n\treverse_proxy 10.44.0.16:5173\n}\n";

const GroupsMerged = "# orbit: app-dev app-instance-17\nhttps://merged.proof-clones-95efde14.nested-dev {\n\treverse_proxy 10.44.0.17:80\n}\n";

it('refuses, before any write, a departing host still served anywhere outside the blocks it removes', function (string $live, bool $refused): void {
    $withdraw = fn () => CaddyfileGroups::withdraw(groupsCaddyfile(GroupsOwned, GroupsMerged, GroupsOwnedDev), groupsCaddyfile(GroupsMerged), $live, 3);

    if ($refused) {
        expect($withdraw)->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict')
            ->and($refusal->getMessage())->toContain('still serves owned-95efde14.proof.test'));
    } else {
        expect($withdraw())->toBe(groupsCaddyfile(GroupsMerged));
    }
})->with([
    'really absent' => [groupsCaddyfile(GroupsMerged), false],
    'the first marker removed' => [groupsCaddyfile(str_replace("# orbit: app-dev app-instance-16\n", '', GroupsOwned), GroupsMerged, GroupsOwnedDev), true],
    'the first marker malformed' => [groupsCaddyfile(str_replace('# orbit: app-dev', '# orbit app-dev', GroupsOwned), GroupsMerged, GroupsOwnedDev), true],
    'the address indented' => [groupsCaddyfile(str_replace("\nhttps://owned", "\n    https://owned", GroupsOwned), GroupsMerged, GroupsOwnedDev), true],
    'https://host written as host' => [groupsCaddyfile(str_replace('https://owned', 'owned', GroupsOwned), GroupsMerged, GroupsOwnedDev), true],
    'only the dev port left, as host:port' => [groupsCaddyfile(GroupsMerged, str_replace('https://owned', 'OWNED', GroupsOwnedDev)), true],
]);

it('reads hosts as Caddy reads site addresses: outside any block, without scheme, path or port, and never a snippet or directive', function (): void {
    expect(CaddyfileGroups::hosts("{\n\tadmin off\n}\n(common) {\n\tlog\n}\n  https://a.orbit:444/x, b.orbit {\n\treverse_proxy https://c.orbit {\n\t}\n}\n"))
        ->toBe(['a.orbit', 'b.orbit']);
});

it('reads a site opener behind a trailing comment, skips a comment-only line and keeps a quoted #, as Caddy\'s lexer does', function (): void {
    $commented = str_replace('https://owned-95efde14.proof.test {', 'https://owned-95efde14.proof.test { # keep this upstream until cutover', GroupsOwned);
    $withdraw = fn (string $live) => CaddyfileGroups::withdraw(groupsCaddyfile(GroupsOwned, GroupsMerged), groupsCaddyfile(GroupsMerged), $live, 3);
    // A comment-only line between blocks, holding what would read as a site opener, serves nothing.
    $note = "# https://owned-95efde14.proof.test {\n";
    $quoted = "# orbit: app-dev app-instance-17\nhttps://merged.proof-clones-95efde14.nested-dev {\n\trespond \"#1 { not a block\"\n\theader X-Tag `#2 {`\n}\n";

    expect(fn () => $withdraw(groupsCaddyfile($commented, GroupsMerged)))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('owned_revision_conflict')
            ->and($refusal->getMessage())->toContain('still serves owned-95efde14.proof.test'))
        ->and($withdraw(groupsCaddyfile(GroupsMerged)."\n".$note))->toBe(groupsCaddyfile(GroupsMerged)."\n".$note)
        ->and(CaddyfileGroups::hosts($commented))->toBe(['owned-95efde14.proof.test'])
        ->and(CaddyfileGroups::hosts($note))->toBe([])
        // The quoted `#` and braces are a directive's arguments: no comment, no block, so the next opener still counts.
        ->and(CaddyfileGroups::hosts($quoted.GroupsOwned))->toBe(['merged.proof-clones-95efde14.nested-dev', 'owned-95efde14.proof.test']);
});

it('ends a guard run again 29 s after its first send within its 30 s budget, the report or the content unread (Codex round 1)', function (bool $report): void {
    $live = groupsCaddyfile(GroupsShop, GroupsOther);
    $node = groupsNode(['file.read_content'], $live);
    $report ? $node->unreadable = PHP_INT_MAX : $node->silent = true;
    // A worker lost the step 29 s after its first send; the engine runs it again with what is left of its budget.
    $run = new EngineRun(51, [...groupsRun($live)->steps, 'guard-3' => (new OperationEngineStep)->forceFill(['name' => 'guard-3', 'status' => 'sent', 'sends' => 1,
        'first_sent_ms' => (int) now()->getTimestampMs() - 29_000, 'budget_ms' => RouteWithdrawalSteps::GuardBudgetMs])], 0, null);
    $started = hrtime(true) / 1e9;

    expect(fn () => app(RouteDestroyEngineFlow::class)->local(groupsOperation(), 'guard-3', $run))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->errorCode)->toBe('route.withdraw_failed'))
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(1.1);
})->with(['the report unread' => [true], 'the content unread' => [false]]);

/** A synthetic credential, as a writer may leave one in what the Gateway reads from a Node. */
const GroupsSecret = 'sk_live_SYNTHETIC0123456789';

it('keeps a string read from the live Caddyfile out of a refusal\'s detail: a marker that holds a credential (Codex round 1)', function (): void {
    $live = groupsCaddyfile(GroupsMerged, '# orbit: app-dev token='.GroupsSecret."\nhttps://owned-95efde14.proof.test {\n}\n");

    expect(fn () => CaddyfileGroups::withdraw(groupsCaddyfile(GroupsOwned, GroupsMerged), groupsCaddyfile(GroupsMerged), $live, 3))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->detail)->toBe('The Caddyfile on Node 3 still serves a host of this Route outside the blocks it wrote.')
            ->and($refusal->getMessage())->toContain(GroupsSecret));
});

it('keeps what a Node answered out of a refusal\'s detail: a read\'s code and a kind in the file\'s place (Codex round 1)', function (): void {
    $node = groupsNode(['file.read_content'], groupsCaddyfile(GroupsShop));
    $node->kind = 'symlink';
    $node->code = 'file.read_failed '.GroupsSecret;
    $run = new EngineRun(51, ['caddyread-3' => (new OperationEngineStep)->forceFill(['name' => 'caddyread-3', 'status' => 'done',
        'output' => json_encode(['state' => 'present', 'type' => GroupsSecret])])], 0, null);

    expect(fn () => app(CaddyfileContentRead::class)->read(3, hrtime(true) / 1e9 + 1.0))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->detail)->toBe('The Caddyfile on Node 3 could not be read.'))
        ->and(fn () => app(RouteDestroyEngineFlow::class)->input(groupsOperation(), 'caddyunlink-3', $run))
        ->toThrow(fn (EngineStepRefusal $refusal) => expect($refusal->detail)->toBe('Step [caddyunlink-3] found no file or link in the file\'s place.'));
});

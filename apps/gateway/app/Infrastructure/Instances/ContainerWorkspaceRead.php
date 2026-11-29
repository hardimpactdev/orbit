<?php

declare(strict_types=1);

namespace App\Infrastructure\Instances;

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Sleep;
use Symfony\Component\Process\Exception\ProcessTimedOutException;
use Throwable;

/**
 * The read-only Git state of a container workspace, beyond its recorded baseline
 * (docs/reference/development-containers.md#workspace-work-state). A Node whose executor reports every catalogue read and
 * feature the composition uses (`ComposedActions`, `ComposedFeatures`) answers it as a chain of signed reads over the machine
 * bus (docs/reference/executor.md#signed-reads, docs/reference/gateway-engine.md#the-workspace-read), composed here. A Node that
 * reports only the predating `instance.work_read` answers that one signed read; any other Node gets one bounded SSH call that runs
 * the fixed reader, as the container Process read does (docs/reference/node-agent.md#commands). All give the same answer.
 */
final readonly class ContainerWorkspaceRead
{
    public const array Reasons = ['stopped', 'asleep', 'timeout', 'not_a_repository', 'unreachable'];

    /** The normal read's budget on the Node; SSH adds its connect time inside the 4 s command bound. */
    public const float BudgetSeconds = 2.0;

    /** A read answers in a few KiB; a record carries the untracked set, up to 2,000 names. */
    private const int ReadBytes = 65536;

    private const int RecordBytes = 1_048_576;

    /**
     * The baseline read's bounds: the reader's budget, the outer `timeout` and the SSH command bound. A clone's create fails when its
     * baseline cannot be read, and that read runs while the host may be under load, where a read took up to 2.2 s: the normal read's
     * 2 s budget is too short for it. With its one retry, a stuck read ends in about 21 s (docs/reference/development-containers.md#workspace-work-state).
     */
    public const float BaselineBudgetSeconds = 6.0;

    public const int BaselineTimeoutSeconds = 8;

    public const int BaselineCommandSeconds = 10;

    /**
     * The pause before the second and last baseline read. Horizon reads it on a connection of its own: one lost connect, such as a
     * dropped SYN on the WireGuard path, must not fail the create.
     */
    public const array BaselineRetrySeconds = [1];

    /** The executor's predating read action; a Node that reports neither it nor the composition is read over SSH. */
    public const string ReadAction = 'instance.work_read';

    /** The catalogue reads the composed read sends. */
    public const array ComposedActions = ['file.read', 'git.history.read', 'git.worktree.read', 'incus.instance.read'];

    /** The options of those reads it uses, each behind its own feature. */
    public const array ComposedFeatures = ['git.history.count_set', 'git.history.reachable_not_remotes', 'git.history.reachable_sets',
        'git.history.reachable_skip', 'git.history.reached', 'git.worktree.lossy_names', 'git.worktree.stashes_except', 'git.worktree.untracked_except'];

    /** Main's bound on the commits handed to the default's held step: above it nothing is inherited. */
    public const int HeldCommits = 5000;

    /** Orbit writes these two files at the workspace root; an untracked copy there is not work. */
    private const array OrbitFiles = ['.env', '.env.testing'];

    private const string Workspace = '/srv/workspace';

    /** How many names the answer carries of each class, and how long each may be. */
    private const int Names = 5;

    private const int NameLength = 200;

    /** The most input bytes one composed order carries inline: the signed order holds 4 KiB once base64 encoded. */
    private const int InlineBytes = 2400;

    /** A signed read's whole budget inside the request, as the SSH read's 4 s command bound. */
    public const float RequestSeconds = 4.0;

    /** Time a reply needs to come back after the Node's budget ends. */
    private const float ReplySeconds = 0.5;

    /** A lost reply is read once more: the first send and one fresh send. */
    private const int Sends = 2;

    /** The most of the budget the Node's capability report may take. */
    private const float LookupSeconds = 1.0;

    public function __construct(private SshExecutor $ssh, private SshKeyProvider $keys, private KnownHostsStore $hosts,
        private NodeReadBus $reads) {}

    /**
     * `$published`: commits origin holds that no remote ref in the workspace names, such as the commit a task copy's publish pushed.
     * They and their history do not count as unpushed.
     *
     * @param  list<string>  $published
     * @return array{instance_id: int, state: string, reason: ?string, read_at: string, duration_ms: int, baseline: ?string,
     *     head: ?string, head_commit: ?string, uncommitted: ?int, unpushed: ?int, modified: ?array<string, mixed>, untracked: ?array<string, mixed>,
     *     commits: ?array{count: int, branch_count: int, branches: list<array{name: string, count: int}>, head: int}, stashes: ?array<string, mixed>}
     */
    public function read(Instance $instance, array $published = []): array
    {
        $started = hrtime(true);
        $runtime = $this->runtime($instance);
        $answer = null;
        if ($runtime !== null) {
            $baseline = $runtime->workspace_baseline;
            $default = $baseline === null && $instance->name !== DefaultInstanceName::Name ? $this->defaultRuntime($instance) : null;
            $baseline = $instance->name === DefaultInstanceName::Name ? null : $baseline;
            // The signed read's whole request budget counts from here: the capability lookup is part of it.
            $deadline = $started / 1e9 + self::RequestSeconds;
            $reported = $this->reads->capabilities($instance->node_id, min($deadline, hrtime(true) / 1e9 + self::LookupSeconds));
            if (array_diff(self::ComposedActions, $reported['actions']) === [] && array_diff(self::ComposedFeatures, $reported['features']) === []) {
                $answer = $this->composed($instance, $runtime, $default, $baseline, $published, $deadline);
            } elseif (in_array(self::ReadAction, $reported['actions'], true)) {
                $answer = $this->signed($instance, $runtime, $default, $baseline, $published, $deadline);
            } else {
                $arguments = ['read', $runtime->incus_project, $runtime->container_name, RuntimeHibernation::asleepPath(RuntimeHibernation::key($instance->id))];
                if ($default !== null) {
                    array_push($arguments, $default->incus_project, $default->container_name);
                }
                $answer = $this->decode($this->execute($instance, $arguments, $baseline, published: $published));
            }
        }

        return self::shape($instance->id, $answer, intdiv(hrtime(true) - $started, 1_000_000));
    }

    /**
     * The baseline a container create or clone records: local branch heads, stash ids and the untracked set (null above
     * 2,000 entries). Null when the workspace cannot be read.
     *
     * @return array{heads: list<string>, stashes: list<string>, untracked: list<string>|null}|null
     */
    public function baseline(Instance $instance): ?array
    {
        $runtime = $this->runtime($instance);
        if ($runtime === null) {
            return null;
        }
        $answer = null;
        foreach ([0, ...self::BaselineRetrySeconds] as $try => $pause) {
            if ($pause > 0) {
                Sleep::for($pause)->seconds();
            }
            $result = $this->execute($instance, ['record', $runtime->incus_project, $runtime->container_name], null, self::RecordBytes,
                budget: self::BaselineBudgetSeconds, timeout: self::BaselineTimeoutSeconds, command: self::BaselineCommandSeconds);
            $answer = $this->decode($result);
            if ($answer !== null && is_array($answer['heads'] ?? null)) {
                break;
            }
            Log::warning('A workspace baseline read failed.', ['instance_id' => $instance->id, 'try' => $try + 1,
                'tries' => count(self::BaselineRetrySeconds) + 1, ...self::failure($result), 'reason' => $answer['reason'] ?? null]);
            $answer = null;
        }
        if ($answer === null) {
            return null;
        }
        $oids = static fn (mixed $values): array => array_values(array_filter(is_array($values) ? $values : [],
            static fn (mixed $oid): bool => is_string($oid) && preg_match('/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/', $oid) === 1));
        $untracked = $answer['untracked'] ?? null;

        return ['heads' => $oids($answer['heads']), 'stashes' => $oids($answer['stashes'] ?? []),
            'untracked' => is_array($untracked) ? array_values(array_filter($untracked, is_string(...))) : null];
    }

    /**
     * The predating signed read: one `instance.work_read` order to the Node's executor, and its reply by `$deadline` (`hrtime`
     * seconds, the request's budget). Null, which reads as `unreachable`, when no send reached the bus or a line is not this
     * read's answer.
     *
     * @param  array<string, mixed>|null  $baseline
     * @param  list<string>  $published
     * @return array<string, mixed>|null
     */
    private function signed(Instance $instance, InstanceRuntime $runtime, ?InstanceRuntime $default, ?array $baseline, array $published, float $deadline): ?array
    {
        $node = $instance->node_id;
        $input = ['project' => $runtime->incus_project, 'name' => $runtime->container_name,
            ...($default === null ? [] : ['default' => ['project' => $default->incus_project, 'name' => $default->container_name]])];
        try {
            if ($baseline !== null || $published !== []) {
                // A baseline may name up to 2,000 untracked files: the order names it by its hash.
                $blob = $this->reads->content($node, json_encode(['baseline' => $baseline, 'published' => $published],
                    JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), $deadline);
                if ($blob === null) {
                    // The content went out and its acknowledgement is missing at the deadline: a lost answer, not a failure to send.
                    return ['state' => 'unknown', 'reason' => 'timeout'];
                }
                $input['state'] = ['blob' => $blob];
            }
        } catch (Throwable $error) {
            Log::warning('A signed workspace read could not start.', ['instance_id' => $instance->id, 'error' => $error::class.': '.mb_strcut($error->getMessage(), 0, 200)]);

            return null;
        }
        $reply = $this->ask($instance, self::ReadAction, (string) $instance->id, static fn (int $budgetMs): array => [...$input, 'budget_ms' => $budgetMs], $deadline);

        return match (true) {
            isset($reply['output']) => $reply['output'],
            ($reply['reason'] ?? null) === 'timeout' => ['state' => 'unknown', 'reason' => 'timeout'],
            default => null,
        };
    }

    /**
     * One signed read: an order to the Node's executor, and its reply by `$deadline`. `$input` takes the Node's budget in ms. A
     * reply that is lost, also by a connection that closed after the order went out, is read once more with a fresh nonce when the
     * budget allows it; a reply still missing at its end is `timeout`, and no reply is taken after it. A read changes nothing, so a
     * second send is harmless. An order that expired, on arrival (`refused` `expired`) or before it ran (`executor.order_expired`),
     * is `timeout`; no send that reached the bus, another refusal or a line that is not this read's answer is `unreachable`.
     *
     * @param  callable(int): array<string, mixed>  $input
     * @return array{output: array<string, mixed>}|array{failed: string}|array{reason: string}
     */
    private function ask(Instance $instance, string $action, string $target, callable $input, float $deadline): array
    {
        $node = $instance->node_id;
        $now = static fn (): float => hrtime(true) / 1e9;
        try {
            $signer = ExecutorOrderSigner::fromConfig();
        } catch (Throwable $error) {
            Log::warning('A signed workspace read could not start.', ['instance_id' => $instance->id, 'error' => $error::class.': '.mb_strcut($error->getMessage(), 0, 200)]);

            return ['reason' => 'unreachable'];
        }
        $sends = 0;
        $failed = 0;
        while ($sends < self::Sends && ($left = $deadline - $now()) > self::ReplySeconds) {
            $sends++;
            $budget = min(self::BudgetSeconds, $left - self::ReplySeconds);
            try {
                $order = $signer->signRead($node, $action, $target, $input(max(1, (int) floor($budget * 1000))), (int) ceil($left * 1000));
                $line = $this->reads->read($node, $order, min($deadline, $now() + $budget + self::ReplySeconds));
            } catch (Throwable $error) {
                // The connection may have closed after the order went out: a lost reply, which the next send reads again.
                Log::warning('A signed workspace read lost its connection.', ['instance_id' => $instance->id, 'action' => $action, 'send' => $sends,
                    'error' => $error::class.': '.mb_strcut($error->getMessage(), 0, 200)]);
                $failed++;

                continue;
            }
            if ($line !== null) {
                return self::answer($line, $order->operation, $target, $action);
            }
        }

        return ['reason' => $sends > 0 && $failed === $sends ? 'unreachable' : 'timeout'];
    }

    /**
     * An executor's result line for this read: its decoded `output`, its failure code, or a reason.
     *
     * @param  array<string, mixed>  $line
     * @return array{output: array<string, mixed>}|array{failed: string}|array{reason: string}
     */
    private static function answer(array $line, string $operation, string $target, string $action): array
    {
        if (($line['operation'] ?? null) !== $operation || ($line['target'] ?? null) !== $target || ($line['action'] ?? null) !== $action) {
            return ['reason' => 'unreachable'];
        }
        $status = $line['status'] ?? null;
        if (($status === 'failed' && ($line['code'] ?? null) === 'executor.order_expired') || ($status === 'refused' && ($line['reason'] ?? null) === 'expired')) {
            return ['reason' => 'timeout'];
        }
        if ($status === 'failed' && is_string($line['code'] ?? null)) {
            return ['failed' => $line['code']];
        }
        if ($status !== 'output' || ! is_string($line['stdout'] ?? null)) {
            return ['reason' => 'unreachable'];
        }
        try {
            return ['output' => ValidatedData::object(json_decode($line['stdout'], true, 16, JSON_THROW_ON_ERROR))];
        } catch (Throwable) {
            return ['reason' => 'unreachable'];
        }
    }

    /**
     * The composed read (docs/reference/gateway-engine.md#the-workspace-read): main's `instance.work_read`, step by step, as
     * catalogue reads inside the same request budget. `incus.instance.read` tells a running copy from a stopped one, `file.read`
     * the asleep marker; `git.worktree.read` reads the work tree and, for a copy that recorded no baseline, the default's;
     * `git.history.read` counts the commits beyond the baseline, the published commits and every remote-tracking ref, lists them
     * for the default's held step and asks that step. The answer is the reader's JSON, shaped as every other read.
     *
     * @param  array<string, mixed>|null  $baseline
     * @param  list<string>  $published
     * @return array<string, mixed>
     */
    private function composed(Instance $instance, InstanceRuntime $runtime, ?InstanceRuntime $default, ?array $baseline, array $published, float $deadline): array
    {
        $copy = ['project' => $runtime->incus_project, 'name' => $runtime->container_name];
        try {
            if (! $this->running($instance, $copy, $deadline)) {
                $marker = $this->call($instance, 'file.read', static fn (): array => ['path' => RuntimeHibernation::asleepPath(RuntimeHibernation::key($instance->id))],
                    $deadline, 'stopped');

                return ['state' => 'unknown', 'reason' => ($marker['state'] ?? null) === 'present' ? 'asleep' : 'stopped'];
            }
            $kind = $baseline !== null ? 'recorded' : 'none';
            $known = is_array($baseline['untracked'] ?? null) ? array_values(array_filter($baseline['untracked'], is_string(...))) : [];
            $tree = $this->worktree($instance, $copy, $deadline, 'not_a_repository', [
                'untracked_except' => $this->carry($instance, array_values(array_unique([...$known, ...self::OrbitFiles])), $deadline),
                'stashes_except' => $this->carry($instance, self::oids($baseline['stashes'] ?? []), $deadline),
            ]);
            $defaultHeads = [];
            if ($baseline === null && $default !== null) {
                $found = $this->defaultBaseline($instance, $default, $deadline);
                if ($found !== null) {
                    [$defaultHeads, $baseline, $kind] = [$found['heads'], $found, 'default_now'];
                }
            }
            $baseline ??= [];
            $seen = self::oids($baseline['stashes'] ?? []);
            $stashes = [];
            foreach (is_array($tree['stashes'] ?? null) ? $tree['stashes'] : [] as $stash) {
                if (is_array($stash) && is_string($stash['commit'] ?? null) && ! in_array($stash['commit'], $seen, true)) {
                    $stashes[] = self::text(is_string($stash['label'] ?? null) ? $stash['label'] : '');
                }
            }
            $heads = [];
            foreach (is_array($tree['heads'] ?? null) ? $tree['heads'] : [] as $head) {
                $commit = is_array($head) ? ($head['commit'] ?? null) : null;
                if (is_array($head) && is_string($head['ref'] ?? null) && str_starts_with($head['ref'], 'refs/heads/') && is_string($commit) && self::oid($commit)) {
                    $heads[] = [self::text(substr($head['ref'], strlen('refs/heads/'))), $commit];
                }
            }
            // A commit that a publish pushed is on origin, and so is its history: a copy never fetches, so no remote ref names it.
            $negative = array_values(array_unique([...self::oids($baseline['heads'] ?? []), ...self::oids($published)]));
            sort($negative);
            $tips = array_values(array_unique(array_column($heads, 1)));
            sort($tips);
            [$count, $own] = $tips === [] ? [0, []] : $this->unpushed($instance, $copy, $default, $tips, $negative, $kind === 'default_now' ? $defaultHeads : null, $deadline);
            $branches = array_values(array_filter($heads, static fn (array $head): bool => ($own[$head[1]] ?? 0) > 0));
            usort($branches, static fn (array $a, array $b): int => [$a[0], $a[1]] <=> [$b[0], $b[1]]);
            $counted = array_map(static fn (array $head): array => ['name' => $head[0], 'count' => $own[$head[1]]], array_slice($branches, 0, self::Names));
            $branch = is_string($tree['branch'] ?? null) && trim($tree['branch'], " \t\n\r\v\f") !== '' ? self::text($tree['branch']) : null;
            $current = null;
            foreach ($heads as [$name, $commit]) {
                if ($name === $branch) {
                    $current = $commit;
                    break;
                }
            }
            $modified = self::paths($tree['modified'] ?? null);
            $untracked = self::paths($tree['untracked'] ?? null);
            $dirty = $modified['count'] + $untracked['count'] + $count + count($stashes) > 0;

            return ['state' => $dirty ? 'dirty' : 'clean', 'reason' => null, 'baseline' => $kind, 'head' => $branch, 'head_commit' => $current,
                'modified' => $modified, 'untracked' => $untracked,
                'commits' => ['count' => $count, 'branch_count' => count($branches), 'branches' => $counted, 'head' => $current === null ? 0 : ($own[$current] ?? 0)],
                'stashes' => ['count' => count($stashes), 'names' => array_slice($stashes, 0, self::Names)]];
        } catch (WorkspaceReadUnknown $unknown) {
            return ['state' => 'unknown', 'reason' => $unknown->reason];
        }
    }

    /**
     * Whether the container runs, by `incus.instance.read`, which never starts it. A container Incus does not hold, or a read
     * that fails, is `unreachable`, as main's state query.
     *
     * @param  array{project: string, name: string}  $container
     */
    private function running(Instance $instance, array $container, float $deadline): bool
    {
        $read = $this->call($instance, 'incus.instance.read', static fn (int $budgetMs): array => [...$container, 'timeout_seconds' => max(1, intdiv($budgetMs + 999, 1000))],
            $deadline, 'unreachable');
        if (($read['state'] ?? null) !== 'present') {
            throw new WorkspaceReadUnknown('unreachable');
        }

        return ($read['status'] ?? null) === 'Running';
    }

    /**
     * One `git.worktree.read` of `/srv/workspace` as `agent`, every name decoded as main decodes it (`lossy_names`). An absent
     * work tree, or a read that fails, is `$failure`.
     *
     * @param  array{project: string, name: string}  $container
     * @param  array<string, mixed>  $options
     * @return array<string, mixed>
     */
    private function worktree(Instance $instance, array $container, float $deadline, string $failure, array $options = []): array
    {
        $tree = $this->call($instance, 'git.worktree.read', static fn (int $budgetMs): array => ['worktree' => self::Workspace,
            'at' => ['instance' => $container, 'user' => 'agent'], 'budget_ms' => min(10_000, $budgetMs), 'lossy_names' => true, ...$options], $deadline, $failure);
        if (($tree['state'] ?? null) !== 'present') {
            throw new WorkspaceReadUnknown($failure);
        }

        return $tree;
    }

    /**
     * The default's branch heads and stashes now, as the baseline of a copy that recorded none; null when the default does not run
     * or cannot be read, unless the budget ran out.
     *
     * @return array{heads: list<string>, stashes: list<string>, untracked: null}|null
     */
    private function defaultBaseline(Instance $instance, InstanceRuntime $default, float $deadline): ?array
    {
        $container = ['project' => $default->incus_project, 'name' => $default->container_name];
        try {
            if (! $this->running($instance, $container, $deadline)) {
                return null;
            }
            $tree = $this->worktree($instance, $container, $deadline, 'unreadable');
        } catch (WorkspaceReadUnknown $unknown) {
            if ($unknown->reason === 'timeout') {
                throw $unknown;
            }

            return null;
        }
        $heads = self::oids(array_map(static fn (mixed $head): mixed => is_array($head) ? ($head['commit'] ?? null) : null, is_array($tree['heads'] ?? null) ? $tree['heads'] : []));
        $heads = array_values(array_unique($heads));
        sort($heads);
        $stashes = self::oids(array_map(static fn (mixed $stash): mixed => is_array($stash) ? ($stash['commit'] ?? null) : null, is_array($tree['stashes'] ?? null) ? $tree['stashes'] : []));

        return ['heads' => $heads, 'stashes' => $stashes, 'untracked' => null];
    }

    /**
     * The commits the copy's branches reach beyond `$negative` and every remote-tracking ref, less those the default still holds
     * and reaches (`$defaultHeads`, only for a `default_now` baseline): their count, and each tip's own count. A tip that the
     * exclusions reach counts 0, so a branch counts exactly when main's `lost` holds its commit.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<string>  $tips
     * @param  list<string>  $negative
     * @param  list<string>|null  $defaultHeads
     * @return array{int, array<string, int>}
     */
    private function unpushed(Instance $instance, array $copy, ?InstanceRuntime $default, array $tips, array $negative, ?array $defaultHeads, float $deadline): array
    {
        $not = $this->carry($instance, $negative, $deadline);
        // The total takes main's tips as a kind, every ref under refs/heads/; each tip's own count takes the tip alone.
        $set = static fn (array $tips, array $minus): array => ['count_set' => [...$tips, 'not' => $not, 'not_remotes' => true, 'ignore_missing' => true,
            ...($minus === [] ? [] : ['minus' => $minus])]];
        $inherited = [];
        if ($defaultHeads !== null && $defaultHeads !== [] && $default !== null) {
            $lost = self::number($this->history($instance, $copy, [$set(['tips_refs' => ['heads']], [])], $deadline)[0]);
            if ($lost > 0 && $lost <= self::HeldCommits) {
                $inherited = $this->held($instance, $default, $this->lost($instance, $copy, $not, $deadline), $defaultHeads, $deadline);
            }
        }
        $minus = $this->carry($instance, $inherited, $deadline);
        $queries = [$set(['tips_refs' => ['heads']], $minus), ...array_map(static fn (string $tip): array => $set(['tips' => [$tip]], $minus), $tips)];
        $answers = [];
        foreach (self::batches($queries) as $batch) {
            array_push($answers, ...$this->history($instance, $copy, $batch, $deadline));
        }
        $own = [];
        foreach ($tips as $index => $tip) {
            $own[$tip] = self::number($answers[$index + 1] ?? null);
        }

        return [self::number($answers[0] ?? null), $own];
    }

    /**
     * The commits main hands the default's held step, `rev-list <tips> --not --remotes <negative>`, page by page, at most
     * `HeldCommits`. The tips are every ref under refs/heads/ (`tips_refs`) and `$not` is carried as `count_set` takes it, so no
     * number of branches or baseline heads passes the order's 4 KiB.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<string>|array{blob: array{sha256: string}}  $not
     * @return list<string>
     */
    private function lost(Instance $instance, array $copy, array $not, float $deadline): array
    {
        $lost = [];
        $skip = 0;
        do {
            $page = $this->history($instance, $copy, [['reachable' => ['tips_refs' => ['heads'], 'not' => $not, 'not_remotes' => true, 'skip' => $skip]]], $deadline)[0];
            $commits = is_array($page) ? self::oids($page['commits'] ?? []) : [];
            array_push($lost, ...$commits);
            $more = is_array($page) && ($page['truncated'] ?? false) === true && is_int($page['next_skip'] ?? null) && $page['next_skip'] > $skip;
            $skip = $more ? $page['next_skip'] : $skip;
        } while ($more && count($lost) < self::HeldCommits);

        return array_values(array_unique($lost));
    }

    /**
     * Main's held step: the lost commits the default holds and reaches from its branches now, by `reached`'s mask. A default that
     * cannot be read inherits nothing, unless the budget ran out.
     *
     * @param  list<string>  $lost
     * @param  list<string>  $defaultHeads
     * @return list<string>
     */
    private function held(Instance $instance, InstanceRuntime $default, array $lost, array $defaultHeads, float $deadline): array
    {
        if ($lost === []) {
            return [];
        }
        $container = ['project' => $default->incus_project, 'name' => $default->container_name];
        try {
            $answer = $this->history($instance, $container, [['reached' => ['commits' => $this->carry($instance, $lost, $deadline),
                'from' => $this->carry($instance, $defaultHeads, $deadline)]]], $deadline, 'unreadable')[0];
        } catch (WorkspaceReadUnknown $unknown) {
            if ($unknown->reason === 'timeout') {
                throw $unknown;
            }

            return [];
        }
        $mask = is_array($answer) && is_string($answer['mask'] ?? null) ? $answer['mask'] : '';
        $held = [];
        foreach ($lost as $index => $commit) {
            $digit = $mask[intdiv($index, 4)] ?? '0';
            if ((hexdec($digit) & (8 >> ($index % 4))) !== 0) {
                $held[] = $commit;
            }
        }

        return $held;
    }

    /**
     * One `git.history.read` of `/srv/workspace` as `agent`; its answers in order. A read that fails is `$failure`.
     *
     * @param  array{project: string, name: string}  $container
     * @param  list<array<string, mixed>>  $queries
     * @return list<mixed>
     */
    private function history(Instance $instance, array $container, array $queries, float $deadline, string $failure = 'not_a_repository'): array
    {
        $read = $this->call($instance, 'git.history.read', static fn (int $budgetMs): array => ['repository' => self::Workspace,
            'at' => ['instance' => $container, 'user' => 'agent'], 'budget_ms' => min(10_000, $budgetMs), 'queries' => $queries], $deadline, $failure);
        $answers = $read['answers'] ?? null;
        if (! is_array($answers) || ! array_is_list($answers) || count($answers) !== count($queries)) {
            throw new WorkspaceReadUnknown($failure);
        }

        return $answers;
    }

    /**
     * Queries in batches whose JSON stays inside one signed order (`InlineBytes`), at most 64 each.
     *
     * @param  list<array<string, mixed>>  $queries
     * @return list<list<array<string, mixed>>>
     */
    private static function batches(array $queries): array
    {
        $batches = [[]];
        $bytes = 0;
        foreach ($queries as $query) {
            $size = strlen(json_encode($query, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)) + 1;
            $last = count($batches) - 1;
            if ($batches[$last] !== [] && ($bytes + $size > self::InlineBytes || count($batches[$last]) === 64)) {
                $batches[] = [];
                $last++;
                $bytes = 0;
            }
            $batches[$last][] = $query;
            $bytes += $size;
        }

        return $batches;
    }

    /**
     * A list as an order carries it: inline while it is short, else as content the order names by its hash.
     *
     * @param  list<string>  $values
     * @return list<string>|array{blob: array{sha256: string}}
     */
    private function carry(Instance $instance, array $values, float $deadline): array
    {
        $json = json_encode($values, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE);
        if (strlen($json) <= 200) {
            return $values;
        }
        try {
            $blob = $this->reads->content($instance->node_id, $json, $deadline);
        } catch (Throwable $error) {
            Log::warning('A signed workspace read could not publish its content.', ['instance_id' => $instance->id, 'error' => $error::class.': '.mb_strcut($error->getMessage(), 0, 200)]);

            throw new WorkspaceReadUnknown('unreachable');
        }

        // The content went out and its acknowledgement is missing at the deadline: a lost answer, not a failure to send.
        return $blob === null ? throw new WorkspaceReadUnknown('timeout') : ['blob' => $blob];
    }

    /**
     * One catalogue read: its output, or `WorkspaceReadUnknown` with `timeout` for a spent budget and `$failure` for any other
     * failure of the read itself.
     *
     * @param  callable(int): array<string, mixed>  $input
     * @return array<string, mixed>
     */
    private function call(Instance $instance, string $action, callable $input, float $deadline, string $failure): array
    {
        $reply = $this->ask($instance, $action, (string) $instance->node_id, $input, $deadline);
        if (isset($reply['output'])) {
            return $reply['output'];
        }
        if (isset($reply['failed'])) {
            throw new WorkspaceReadUnknown(in_array($reply['failed'], ['git.read_timeout', 'incus.operation_timeout'], true) ? 'timeout' : $failure);
        }

        throw new WorkspaceReadUnknown($reply['reason']);
    }

    /** @return list<string> */
    private static function oids(mixed $values): array
    {
        $oids = [];
        foreach (is_array($values) ? $values : [] as $value) {
            if (is_string($value) && self::oid($value)) {
                $oids[] = $value;
            }
        }

        return $oids;
    }

    private static function oid(string $value): bool
    {
        return preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/', $value) === 1;
    }

    /** A count a history read answered; anything else is no answer of this read. */
    private static function number(mixed $value): int
    {
        return is_int($value) && $value >= 0 ? $value : throw new WorkspaceReadUnknown('not_a_repository');
    }

    /** A name as main's reader answers it: at most 200 characters, the last one an ellipsis when it was cut. */
    private static function text(string $name): string
    {
        return mb_strlen($name) <= self::NameLength ? $name : mb_substr($name, 0, self::NameLength - 1).'…';
    }

    /**
     * A path class of `git.worktree.read` as main counts it: the full count and the first names.
     *
     * @return array{count: int, names: list<string>}
     */
    private static function paths(mixed $class): array
    {
        if (! is_array($class) || ! is_int($class['count'] ?? null) || ! is_array($class['paths'] ?? null)) {
            throw new WorkspaceReadUnknown('not_a_repository');
        }

        return ['count' => $class['count'], 'names' => array_map(self::text(...), array_slice(array_values(array_filter($class['paths'], is_string(...))), 0, self::Names))];
    }

    private function runtime(Instance $instance): ?InstanceRuntime
    {
        $runtime = $instance->runtime()->first();
        if ($runtime === null || $instance->node->status !== LifecycleStatus::Active
            || ! in_array($runtime->incus_project, InstancePlacement::projects(), true)
            || $runtime->container_name !== InstanceContainer::name($instance)) {
            return null;
        }

        return $runtime;
    }

    /** The Project default's container on the same Node: the fall-back baseline of an Instance that has none. */
    private function defaultRuntime(Instance $instance): ?InstanceRuntime
    {
        $default = Instance::query()->where('project_id', $instance->project_id)->where('node_id', $instance->node_id)
            ->where('name', DefaultInstanceName::Name)->first();

        return $default === null ? null : $this->runtime($default);
    }

    /**
     * @param  list<string>  $arguments
     * @param  array<string, mixed>|null  $baseline
     * @param  list<string>  $published
     */
    private function execute(Instance $instance, array $arguments, ?array $baseline, int $bytes = self::ReadBytes, array $published = [],
        float $budget = self::BudgetSeconds, int $timeout = 3, int $command = 4): CommandResult|string|null
    {
        $node = $instance->node;
        if (! is_string($node->wireguard_ip) || $node->wireguard_ip === '') {
            return null;
        }
        // Base64 keeps every byte of a stored name intact on its way into the reader's Python source.
        $literal = static fn (mixed $value): string => 'json.loads(base64.b64decode("'.base64_encode(json_encode($value, JSON_THROW_ON_ERROR)).'"))';
        $prelude = "import base64\nimport json\nINSTANCE_PROJECTS = ".$literal(InstancePlacement::projects())."\nBASELINE = ".$literal($baseline)
            ."\nPUBLISHED = ".$literal($published)."\nBUDGET = ".$budget."\n";
        try {
            return $this->ssh->execute(new SshConnection(
                host: $node->wireguard_ip, user: $node->user, port: 22,
                identityFile: $this->keys->privateKeyPath(), knownHostsFile: $this->hosts->path(),
                connectTimeout: 2, commandTimeout: $command,
            ), new RemoteCommand(
                ['timeout', (string) $timeout, 'python3', '-', ...$arguments],
                input: $prelude.File::get(resource_path('instances/workspace-git-read.py')),
                maxOutputBytes: $bytes, timeout: $command,
            ));
        } catch (Throwable $error) {
            return $error instanceof ProcessTimedOutException || $error->getPrevious() instanceof ProcessTimedOutException
                ? 'timeout' : $error::class.': '.mb_strcut($error->getMessage(), 0, 500);
        }
    }

    /**
     * What a failed read's SSH call returned, for the log: its exit code and the end of its stderr, `timeout`, or the error it threw.
     *
     * @return array<string, mixed>
     */
    private static function failure(CommandResult|string|null $result): array
    {
        return match (true) {
            $result instanceof CommandResult => ['exit_code' => $result->exitCode, 'stderr' => mb_strcut(trim($result->stderr), -500),
                'stdout_bytes' => strlen($result->stdout)],
            default => ['error' => $result ?? 'no connection'],
        };
    }

    /**
     * An answer of the reader, an unknown answer with `timeout` when the SSH call or the outer bound (exit 124) ran out,
     * or null for every other failure, such as the error text of a call that threw.
     *
     * @return array<string, mixed>|null
     */
    private function decode(CommandResult|string|null $result): ?array
    {
        if ($result === 'timeout' || ($result instanceof CommandResult && $result->exitCode === 124)) {
            return ['state' => 'unknown', 'reason' => 'timeout'];
        }
        if (! $result instanceof CommandResult || ! $result->succeeded()) {
            return null;
        }
        try {
            return ValidatedData::object(json_decode($result->stdout, true, 16, JSON_THROW_ON_ERROR));
        } catch (Throwable) {
            return null;
        }
    }

    /**
     * @param  array<string, mixed>|null  $answer
     * @return array{instance_id: int, state: string, reason: ?string, read_at: string, duration_ms: int, baseline: ?string,
     *     head: ?string, head_commit: ?string, uncommitted: ?int, unpushed: ?int, modified: ?array<string, mixed>, untracked: ?array<string, mixed>,
     *     commits: ?array{count: int, branch_count: int, branches: list<array{name: string, count: int}>, head: int}, stashes: ?array<string, mixed>}
     */
    private static function shape(int $instanceId, ?array $answer, int $milliseconds): array
    {
        $at = now()->toIso8601ZuluString();
        $state = $answer['state'] ?? null;
        $classes = [];
        foreach (['modified', 'untracked', 'stashes'] as $class) {
            $classes[$class] = self::listed($answer[$class] ?? null);
        }
        $commits = self::commits($answer['commits'] ?? null);
        if (! in_array($state, ['clean', 'dirty'], true) || in_array(null, $classes, true) || $commits === null
            || ! in_array($answer['baseline'] ?? null, ['recorded', 'default_now', 'none'], true)) {
            $reason = $answer['reason'] ?? null;

            return ['instance_id' => $instanceId, 'state' => 'unknown',
                'reason' => $state === 'unknown' && in_array($reason, self::Reasons, true) ? $reason : 'unreachable',
                'read_at' => $at, 'duration_ms' => $milliseconds, 'baseline' => null, 'head' => null, 'head_commit' => null, 'uncommitted' => null,
                'unpushed' => null, 'modified' => null, 'untracked' => null, 'commits' => null, 'stashes' => null];
        }
        $uncommitted = $classes['modified']['count'] + $classes['untracked']['count'];
        $dirty = $uncommitted + $commits['count'] + $classes['stashes']['count'] > 0;

        return ['instance_id' => $instanceId, 'state' => $dirty ? 'dirty' : 'clean', 'reason' => null, 'read_at' => $at,
            'duration_ms' => $milliseconds, 'baseline' => $answer['baseline'],
            'head' => is_string($answer['head'] ?? null) ? $answer['head'] : null,
            'head_commit' => is_string($answer['head_commit'] ?? null) && preg_match('/\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z/', $answer['head_commit']) === 1 ? $answer['head_commit'] : null,
            'uncommitted' => $uncommitted, 'unpushed' => $commits['count'],
            'modified' => $classes['modified'], 'untracked' => $classes['untracked'], 'commits' => $commits, 'stashes' => $classes['stashes']];
    }

    /** @return array{count: int, names: list<string>}|null */
    private static function listed(mixed $class): ?array
    {
        if (! is_array($class) || ! is_int($class['count'] ?? null) || $class['count'] < 0 || ! is_array($class['names'] ?? null)) {
            return null;
        }
        $names = array_values(array_filter($class['names'], is_string(...)));

        return ['count' => $class['count'], 'names' => array_slice($names, 0, 5)];
    }

    /**
     * `head`: how many of the counted commits the checked-out branch holds; an answer without it holds none, so none is cleared.
     *
     * @return array{count: int, branch_count: int, branches: list<array{name: string, count: int}>, head: int}|null
     */
    private static function commits(mixed $class): ?array
    {
        if (! is_array($class) || ! is_int($class['count'] ?? null) || ! is_int($class['branch_count'] ?? null) || ! is_array($class['branches'] ?? null)) {
            return null;
        }
        $head = $class['head'] ?? 0;
        $head = is_int($head) && $head >= 0 && $head <= $class['count'] ? $head : 0;
        $branches = [];
        foreach (array_slice($class['branches'], 0, 5) as $branch) {
            if (is_array($branch) && is_string($branch['name'] ?? null) && is_int($branch['count'] ?? null)) {
                $branches[] = ['name' => $branch['name'], 'count' => $branch['count']];
            }
        }

        return ['count' => $class['count'], 'branch_count' => $class['branch_count'], 'branches' => $branches, 'head' => $head];
    }
}

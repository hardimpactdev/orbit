<?php

declare(strict_types=1);

namespace App\Infrastructure\Instances;

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Executor\SignedExecutorOrder;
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
 * (docs/reference/development-containers.md#workspace-work-state). A Node that reports the predating `instance.work_read`
 * answers that one signed read (a temporary fallback, see read()). A Node without it whose executor reports every catalogue read
 * and feature the composition uses (`ComposedActions`, `ComposedFeatures`) answers it as a chain of signed reads over the machine
 * bus (docs/reference/executor.md#signed-reads, docs/reference/gateway-engine.md#the-workspace-read), composed here. Any other Node gets one bounded SSH call that runs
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

    /**
     * The options of those reads it uses, each behind its own feature. `git.at_safe_directory` (ORB-6591) is required because guest
     * Git refuses a `.git` that `agent` does not own, as in ordinary copies, without `safe.directory` for the order's own path; until a
     * Node reports it, that Node uses the predating `instance.work_read`. `git.at_overridden_keys` is required because without it guest
     * Git refuses a work tree whose configuration sets `core.hooksPath`, as Vite+'s hooks do, though every call overrides that key.
     */
    public const array ComposedFeatures = ['git.at_overridden_keys', 'git.at_safe_directory', 'git.history.count_set', 'git.history.reachable_not_remotes', 'git.history.reachable_sets',
        'git.history.reachable_skip', 'git.history.reached', 'git.worktree.counts_only', 'git.worktree.heads_bound', 'git.worktree.lossy_names',
        'git.worktree.untracked_except'];

    /** Main's bound on the commits handed to the default's held step: above it nothing is inherited. */
    public const int HeldCommits = 5000;

    /** The most entries one list of `git.history.read` takes. */
    private const int ListEntries = 5000;

    /** The failure of an optional step whose resource Git or Incus could not read: it leaves the step's fallback. */
    private const string Unreadable = 'unreadable';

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
            $reported = $this->reads->capabilities($instance->node_id, min($deadline, hrtime(true) / 1e9 + self::LookupSeconds)) ?? ['actions' => [], 'features' => []];
            // Temporary fallback: the predating `instance.work_read` wins wherever the Node reports it. On real copies the
            // composed read answered `not_a_repository` (the guest Git refuses a `.git` that `agent` does not own), so it runs
            // only on a Node without the predating read until that is fixed and proven on real copies.
            if (in_array(self::ReadAction, $reported['actions'], true)) {
                $answer = $this->signed($instance, $runtime, $default, $baseline, $published, $deadline);
            } elseif (array_diff(self::ComposedActions, $reported['actions']) === [] && array_diff(self::ComposedFeatures, $reported['features']) === []) {
                $answer = $this->composed($instance, $runtime, $default, $baseline, $published, $deadline);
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
     * `$slice` bounds each send's Node budget (the predating read's 2 s); null gives each send what is left of the request.
     *
     * @param  callable(int): array<string, mixed>  $input
     * @return array{output: array<string, mixed>}|array{failed: string}|array{reason: string}
     */
    private function ask(Instance $instance, string $action, string $target, callable $input, float $deadline, ?float $slice = self::BudgetSeconds): array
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
            $budget = min($slice ?? PHP_FLOAT_MAX, $left - self::ReplySeconds);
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
     * the asleep marker; `git.worktree.read` reads the work tree, `HEAD`'s short name and, for a copy that recorded no baseline,
     * the default's; `git.history.read` counts and lists the commits beyond the baseline, the published commits and every
     * remote-tracking ref, and asks the default's held step. The answer is the reader's JSON, shaped as every other read.
     *
     * @param  array<string, mixed>|null  $baseline
     * @param  list<string>  $published
     * @return array<string, mixed>
     */
    private function composed(Instance $instance, InstanceRuntime $runtime, ?InstanceRuntime $default, ?array $baseline, array $published, float $deadline): array
    {
        $copy = ['project' => $runtime->incus_project, 'name' => $runtime->container_name];
        $asleep = fn (): array => ['state' => 'unknown', 'reason' => ($this->call($instance, 'file.read',
            static fn (): array => ['path' => RuntimeHibernation::asleepPath(RuntimeHibernation::key($instance->id))], $deadline, 'stopped')['state'] ?? null) === 'present' ? 'asleep' : 'stopped'];
        try {
            $kind = $baseline !== null ? 'recorded' : 'none';
            $known = is_array($baseline['untracked'] ?? null) ? array_values(array_filter($baseline['untracked'], is_string(...))) : [];
            $except = ['untracked_except' => $this->carry($instance, array_values(array_unique([...$known, ...self::OrbitFiles])), $deadline)];
            // The work tree first: the git family reads the instance's state itself, so a running copy takes no Incus read. A copy
            // with no recorded baseline also needs the default's, which does not depend on it: both go together, read at once.
            $defaulted = $baseline === null && $default !== null;
            $outcomes = $defaulted
                ? $this->callAll($instance, [['git.worktree.read', self::tree($copy, $except), 'not_a_repository'],
                    ['git.worktree.read', self::tree(['project' => $default->incus_project, 'name' => $default->container_name]), self::Unreadable]], $deadline)
                : [self::outcome($this->ask($instance, 'git.worktree.read', (string) $instance->node_id, self::tree($copy, $except), $deadline, null),
                    'git.worktree.read', 'not_a_repository')];
            try {
                $tree = self::present($outcomes[0] instanceof WorkspaceReadUnknown ? throw $outcomes[0] : $outcomes[0], 'not_a_repository');
            } catch (WorkspaceReadUnknown $unknown) {
                if ($unknown->failure === 'git.instance_unavailable') {
                    return $asleep();
                }
                if ($unknown->failure !== 'git.instance_unreachable') {
                    throw $unknown;
                }
                // Main's state query failing is `unreachable`; a running copy whose `incus exec` failed is `not_a_repository`.
                if (! $this->running($instance, $copy, $deadline, 'unreachable')) {
                    return $asleep();
                }

                throw new WorkspaceReadUnknown('not_a_repository');
            }
            $defaultHeads = [];
            if ($defaulted) {
                $found = self::defaultBaseline($outcomes[1]);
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
            $tips = self::sorted(array_column($heads, 1));
            // Main's rev-list skips an id it cannot find (--ignore-missing), so one of the other object format counts for nothing.
            $width = $tips === [] ? 0 : strlen($tips[0]);
            $negative = self::sorted(array_filter([...self::oids($baseline['heads'] ?? []), ...self::oids($published)],
                static fn (string $oid): bool => strlen($oid) === $width));
            $branch = $this->head($instance, $copy, $tree, $deadline);
            $current = null;
            foreach ($heads as [$name, $commit]) {
                if ($name === $branch) {
                    $current = $commit;
                    break;
                }
            }
            // Every tip an exclusion itself, as on a copy whose branches stayed where the baseline found them: nothing is lost,
            // exactly, and no history is read.
            [$count, $members, $own] = $tips === [] || array_diff($tips, $negative) === [] ? [0, [], []]
                : $this->unpushed($instance, $copy, $default, $heads, $tips, $negative, $kind === 'default_now' ? $defaultHeads : null, $current, $deadline);
            $branches = self::ordered(array_values(array_filter($heads, static fn (array $head): bool => isset($members[$head[1]]))));
            $counted = array_map(static fn (array $head): array => ['name' => $head[0], 'count' => $own[$head[1]] ?? 0], array_slice($branches, 0, self::Names));
            [$modified, $untracked] = [self::paths($tree['modified'] ?? null), self::paths($tree['untracked'] ?? null)];
            if (self::cut($modified) || self::cut($untracked)) {
                // The heads took the answer's room before the fifth name: read the names again without them.
                $named = $this->worktree($instance, $copy, $deadline, 'not_a_repository', [...$except, 'heads_bound' => ['first' => 0, 'heads' => [], 'stashes' => []]]);
                [$modified, $untracked] = [self::paths($named['modified'] ?? null), self::paths($named['untracked'] ?? null)];
            }
            $dirty = $modified['count'] + $untracked['count'] + $count + count($stashes) > 0;

            return ['state' => $dirty ? 'dirty' : 'clean', 'reason' => null, 'baseline' => $kind, 'head' => $branch, 'head_commit' => $current,
                'modified' => self::names($modified), 'untracked' => self::names($untracked),
                'commits' => ['count' => $count, 'branch_count' => count($branches), 'branches' => $counted,
                    'head' => $current !== null && isset($members[$current]) ? ($own[$current] ?? 0) : 0],
                'stashes' => ['count' => count($stashes), 'names' => array_slice($stashes, 0, self::Names)]];
        } catch (WorkspaceReadUnknown $unknown) {
            return ['state' => 'unknown', 'reason' => $unknown->reason];
        }
    }

    /**
     * Whether the container runs, by `incus.instance.read`, which never starts it. A container Incus does not hold, or an Incus
     * failure, is `$failure`; a read that was not delivered is `unreachable` or `timeout`.
     *
     * @param  array{project: string, name: string}  $container
     */
    private function running(Instance $instance, array $container, float $deadline, string $failure): bool
    {
        $read = $this->call($instance, 'incus.instance.read', static fn (int $budgetMs): array => [...$container, 'timeout_seconds' => max(1, intdiv($budgetMs + 999, 1000))],
            $deadline, $failure);
        if (($read['state'] ?? null) !== 'present') {
            throw new WorkspaceReadUnknown($failure);
        }

        return ($read['status'] ?? null) === 'Running';
    }

    /**
     * One `git.worktree.read` of `/srv/workspace` as `agent`, every name decoded as main decodes it (`lossy_names`). An absent
     * work tree, or a Git failure, is `$failure`.
     *
     * @param  array{project: string, name: string}  $container
     * @param  array<string, mixed>  $options
     * @return array<string, mixed>
     */
    private function worktree(Instance $instance, array $container, float $deadline, string $failure, array $options = []): array
    {
        return self::present($this->call($instance, 'git.worktree.read', self::tree($container, $options), $deadline, $failure), $failure);
    }

    /**
     * The input of a `git.worktree.read` of `/srv/workspace` as `agent`, with every name decoded as main decodes it.
     *
     * @param  array{project: string, name: string}  $container
     * @param  array<string, mixed>  $options
     * @return callable(int): array<string, mixed>
     */
    private static function tree(array $container, array $options = []): callable
    {
        return static fn (int $budgetMs): array => ['worktree' => self::Workspace, 'at' => ['instance' => $container, 'user' => 'agent'],
            'budget_ms' => min(10_000, $budgetMs), 'lossy_names' => true, ...$options];
    }

    /**
     * A work tree read's answer when a work tree is there; an absent one is `$failure`.
     *
     * @param  array<string, mixed>  $tree
     * @return array<string, mixed>
     */
    private static function present(array $tree, string $failure): array
    {
        return ($tree['state'] ?? null) === 'present' ? $tree : throw new WorkspaceReadUnknown($failure);
    }

    /**
     * `HEAD`'s branch as main reads it, `symbolic-ref --short`: `heads/<name>` where another ref holds the short name. The full
     * read's branch is that name unless such a ref exists, so the `counts_only` read, which answers that call, runs only when one
     * could: `refs/stash` for a branch named `stash`, a name Git may also find in the Git folder (`HEAD`, `FETCH_HEAD` and the like),
     * or one already under `heads/`. A tag or a remote-tracking ref of the name is the known limit. A branch name that is not
     * UTF-8 fails `counts_only`, and the decoded name stands.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  array<string, mixed>  $tree
     */
    private function head(Instance $instance, array $copy, array $tree, float $deadline): ?string
    {
        $full = $tree['branch'] ?? null;
        $stash = is_array($tree['stashes'] ?? null) && $tree['stashes'] !== [];
        $shared = is_string($full) && (($full === 'stash' && $stash) || preg_match('/\A[A-Z_]+\z/', $full) === 1 || str_starts_with($full, 'heads/'));
        $branch = $full;
        if ($shared) {
            try {
                $counted = $this->call($instance, 'git.worktree.read', static fn (int $budgetMs): array => ['worktree' => self::Workspace,
                    'at' => ['instance' => $copy, 'user' => 'agent'], 'budget_ms' => min(10_000, $budgetMs), 'counts_only' => true], $deadline, self::Unreadable);
                $branch = ($counted['state'] ?? null) === 'present' ? ($counted['branch'] ?? null) : $full;
            } catch (WorkspaceReadUnknown $unknown) {
                if ($unknown->reason !== self::Unreadable) {
                    throw $unknown;
                }
            }
        }

        return is_string($branch) && trim($branch, " \t\n\r\v\f") !== '' ? self::text($branch) : null;
    }

    /**
     * The default's branch heads and stashes now, from its work tree read, as the baseline of a copy that recorded none; null when
     * the default does not run or Git cannot read it. A read that was not delivered, or ran out of time, ends the whole read.
     *
     * @param  array<string, mixed>|WorkspaceReadUnknown  $outcome
     * @return array{heads: list<string>, stashes: list<string>, untracked: null}|null
     */
    private static function defaultBaseline(array|WorkspaceReadUnknown $outcome): ?array
    {
        try {
            $tree = self::present($outcome instanceof WorkspaceReadUnknown ? throw $outcome : $outcome, self::Unreadable);
        } catch (WorkspaceReadUnknown $unknown) {
            if ($unknown->reason !== self::Unreadable) {
                throw $unknown;
            }

            return null;
        }
        $heads = self::sorted(self::oids(array_map(static fn (mixed $head): mixed => is_array($head) ? ($head['commit'] ?? null) : null,
            is_array($tree['heads'] ?? null) ? $tree['heads'] : [])));
        $stashes = self::oids(array_map(static fn (mixed $stash): mixed => is_array($stash) ? ($stash['commit'] ?? null) : null, is_array($tree['stashes'] ?? null) ? $tree['stashes'] : []));

        return ['heads' => $heads, 'stashes' => $stashes, 'untracked' => null];
    }

    /**
     * Main's `lost`: the commits the copy's branches reach beyond `$negative` and every remote-tracking ref, less those the default
     * still holds and reaches (`$defaultHeads`, only for `default_now`). Answers their count, the tips main's set holds (`members`)
     * and the own count of each tip the answer names. With no lost commit nothing more is read. Up to 5,000 the set is listed, as
     * main hands it to the held step; above, main inherits nothing, and each tip's membership is one commit less with it as `minus`.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<array{string, string}>  $heads
     * @param  list<string>  $tips
     * @param  list<string>  $negative
     * @param  list<string>|null  $defaultHeads
     * @return array{int, array<string, true>, array<string, int>}
     */
    private function unpushed(Instance $instance, array $copy, ?InstanceRuntime $default, array $heads, array $tips, array $negative, ?array $defaultHeads,
        ?string $current, float $deadline): array
    {
        $not = $this->carry($instance, $this->heldByCopy($instance, $copy, $negative, $deadline), $deadline);
        $query = static fn (array $tips, bool $branches, array $minus): array => ['count_set' => ['tips' => $tips,
            ...($branches ? ['tips_refs' => ['heads']] : []), 'not' => $not, 'not_remotes' => true, 'ignore_missing' => true,
            ...($minus === [] ? [] : ['minus' => $minus])]];
        // The first order asks everything that needs no earlier answer: the count, whether the copy holds every head of the default
        // (`reached` of them from themselves), and, when they fit the same order, each tip's membership and own count.
        $width = strlen($tips[0]);
        $defaultHeads = $default === null ? [] : array_slice(array_values(array_filter($defaultHeads ?? [], static fn (string $head): bool => strlen($head) === $width)), 0, self::ListEntries);
        $first = [$query([], true, [])];
        if ($defaultHeads !== []) {
            $listed = $this->carry($instance, $defaultHeads, $deadline);
            $first[] = ['reached' => ['commits' => $listed, 'from' => $listed]];
        }
        $perTip = [];
        foreach ($tips as $tip) {
            array_push($perTip, $query([], true, [$tip]), $query([$tip], false, []));
        }
        $folded = count(self::batches([...$first, ...$perTip])) === 1;
        $asks = $folded ? [...$first, ...$perTip] : $first;
        $candidates = null;
        if ($defaultHeads !== []) {
            // Main's held step needs the lost commits the default reaches from its heads. Those it reaches from a head that is
            // also one of the copy's branch commits the copy reaches too, from an exclusion, so none is lost. The rest, the
            // default's commits past the copy's branches, are listed in the default in the same round trip as this order.
            $known = $this->carry($instance, array_values(array_intersect($defaultHeads, $tips)), $deadline);
            $outcomes = $this->callAll($instance, [['git.history.read', self::queries($copy, $asks), 'not_a_repository'],
                ['git.history.read', self::queries(['project' => $default->incus_project, 'name' => $default->container_name],
                    [['reachable' => ['tips' => [], 'tips_refs' => ['heads'], 'not' => $known, 'skip' => 0]]]), self::Unreadable]], $deadline);
            $answers = self::answers($outcomes[0], count($asks), 'not_a_repository');
            $candidates = $outcomes[1];
        } else {
            $answers = $this->history($instance, $copy, $asks, $deadline);
        }
        $total = self::number($answers[0]);
        if ($total === 0) {
            return [0, [], []];
        }
        // A lost commit the default reaches from a head the copy holds is reached in the copy too, from that head, which is one of
        // the exclusions: so a copy that holds every head of the default inherits nothing, and main's held step needs no list.
        $inheriting = $defaultHeads !== [] && count(self::masked($defaultHeads, $answers[1] ?? null)) < count($defaultHeads) && $total <= self::HeldCommits;
        if ($inheriting) {
            $past = self::past($candidates);
            if ($past !== null) {
                // The inherited commits are the lost ones among the default's commits past the copy's branches: one order
                // subtracts them from every count (`minus`), with no list of the lost commits.
                return $this->inheriting($instance, $copy, $query, $tips, $past, $deadline);
            }
        }
        if ($folded && ! $inheriting) {
            [$members, $own] = [[], []];
            foreach ($tips as $index => $tip) {
                $at = count($first) + 2 * $index;
                if ($total - self::number($answers[$at] ?? null) === 1) {
                    $members[$tip] = true;
                }
                $own[$tip] = self::number($answers[$at + 1] ?? null);
            }

            return [$total, $members, $own];
        }
        $inherited = [];
        if ($total <= self::HeldCommits) {
            // Up to 5,000 the list itself, main's set, tells each tip's membership, a page per 1,090 commits instead of a query per tip.
            $lost = $this->lost($instance, $copy, $not, $deadline);
            if ($inheriting && count($lost) <= self::HeldCommits) {
                $inherited = $this->held($instance, $default, $lost, $defaultHeads, $deadline);
            }
            $kept = array_flip(array_diff($lost, $inherited));
            $members = array_fill_keys(array_values(array_filter($tips, static fn (string $tip): bool => isset($kept[$tip]))), true);
            $count = $total - count($inherited);
        } else {
            $answers = [];
            foreach (self::batches(array_map(static fn (string $tip): array => $query([], true, [$tip]), $tips)) as $batch) {
                array_push($answers, ...$this->history($instance, $copy, $batch, $deadline));
            }
            $members = [];
            foreach ($tips as $index => $tip) {
                if ($total - self::number($answers[$index] ?? null) === 1) {
                    $members[$tip] = true;
                }
            }
            $count = $total;
        }
        if ($folded && $inherited === []) {
            // Nothing inherited: the first order's own counts already are main's, so no further order is sent.
            $own = [];
            foreach ($tips as $index => $tip) {
                $own[$tip] = self::number($answers[count($first) + 2 * $index + 1] ?? null);
            }

            return [$count, $members, $own];
        }
        // Main counts own commits only for the branches it names and the checked-out one.
        $named = array_slice(self::ordered(array_values(array_filter($heads, static fn (array $head): bool => isset($members[$head[1]])))), 0, self::Names);
        $asked = self::sorted([...array_column($named, 1), ...($current !== null && isset($members[$current]) ? [$current] : [])]);
        $minus = $this->carry($instance, $inherited, $deadline);
        $answers = [];
        foreach (self::batches(array_map(static fn (string $tip): array => $query([$tip], false, $minus), $asked)) as $batch) {
            array_push($answers, ...$this->history($instance, $copy, $batch, $deadline));
        }
        $own = [];
        foreach ($asked as $index => $tip) {
            $own[$tip] = self::number($answers[$index] ?? null);
        }

        return [$count, $members, $own];
    }

    /**
     * Branches in main's order: (name, commit) pairs by code point, which is the byte order of UTF-8, never as numbers.
     *
     * @param  list<array{string, string}>  $heads
     * @return list<array{string, string}>
     */
    private static function ordered(array $heads): array
    {
        usort($heads, static fn (array $a, array $b): int => strcmp($a[0], $b[0]) ?: strcmp($a[1], $b[1]));

        return $heads;
    }

    /**
     * The default's commits past the copy's branches, from its `reachable` answer: [] when Git could not read the default, as main's
     * held step then holds nothing; null when the list did not fit one page, so the lost commits are listed instead.
     *
     * @param  array<string, mixed>|WorkspaceReadUnknown|null  $outcome
     * @return list<string>|null
     */
    private static function past(array|WorkspaceReadUnknown|null $outcome): ?array
    {
        if ($outcome instanceof WorkspaceReadUnknown && $outcome->reason === self::Unreadable) {
            return [];
        }
        $page = self::answers($outcome ?? throw new WorkspaceReadUnknown('not_a_repository'), 1, self::Unreadable)[0];
        if (! is_array($page) || ($page['truncated'] ?? true) !== false || count(self::oids($page['commits'] ?? [])) > self::ListEntries) {
            return null;
        }

        return self::oids($page['commits'] ?? []);
    }

    /**
     * The counts with the default's commits past the copy's branches (`$past`) left out, as main leaves out the inherited ones:
     * the count, each tip's membership (one commit less with it in `minus` too) and own count, in as few orders as fit.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  callable(list<string>, bool, list<string>|array{blob: array{sha256: string}}): array<string, mixed>  $query
     * @param  list<string>  $tips
     * @param  list<string>  $past
     * @return array{int, array<string, true>, array<string, int>}
     */
    private function inheriting(Instance $instance, array $copy, callable $query, array $tips, array $past, float $deadline): array
    {
        $minus = $this->carry($instance, $past, $deadline);
        $queries = [$query([], true, $minus)];
        foreach ($tips as $tip) {
            $queries[] = $query([], true, $this->carry($instance, self::sorted([...$past, $tip]), $deadline));
            $queries[] = $query([$tip], false, $minus);
        }
        $answers = [];
        foreach (self::batches($queries) as $batch) {
            array_push($answers, ...$this->history($instance, $copy, $batch, $deadline));
        }
        $count = self::number($answers[0] ?? null);
        [$members, $own] = [[], []];
        foreach ($tips as $index => $tip) {
            if ($count - self::number($answers[1 + 2 * $index] ?? null) === 1) {
                $members[$tip] = true;
            }
            $own[$tip] = self::number($answers[2 + 2 * $index] ?? null);
        }

        return [$count, $members, $own];
    }

    /**
     * The exclusions as one list within the primitives' 5,000 entries, excluding exactly what main's `--not` list excludes. Main's
     * rev-list skips an id the copy lacks (`--ignore-missing`), so above 5,000 only the ids the copy holds stay: `reached` of the
     * ids from themselves. An id that another id reaches excludes nothing more, so while the list passes 5,000 those are dropped
     * too (`redundant`).
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<string>  $negative
     * @return list<string>
     */
    private function heldByCopy(Instance $instance, array $copy, array $negative, float $deadline): array
    {
        if (count($negative) <= self::ListEntries) {
            return $negative;
        }
        $chunks = array_chunk($negative, self::ListEntries);
        $lists = array_map(fn (array $chunk): array => $this->carry($instance, $chunk, $deadline), $chunks);
        $answers = $this->reached($instance, $copy, array_map(static fn (array $list): array => [$list, $list], $lists), $deadline);
        $held = [];
        foreach ($chunks as $index => $chunk) {
            array_push($held, ...self::masked($chunk, $answers[$index] ?? null));
        }
        $held = $this->redundant($instance, $copy, self::sorted($held), $deadline);
        if (count($held) > self::ListEntries) {
            // More than 5,000 exclusions the copy holds, none of which another reaches: no list of the primitives carries them.
            throw new WorkspaceReadUnknown('not_a_repository');
        }

        return $held;
    }

    /**
     * `$held` less every id that another of them reaches: each part of at most 5,000 ids is checked against every other part by
     * `reached`. Every dropped id is reached from a kept one (reachability has no cycle), so the kept ids exclude the same commits.
     * A pair in one part is never compared, so the next pass parts the ids another way, up to three passes while the list still passes 5,000.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<string>  $held
     * @return list<string>
     */
    private function redundant(Instance $instance, array $copy, array $held, float $deadline): array
    {
        for ($pass = 0; count($held) > self::ListEntries && $pass < 3; $pass++) {
            $count = (int) ceil(count($held) / self::ListEntries);
            $parts = array_fill(0, $count, []);
            foreach ($held as $index => $commit) {
                // The first pass parts the ids in order, the second interleaves them, the third shifts the first by half a part.
                $parts[match ($pass) {
                    0 => intdiv($index, self::ListEntries),
                    1 => $index % $count,
                    default => intdiv(($index + intdiv(self::ListEntries, 2)) % count($held), self::ListEntries) % $count,
                }][] = $commit;
            }
            $lists = array_map(fn (array $part): array => $this->carry($instance, $part, $deadline), $parts);
            [$pairs, $owners] = [[], []];
            foreach ($lists as $one => $list) {
                foreach ($lists as $other => $from) {
                    if ($one !== $other) {
                        [$pairs[], $owners[]] = [[$list, $from], $one];
                    }
                }
            }
            $dropped = [];
            foreach ($this->reached($instance, $copy, $pairs, $deadline) as $query => $answer) {
                foreach (self::masked($parts[$owners[$query]], $answer) as $commit) {
                    $dropped[$commit] = true;
                }
            }
            $held = array_values(array_filter($held, static fn (string $commit): bool => ! isset($dropped[$commit])));
        }

        return $held;
    }

    /**
     * `reached` of each pair's commits from its revisions, in batches; the answers in the pairs' order.
     *
     * @param  array{project: string, name: string}  $copy
     * @param  list<array{mixed, mixed}>  $pairs
     * @return list<mixed>
     */
    private function reached(Instance $instance, array $copy, array $pairs, float $deadline): array
    {
        $answers = [];
        foreach (self::batches(array_map(static fn (array $pair): array => ['reached' => ['commits' => $pair[0], 'from' => $pair[1]]], $pairs)) as $batch) {
            array_push($answers, ...$this->history($instance, $copy, $batch, $deadline));
        }

        return $answers;
    }

    /**
     * The commits main hands the default's held step, `rev-list <tips> --not --remotes <negative>`, page by page. The tips are
     * every ref under refs/heads/ (`tips_refs`) and `$not` is carried as `count_set` takes it, so no number of branches or baseline
     * heads passes the order's 4 KiB.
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
            $page = $this->history($instance, $copy, [['reachable' => ['tips' => [], 'tips_refs' => ['heads'], 'not' => $not, 'not_remotes' => true, 'skip' => $skip]]], $deadline)[0];
            $commits = is_array($page) ? self::oids($page['commits'] ?? []) : [];
            array_push($lost, ...$commits);
            $more = is_array($page) && ($page['truncated'] ?? false) === true && is_int($page['next_skip'] ?? null) && $page['next_skip'] > $skip;
            $skip = $more ? $page['next_skip'] : $skip;
            // Main runs no reach test above 5,000 lost commits, so no more of them are read (G9: the list moved between pages).
        } while ($more && count($lost) <= self::HeldCommits);

        return array_values(array_unique($lost));
    }

    /**
     * Main's held step: the lost commits the default holds and reaches from its branches now, by `reached`'s mask. A default Git
     * cannot read inherits nothing; a read that was not delivered, or ran out of time, ends the whole read.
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
                'from' => $this->carry($instance, array_slice($defaultHeads, 0, self::ListEntries), $deadline)]]], $deadline, self::Unreadable)[0];
        } catch (WorkspaceReadUnknown $unknown) {
            if ($unknown->reason !== self::Unreadable) {
                throw $unknown;
            }

            return [];
        }

        return self::masked($lost, $answer);
    }

    /**
     * The entries of `$commits` whose bit `reached`'s mask sets.
     *
     * @param  list<string>  $commits
     * @return list<string>
     */
    private static function masked(array $commits, mixed $answer): array
    {
        $mask = is_array($answer) && is_string($answer['mask'] ?? null) ? $answer['mask'] : '';
        $set = [];
        foreach ($commits as $index => $commit) {
            if ((hexdec($mask[intdiv($index, 4)] ?? '0') & (8 >> ($index % 4))) !== 0) {
                $set[] = $commit;
            }
        }

        return $set;
    }

    /**
     * One `git.history.read` of `/srv/workspace` as `agent`; its answers in order. A Git failure is `$failure`.
     *
     * @param  array{project: string, name: string}  $container
     * @param  list<array<string, mixed>>  $queries
     * @return list<mixed>
     */
    private function history(Instance $instance, array $container, array $queries, float $deadline, string $failure = 'not_a_repository'): array
    {
        return self::answers($this->call($instance, 'git.history.read', self::queries($container, $queries), $deadline, $failure), count($queries), $failure);
    }

    /**
     * The input of a `git.history.read` of `/srv/workspace` as `agent`.
     *
     * @param  array{project: string, name: string}  $container
     * @param  list<array<string, mixed>>  $queries
     * @return callable(int): array<string, mixed>
     */
    private static function queries(array $container, array $queries): callable
    {
        return static fn (int $budgetMs): array => ['repository' => self::Workspace, 'at' => ['instance' => $container, 'user' => 'agent'],
            'budget_ms' => min(10_000, $budgetMs), 'queries' => $queries];
    }

    /**
     * A history read's answers in order; a read that failed throws its unknown, and an answer of the wrong shape is `$failure`.
     *
     * @param  array<string, mixed>|WorkspaceReadUnknown  $outcome
     * @return list<mixed>
     */
    private static function answers(array|WorkspaceReadUnknown $outcome, int $count, string $failure): array
    {
        $answers = ($outcome instanceof WorkspaceReadUnknown ? throw $outcome : $outcome)['answers'] ?? null;
        if (! is_array($answers) || ! array_is_list($answers) || count($answers) !== $count) {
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

        return $batches === [[]] ? [] : $batches;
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
     * One catalogue read: its output, or `WorkspaceReadUnknown`. A spent budget is `timeout`. A failure of the action's own
     * family, the executor having read and found the resource unreadable, is `$failure`. Every other failure is a read that was
     * not delivered, such as a blob it could not fetch or input it refused, and is `unreachable`, as main's signed read gives it.
     *
     * @param  callable(int): array<string, mixed>  $input
     * @return array<string, mixed>
     */
    private function call(Instance $instance, string $action, callable $input, float $deadline, string $failure): array
    {
        // A composed read is a chain: each read takes what is left of the request, so a slow Git call is not cut at a fixed slice.
        $outcome = self::outcome($this->ask($instance, $action, (string) $instance->node_id, $input, $deadline, null), $action, $failure);

        return $outcome instanceof WorkspaceReadUnknown ? throw $outcome : $outcome;
    }

    /**
     * Reads that do not depend on each other, sent together on one connection so the executor runs them at once: each read's
     * output, or its `WorkspaceReadUnknown` as `call` would throw it, in the reads' order. The joint send takes the predating
     * read's first send: a Node budget of at most `BudgetSeconds` and a wait that ends `ReplySeconds` after it, so a reply missing
     * then is signed once more alone, with a fresh nonce, in what is left of the request. The replies that came are kept.
     *
     * @param  list<array{string, callable(int): array<string, mixed>, string}>  $reads  action, input and failure, as `call` takes them
     * @return list<array<string, mixed>|WorkspaceReadUnknown>
     */
    private function callAll(Instance $instance, array $reads, float $deadline): array
    {
        $node = $instance->node_id;
        $target = (string) $node;
        $now = static fn (): float => hrtime(true) / 1e9;
        $replies = array_fill(0, count($reads), null);
        if (($left = $deadline - $now()) > self::ReplySeconds) {
            try {
                $signer = ExecutorOrderSigner::fromConfig();
                $budget = min(self::BudgetSeconds, $left - self::ReplySeconds);
                $orders = array_map(static fn (array $read): SignedExecutorOrder => $signer->signRead($node, $read[0], $target,
                    ($read[1])(max(1, (int) floor($budget * 1000))), (int) ceil($left * 1000)), $reads);
                foreach ($this->reads->readAll($node, $orders, min($deadline, $now() + $budget + self::ReplySeconds)) as $index => $line) {
                    $replies[$index] = $line === null ? null : self::answer($line, $orders[$index]->operation, $target, $reads[$index][0]);
                }
            } catch (Throwable $error) {
                Log::warning('Signed workspace reads sent together lost their connection.', ['instance_id' => $instance->id,
                    'error' => $error::class.': '.mb_strcut($error->getMessage(), 0, 200)]);
            }
        }

        return array_map(fn (array $read, ?array $reply): array|WorkspaceReadUnknown => self::outcome(
            $reply ?? $this->ask($instance, $read[0], $target, $read[1], $deadline, null), $read[0], $read[2]), $reads, $replies);
    }

    /**
     * A read's output, or the `WorkspaceReadUnknown` it ends in. A spent budget is `timeout`. A failure of the action's own
     * family, the executor having read and found the resource unreadable, is `$failure`. Every other failure is a read that was
     * not delivered, such as a blob it could not fetch or input it refused, and is `unreachable`, as main's signed read gives it.
     *
     * @param  array{output: array<string, mixed>}|array{failed: string}|array{reason: string}  $reply
     * @return array<string, mixed>|WorkspaceReadUnknown
     */
    private static function outcome(array $reply, string $action, string $failure): array|WorkspaceReadUnknown
    {
        if (isset($reply['output'])) {
            return $reply['output'];
        }
        if (isset($reply['failed'])) {
            $code = $reply['failed'];
            if (in_array($code, ['git.read_timeout', 'incus.operation_timeout'], true)) {
                return new WorkspaceReadUnknown('timeout');
            }
            $family = strstr($action, '.', true).'.';

            return new WorkspaceReadUnknown(str_starts_with($code, $family) && ! str_ends_with($code, '.input_invalid') ? $failure : 'unreachable', $code);
        }

        return new WorkspaceReadUnknown($reply['reason']);
    }

    /**
     * Unique values in byte order, never compared as numbers.
     *
     * @param  array<array-key, string>  $values
     * @return list<string>
     */
    private static function sorted(array $values): array
    {
        $values = array_values(array_unique($values, SORT_STRING));
        sort($values, SORT_STRING);

        return $values;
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
     * A path class of `git.worktree.read`: the full count and the paths the answer holds.
     *
     * @return array{count: int, paths: list<string>}
     */
    private static function paths(mixed $class): array
    {
        if (! is_array($class) || ! is_int($class['count'] ?? null) || ! is_array($class['paths'] ?? null)) {
            throw new WorkspaceReadUnknown('not_a_repository');
        }

        return ['count' => $class['count'], 'paths' => array_values(array_filter($class['paths'], is_string(...)))];
    }

    /**
     * Whether the answer's bound cut a class before main's fifth name.
     *
     * @param  array{count: int, paths: list<string>}  $class
     */
    private static function cut(array $class): bool
    {
        return count($class['paths']) < min($class['count'], self::Names);
    }

    /**
     * A path class as main answers it: the full count and the first names.
     *
     * @param  array{count: int, paths: list<string>}  $class
     * @return array{count: int, names: list<string>}
     */
    private static function names(array $class): array
    {
        return ['count' => $class['count'], 'names' => array_map(self::text(...), array_slice($class['paths'], 0, self::Names))];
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

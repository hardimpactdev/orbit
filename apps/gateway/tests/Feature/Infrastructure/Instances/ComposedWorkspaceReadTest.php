<?php

declare(strict_types=1);

use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Hibernation\RuntimeHibernation;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceState;
use App\Infrastructure\Instances\ContainerWorkspaceRead;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\Instance;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\Queue;
use Symfony\Component\Process\Process as LocalProcess;
use Tests\Support\TimeBudget;

/*
 * The composed workspace read (docs/reference/gateway-engine.md#the-workspace-read) against main's reader on the same real Git
 * repositories. Main's answer is the fixed reader `workspace-git-read.py`, which `instance.work_read` (work.rs) builds call for
 * call, run over the SSH path with the local Incus stand-in. The composed answer comes from a stand-in executor that answers each
 * catalogue read by its contract (docs/reference/executor.md#the-git-family) with real Git on the same repository, including
 * ORB-6536's `reachable` `not_remotes` and `skip`. No container or Node is contacted.
 */

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/../../Domain/Instances/ContainerInstanceHelpers.php';

beforeEach(function (): void {
    // The fixtures build repositories of up to 5,001 commits and one case sleeps its Node's round-trip latency: 1 to 2 s of processor time and
    // 2 to 6.5 s of wall clock in a four-worker run, from the Git processes of each test (docs/reference/implementation-loop.md#gateway-test-time-limits).
    TimeBudget::seconds(20);
    $this->folder = sys_get_temp_dir().'/composed-read-'.bin2hex(random_bytes(6));
    $default = composedRepositories($this->folder);

    Queue::fake();
    $control = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'control', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit',
    ]));
    $control->roles()->create(['role' => 'swamp', 'status' => 'active']);
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/fixture-ca', 'swamp.run_token' => 'fixture-token']);
    $node = containerDefaultNode();
    $create = containerCreate(containerDefaultProject(), $node);
    $create->forceFill(['status' => 'succeeded', 'finished_at' => now()])->save();
    $this->default = Instance::query()->findOrFail($create->target_id);
    $this->default->update(['status' => InstanceState::Active, 'first_setup_pending' => false]);
    $clone = Instance::query()->create(['project_id' => $this->default->project_id, 'node_id' => $node->id, 'name' => 'feature',
        'status' => InstanceState::Active, 'branch' => 'feature', 'starting_commit' => str_repeat('c', 40),
        'checkout_path' => '/fixture/reservation', 'source_layout' => 'checkout', 'first_setup_pending' => false]);
    app(InstanceContainer::class)->reserve($clone, $node, $this->default);
    $this->clone = $clone->refresh();
    $this->project = $this->clone->runtime()->firstOrFail()->incus_project;
    $this->containers = [
        InstanceContainer::name($this->default) => ['status' => 'Running', 'repo' => $default],
        InstanceContainer::name($this->clone) => ['status' => 'Running', 'repo' => $this->folder.'/clone'],
    ];
    composedSsh();
});

afterEach(function (): void {
    new LocalProcess(['rm', '-rf', '--', $this->folder])->run();
});

/**
 * The Git fixture of each test in `$folder`: a bare origin, a default with local-only work, and a copy of it as the clone. Built once per
 * process, with some 20 Git processes, and copied by every test: the copy takes the origin's path anew in both remotes.
 */
function composedRepositories(string $folder): string
{
    static $template = null;
    if ($template === null) {
        $template = sys_get_temp_dir().'/composed-read-template-'.bin2hex(random_bytes(6));
        // Only the process that built the template removes it: a forked child that exits runs inherited shutdown functions too.
        $owner = getmypid();
        register_shutdown_function(static function () use ($template, $owner): void {
            if (getmypid() === $owner) {
                new LocalProcess(['rm', '-rf', '--', $template])->run();
            }
        });
        mkdir($template, 0700);
        copy(base_path('tests/Fixtures/workspace-git-incus.py'), $template.'/incus');
        chmod($template.'/incus', 0700);
        composedGit($template, 'init', '-q', '--bare', '-b', 'main', $template.'/origin.git');
        composedGit($template, 'clone', '-q', $template.'/origin.git', $template.'/default');
        $default = $template.'/default';
        composedCommit($default, 'README.md', "readme\n");
        composedGit($default, 'push', '-q', 'origin', 'main');
        // A clone's origin/HEAD is a symbolic ref: --remotes reads through it.
        composedGit($default, 'remote', 'set-head', 'origin', 'main');
        composedGit($default, 'checkout', '-q', '-b', 'feature-a');
        composedCommit($default, 'a.txt', "a1\n");
        composedCommit($default, 'a.txt', "a2\n");
        composedGit($default, 'checkout', '-q', 'main');
        file_put_contents($default.'/README.md', "stashed\n");
        composedGit($default, 'stash', 'push', '-q', '-m', 'kept');
        file_put_contents($default.'/notes.txt', "untracked\n");
        file_put_contents($default.'/.env', "APP_KEY=x\n");
        new LocalProcess(['cp', '-a', $default, $template.'/clone'])->mustRun();
    }
    new LocalProcess(['cp', '-a', '--', $template, $folder])->mustRun();
    foreach (['default', 'clone'] as $repository) {
        composedGit($folder.'/'.$repository, 'remote', 'set-url', 'origin', $folder.'/origin.git');
    }

    return $folder.'/default';
}

function composedGit(string $directory, string ...$arguments): string
{
    // Never fall back to the process's own folder: there Git would change the developer's checkout (its origin remote among others).
    if (! is_dir($directory)) {
        throw new RuntimeException("The Git fixture folder {$directory} is missing.");
    }
    $process = new LocalProcess(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test', '-c', 'init.defaultBranch=main', ...$arguments],
        $directory, ['HOME' => sys_get_temp_dir(), 'GIT_CONFIG_NOSYSTEM' => '1']);
    $process->setTimeout(120);
    $process->mustRun();

    return $process->getOutput();
}

function composedCommit(string $repository, string $file, string $content): void
{
    file_put_contents($repository.'/'.$file, $content);
    composedGit($repository, 'add', '--', $file);
    composedGit($repository, 'commit', '-q', '-m', 'change '.$file);
}

/** `$count` commits on the checked-out branch in one fast-import, each its own tree. */
function composedCommits(string $repository, int $count): void
{
    $branch = trim(composedGit($repository, 'symbolic-ref', 'HEAD'));
    $stream = '';
    for ($index = 1; $index <= $count; $index++) {
        $body = "bulk {$index}\n";
        $stream .= "commit {$branch}\ncommitter Fixture <fixture@example.test> ".(1_700_000_000 + $index)." +0000\ndata 5\nbulk\n"
            .($index === 1 ? "from {$branch}^0\n" : '')."M 100644 inline bulk.txt\ndata ".strlen($body)."\n{$body}\n";
    }
    $process = new LocalProcess(['git', 'fast-import', '--quiet'], $repository);
    $process->setInput($stream);
    $process->setTimeout(120);
    $process->mustRun();
    composedGit($repository, 'reset', '-q', '--hard');
}

/** The SSH path: the Node's fixed reader, run here with the Incus stand-in on the same repositories. */
function composedSsh(): void
{
    $folder = test()->folder;
    app()->instance(SshExecutor::class, new class($folder) implements SshExecutor
    {
        public function __construct(private string $folder) {}

        public function execute(SshConnection $connection, RemoteCommand $command): CommandResult
        {
            file_put_contents($this->folder.'/containers.json', json_encode(test()->containers, JSON_THROW_ON_ERROR));
            $arguments = $command->arguments;
            // The asleep marker the Gateway names is a Node path; here it is one of the fixture's.
            if ($arguments[4] === 'read') {
                $arguments[7] = $this->folder.'/'.basename($arguments[7]);
            }
            $read = new LocalProcess($arguments, env: ['PATH' => $this->folder.':/usr/bin:/bin', 'WORKSPACE_READ_FIXTURE' => $this->folder]);
            $read->setInput($command->input);
            $read->run();

            return new CommandResult((int) $read->getExitCode(), $read->getOutput(), $read->getErrorOutput(), 5, false);
        }
    });
    $keys = Mockery::mock(SshKeyProvider::class);
    $keys->shouldReceive('privateKeyPath')->andReturn('/fixture/key');
    app()->instance(SshKeyProvider::class, $keys);
    $hosts = Mockery::mock(KnownHostsStore::class);
    $hosts->shouldReceive('path')->andReturn('/fixture/known_hosts');
    app()->instance(KnownHostsStore::class, $hosts);
}

/**
 * A Node whose executor reports `$actions` and `$features` and answers each signed catalogue read by its contract with real Git on
 * the container's repository. `reachable` pages `$page` commits at a time.
 *
 * @param  list<string>  $actions
 * @param  list<string>  $features
 */
function composedExecutor(array $actions = ContainerWorkspaceRead::ComposedActions, array $features = ContainerWorkspaceRead::ComposedFeatures, int $page = 5000): object
{
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair))]);
    $executor = new class($actions, $features, $page) implements NodeReadBus
    {
        /** @var list<array{action: string, input: array<string, mixed>}> */
        public array $orders = [];

        /** @var array<string, string> */
        public array $blobs = [];

        /** @var list<string> paths that hold an asleep marker */
        public array $markers = [];

        /** @var array<string, string> a failure code by action, or by `<action> <container>`, answered instead of the read */
        public array $failures = [];

        /** Bytes a full worktree read without `heads_bound` leaves for paths after its heads and stashes; null for no bound. */
        public ?int $room = null;

        /** @var list<int> how many orders each round trip carried: a round is one `read`, or one `readAll` of orders sent together */
        public array $rounds = [];

        /** Seconds each round trip takes on the Node, as a slow real one does: orders sent together share one. */
        public float $latency = 0.0;

        private bool $joint = false;

        /** @var array<string, int> replies to withhold, by `<action> <container>`, as replies the bus lost */
        public array $withheld = [];

        /** @var list<float> seconds each joint wait was given, from its call: a lost reply holds the real wait that long */
        public array $waits = [];

        public function __construct(public array $actions, public array $features, public int $page) {}

        public function capabilities(int $node, float $deadline): array
        {
            return ['actions' => $this->actions, 'features' => $this->features];
        }

        public function features(int $node, float $deadline): ?array
        {
            return $this->features;
        }

        public function content(int $node, string $content, float $deadline): ?array
        {
            $this->blobs[hash('sha256', $content)] = $content;

            return ['sha256' => hash('sha256', $content)];
        }

        public function readAll(int $node, array $orders, float $deadline): array
        {
            $this->rounds[] = count($orders);
            $this->waits[] = $deadline - hrtime(true) / 1e9;
            usleep((int) ($this->latency * 1e6));
            $this->joint = true;
            try {
                $lines = array_map(function (SignedExecutorOrder $order) use ($node, $deadline): ?array {
                    $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
                    $key = $payload['action'].' '.($payload['input']['at']['instance']['name'] ?? '');
                    $line = $this->read($node, $order, $deadline);
                    if (($this->withheld[$key] ?? 0) > 0) {
                        $this->withheld[$key]--;

                        return null;
                    }

                    return $line;
                }, $orders);

                return $lines;
            } finally {
                $this->joint = false;
            }
        }

        public function read(int $node, SignedExecutorOrder $order, float $deadline): ?array
        {
            if (! $this->joint) {
                $this->rounds[] = 1;
                usleep((int) ($this->latency * 1e6));
            }
            $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
            $this->orders[] = ['action' => $payload['action'], 'input' => $payload['input']];
            $line = ['operation' => $order->operation, 'action' => $payload['action'], 'target' => $payload['target']];
            $container = $payload['input']['at']['instance']['name'] ?? $payload['input']['name'] ?? '';
            $failure = $this->failures[$payload['action'].' '.$container] ?? $this->failures[$payload['action']] ?? null;
            if ($failure !== null) {
                return [...$line, 'status' => 'failed', 'code' => $failure];
            }
            try {
                $output = match ($payload['action']) {
                    'incus.instance.read' => $this->instance($payload['input']),
                    'file.read' => ['state' => in_array($payload['input']['path'], $this->markers, true) ? 'present' : 'absent'],
                    'git.worktree.read' => $this->worktree($payload['input']),
                    'git.history.read' => $this->history($payload['input']),
                    'instance.work_read' => throw new RuntimeException('executor.unexpected'),
                };
            } catch (RuntimeException $failure) {
                return [...$line, 'status' => 'failed', 'code' => $failure->getMessage()];
            }

            return [...$line, 'status' => 'output', 'stdout' => json_encode($output, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)];
        }

        /** @return array<string, mixed> */
        private function instance(array $input): array
        {
            $container = test()->containers[$input['name']] ?? null;

            return $container === null ? ['state' => 'absent'] : ['state' => 'present', 'status' => $container['status'], 'config' => [], 'snapshots' => []];
        }

        private function repository(array $input): string
        {
            $container = test()->containers[$input['at']['instance']['name']] ?? null;
            if ($container === null || $container['status'] !== 'Running') {
                throw new RuntimeException('git.instance_unavailable');
            }

            return $container['repo'];
        }

        /** @return array{int, string} */
        private function git(string $repository, string ...$arguments): array
        {
            $process = new LocalProcess(['git', '-c', 'core.hooksPath=/dev/null', '--no-optional-locks', '-C', $repository, ...$arguments],
                env: ['PATH' => '/usr/bin:/bin', 'HOME' => '/nonexistent', 'LC_ALL' => 'C', 'GIT_CONFIG_NOSYSTEM' => '1', 'GIT_CONFIG_GLOBAL' => '/dev/null']);
            $process->setTimeout(120);
            $process->run();

            return [(int) $process->getExitCode(), $process->getOutput()];
        }

        /**
         * `git rev-list` with its revisions on standard input, one a line, as long lists read there in a fraction of the time
         * their argument list takes: the stand-in's speed only, the same list.
         *
         * @param  list<string>  $options
         * @param  list<string>  $revisions
         * @return array{int, string}
         */
        private function revList(string $repository, array $options, array $revisions): array
        {
            $process = new LocalProcess(['git', '-c', 'core.hooksPath=/dev/null', '--no-optional-locks', '-C', $repository, 'rev-list', ...$options, '--stdin'],
                env: ['PATH' => '/usr/bin:/bin', 'HOME' => '/nonexistent', 'LC_ALL' => 'C', 'GIT_CONFIG_NOSYSTEM' => '1', 'GIT_CONFIG_GLOBAL' => '/dev/null']);
            $process->setInput(implode("\n", $revisions)."\n");
            $process->setTimeout(120);
            $process->run();

            return [(int) $process->getExitCode(), $process->getOutput()];
        }

        private static function lossy(string $raw): string
        {
            $previous = mb_substitute_character();
            mb_substitute_character(0xFFFD);
            $text = mb_scrub($raw, 'UTF-8');
            mb_substitute_character($previous);

            return $text;
        }

        /**
         * A list operand as the executor takes it: inline or a blob, at most `$limit` entries, object ids of the repository's own
         * width when `$width` is given; anything else refuses `git.input_invalid`.
         *
         * @return list<string>
         */
        private function list(mixed $list, int $limit = 5000, ?int $width = null): array
        {
            $values = is_array($list) && isset($list['blob']) ? json_decode($this->blobs[$list['blob']['sha256']], true, flags: JSON_THROW_ON_ERROR) : ($list ?? []);
            if (count($values) > $limit || ($width !== null && array_filter($values, static fn (string $value): bool => strlen($value) !== $width) !== [])) {
                throw new RuntimeException('git.input_invalid');
            }

            return $values;
        }

        /** @var array<string, int> each repository's object id width, read once */
        private array $widths = [];

        private function width(string $repository): int
        {
            return $this->widths[$repository] ??= trim($this->git($repository, 'rev-parse', '--show-object-format')[1]) === 'sha256' ? 64 : 40;
        }

        /** The executor's rule for a set query: `tips` is required, even empty. */
        private function sets(array $query): void
        {
            if (! array_key_exists('tips', $query)) {
                throw new RuntimeException('git.input_invalid');
            }
        }

        /** @return array<string, mixed> */
        private function worktree(array $input): array
        {
            expect($input)->not->toHaveKey('renames')->not->toHaveKey('stashes_except');
            $repository = $this->repository($input);
            [$code] = $this->git($repository, 'rev-parse', '--show-toplevel');
            [$status, $listing] = $this->git($repository, 'status', '--porcelain=v1', '-z', '--untracked-files=all', '--no-renames');
            if ($code !== 0 || $status !== 0) {
                throw new RuntimeException('git.read_failed');
            }
            [$code, $short] = $this->git($repository, 'symbolic-ref', '--quiet', '--short', 'HEAD');
            [, $head] = $this->git($repository, 'rev-parse', '--verify', '--quiet', 'HEAD');
            if ($input['counts_only'] ?? false) {
                expect($input)->not->toHaveKey('lossy_names');
                if ($code === 0 && ! mb_check_encoding($short, 'UTF-8')) {
                    throw new RuntimeException('git.read_failed');
                }

                return ['state' => 'present', 'head' => trim($head) ?: null, 'branch' => $code === 0 ? rtrim($short, "\n") : null];
            }
            expect($input['lossy_names'] ?? false)->toBeTrue();
            [, $listed] = $this->git($repository, 'for-each-ref', '--format=%(objectname) %(refname)', 'refs/heads/');
            $heads = [];
            foreach (array_filter(explode("\n", $listed)) as $line) {
                [$commit, $ref] = explode(' ', $line, 2);
                $heads[] = ['ref' => self::lossy($ref), 'commit' => $commit];
            }
            [$code, $named] = $this->git($repository, 'symbolic-ref', '--quiet', '--no-recurse', 'HEAD');
            $branch = $code === 0 ? self::lossy(substr(rtrim($named, "\n"), strlen('refs/heads/'))) : null;
            $except = $this->list($input['untracked_except'] ?? [], 10_000);
            [$modified, $untracked] = [[], []];
            foreach (array_filter(explode("\0", $listing), static fn (string $entry): bool => $entry !== '') as $entry) {
                $path = self::lossy(substr($entry, 3));
                if (! str_starts_with($entry, '??')) {
                    $modified[] = $path;
                } elseif (! in_array($path, $except, true)) {
                    $untracked[] = $path;
                }
            }
            $stashes = [];
            [$code] = $this->git($repository, 'rev-parse', '--verify', '--quiet', 'refs/stash');
            if ($code === 0) {
                [, $log] = $this->git($repository, 'log', '--walk-reflogs', '-z', '--format=%H %gd: %gs', 'refs/stash', '--');
                foreach (array_filter(explode("\0", $log), static fn (string $entry): bool => $entry !== '') as $entry) {
                    [$commit, $label] = explode(' ', $entry, 2);
                    $stashes[] = ['commit' => $commit, 'label' => self::lossy($label)];
                }
            }
            $bound = $input['heads_bound'] ?? null;
            if ($bound !== null) {
                $heads = ['count' => count($heads), 'first' => array_slice($heads, 0, $bound['first']), 'named' => []];
                $stashes = ['count' => count($stashes), 'first' => array_slice($stashes, 0, $bound['first']), 'named' => []];
            }
            // The answer's bound: the first five untracked paths keep their room, then modified paths, then the other untracked ones.
            [$listedModified, $listedUntracked] = [$modified, $untracked];
            if ($this->room !== null && $bound === null) {
                $left = $this->room;
                $take = static function (array $paths) use (&$left): array {
                    $kept = [];
                    foreach ($paths as $path) {
                        $cost = strlen(json_encode($path, JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE)) + 1;
                        if ($cost > $left) {
                            break;
                        }
                        $left -= $cost;
                        $kept[] = $path;
                    }

                    return $kept;
                };
                $first = $take(array_slice($untracked, 0, 5));
                $listedModified = $take($modified);
                $listedUntracked = count($first) < min(5, count($untracked)) ? $first : [...$first, ...$take(array_slice($untracked, 5))];
            }

            return ['state' => 'present', 'head' => trim($head) ?: null, 'branch' => $branch, 'staged' => 0, 'unstaged' => 0, 'unmerged' => 0,
                'modified' => ['count' => count($modified), 'paths' => $listedModified, 'truncated' => count($listedModified) < count($modified)],
                'untracked' => ['count' => count($untracked), 'paths' => $listedUntracked, 'truncated' => count($listedUntracked) < count($untracked)],
                'stashes' => $stashes, 'heads' => $heads];
        }

        /** @return array{answers: list<mixed>} */
        private function history(array $input): array
        {
            $repository = $this->repository($input);
            $answers = [];
            foreach ($input['queries'] as $query) {
                $answers[] = match (array_key_first($query)) {
                    'count_set' => $this->countSet($repository, $query['count_set']),
                    'reachable' => $this->reachable($repository, $query['reachable']),
                    'reached' => $this->reached($repository, $query['reached']),
                };
            }

            return ['answers' => $answers];
        }

        private function countSet(string $repository, array $set): int
        {
            expect($set['not_remotes'])->toBeTrue()->and($set['ignore_missing'])->toBeTrue();
            $this->sets($set);
            $width = $this->width($repository);
            $options = ['--ignore-missing', ...(in_array('heads', $set['tips_refs'] ?? [], true) ? ['--branches'] : []), '--not', '--remotes', '--not'];
            $revisions = [...$this->list($set['tips'], width: $width), ...array_map(static fn (string $not): string => '^'.$not, $this->list($set['not'] ?? [], width: $width))];
            $minus = $this->list($set['minus'] ?? [], width: $width);
            [$code, $listed] = $this->revList($repository, $options, $revisions);
            if ($code !== 0) {
                throw new RuntimeException('git.read_failed');
            }

            return count(array_diff(array_filter(explode("\n", $listed)), $minus));
        }

        /**
         * `reachable` as #4349 answers it (docs/reference/executor.md#paging-reachable): `tips` and `not` required, at most 5,000
         * together; full-width ids only in the set form (a blob or a tip kind); empty `tips` needs a kind; `skip` 0 to
         * 2,147,483,647. A page holds at most 5,000 commits that fit the 48 KiB lists' share, 45 bytes each for SHA-1, or `$page`
         * when a test asks for smaller pages. `next_skip` only with `skip`.
         *
         * @return array{commits: list<string>, truncated: bool, next_skip?: int}
         */
        private function reachable(string $repository, array $reachable): array
        {
            $remotes = $reachable['not_remotes'] ?? false;
            if (! is_bool($remotes)) {
                throw new RuntimeException('git.input_invalid');
            }
            $skip = $reachable['skip'] ?? null;
            $kinds = $reachable['tips_refs'] ?? [];
            if (! array_key_exists('tips', $reachable) || ! array_key_exists('not', $reachable) || ($skip !== null && (! is_int($skip) || $skip < 0 || $skip > 2_147_483_647))) {
                throw new RuntimeException('git.input_invalid');
            }
            $set = $kinds !== [] || isset($reachable['tips']['blob']) || isset($reachable['not']['blob']);
            $width = $set ? $this->width($repository) : null;
            [$tips, $not] = [$this->list($reachable['tips'], width: $width), $this->list($reachable['not'], width: $width)];
            if (($tips === [] && $kinds === []) || count($tips) + count($not) > 5000) {
                throw new RuntimeException('git.input_invalid');
            }
            $options = ['--ignore-missing', '--max-count=5001', ...($skip !== null ? ["--skip={$skip}"] : []), ...($remotes ? ['--not', '--remotes', '--not'] : [])];
            $revisions = [...$tips, ...(in_array('heads', $kinds, true) ? self::sortedHeads($this->git($repository, 'for-each-ref', '--format=%(objectname)', 'refs/heads/')[1]) : []),
                ...array_map(static fn (string $commit): string => '^'.$commit, $not)];
            [$code, $listed] = $this->revList($repository, $options, $revisions);
            if ($code !== 0) {
                throw new RuntimeException('git.read_failed');
            }
            $all = array_values(array_filter(explode("\n", $listed)));
            $fits = intdiv(48 * 1024 - 64, strlen((string) ($all[0] ?? str_repeat('0', 40))) + 5);
            $commits = array_slice($all, 0, min(5000, $fits, $this->page));
            $answer = ['commits' => $commits, 'truncated' => count($all) > count($commits)];

            return $skip === null ? $answer : [...$answer, 'next_skip' => $skip + count($commits)];
        }

        /** @return list<string> every branch's object once, sorted by id, as main's tips are */
        private static function sortedHeads(string $listed): array
        {
            $heads = array_values(array_unique(array_filter(explode("\n", $listed))));
            sort($heads, SORT_STRING);

            return $heads;
        }

        /** @return array{count: int, mask: string} */
        private function reached(string $repository, array $reached): array
        {
            $width = $this->width($repository);
            $commits = $this->list($reached['commits'], width: $width);
            $from = $this->list($reached['from'], width: $width);
            [, $held] = $this->revList($repository, ['--no-walk=unsorted', '--ignore-missing'], $commits);
            $held = array_filter(explode("\n", $held));
            [, $beyond] = $held === [] ? [0, ''] : $this->revList($repository, ['--ignore-missing'], [...$held, ...array_map(static fn (string $commit): string => '^'.$commit, $from)]);
            $in = array_flip(array_diff($held, array_filter(explode("\n", $beyond))));
            $bits = array_map(static fn (string $commit): int => isset($in[$commit]) ? 1 : 0, $commits);
            $mask = '';
            foreach (array_chunk($bits, 4) as $nibble) {
                $mask .= dechex(($nibble[0] << 3) | (($nibble[1] ?? 0) << 2) | (($nibble[2] ?? 0) << 1) | ($nibble[3] ?? 0));
            }

            return ['count' => array_sum($bits), 'mask' => $mask];
        }
    };
    app()->instance(NodeReadBus::class, $executor);

    return $executor;
}

/** Main's answer, over the SSH path, and the composed answer, on the same repositories. */
function composedBoth(Instance $instance, array $published = [], int $page = 5000, ?Closure $setup = null): array
{
    app()->instance(NodeReadBus::class, composedExecutor([], []));
    $main = app(ContainerWorkspaceRead::class)->read($instance, $published);
    $executor = composedExecutor(page: $page);
    if ($setup !== null) {
        $setup($executor);
    }
    $composed = app(ContainerWorkspaceRead::class)->read($instance, $published);
    expect(array_unique(array_column($executor->orders, 'action')))->each->toBeIn(ContainerWorkspaceRead::ComposedActions);

    return [Arr::except($main, ['read_at', 'duration_ms']), Arr::except($composed, ['read_at', 'duration_ms']), $executor];
}

function composedRecord(Instance $instance): void
{
    $baseline = app(ContainerWorkspaceRead::class)->baseline($instance);
    expect($baseline)->not->toBeNull();
    $instance->runtime()->update(['workspace_baseline' => $baseline, 'workspace_baseline_at' => now()]);
}

it('reads a clean clone against its recorded baseline as main reads it, the stash and untracked baseline left out', function (): void {
    composedRecord($this->clone);
    [$main, $composed, $executor] = composedBoth($this->clone);
    expect($main['state'])->toBe('clean')->and($main['baseline'])->toBe('recorded')->and($composed)->toBe($main);
    $tree = collect($executor->orders)->firstWhere('action', 'git.worktree.read')['input'];
    expect($tree['untracked_except'])->toBe(['notes.txt', '.env', '.env.testing'])->and($tree)->not->toHaveKey('stashes_except');
});

it('counts local work as main counts it: commits, a branch, a tracked change, an untracked file and a new stash', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    composedCommit($clone, 'a.txt', "on main\n");
    composedGit($clone, 'checkout', '-q', '-b', 'topic');
    composedCommit($clone, 't.txt', "t1\n");
    composedCommit($clone, 't.txt', "t2\n");
    file_put_contents($clone.'/README.md', "again\n");
    composedGit($clone, 'stash', 'push', '-q', '-m', 'second');
    file_put_contents($clone.'/README.md', "changed\n");
    file_put_contents($clone.'/fresh.txt', "new\n");
    [$main, $composed] = composedBoth($this->clone);
    expect($main['state'])->toBe('dirty')->and($main['unpushed'])->toBe(3)->and($main['commits']['branch_count'])->toBe(2)
        ->and($main['commits']['head'])->toBe(3)->and($main['stashes']['count'])->toBe(1)->and($composed)->toBe($main);
});

it('reads names that are not UTF-8 with U+FFFD as main does, a branch, a modified and an untracked path', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    composedGit($clone, 'checkout', '-q', '-b', "t\xffopic");
    composedCommit($clone, "r\xfe.txt", "raw\n");
    file_put_contents($clone."/r\xfe.txt", "changed\n");
    file_put_contents($clone."/u\xff.txt", "new\n");
    [$main, $composed] = composedBoth($this->clone);
    expect($main['head'])->toBe("t\u{FFFD}opic")->and($main['modified']['names'])->toBe(["r\u{FFFD}.txt"])
        ->and($main['untracked']['names'])->toBe(["u\u{FFFD}.txt"])->and($composed)->toBe($main);
});

it('reads a copy behind main as clean, with every remote-tracking ref and a symbolic origin/HEAD excluded, and a published commit not counted', function (): void {
    composedRecord($this->clone);
    composedCommit($this->folder.'/default', 'later.txt', "later\n");
    composedGit($this->folder.'/default', 'push', '-q', 'origin', 'main');
    $clone = $this->folder.'/clone';
    expect(trim(composedGit($clone, 'symbolic-ref', 'refs/remotes/origin/HEAD')))->toBe('refs/remotes/origin/main');
    [$main, $composed] = composedBoth($this->clone);
    expect($main['state'])->toBe('clean')->and($composed)->toBe($main);

    composedCommit($clone, 'pushed.txt', "pushed\n");
    $pushed = trim(composedGit($clone, 'rev-parse', 'HEAD'));
    [$main, $composed] = composedBoth($this->clone, [$pushed]);
    expect($main['unpushed'])->toBe(0)->and($composed)->toBe($main);
});

it('reads a copy without a baseline against the default now, with the held step paged when the default\'s commits past it pass a page', function (): void {
    $clone = $this->folder.'/clone';
    composedCommit($clone, 'own.txt', "own\n");
    // The default moves on past the commits the clone inherited and never pushed: main's held step drops them.
    composedGit($this->folder.'/default', 'checkout', '-q', 'feature-a');
    composedCommit($this->folder.'/default', 'a.txt', "a3\n");
    // Published commits the copy does not hold make `not` long enough to travel as a blob.
    $published = array_map(static fn (int $index): string => hash('sha1', "published {$index}"), range(1, 8));
    // Pages of one commit: the default's three commits past the copy do not fit one, so the lost commits are listed instead.
    [$main, $composed, $executor] = composedBoth($this->clone, $published, page: 1);
    $copy = $this->clone->runtime()->firstOrFail()->container_name;
    $pages = collect($executor->orders)->filter(fn (array $order): bool => ($order['input']['at']['instance']['name'] ?? null) === $copy)
        ->map(fn (array $order): ?array => $order['input']['queries'][0]['reachable'] ?? null)->filter()->values();
    expect($main['baseline'])->toBe('default_now')->and($main['unpushed'])->toBe(1)->and($composed)->toBe($main)
        ->and($pages)->toHaveCount(3)->and($pages[0]['tips_refs'])->toBe(['heads'])->and($pages[0]['tips'])->toBe([])
        ->and(array_keys($pages[0]['not']))->toBe(['blob'])->and($pages->pluck('skip')->all())->toBe([0, 1, 2]);
});

it('inherits nothing above 5,000 lost commits, as main, and counts them all exactly', function (): void {
    $clone = $this->folder.'/clone';
    composedCommits($clone, 5001);
    composedGit($this->folder.'/default', 'checkout', '-q', 'feature-a');
    composedCommit($this->folder.'/default', 'a.txt', "a3\n");
    [$main, $composed, $executor] = composedBoth($this->clone);
    $copy = $this->clone->runtime()->firstOrFail()->container_name;
    expect($main['unpushed'])->toBe(5003)->and($composed)->toBe($main)
        ->and(collect($executor->orders)->filter(fn (array $order): bool => ($order['input']['at']['instance']['name'] ?? null) === $copy
            && isset($order['input']['queries'][0]['reachable'])))->toBeEmpty();
});

it('answers stopped and asleep without reading Git, and not_a_repository for a folder that is no work tree', function (): void {
    $runtime = $this->clone->runtime()->firstOrFail();
    $this->containers[$runtime->container_name]['status'] = 'Stopped';
    [$main, $composed] = composedBoth($this->clone);
    expect($main['reason'])->toBe('stopped')->and($composed)->toBe($main);
    $executor = composedExecutor();
    $executor->markers = [RuntimeHibernation::asleepPath(RuntimeHibernation::key($this->clone->id))];
    expect(app(ContainerWorkspaceRead::class)->read($this->clone)['reason'])->toBe('asleep')
        ->and(array_column($executor->orders, 'action'))->toBe(['git.worktree.read', 'git.worktree.read', 'file.read'])->and($executor->rounds)->toBe([2, 1]);

    $this->containers[$runtime->container_name] = ['status' => 'Running', 'repo' => $this->folder];
    [$main, $composed] = composedBoth($this->clone);
    expect($main['reason'])->toBe('not_a_repository')->and($composed)->toBe($main);
});

it('composes only on a Node that reports every catalogue read and feature and not instance.work_read, else sends instance.work_read, decided on each read', function (): void {
    composedRecord($this->clone);
    // `at_safe_directory`: without it the copy's Git, run as `agent`, refuses the work tree `orbit` owns (`not_a_repository`).
    // `at_overridden_keys`: without it the git family refuses a work tree whose configuration sets `core.hooksPath` (Vite+'s hooks).
    expect(ContainerWorkspaceRead::ComposedFeatures)->toContain('git.history.reachable_sets')->toContain('git.at_safe_directory')
        ->toContain('git.at_overridden_keys');
    $all = [...ContainerWorkspaceRead::ComposedActions, ContainerWorkspaceRead::ReadAction];
    foreach (ContainerWorkspaceRead::ComposedFeatures as $missing) {
        $executor = composedExecutor($all, array_values(array_diff(ContainerWorkspaceRead::ComposedFeatures, [$missing])));
        app(ContainerWorkspaceRead::class)->read($this->clone);
        expect(array_column($executor->orders, 'action'))->toBe([ContainerWorkspaceRead::ReadAction]);
    }
    foreach (ContainerWorkspaceRead::ComposedActions as $missing) {
        $executor = composedExecutor(array_values(array_diff($all, [$missing])));
        app(ContainerWorkspaceRead::class)->read($this->clone);
        expect(array_column($executor->orders, 'action'))->toBe([ContainerWorkspaceRead::ReadAction]);
    }
    // Temporary fallback: a Node that reports the composition and the predating read still gets the predating read.
    $executor = composedExecutor($all);
    app(ContainerWorkspaceRead::class)->read($this->clone);
    expect(array_column($executor->orders, 'action'))->toBe([ContainerWorkspaceRead::ReadAction]);
    // The next read on the same copy, once the Node reports the composition without the predating read, sends catalogue reads only.
    $executor = composedExecutor();
    expect(app(ContainerWorkspaceRead::class)->read($this->clone)['state'])->toBe('clean')
        ->and(array_column($executor->orders, 'action'))->not->toContain(ContainerWorkspaceRead::ReadAction)->toBe(['git.worktree.read']);
});

/** Branches `<prefix><n>` at the last `$count` commits of the checked-out branch, made in one ref transaction. */
function composedBranches(string $repository, int $count, string $prefix = 'b'): void
{
    $commits = array_values(array_filter(explode("\n", composedGit($repository, 'rev-list', '--max-count='.$count, 'HEAD'))));
    $process = new LocalProcess(['git', 'update-ref', '--stdin'], $repository);
    $process->setInput(implode('', array_map(static fn (string $commit, int $index): string => "create refs/heads/{$prefix}{$index} {$commit}\n", $commits, array_keys($commits))));
    $process->mustRun();
}

it('names the first five branches in main\'s byte order, never as numbers', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    foreach (['9', '10', '100', '20', '3', '7'] as $name) {
        composedGit($clone, 'checkout', '-q', '-b', $name, 'main');
        composedCommit($clone, "n{$name}.txt", "{$name}\n");
    }
    [$main, $composed] = composedBoth($this->clone);
    expect(array_column($main['commits']['branches'], 'name'))->toBe(['10', '100', '20', '3', '7'])->and($composed)->toBe($main);
});

it('keeps Git\'s short name for a branch that shares its name with refs/stash, and its head commit and count with it', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    composedGit($clone, 'checkout', '-q', '-b', 'stash');
    composedCommit($clone, 'own.txt', "own\n");
    [$main, $composed] = composedBoth($this->clone);
    expect($main['head'])->toBe('heads/stash')->and($main['head_commit'])->toBeNull()->and($main['commits']['head'])->toBe(0)
        ->and($main['unpushed'])->toBe(1)->and($composed)->toBe($main);
});

it('reads a clean copy in one work tree read, also with 480 recorded branches, and no tip one by one when one is lost', function (): void {
    $clone = $this->folder.'/clone';
    composedCommits($clone, 480);
    composedBranches($clone, 480);
    composedRecord($this->clone);
    [$main, $composed, $executor] = composedBoth($this->clone);
    // Every tip is a recorded head, so nothing is lost and the copy takes one read: its work tree.
    expect($main['state'])->toBe('clean')->and($composed)->toBe($main)->and(array_column($executor->orders, 'action'))->toBe(['git.worktree.read']);

    composedGit($clone, 'checkout', '-q', 'b7');
    composedCommit($clone, 'own.txt', "own\n");
    [$main, $composed, $executor] = composedBoth($this->clone);
    $history = collect($executor->orders)->where('action', 'git.history.read')->values();
    expect($main['unpushed'])->toBe(1)->and($composed)->toBe($main)->and($history)->not->toBeEmpty()
        ->and($history->sum(fn (array $order): int => count($order['input']['queries'])))->toBeLessThanOrEqual(8);
});

it('keeps main\'s exclusions inside the list limits: 5,001 published ids, an id of the other format and 10,001 baseline stashes', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    composedCommit($clone, 'pushed.txt', "pushed\n");
    $pushed = trim(composedGit($clone, 'rev-parse', 'HEAD'));
    $published = [...array_map(static fn (int $index): string => hash('sha1', "published {$index}"), range(1, 5000)), $pushed];
    [$main, $composed] = composedBoth($this->clone, $published);
    expect($main['state'])->toBe('clean')->and($composed)->toBe($main);

    [$main, $composed] = composedBoth($this->clone, [$pushed, hash('sha256', 'another format')]);
    expect($main['state'])->toBe('clean')->and($composed)->toBe($main);

    $runtime = $this->clone->runtime()->firstOrFail();
    $baseline = $runtime->workspace_baseline;
    $baseline['stashes'] = [...$baseline['stashes'], ...array_map(static fn (int $index): string => hash('sha1', "stash {$index}"), range(1, 10_001))];
    $runtime->update(['workspace_baseline' => $baseline]);
    [$main, $composed] = composedBoth($this->clone->refresh(), [$pushed]);
    expect($main['state'])->toBe('clean')->and($composed)->toBe($main);
});

it('gives unreachable, as main\'s signed read, for a read the executor could not deliver, also in the default and held steps', function (): void {
    $runtime = $this->clone->runtime()->firstOrFail();
    $default = $this->default->runtime()->firstOrFail()->container_name;
    $read = function (array $failures): array {
        $executor = composedExecutor();
        $executor->failures = $failures;

        return app(ContainerWorkspaceRead::class)->read($this->clone);
    };
    expect($read(['git.worktree.read' => 'blob.fetch_failed'])['reason'])->toBe('unreachable')
        ->and($read(['git.worktree.read' => 'git.read_failed'])['reason'])->toBe('not_a_repository');

    // No recorded baseline: the default's read failing in Git leaves `none`; failing to deliver ends the read.
    expect($runtime->workspace_baseline)->toBeNull()
        ->and($read(["git.worktree.read {$default}" => 'git.read_failed'])['baseline'])->toBe('none')
        ->and($read(["git.worktree.read {$default}" => 'blob.fetch_failed'])['reason'])->toBe('unreachable')
        ->and($read(["git.worktree.read {$default}" => 'git.instance_unreachable'])['baseline'])->toBe('none')
        ->and($read(["git.worktree.read {$default}" => 'git.instance_unavailable'])['baseline'])->toBe('none');
    composedCommit($this->folder.'/clone', 'own.txt', "own\n");
    composedGit($this->folder.'/default', 'checkout', '-q', 'feature-a');
    composedCommit($this->folder.'/default', 'a.txt', "a3\n");
    expect($read(['git.history.read' => 'executor.blob_missing'])['reason'])->toBe('unreachable')
        ->and($read(["git.history.read {$default}" => 'blob.fetch_failed'])['reason'])->toBe('unreachable')
        ->and($read(["git.history.read {$default}" => 'git.read_failed'])['unpushed'])->toBe(3);
});

it('reads the first five names again without the heads when the answer\'s bound cut them', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    foreach (range(1, 6) as $index) {
        file_put_contents($clone."/u{$index}.txt", "new\n");
        composedCommit($clone, "m{$index}.txt", "base\n");
        file_put_contents($clone."/m{$index}.txt", "changed\n");
    }
    [$main, $composed, $executor] = composedBoth($this->clone, setup: fn (object $executor) => $executor->room = 30);
    $trees = collect($executor->orders)->where('action', 'git.worktree.read')->pluck('input');
    expect($main['modified']['names'])->toHaveCount(5)->and($main['untracked']['names'])->toHaveCount(5)->and($composed)->toBe($main)
        ->and($trees->filter(fn (array $input): bool => isset($input['heads_bound']))->first()['heads_bound'])->toBe(['first' => 0, 'heads' => [], 'stashes' => []]);
});

it('leaves baseline none for a default whose index Git cannot read, the named difference from main, which reads its refs alone', function (): void {
    composedCommit($this->folder.'/clone', 'own.txt', "own\n");
    file_put_contents($this->folder.'/default/.git/index', 'garbage');
    [$main, $composed] = composedBoth($this->clone);
    expect($main['baseline'])->toBe('default_now')->and($composed['baseline'])->toBe('none')
        ->and(Arr::except($composed, ['baseline', 'unpushed', 'commits', 'state', 'stashes']))->toBe(Arr::except($main, ['baseline', 'unpushed', 'commits', 'state', 'stashes']));
});

it('keeps main\'s result above 5,000 exclusions the copy holds, dropping those another exclusion reaches', function (): void {
    composedRecord($this->clone);
    $clone = $this->folder.'/clone';
    composedCommits($clone, 5001);
    // Every commit was published, one by one, and one more is local: main counts that one alone.
    $published = array_values(array_filter(explode("\n", composedGit($clone, 'rev-list', '--max-count=5001', 'HEAD'))));
    composedCommit($clone, 'local.txt', "local\n");
    [$main, $composed, $executor] = composedBoth($this->clone, $published);
    $reached = collect($executor->orders)->where('action', 'git.history.read')->flatMap(fn (array $order): array => $order['input']['queries'])
        ->filter(fn (array $query): bool => isset($query['reached']));
    expect($main['state'])->toBe('dirty')->and($main['unpushed'])->toBe(1)->and($composed)->toBe($main)->and($reached->count())->toBeGreaterThanOrEqual(4);
    expect(file_get_contents($this->folder.'/argv.log'))->toContain('"rev-list", "--ignore-missing", "--not", "--remotes", "--stdin"');
});

it('reads not_a_repository above 5,000 held exclusions none of which another reaches, the named difference from main', function (): void {
    // A recorded baseline with no heads, so no default is read: only the exclusions cost time.
    $this->clone->runtime()->update(['workspace_baseline' => ['heads' => [], 'stashes' => [], 'untracked' => []], 'workspace_baseline_at' => now()]);
    $clone = $this->folder.'/clone';
    $base = trim(composedGit($clone, 'rev-parse', 'HEAD'));
    // 5,001 published siblings of one commit, the fewest that cross the lists' 5,000: none reaches another, and no branch holds them.
    $stream = '';
    foreach (range(1, 5001) as $index) {
        $stream .= "commit refs/side/{$index}\ncommitter Fixture <fixture@example.test> ".(1_700_000_000 + $index)." +0000\ndata 0\nfrom {$base}\n\n";
    }
    $import = new LocalProcess(['git', 'fast-import', '--quiet'], $clone);
    $import->setInput($stream);
    $import->mustRun();
    $published = array_values(array_filter(explode("\n", composedGit($clone, 'for-each-ref', '--format=%(objectname)', 'refs/side/'))));
    new LocalProcess(['sh', '-c', 'git for-each-ref --format="delete %(refname)" refs/side/ | git update-ref --stdin'], $clone)->mustRun();
    // Main reads this copy clean; the composition has no list to carry the exclusions, and no other Git read runs for it.
    $executor = composedExecutor();
    $composed = app(ContainerWorkspaceRead::class)->read($this->clone->refresh(), $published);
    expect(count($published))->toBe(5001)->and($composed['state'])->toBe('unknown')->and($composed['reason'])->toBe('not_a_repository');
});

it('reads the 5,000-lost-commit shape with no baseline in two round trips, inside the budget of a slow Node', function (): void {
    // The proof's paged shape (work-read-composed, Op 38297): no recorded baseline, a local commit and 4,990 on a branch over it.
    $clone = $this->folder.'/clone';
    composedGit($clone, 'checkout', '-q', '-b', 'work');
    composedCommit($clone, 'work.txt', "work\n");
    composedGit($clone, 'checkout', '-q', '-b', 'bulk');
    composedCommits($clone, 4990);
    // Each round trip takes 0.9 s on the Node, so five in a row pass the 4 s: the copy's and the default's work trees go together,
    // then the copy's history order with the default's commits past it.
    // Main's answer here is the proof's: dirty, 4,991 unpushed over the two branches, all on the checked-out one.
    $executor = composedExecutor();
    $executor->latency = 0.9;
    $composed = app(ContainerWorkspaceRead::class)->read($this->clone);
    expect($composed['state'])->toBe('dirty')->and($composed['baseline'])->toBe('default_now')->and($composed['unpushed'])->toBe(4991)
        ->and($composed['commits'])->toBe(['count' => 4991, 'branch_count' => 2, 'branches' => [['name' => 'bulk', 'count' => 4991], ['name' => 'work', 'count' => 1]], 'head' => 4991])
        ->and($composed['head'])->toBe('bulk')->and($composed['duration_ms'])->toBeLessThan(4000)
        ->and($executor->rounds)->toBe([2, 2])
        ->and(collect($executor->orders)->where('action', 'git.history.read')->filter(fn (array $order): bool => $order['input']['at']['instance']['name'] === $this->clone->runtime()->firstOrFail()->container_name)
            ->flatMap(fn (array $order): array => $order['input']['queries'])->filter(fn (array $query): bool => isset($query['reachable'])))->toBeEmpty();
});

it('keeps the replies that came when one of the reads sent together is lost, and reads that one again inside the 4 s', function (): void {
    $default = $this->default->runtime()->firstOrFail()->container_name;
    composedCommit($this->folder.'/clone', 'own.txt', "own\n");
    [$main, $composed, $executor] = composedBoth($this->clone, setup: fn (object $executor) => $executor->withheld = ["git.worktree.read {$default}" => 1]);
    $trees = collect($executor->orders)->where('action', 'git.worktree.read')->values();
    // The joint wait is the first send's: 2 s on the Node and 0.5 s for the reply, so a lost reply leaves 1.5 s of the 4 s for
    // its fresh send, which reads the default alone.
    expect($main['baseline'])->toBe('default_now')->and($composed)->toBe($main)
        ->and($trees)->toHaveCount(3)->and($trees[2]['input']['at']['instance']['name'])->toBe($default)
        ->and($executor->rounds[0])->toBe(2)->and($executor->rounds[1])->toBe(1)
        ->and($executor->waits[0])->toBeLessThanOrEqual(2.5)->and($executor->waits[0])->toBeGreaterThan(2.4);
});

it('reads a moved default\'s held step in three round trips and no page of lost commits, inherited commits subtracted', function (): void {
    // The proof's moved-default shape (work-read-composed, Op 38563): no recorded baseline, the copy holds 1,201 lost commits, and
    // the default moved its feature-a branch on past the two commits the copy holds from it, which main's held step inherits.
    $clone = $this->folder.'/clone';
    composedGit($clone, 'checkout', '-q', '-b', 'moved');
    composedCommits($clone, 1200);
    composedCommit($clone, 'own.txt', "own\n");
    composedGit($this->folder.'/default', 'checkout', '-q', 'feature-a');
    composedCommit($this->folder.'/default', 'a.txt', "a3\n");
    [$main, $composed, $executor] = composedBoth($this->clone);
    $copy = $this->clone->runtime()->firstOrFail()->container_name;
    $copyPages = collect($executor->orders)->filter(fn (array $order): bool => ($order['input']['at']['instance']['name'] ?? null) === $copy)
        ->flatMap(fn (array $order): array => $order['input']['queries'] ?? [])->filter(fn (array $query): bool => isset($query['reachable']));
    // Three rounds: the two work trees, the copy's first order with the default's commits past it, then the subtraction. The
    // paged read took five orders in four rounds and timed out at about 0.9 s a round on the Node.
    expect($main['baseline'])->toBe('default_now')->and($main['unpushed'])->toBe(1201)->and($composed)->toBe($main)
        ->and($executor->rounds)->toBe([2, 2, 1])->and($copyPages)->toBeEmpty();
});

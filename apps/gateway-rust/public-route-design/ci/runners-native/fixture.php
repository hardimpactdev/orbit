<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Proof\ProofCopyHosts;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Models\Node;
use Carbon\CarbonImmutable;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

final class CiFixture
{
    public const string Time = '2026-11-16T12:00:00Z';

    public const string PrivateUrl = 'http://127.0.0.1/api/v1/private/ci/runners';

    public const string Grafana = 'http://10.45.0.193:3000';

    public const string GitHub = 'https://api.github.com';

    public const string BetaWorkflows = 'orbit:ci-runners:workflows:acme/beta';

    public const string AlphaJobCache = 'orbit:ci-runners:run-jobs:acme/alpha:80:2';

    public static function activityKey(): string
    {
        return 'orbit:activity:read:'.sha1('ci:runners|10.45.0.2|api/v1/ci/runners');
    }

    public static function clock(int $seconds = 0): void
    {
        CarbonImmutable::setTestNow(CarbonImmutable::parse(self::Time)->addSeconds($seconds));
    }

    public static function adapters(): void
    {
        $script = self::script();
        $offset = 0;
        Http::preventStrayRequests()->allowStrayRequests([self::PrivateUrl])->fake(static function (Request $request) use ($script, &$offset) {
            if ($request->url() === self::PrivateUrl && $request->method() === 'POST') {
                return null;
            }
            $url = explode('?', $request->url(), 2);
            parse_str($url[1] ?? '', $query);
            $expected = $script[$offset++] ?? null;
            $seen = [$request->method(), $url[0], $query];
            ciEvidence('adapters', ['position' => $offset, 'call' => $seen]);
            if ($expected === null || $seen !== array_slice($expected, 0, 3)) {
                throw new RuntimeException('Unexpected fixture provider method, URL, query or request order.');
            }

            [$method, $address, , $response, $status, $scope] = $expected;
            $authorization = $request->header('Authorization')[0] ?? '';
            if (str_starts_with($address, self::Grafana)) {
                self::check(str_starts_with($authorization, 'Basic '), 'Grafana Basic Auth absent');
            } elseif ($scope !== null && $method === 'POST') {
                self::check(str_starts_with($authorization, 'Bearer ey'), 'App JWT absent');
                self::check($request->data() === $scope, 'GitHub token scope mismatch');
            } elseif (str_ends_with($address, '/installation')) {
                self::check(str_starts_with($authorization, 'Bearer ey'), 'installation JWT absent');
            } else {
                self::check($authorization === 'Bearer '.$scope, 'GitHub installation token mismatch');
            }
            if ($address === self::GitHub.'/repos/acme/beta/actions/workflows/22/runs') {
                self::clock(20);
            }

            return Http::response($response, $status);
        });
    }

    private static function script(): array
    {
        $alpha = self::GitHub.'/repos/acme/alpha';
        $beta = self::GitHub.'/repos/acme/beta';
        $mint = self::GitHub.'/app/installations/17/access_tokens';
        $page1 = ['per_page' => '100', 'page' => '1'];
        $runs = ['created' => '2026-11-14T12:00:00Z..'.self::Time, 'exclude_pull_requests' => 'true', ...$page1];
        $jobs1 = ['filter' => 'latest', ...$page1];
        $jobs2 = [...$jobs1, 'page' => '2'];
        $current = static fn (int $id, ?string $runner, string $status, string $at): array => [
            'id' => $id, 'name' => "job-$id", 'labels' => ['self-hosted'], 'runner_name' => $runner,
            'status' => $status, 'created_at' => $at, 'started_at' => '2026-11-16T11:59:30Z',
            'html_url' => "https://github.com/acme/alpha/actions/runs/90/job/$id",
        ];
        $pageOne = [
            $current(905, 'ci-a-1', 'in_progress', '2026-11-16T11:59:00Z'),
            $current(906, 'CI-A-1', 'in_progress', '2026-11-16T11:58:30Z'),
        ];
        for ($i = 1; $i <= 98; $i++) {
            $pageOne[] = ['id' => $i, 'labels' => ['ubuntu-latest']];
        }
        $pageTwo = [
            $current(904, 'ci-a-1', 'in_progress', '2026-11-16T11:59:00Z'),
            $current(903, null, 'queued', '2026-11-16T11:58:00Z'),
        ];
        $run = static fn (int $id, string $status, int $attempt = 1): array => [
            'id' => $id, 'name' => 'CI', 'run_attempt' => $attempt, 'status' => $status,
        ];
        $series = static fn (string $metric, int $value, array $labels = []): array => [
            'metric' => ['__name__' => $metric, 'job' => 'orbit-node-exporter', 'node' => 'ci-a', ...$labels],
            'value' => [CarbonImmutable::parse(self::Time)->getTimestamp(), (string) $value],
        ];
        $promql = '{job="orbit-node-exporter",__name__=~"orbit_ci_runner_info|orbit_ci_runner_busy|orbit_ci_runners_observed_timestamp_seconds|orbit_ci_runners_read_ok"}';
        $raw = [
            $series('orbit_ci_runners_observed_timestamp_seconds', CarbonImmutable::parse(self::Time)->subSeconds(61)->getTimestamp()),
            $series('orbit_ci_runners_read_ok', 1),
            $series('orbit_ci_runner_info', 1, ['runner' => 'ci-a-2', 'state' => 'running', 'service' => 'active', 'version' => '']),
            $series('orbit_ci_runner_info', 1, ['runner' => 'ci-a-1', 'state' => 'running', 'service' => 'active', 'version' => '2.330.0']),
            $series('orbit_ci_runner_busy', 1, ['runner' => 'ci-a-2']),
            $series('orbit_ci_runner_busy', 1, ['runner' => 'busy-only']),
        ];

        return [
            ['GET', "$alpha/installation", [], ['id' => 17], 200, null],
            ['POST', $mint, [], ['token' => 'fixture-alpha-actions', 'permissions' => ['actions' => 'read']], 201, ['repositories' => ['alpha'], 'permissions' => ['actions' => 'read']]],
            ['GET', "$alpha/actions/workflows", $page1, ['total_count' => 1, 'workflows' => [['id' => 11, 'path' => '.github/workflows/ci.yml']]], 200, 'fixture-alpha-actions'],
            ['GET', "$alpha/installation", [], ['id' => 17], 200, null],
            ['POST', $mint, [], ['token' => 'fixture-alpha-contents', 'permissions' => ['contents' => 'read']], 201, ['repositories' => ['alpha'], 'permissions' => ['contents' => 'read']]],
            ['GET', "$alpha/contents/.github/workflows/ci.yml", [], ['encoding' => 'base64', 'content' => base64_encode("jobs:\n  fixture:\n    runs-on: [self-hosted, orbit]\n")], 200, 'fixture-alpha-contents'],
            ['GET', "$alpha/actions/workflows/11/runs", $runs, ['total_count' => 2, 'workflow_runs' => [$run(90, 'in_progress'), $run(80, 'completed', 2)]], 200, 'fixture-alpha-actions'],
            ['GET', "$alpha/actions/runs/90/jobs", $jobs1, ['total_count' => 102, 'jobs' => $pageOne], 200, 'fixture-alpha-actions'],
            ['GET', "$alpha/actions/runs/90/jobs", $jobs2, ['total_count' => 102, 'jobs' => $pageTwo], 200, 'fixture-alpha-actions'],
            ['GET', "$beta/installation", [], ['id' => 17], 200, null],
            ['POST', $mint, [], ['token' => 'fixture-beta-actions', 'permissions' => ['actions' => 'read']], 201, ['repositories' => ['beta'], 'permissions' => ['actions' => 'read']]],
            ['GET', "$beta/actions/workflows/22/runs", $runs, ['total_count' => 1, 'workflow_runs' => [$run(100, 'in_progress')]], 200, 'fixture-beta-actions'],
            ['GET', self::Grafana.'/api/datasources', [], [['type' => 'prometheus', 'uid' => 'proof-prom']], 200, null],
            ['GET', self::Grafana.'/api/datasources/proxy/uid/proof-prom/api/v1/query', ['query' => $promql], ['data' => ['result' => $raw]], 200, null],
        ];
    }

    public static function seed(): void
    {
        $nodes = [
            1 => ['fixture-gateway', '10.45.0.1'], 2 => ['fixture-caller', '10.45.0.2'],
            3 => ['ci-a', '10.45.0.192'], 4 => ['fixture-metrics', '10.45.0.193'],
        ];
        foreach ($nodes as $id => [$name, $address]) {
            DB::table('nodes')->insert(['id' => $id, 'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
                'status' => 'active', 'platform' => 'linux', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fixture-only']);
        }
        DB::table('nodes')->where('id', 3)->update(['settings' => '{"ci":{"places":3,"proof_only":false}}',
            'ci_hold_digest' => ProofCopyHosts::holdDigest(), 'ci_nested_hosting' => true]);
        DB::table('node_roles')->insert([
            ['node_id' => 1, 'role' => 'gateway', 'status' => 'active'],
            ['node_id' => 3, 'role' => 'ci-runner', 'status' => 'active'],
            ['node_id' => 4, 'role' => 'metrics', 'status' => 'active'],
        ]);
        Node::query()->findOrFail(2)->accessibleNodes()->attach(1);

        foreach ([11 => 'alpha', 12 => 'beta'] as $id => $slug) {
            $origin = "https://github.com/acme/$slug.git";
            DB::table('projects')->insert(['id' => $id, 'slug' => $slug, 'name' => $slug, 'repository_url' => $origin,
                'repository_identity' => GitRepositoryIdentity::derive($origin), 'code' => strtoupper(substr($slug, 0, 3)),
                'default_branch' => 'main', 'root' => '.', 'source_access' => 'github_app']);
        }
        DB::table('tasks')->insert(['id' => 21, 'project_id' => 11, 'title' => 'fixture copy owner',
            'brief' => 'Fixture-only record', 'status' => 'running', 'orchestration' => 'external']);
        DB::table('instances')->insert(['id' => 31, 'project_id' => 11, 'node_id' => 3, 'name' => 'fixture-warm-copy',
            'checkout_path' => '/srv/fixture-warm-copy', 'status' => 'active', 'branch' => 'task-21',
            'task_workspace_owner_id' => 21, 'starting_commit' => str_repeat('a', 40)]);
        DB::table('instance_runtimes')->insert(['instance_id' => 31, 'node_id' => 3, 'power_state' => 'running',
            'runtime_version' => 'fixture', 'agent_version' => 'fixture', 'incus_project' => 'orbit-instances-nested',
            'container_name' => 'fixture-copied-record', 'bridge_address' => '10.253.0.30']);
        DB::table('proof_warm_copies')->insert(['task_id' => 21, 'node_id' => 3,
            'seed_commit' => str_repeat('a', 40), 'seed_taken_at' => '2026-11-16 11:00:00']);
        $metrics = json_encode(['memory' => ['used' => 4000, 'total' => 16000],
            'pressure' => ['cpu' => ['some_avg10' => 12.5], 'memory' => ['some_avg10' => 0.5]],
            'disks' => [['mount' => '/', 'used' => 300, 'total' => 1000, 'observed_at' => null, 'stale' => false]]], JSON_THROW_ON_ERROR);
        DB::table('node_facts')->insert(['node_id' => 3, 'kind' => 'metrics', 'data' => $metrics, 'digest' => hash('sha256', $metrics),
            'observed_at' => '2026-11-16 11:59:30', 'received_at' => '2026-11-16 12:00:00']);

        $key = openssl_pkey_new(['private_key_type' => OPENSSL_KEYTYPE_RSA, 'private_key_bits' => 2048]);
        self::check($key !== false && openssl_pkey_export($key, $pem), 'fixture signing key generation failed');
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'fixture', 'fixture', 'acme', 'organization', 'https://github.com/apps/fixture', $pem));
        app(SettingRepository::class)->put(new SettingScope(SettingScopeType::Node, 4), NativeMetricsCredentialManager::ActivePasswordKey,
            bin2hex(random_bytes(16)), SettingValueProtection::Secret);

        Cache::put(self::BetaWorkflows, [22], 3600);
        $completed = static fn (int $id, string $conclusion, string $created, string $started, string $completed, int $wait, int $run): array => [
            'job_id' => $id, 'run_id' => 80, 'repository' => 'acme/alpha', 'workflow' => 'CI', 'job' => "job-$id",
            'runner_name' => 'ci-a-1', 'status' => 'completed', 'conclusion' => $conclusion, 'created_at' => $created,
            'started_at' => $started, 'completed_at' => $completed, 'queue_wait_seconds' => $wait, 'run_seconds' => $run, 'url' => null,
        ];
        Cache::put(self::AlphaJobCache, [
            $completed(801, 'failure', '2026-11-16T11:00:00Z', '2026-11-16T11:00:10Z', '2026-11-16T11:00:50Z', 10, 40),
            $completed(802, 'success', '2026-11-16T10:00:00Z', '2026-11-16T10:00:15Z', '2026-11-16T10:01:06Z', 15, 51),
        ], 49 * 3600);
    }

    public static function snapshot(): array
    {
        $durable = [];
        foreach (['nodes', 'node_roles', 'node_access', 'projects', 'tasks', 'instances', 'instance_runtimes', 'proof_warm_copies',
            'node_facts', 'problem_fingerprints', 'settings', 'operations', 'jobs'] as $table) {
            $rows = DB::table($table)->get()->all();
            $durable[$table] = ['count' => count($rows), 'sha256' => hash('sha256', json_encode($rows, JSON_THROW_ON_ERROR))];
        }
        $keys = [self::BetaWorkflows, self::AlphaJobCache, 'orbit:ci-runners:jobs', 'orbit:ci-runners:next', 'orbit:ci-runners:states',
            'orbit:ci-runners:workflows:acme/alpha', 'orbit:ci-runners:workflows:acme/alpha:11', 'orbit:ci-runners:workflows:acme/alpha:11:once', self::activityKey()];
        $cache = [];
        foreach ($keys as $key) {
            $cache[$key] = Cache::get($key);
        }

        return ['durable' => $durable, 'cache' => $cache,
            'activity' => DB::table('activity_log')->orderBy('id')->get(['command', 'status', 'request_id', 'caller_node_id', 'error_code'])->all()];
    }

    private static function check(bool $valid, string $reason): void
    {
        if (! $valid) {
            throw new RuntimeException($reason);
        }
    }
}

<?php

declare(strict_types=1);

namespace App\Domain\Clusters;

use App\Domain\Firewall\RouterLanIngressPolicy;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Process;

final readonly class RustRouterSetAdmission
{
    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string, mixed> $input
     * @return array<string, array<string, mixed>>|null
     */
    public function plan(Node $node, array $input): ?array
    {
        $router = ValidatedData::object($input['cluster_router']);
        $phases = ValidatedData::object($input['cluster_router_plan']);
        $candidate = ValidatedData::object($router['candidate']);
        $prerequisites = ValidatedData::object($candidate['prerequisites']);
        $apt = config()->string('orbit.rust_router_apt_source');
        if ($node->platform !== 'linux' || $node->architecture !== 'x86_64' || $apt === ''
            || $router['noop'] || $input['route_ids'] !== [] || $router['old_nodes'] !== []
            || $phases['lan_present'] !== [] || $phases['dns'] !== []
            || array_diff(ValidatedData::stringList($prerequisites['packages']), ['caddy', 'openssl']) !== []
            || ! $this->worker->available('cluster.router_set', $node->id, [
                'account.read', 'file.read', 'apt.index_refresh', 'package.ensure', 'package.read', 'file.download.ensure', 'ufw.rule.list',
            ], ['file.read_content', 'package.ensure_verify_only'])) {
            return null;
        }
        $releasePath = ['path' => '/usr/lib/os-release'];
        $account = ['user' => $node->user];
        $rules = ['comment_prefix' => RouterLanIngressPolicy::CommentPrefix];
        $artifact = ValidatedData::object($candidate['caddy_package']);
        $requests = [
            'os' => ['file.read', [...$releasePath, 'content' => ['offset' => 0, 'length' => 4096]]],
            'caddy' => ['package.read', ['package' => 'caddy']],
            'openssl' => ['package.read', ['package' => 'openssl']],
        ];
        $live = $this->worker->read($node->id, $requests);
        $encodedRelease = data_get($live, 'os.content.base64');
        $os = is_string($encodedRelease) ? base64_decode($encodedRelease, true) : false;
        $coordinate = $live['caddy']['coordinate'] ?? null;
        if ($os === false || ! preg_match('/^ID=ubuntu$/m', $os)
            || ! preg_match('/^VERSION_CODENAME=([a-z]+)$/m', $os, $release)
            || ! in_array($release[1], ValidatedData::stringList($prerequisites['releases']), true)
            || ! is_string($coordinate) || ! is_string($live['openssl']['coordinate'] ?? null)
            || ! Process::timeout(2)->run(['dpkg', '--compare-versions', $coordinate, 'ge', ValidatedData::string($artifact['minimum_version'])])->successful()) {
            return null;
        }
        $steps = [
            'read-account' => self::read('account.read', $account, ['state' => 'present', 'user' => $node->user]),
            'read-release' => self::read('file.read', $releasePath, ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $os)]),
            'refresh-apt' => ['action' => 'apt.index_refresh', 'input' => ['source_list' => $apt]],
        ];
        foreach (['caddy', 'openssl'] as $name) {
            $steps['ensure-'.$name] = ['action' => 'package.ensure', 'input' => [
                'package' => $name, 'state' => 'present', 'version' => $live[$name]['coordinate'], 'verify_only' => true,
            ]];
            $steps['read-'.$name] = self::read('package.read', ['package' => $name], $live[$name]);
        }
        // The last candidate is the upstream pinned URL. The executor checks the artifact digest after the redirect.
        $urls = ValidatedData::stringList($artifact['urls']);
        $url = end($urls);
        if (! is_string($url) || parse_url($url, PHP_URL_SCHEME) !== 'https') {
            return null;
        }
        $steps['stage-caddy'] = ['action' => 'file.download.ensure', 'input' => [
            'path' => $artifact['path'], 'url' => $url, 'sha256' => $artifact['sha256'],
            'redirect_hosts' => parse_url($url, PHP_URL_HOST) === 'github.com' ? ['release-assets.githubusercontent.com', 'objects.githubusercontent.com'] : [],
            'max_bytes' => 64 * 1024 * 1024, 'budget_ms' => 90_000, 'expected' => 'absent',
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
        ], 'receipt_expect' => ['sha256' => $artifact['sha256'], 'uid' => 0, 'gid' => 0, 'mode' => 0644]];
        $steps['check-lan-before'] = self::read('ufw.rule.list', $rules, ['rules' => []]);
        $steps['check-lan-after'] = self::read('ufw.rule.list', $rules, ['rules' => []]);

        return $steps;
    }

    /** @param array<string, mixed> $input
     * @param  array<string, mixed>  $expect
     * @return array<string, mixed>
     */
    private static function read(string $action, array $input, array $expect): array
    {
        return ['action' => $action, 'input' => $input, 'expect' => $expect];
    }
}

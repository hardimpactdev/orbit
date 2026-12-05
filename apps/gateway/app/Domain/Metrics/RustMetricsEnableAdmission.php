<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Metrics\MetricsFootprint;
use App\Infrastructure\Metrics\PrometheusConfigRenderer;
use App\Models\Node;
use App\Models\NodeRole;
use App\Support\ValidatedData;
use SensitiveParameter;
use SodiumException;

/** Qualifies a clean singleton Gateway and captures preparation and publication for its receipt owner. */
final readonly class RustMetricsEnableAdmission
{
    private const array Packages = ['docker.io', 'openssl', MetricsFootprint::ExporterPackage];

    private const string RecipientPath = '/etc/orbit/executor/database.key';

    public function __construct(private RustReceiptPlan $worker, private LeafCertificateSigner $signer) {}

    /** @param array<string,mixed> $input
     * @return array{prepare:array<string,array<string,mixed>>,publish:array<string,mixed>}|null
     */
    public function plan(NodeRole $assignment, array $input, #[SensitiveParameter] string $password): ?array
    {
        $node = $assignment->node;
        $fleet = RouteExecutionProof::objects($input['fleet']);
        $caddy = ValidatedData::object($input['caddy']);
        $publication = ValidatedData::object($caddy['caddy']);
        $leaves = RouteExecutionProof::objects(ValidatedData::object($input['certificates'])['leaves']);
        $public = self::recipient($node) ?? false;
        if ($node->architecture !== 'x86_64' || $caddy['node_id'] !== $node->id || $publication['unserved']
            || count($fleet) !== 1 || $fleet[0]['exporter_node_id'] !== $node->id || $fleet[0]['enabled'] !== true
            || data_get($fleet[0], 'service.pools') !== [] || data_get($fleet[0], 'service.caddy') !== null
            || count($leaves) !== 1 || $leaves[0]['node_id'] !== $node->id || $leaves[0]['scope'] !== 'role-metrics'
            || ! array_all(RouteExecutionProof::objects($input['dns']), static fn (array $dns): bool => $dns['before'] === $dns['after'])
            || ! is_string($public) || strlen($public) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES
            || ! $this->worker->available('metrics.enable', $node->id, [
                'config.apply', 'docker.container.ensure', 'docker.image.ensure', 'docker.promtool.validate', 'docker.volume.ensure',
                'file.create_if_absent', 'file.delete_if_digest', 'file.download.ensure', 'file.ensure', 'file.private.match',
                'file.read', 'file.sealed.ensure', 'http.probe', 'package.ensure', 'package.read', 'systemd.manager.ensure',
                'systemd.unit.ensure', 'systemd.unit.restart', 'tls.ensure_csr', 'ufw.ensure_rule',
            ], ['docker.container.expected_id', 'docker.promtool.validate_rules', 'file.private.match_numeric_owner', 'file.sealed.ensure_numeric_owner',
                'package.ensure_verify_only', 'systemd.manager.ensure_files', 'tls.csr_input', 'ufw.ensure_rule_untagged_input'])) {
            return null;
        }

        $reads = [
            'caddy' => ['file.read', ['path' => RouteHostSteps::Caddyfile]],
            'recipient' => ['file.read', ['path' => self::RecipientPath]],
            'metrics-folder' => ['file.read', ['path' => '/etc/orbit/metrics']],
            'certificate-folder' => ['file.read', ['path' => '/etc/caddy/orbit-metrics-cert-current']],
        ];
        $live = $this->worker->read($node->id, $reads);
        $from = $live['caddy']['sha256'] ?? null;
        if (! is_string($from) || ! preg_match('/\A[0-9a-f]{64}\z/D', $from)
            || ($live['recipient']['type'] ?? null) !== 'file' || ($live['recipient']['mode'] ?? null) !== '0600' || ($live['recipient']['uid'] ?? null) !== 0
            || ($live['metrics-folder']['state'] ?? null) !== 'absent' || ($live['certificate-folder']['state'] ?? null) !== 'absent') {
            return null;
        }
        $versions = app(RustEngineWorker::class)->metricsPackageVersions($node->id);
        if ($versions === null || ! array_all(self::Packages, static fn (string $package): bool => isset($versions[$package]) && $versions[$package] !== '')) {
            return null;
        }
        try {
            $sealed = base64_encode(sodium_crypto_box_seal($password, $public));
        } catch (SodiumException) {
            return null;
        }
        $address = ValidatedData::string($node->wireguard_ip);
        $files = ValidatedData::stringMap(array_column(RouteExecutionProof::objects($input['files']), 'content', 'path'));
        $containers = app(MetricsContainerPlan::class);
        $pinned = $containers->for($assignment->id, $address, $files, pinned: true);
        $prepare = [];
        foreach (['docker.io', 'openssl'] as $package) {
            $prepare['package-'.str_replace('.', '-', $package)] = self::package($package, ValidatedData::string($versions[$package]));
        }
        $prepare['docker-daemon'] = self::step('systemd.unit.ensure', RouteHostSteps::running('docker.service'));
        foreach (array_keys($containers->ownedContainers($assignment->id)) as $index => $name) {
            $prepare['verify-no-container-'.$index] = self::step('docker.container.ensure', [
                'name' => $name, 'state' => 'absent', 'expected_id' => null, 'timeout_seconds' => 20,
            ]);
        }
        foreach (MetricsContainerPlan::PinnedImages as $repository => $digest) {
            $prepare['pull-'.basename($repository)] = self::step('docker.image.ensure', [
                'name' => $repository, 'digest' => $digest, 'state' => 'present', 'timeout_seconds' => 120,
            ]);
        }
        foreach ($containers->retainedVolumes() as $name => $labels) {
            $prepare['volume-'.$name] = self::step('docker.volume.ensure', ['name' => $name, 'labels' => $labels, 'state' => 'present', 'timeout_seconds' => 20]);
        }
        foreach (ValidatedData::stringList($input['directories']) as $index => $path) {
            $prepare['directory-'.$index] = self::directory($path);
        }
        $prometheus = '/etc/orbit/metrics/prometheus.yml';
        foreach ($files as $path => $content) {
            if ($path !== $prometheus) {
                $prepare['config-'.count($prepare)] = RustReceiptPlan::createFile($path, $content);
            }
        }
        $candidate = '/etc/orbit/metrics/prometheus-candidate-'.$assignment->id.'.yml';
        $digest = hash('sha256', $files[$prometheus]);
        $prepare['stage-prometheus'] = RustReceiptPlan::createFile($candidate, $files[$prometheus]);
        $prepare['validate-prometheus'] = self::step('docker.promtool.validate', [
            'name' => 'orbit-metrics-check-'.$assignment->id, 'image' => $pinned['services'][0]['image'], 'path' => $candidate,
            'rules_path' => PrometheusConfigRenderer::HostPoolRulesPath, 'timeout_seconds' => 30,
        ]);
        $prepare['publish-prometheus'] = self::step('file.ensure', [
            'state' => 'file', 'path' => $prometheus, 'source_path' => $candidate, 'source_sha256' => $digest,
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
        ]);
        $prepare['remove-prometheus-candidate'] = [
            ...self::step('file.delete_if_digest', ['path' => $candidate, 'sha256' => $digest]),
            'cleanup_after' => 'stage-prometheus',
        ];
        $fingerprint = hash('sha256', $password);
        $credential = ['path' => MetricsFootprint::GrafanaPasswordPath, 'sha256' => $fingerprint, 'owner' => MetricsFootprint::GrafanaPasswordOwner];
        $prepare['write-grafana-credential'] = self::step('file.sealed.ensure', [...$credential, 'recipient_path' => self::RecipientPath, 'sealed' => $sealed]);
        $prepare['read-grafana-credential'] = ['action' => 'file.private.match', 'input' => $credential, 'expect' => ['matches' => true]];
        foreach ($pinned['files'] as $index => $file) {
            $prepare['unit-file-'.$index] = RustReceiptPlan::createFile($file['path'], $file['content']);
        }
        $units = array_map(static fn (array $service): string => $service['name'].'.service', $pinned['services']);
        $prepare['load-metrics-units'] = self::reload('metrics-'.$assignment->id, $units);
        foreach ($units as $index => $unit) {
            $prepare['start-metrics-unit-'.$index] = self::step('systemd.unit.ensure', ['unit' => $unit, 'enabled' => false, 'state' => 'running', 'budget_ms' => 30_000]);
        }
        $prepare['prometheus-ready'] = self::probe('http://127.0.0.1:9090/-/ready');
        $prepare['grafana-ready'] = self::probe('http://'.$address.':3000/api/health');

        $service = ValidatedData::object($fleet[0]['service']);
        $prepare['exporter-package'] = self::package(MetricsFootprint::ExporterPackage, ValidatedData::string($versions[MetricsFootprint::ExporterPackage]));
        $prepare['exporter-drop-in-directory'] = self::directory(MetricsFootprint::ExporterDropInDirectory);
        $prepare['exporter-config-directory'] = self::directory('/etc/orbit/service-metrics');
        foreach (RouteExecutionProof::objects($service['downloads']) as $index => $download) {
            $prepare['exporter-download-'.$index] = [
                'action' => 'file.download.ensure', 'input' => ['path' => $download['path'], 'url' => $download['url'], 'sha256' => $download['checksum'],
                    'redirect_hosts' => ['release-assets.githubusercontent.com', 'objects.githubusercontent.com'],
                    'max_bytes' => 64 * 1024 * 1024, 'budget_ms' => 90_000, 'expected' => 'absent',
                    'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0755']],
                'receipt_expect' => ['sha256' => $download['checksum'], 'uid' => 0, 'gid' => 0, 'mode' => 0755],
            ];
        }
        foreach (RouteExecutionProof::objects($service['files']) as $index => $file) {
            if ($file['ensure'] === 'present') {
                $prepare['exporter-file-'.$index] = RustReceiptPlan::createFile(
                    ValidatedData::string($file['path']), ValidatedData::string($file['content']), ValidatedData::string($file['mode']),
                );
            }
        }
        $exporters = ValidatedData::stringList(array_column(
            array_filter(RouteExecutionProof::objects($service['units']), static fn (array $unit): bool => $unit['enabled'] === true),
            'service',
        ));
        $prepare['load-exporter-units'] = self::reload('exporters-'.$assignment->id, $exporters);
        foreach ($exporters as $index => $unit) {
            $prepare['start-exporter-'.$index] = self::step('systemd.unit.ensure', RouteHostSteps::running($unit));
            $prepare['restart-exporter-'.$index] = [
                'action' => 'systemd.unit.restart', 'input' => ['unit' => $unit, 'budget_ms' => 30_000],
                'receipt_expect' => ['state' => 'restarted'],
            ];
        }
        foreach (RouteExecutionProof::objects($service['rules']) as $index => $rule) {
            $prepare['exporter-rule-'.$index] = self::firewall($rule);
        }
        foreach (ValidatedData::stringList($service['checks']) as $index => $check) {
            $prepare['verify-exporter-'.$index] = self::probe($check);
        }

        $leaf = $leaves[0];
        $root = $this->signer->rootCertificate();
        if (hash('sha256', $root) !== $leaf['root_hash'] || $leaf['domain'] !== 'metrics.orbit') {
            return null;
        }
        $directory = '/var/lib/orbit/role-certificates/role-metrics/'.ValidatedData::string($leaf['version']);
        $prepare['metrics-csr'] = ['action' => 'tls.ensure_csr', 'input' => [
            'directory' => $directory, 'key' => $directory.'/key.pem', 'user' => 'root', 'group' => 'root',
            'directory_mode' => '0700', 'key_mode' => '0600', 'subject' => '/CN=Orbit', 'domain' => $leaf['domain'],
        ], 'receipt_expect' => ['format' => 'pem-csr']];

        return [
            'prepare' => $prepare,
            'publish' => [
                'node' => $node->id, 'address' => $address, 'domain' => $leaf['domain'],
                'root' => $root, 'root_hash' => $leaf['root_hash'], 'key' => $directory.'/key.pem', 'password_sha256' => $fingerprint,
                'steps' => [
                    'metrics-allow-gateway' => self::firewall(ValidatedData::object($input['firewall'])),
                    'metrics-publish-site' => self::step('config.apply', RouteHostSteps::caddy(ValidatedData::string($publication['content']), $from)),
                ],
            ],
        ];
    }

    /** @return array<string,mixed> */
    /**
     * The Node's recorded executor recipient key, which its converge reported (docs/reference/executor.md#the-database-recipient-key),
     * as raw public key bytes, or null when the Node has none.
     */
    public static function recipient(Node $node): ?string
    {
        $recipient = $node->executor_database_recipient;
        $public = is_string($recipient) ? base64_decode($recipient, true) : false;

        return is_string($public) && strlen($public) === SODIUM_CRYPTO_BOX_PUBLICKEYBYTES ? $public : null;
    }

    private static function package(string $package, string $version): array
    {
        return self::step('package.ensure', ['package' => $package, 'state' => 'present', 'version' => $version, 'verify_only' => true]);
    }

    /** @return array<string,mixed> */
    private static function directory(string $path): array
    {
        return self::step('file.ensure', RouteHostSteps::directory($path, 'root', 'root', '0755'));
    }

    /** @param list<string> $units
     * @return array<string,mixed>
     */
    private static function reload(string $nonce, array $units): array
    {
        return self::step('systemd.manager.ensure', ['reloaded' => true, 'budget_ms' => 30_000,
            'files' => ['nonce' => substr(hash('sha256', $nonce), 0, 32), 'marker' => '/var/lib/orbit/executor/metrics-systemd.marker', 'units' => $units]]);
    }

    /** @return array<string,mixed> */
    private static function probe(string $url): array
    {
        return self::step('http.probe', ['url' => $url, 'budget_ms' => 30_000]);
    }

    /** @param array<string,mixed> $rule
     * @return array<string,mixed>
     */
    private static function firewall(array $rule): array
    {
        return self::step('ufw.ensure_rule', [
            'action' => $rule['action'], 'port' => (string) ValidatedData::integer($rule['port']),
            'protocol' => 'tcp', 'source' => $rule['source'], 'comment' => '', 'ensure' => $rule['ensure'],
            'route' => false, 'destination' => 'any',
        ]);
    }

    /** @param array<string,mixed> $input
     * @return array<string,mixed>
     */
    private static function step(string $action, array $input): array
    {
        return ['action' => $action, 'input' => $input];
    }
}

<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Metrics\MetricsFootprint;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Models\NodeRole;
use App\Support\ValidatedData;

/** Qualifies a retain-data removal and captures its guarded single-Node receipt graph. */
final readonly class RustMetricsDisableAdmission
{
    private const string Kind = 'metrics.disable';

    private const string CertificateDirectory = '/etc/caddy/orbit-metrics-cert-current';

    public function __construct(private RustReceiptPlan $worker, private SettingRepository $settings) {}

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(NodeRole $assignment, array $input): ?array
    {
        $node = $assignment->node;
        $fleet = RouteExecutionProof::objects($input['fleet']);
        $caddy = ValidatedData::object($input['caddy']);
        $publication = ValidatedData::object($caddy['caddy']);
        $certificates = ValidatedData::object($input['certificates']);
        if ($input['purge_data'] || $node->architecture !== 'x86_64' || $caddy['node_id'] !== $node->id || $publication['unserved']
            || count($fleet) !== 1 || $fleet[0]['exporter_node_id'] !== $node->id
            || data_get($fleet[0], 'service.pools') !== [] || data_get($fleet[0], 'service.caddy') !== null
            || $certificates['withdrawals'] !== [['node_id' => $node->id, 'scope' => 'role-metrics']]
            || ! array_all(RouteExecutionProof::objects($input['dns']), static fn (array $dns): bool => $dns['before'] === $dns['after'])
            || ! $this->worker->available(self::Kind, $node->id, [
                'config.apply', 'docker.container.ensure', 'docker.container.read', 'docker.volume.read',
                'file.delete_if_digest', 'file.ensure', 'file.private.match', 'file.read', 'package.ensure',
                'systemd.manager.ensure', 'systemd.unit.ensure', 'tcp.listen.read', 'ufw.ensure_rule',
            ], ['docker.container.expected_id', 'docker.container.read_presence', 'docker.container.read_membership',
                'file.private.match_numeric_owner', 'systemd.unit.ensure_reset_failed', 'ufw.ensure_rule_untagged_input'])) {
            return null;
        }

        $password = $this->settings->get(new SettingScope(SettingScopeType::Node, $node->id), NativeMetricsCredentialManager::ActivePasswordKey);
        if (! is_string($password) || $password === '') {
            return null;
        }
        $protected = ['path' => MetricsFootprint::GrafanaPasswordPath, 'sha256' => hash('sha256', $password)];
        $containerPlan = app(MetricsContainerPlan::class);
        $retained = $containerPlan->retainedVolumes();
        $containers = $containerPlan->ownedContainers($assignment->id);
        $current = ValidatedData::stringMap(app(MetricsFleetCapture::class)->captureFor($assignment, true)['runtime_files']);
        $address = ValidatedData::string($node->wireguard_ip);
        $stockUnits = $containerPlan->for($assignment->id, $address, $current)['files'];
        $pinnedUnits = $containerPlan->for($assignment->id, $address, $current, pinned: true)['files'];
        $reads = [
            'caddy' => ['file.read', ['path' => RouteHostSteps::Caddyfile]],
            'role-marker' => ['file.read', ['path' => '/etc/orbit/metrics/.orbit-owner']],
            'exporter-marker' => ['file.read', ['path' => MetricsFootprint::ExporterDropIn]],
            'grafana-file' => ['file.private.match', [...$protected, 'owner' => MetricsFootprint::GrafanaPasswordOwner]],
        ];
        $certificateFiles = ['metrics.key', 'metrics.pem', 'root-ca.pem'];
        foreach ($certificateFiles as $index => $file) {
            $reads['cert-'.$index] = ['file.read', ['path' => self::CertificateDirectory.'/'.$file]];
        }
        foreach ($containers as $name => $labels) {
            $reads['container-'.$name] = ['docker.container.read', [
                'name' => $name, 'presence' => true, 'labels' => array_keys($labels), 'timeout_seconds' => 3,
            ]];
        }
        foreach ($retained as $name => $labels) {
            $reads['volume-'.$name] = ['docker.volume.read', ['name' => $name, 'labels' => $labels, 'timeout_seconds' => 3]];
        }
        foreach ($stockUnits as $index => $file) {
            $reads['unit-'.$index] = ['file.read', ['path' => $file['path']]];
        }
        $live = $this->worker->read($node->id, $reads);
        $from = self::digest($live['caddy'] ?? []);
        $service = ValidatedData::object($fleet[0]['service']);
        $exporterFiles = RouteExecutionProof::objects($service['files']);
        $exporterDropIn = ValidatedData::string($exporterFiles[0]['content']);
        if ($from === null || self::digest($live['role-marker'] ?? []) !== hash('sha256', "metrics\n")
            || self::digest($live['exporter-marker'] ?? []) !== hash('sha256', $exporterDropIn)
            || ($live['grafana-file']['matches'] ?? null) !== true) {
            return null;
        }

        $content = ValidatedData::string($publication['content']);
        $steps = ['withdraw-site' => self::step('config.apply', RouteHostSteps::caddy($content, $from))];
        foreach ($certificateFiles as $index => $file) {
            $digest = self::digest($live['cert-'.$index] ?? []);
            if ($digest === null) {
                return null;
            }
            $steps['remove-cert-'.$index] = self::delete(self::CertificateDirectory.'/'.$file, $digest);
        }
        $steps['remove-cert-directory'] = self::step('file.ensure', RouteHostSteps::absent(self::CertificateDirectory));

        $plan = ValidatedData::object($input['plan']);
        $units = RouteExecutionProof::objects($plan['services']);
        foreach ($units as $index => $unit) {
            $name = ValidatedData::string($unit['name']);
            $labels = $containers[$name];
            $observed = $live['container-'.$name] ?? [];
            $id = $observed['id'] ?? null;
            if (! is_string($id) || ! preg_match('/\A[0-9a-f]{64}\z/D', $id)
                || array_diff_assoc($labels, ValidatedData::stringMap($observed['labels'] ?? [])) !== []) {
                return null;
            }
            $steps['stop-service-'.$index] = self::stop($name.'.service');
            $steps['remove-container-'.$index] = self::step('docker.container.ensure', [
                'name' => $name, 'state' => 'absent', 'expected_id' => $id, 'force' => true, 'timeout_seconds' => 20,
            ]);
        }
        foreach (RouteExecutionProof::objects($service['units']) as $index => $unit) {
            $steps['stop-exporter-'.$index] = self::stop(ValidatedData::string($unit['service']));
        }
        foreach ($stockUnits as $index => $file) {
            if (! str_ends_with($file['path'], '.service')) {
                continue;
            }
            $observed = self::digest($live['unit-'.$index] ?? []);
            if (! in_array($observed, [hash('sha256', $file['content']), hash('sha256', $pinnedUnits[$index]['content'])], true)) {
                return null;
            }
            $steps['remove-unit-'.$index] = self::delete($file['path'], $observed);
        }
        $steps['create-exporter-drop-in-directory'] = self::step('file.ensure', RouteHostSteps::directory(MetricsFootprint::ExporterDropInDirectory, 'root', 'root', '0755'));
        $steps['create-exporter-config-directory'] = self::step('file.ensure', RouteHostSteps::directory('/etc/orbit/service-metrics', 'root', 'root', '0755'));
        $steps['remove-exporter-drop-in'] = self::delete(MetricsFootprint::ExporterDropIn, hash('sha256', $exporterDropIn));
        $steps['remove-cadvisor-unit'] = self::delete(MetricsFootprint::CadvisorUnitPath, hash('sha256', ValidatedData::string($exporterFiles[1]['content'])));
        $steps['remove-cadvisor-binary'] = self::delete(MetricsFootprint::CadvisorBinaryPath, MetricsFootprint::CadvisorSha256);
        foreach ($exporterFiles as $index => $file) {
            $path = ValidatedData::string($file['path']);
            if ($path === MetricsFootprint::ZfsSamples) {
                $steps['remove-zfs-samples'] = self::step('file.ensure', RouteHostSteps::absent($path));
            } elseif (in_array($path, MetricsFootprint::ZfsFiles, true)) {
                $steps['remove-zfs-collector-'.$index] = self::delete($path, hash('sha256', ValidatedData::string($file['content'])));
            }
        }
        $steps['reload-systemd'] = self::step('systemd.manager.ensure', ['reloaded' => true, 'budget_ms' => 30_000]);
        // The package goes only when Orbit installed it; an operator's own exporter stays.
        if (app(ExporterPackageOwnership::class)->owns($node->id)) {
            $steps['remove-exporter-package'] = self::step('package.ensure', ['package' => MetricsFootprint::ExporterPackage, 'state' => 'absent']);
        }

        // The workflow's official firewall model writes inbound TCP rules from one source to any destination.
        foreach ([...RouteExecutionProof::objects($service['rules']), ValidatedData::object($input['firewall'])] as $index => $rule) {
            if ($rule['ensure'] !== 'absent' || $rule['action'] !== 'allow' || $rule['source'] !== $node->wireguard_ip) {
                return null;
            }
            $steps['withdraw-firewall-'.$index] = self::step('ufw.ensure_rule', [
                'action' => 'allow', 'port' => (string) ValidatedData::integer($rule['port']),
                'protocol' => 'tcp', 'source' => $rule['source'], 'comment' => '', 'ensure' => 'absent',
                'route' => false, 'destination' => 'any',
            ]);
        }

        foreach ($current as $path => $bytes) {
            $steps['remove-config-'.count($steps)] = self::delete($path, hash('sha256', $bytes));
        }
        $steps['remove-grafana-file'] = self::step('file.delete_if_digest', $protected);
        $steps['remove-role-marker'] = self::delete('/etc/orbit/metrics/.orbit-owner', hash('sha256', "metrics\n"));
        foreach (self::directories(ValidatedData::stringList($input['directories'])) as $index => $path) {
            $steps['remove-directory-'.$index] = self::step('file.ensure', RouteHostSteps::absent($path));
        }

        foreach (array_keys($containers) as $index => $name) {
            $steps['verify-container-absent-'.$index] = self::step('docker.container.ensure', [
                'name' => $name, 'state' => 'absent', 'expected_id' => null, 'timeout_seconds' => 20,
            ]);
        }
        foreach ($retained as $name => $labels) {
            $expect = ['name' => $name, 'labels' => $labels];
            $observed = $live['volume-'.$name] ?? [];
            if (($observed['name'] ?? null) !== $name || ($observed['labels'] ?? null) !== $labels) {
                return null;
            }
            $steps['verify-volume-'.$name] = self::step('docker.volume.read', [...$expect, 'timeout_seconds' => 20], $expect);
        }
        $steps['verify-config-absent'] = self::step('file.read', ['path' => '/etc/orbit/metrics'], ['state' => 'absent']);
        $steps['verify-site'] = self::step('file.read', ['path' => RouteHostSteps::Caddyfile], ['sha256' => hash('sha256', $content)]);
        $steps['verify-grafana-closed'] = self::step('tcp.listen.read', [
            'address' => $node->wireguard_ip.':'.MetricsFootprint::PublicationPort,
        ], ['state' => 'idle']);

        return $steps;
    }

    /** @param list<string> $captured
     * @return list<string>
     */
    private static function directories(array $captured): array
    {
        $root = '/etc/orbit/metrics';
        $paths = [$root];
        foreach ($captured as $directory) {
            while (str_starts_with($directory, $root.'/')) {
                $paths[] = $directory;
                $directory = dirname($directory);
            }
        }
        $paths = array_values(array_unique($paths));
        usort($paths, static fn (string $a, string $b): int => substr_count($b, '/') <=> substr_count($a, '/'));

        return $paths;
    }

    /** @param array<string,mixed> $file */
    private static function digest(array $file): ?string
    {
        $digest = $file['sha256'] ?? null;

        return ($file['state'] ?? null) === 'present' && ($file['type'] ?? null) === 'file'
            && ($file['uid'] ?? null) === 0 && is_string($digest) && preg_match('/\A[0-9a-f]{64}\z/D', $digest)
            ? $digest : null;
    }

    /** @return array<string,mixed> */
    private static function delete(string $path, string $sha256): array
    {
        return self::step('file.delete_if_digest', ['path' => $path, 'sha256' => $sha256]);
    }

    /** @return array<string,mixed> */
    private static function stop(string $unit): array
    {
        return self::step('systemd.unit.ensure', ['unit' => $unit, 'enabled' => false, 'state' => 'stopped', 'budget_ms' => 30_000, 'reset_failed' => true]);
    }

    /** @param array<string,mixed> $input
     * @param  array<string,mixed>|null  $expect
     * @return array<string,mixed>
     */
    private static function step(string $action, array $input, ?array $expect = null): array
    {
        return ['action' => $action, 'input' => $input, ...($expect === null ? [] : ['expect' => $expect])];
    }
}

<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Data\Fleet\DesiredCliReleaseData;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Nodes\NodeCliFootprint;
use App\Models\Node;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Process;
use Illuminate\Support\Str;
use Throwable;

final readonly class RustNodeBaseConverge
{
    public const string Kind = 'node.converge';

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string,string> $recorded
     * @return array{intent:array<string,mixed>,steps:array<string,array<string,mixed>>}|null
     */
    public function plan(Node $node, array $recorded, ?DesiredCliReleaseData $cli): ?array
    {
        $bundle = config('orbit.node_converge_bundle');
        // A rekey's pending key may be on the Node; the full converge checks the file against both keys.
        if (! is_string($bundle) || ! str_starts_with($bundle, '/') || ! is_dir($bundle) || $node->agent_secret_pending_hash !== null
            || $node->architecture !== 'x86_64' || array_diff(NodeConvergeResult::Skippable, array_keys($recorded)) !== []
            || ! $this->worker->available(self::Kind, $node->id, ['platform.read', 'file.read', 'systemd.unit.read', 'symlink.digest.read'], [])) {
            return null;
        }

        $intent = [...app(NodeDesiredConvergeInput::class)->baseIntent($node, $cli), 'automatic' => false, 'recorded_digests' => $recorded];
        $agent = data_get($intent, 'agent.sha256');
        $version = data_get($intent, 'cli.release.version');
        $sha = data_get($intent, 'cli.release.sha256');
        $ubuntu = data_get(json_decode(ValidatedData::string($intent['recipe']), true), 'ubuntu.release');
        if (! self::digest($agent) || ! self::digest($sha) || ! self::digest($node->agent_secret_hash)
            || ! is_string(data_get($intent, 'agent.url'))
            || ! is_string($version) || preg_match('/\A[0-9][A-Za-z0-9.+-]{0,80}\z/', $version) !== 1
            || ! is_string($ubuntu) || ! $this->unchanged($bundle, $intent, (string) $node->agent_secret_hash)) {
            return null;
        }

        $link = NodeCliFootprint::LinkPath;
        $binary = NodeCliFootprint::binaryPath($version);

        return ['intent' => $intent, 'steps' => [
            'verify-platform' => ['action' => 'platform.read', 'input' => ['os_release' => '/usr/lib/os-release'],
                'expect' => ['id' => 'ubuntu', 'version_id' => $ubuntu, 'architecture' => 'x86_64']],
            'verify-agent-file' => ['action' => 'file.read', 'input' => ['path' => '/usr/local/bin/orbit-agent'],
                'expect' => ['state' => 'present', 'type' => 'file', 'sha256' => $agent]],
            'verify-agent-unit' => ['action' => 'systemd.unit.read', 'input' => ['unit' => 'orbit-agent.service', 'budget_ms' => 30_000],
                'expect' => ['active_state' => 'active']],
            'verify-cli-link' => ['action' => 'file.read', 'input' => ['path' => $link, 'entries' => ['limit' => 1]],
                'expect' => ['state' => 'present', 'type' => 'symlink'], 'expect_one_of' => ['listing' => [
                    ['state' => 'target', 'target' => $binary],
                    ['state' => 'target', 'target' => basename($binary)],
                ]]],
            'verify-cli-file' => ['action' => 'symlink.digest.read', 'input' => ['path' => $link, 'target_path' => $binary, 'sha256' => $sha],
                'expect' => ['sha256' => $sha], 'expect_one_of' => ['target' => [$binary, basename($binary)]]],
        ]];
    }

    /** @param array<string,mixed> $intent */
    private function unchanged(string $bundle, array $intent, #[\SensitiveParameter] string $verifier): bool
    {
        $folder = '/tmp/orbit-ansible-'.Str::uuid();
        $script = base_path('../../apps/gateway-rust/swamp/node/converge/phase-digests.ts');
        if (! is_file($script) || ! mkdir($folder, 0700)) {
            return false;
        }
        try {
            $result = Process::timeout(8)->input(json_encode(['intent' => $intent, 'verifier' => $verifier], JSON_THROW_ON_ERROR))
                ->run(['deno', 'run', '--cached-only', '--quiet', '--allow-read='.$bundle.','.$folder,
                    '--allow-write='.$folder, $script, $bundle, $folder]);
            if (! $result->successful()) {
                return false;
            }

            return json_decode($result->output(), true) === NodeConvergeResult::Skippable;
        } catch (Throwable) {
            return false;
        } finally {
            File::deleteDirectory($folder);
        }
    }

    private static function digest(mixed $value): bool
    {
        return is_string($value) && preg_match('/\A[0-9a-f]{64}\z/', $value) === 1;
    }
}

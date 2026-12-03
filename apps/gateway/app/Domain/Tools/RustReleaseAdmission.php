<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Infrastructure\Engine\BoundedArtifact;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;

final readonly class RustReleaseAdmission
{
    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string, mixed> $input */
    public function qualify(int $node, array $input): ?string
    {
        $release = ValidatedData::stringMap($input['release']);
        if (! preg_match('~\A[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*\z~D', $release['source'])
            || array_intersect(explode('/', $release['source']), ['.', '..']) !== []
            || ! $this->worker->available('tool.release', $node,
                ['file.read', 'file.create_if_absent', 'archive.unpack', 'symlink.publish_if_absent', 'file.delete_if_digest', 'file.ensure'], ['file.read_entries'])) {
            return null;
        }
        $reads = $this->worker->read($node, [
            'root' => ['file.read', ['path' => $release['root']]],
            'bin' => ['file.read', ['path' => dirname($release['link'])]],
            'link' => ['file.read', ['path' => $release['link'], 'entries' => ['limit' => 1]]],
        ]);
        if (($reads['link']['state'] ?? null) !== 'absent') {
            return null;
        }
        foreach (['root', 'bin'] as $name) {
            if (($reads[$name]['type'] ?? null) !== 'directory' || ($reads[$name]['uid'] ?? null) !== 0 || ($reads[$name]['mode'] ?? null) !== '0755') {
                return null;
            }
        }
        [$algorithm, $expected] = explode(':', $release['checksum'], 2);
        $bytes = BoundedArtifact::fetch($release['url'], 900 * 1024, redirects: true);
        if ($bytes === null || ! str_starts_with($bytes, "\x1f\x8b") || ! hash_equals($expected, hash($algorithm, $bytes))) {
            return null;
        }

        return $bytes;
    }

    public function bind(Operation $operation, string $archive): void
    {
        $input = $operation->input;
        $release = ValidatedData::stringMap($input['release']);
        $version = ValidatedData::string($input['desired_version']);
        $folder = $release['root'].'/'.$version.'-engine-'.$operation->id;
        $stage = $release['root'].'/.archive-engine-'.$operation->id.'.tar.gz';
        $target = $folder.'/'.$release['source'];
        $digest = hash('sha256', $archive);
        $linkRead = ['path' => $release['link'], 'entries' => ['limit' => 1]];
        $this->worker->bind($operation, [
            'check-link' => ['action' => 'file.read', 'input' => $linkRead, 'expect' => ['state' => 'absent']],
            'stage-archive' => RustReceiptPlan::createFile($stage, $archive, '0600'),
            'unpack' => ['action' => 'archive.unpack', 'input' => [
                'archive' => $stage, 'sha256' => $digest, 'destination' => $folder, 'format' => 'tar.gz',
            ]],
            'check-binary' => ['action' => 'file.read', 'input' => ['path' => $target],
                'expect' => ['state' => 'present', 'type' => 'file', 'uid' => 0, 'execute' => true]],
            'mark-version' => RustReceiptPlan::createFile($folder.'/.orbit-version', $version."\n"),
            'mark-binary' => RustReceiptPlan::createFile($folder.'/.orbit-binary', $release['source']."\n"),
            'publish-link' => ['action' => 'symlink.publish_if_absent', 'input' => [
                'path' => $release['link'], 'target' => $target, 'user' => 'root', 'group' => 'root',
            ]],
            'verify-link' => ['action' => 'file.read', 'input' => $linkRead,
                'expect' => ['state' => 'present', 'type' => 'symlink', 'listing' => ['state' => 'target', 'target' => $target]]],
            'retire-archive' => ['action' => 'file.delete_if_digest', 'input' => ['path' => $stage, 'sha256' => $digest],
                'cleanup_after' => 'stage-archive'],
            'check-link-before-retirement' => ['action' => 'file.read', 'input' => $linkRead,
                'expect' => ['state' => 'absent'], 'optional' => true,
                'cleanup_after' => 'unpack', 'cleanup_only' => true],
            'retire-unpublished-tree' => ['action' => 'file.ensure', 'input' => [
                'path' => $folder, 'state' => 'absent', 'recursive' => true,
            ], 'cleanup_after' => 'check-link-before-retirement', 'cleanup_only' => true],
        ]);
    }
}

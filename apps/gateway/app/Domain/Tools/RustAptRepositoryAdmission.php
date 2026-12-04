<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\BoundedArtifact;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Process;
use RuntimeException;

final readonly class RustAptRepositoryAdmission
{
    private const int KeyLimit = 8192;

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string, mixed> $definition
     * @return array<string, array<string, mixed>>|null
     */
    public function plan(Node $node, array $definition, bool $remove): ?array
    {
        $kind = $remove ? 'tool.apt_repository_remove' : 'tool.apt_repository_add';
        $actions = $remove ? ['file.read', 'file.delete_if_digest'] : ['file.read', 'file.create_if_absent', 'apt.index_refresh'];
        $features = $remove ? ['file.read_content'] : ['apt.index_refresh_require_packages'];
        if (! $this->worker->available($kind, $node->id, $actions, $features)) {
            return null;
        }
        $name = 'orbit-'.ValidatedData::string($definition['name']);
        $paths = ['source' => "/etc/apt/sources.list.d/{$name}.sources", 'key' => "/etc/apt/keyrings/{$name}.gpg",
            'pins' => "/etc/apt/preferences.d/{$name}.pref"];
        $requests = ['brew' => ['file.read', ['path' => '/home/linuxbrew/.linuxbrew']]];
        foreach ($paths as $part => $path) {
            $requests[$part] = ['file.read', ['path' => $path,
                ...($remove && $part === 'key' ? ['content' => ['offset' => 0, 'length' => self::KeyLimit]] : [])]];
        }
        $live = $this->worker->read($node->id, $requests);
        if (($live['brew']['state'] ?? null) !== 'absent') {
            return null;
        }
        $join = static fn (string $field, array $default = []): string => implode(' ', ValidatedData::stringList($definition[$field] ?? $default));
        $source = "Types: deb\nURIs: {$join('uris')}\nSuites: {$join('suites')}\nComponents: {$join('components')}\n"
            ."Architectures: {$join('architectures', ['amd64'])}\nSigned-By: {$paths['key']}\n";
        $hosts = array_unique(array_map(static fn (string $uri): string => strtolower(trim((string) parse_url($uri, PHP_URL_HOST), '[]')), ValidatedData::stringList($definition['uris'])));
        $pins = implode("\n", array_map(static fn (string $host): string => "Package: *\nPin: origin \"{$host}\"\nPin-Priority: 1\n", $hosts));
        $bytes = ['source' => $source, 'pins' => $pins];
        $keyDefinition = ValidatedData::stringMap($definition['signing_key']);
        $fingerprint = $keyDefinition['fingerprint'];
        $steps = [];
        if ($remove) {
            foreach ($paths as $part => $path) {
                if ($live[$part]['state'] === 'absent') {
                    continue;
                }
                $digest = $live[$part]['sha256'] ?? null;
                if (! self::matches($live[$part], ['state' => 'present', 'type' => 'file', 'uid' => 0, 'gid' => 0, 'mode' => '0644'])
                    || ! is_string($digest) || preg_match('/\A[a-f0-9]{64}\z/D', $digest) !== 1) {
                    throw self::foreignFile();
                }
                if ($part === 'key') {
                    $encodedKey = data_get($live[$part], 'content.base64');
                    $key = is_string($encodedKey) ? base64_decode($encodedKey, true) : false;
                    if ($key === false || hash('sha256', $key) !== $digest || OpenPgpPrimaryKeys::fingerprints($key) !== [$fingerprint]) {
                        throw self::foreignFile();
                    }
                } elseif (hash('sha256', $bytes[$part]) !== $digest) {
                    throw self::foreignFile();
                }
                $steps['remove-'.$part] = ['action' => 'file.delete_if_digest',
                    'input' => ['path' => $path, 'sha256' => $digest], 'optional' => true];
            }
        } else {
            foreach ($paths as $part => $path) {
                if ($live[$part]['state'] !== 'absent') {
                    return null;
                }
            }
            $keyring = $this->keyring($keyDefinition['url'], $fingerprint);
            if ($keyring === null) {
                return null;
            }
            $bytes['key'] = $keyring;
            foreach (['pins', 'key', 'source'] as $part) {
                $steps['publish-'.$part] = RustReceiptPlan::createFile($paths[$part], $bytes[$part]);
            }
        }
        foreach ($paths as $part => $path) {
            $steps['check-'.$part] = ['action' => 'file.read', 'input' => ['path' => $path],
                'expect' => $remove ? ['state' => 'absent'] : [
                    'state' => 'present', 'type' => 'file', 'uid' => 0, 'gid' => 0, 'mode' => '0644',
                    'sha256' => hash('sha256', $bytes[$part]),
                ], 'optional' => $remove];
        }
        if (! $remove) {
            $steps['refresh-index'] = ['action' => 'apt.index_refresh', 'input' => ['source_list' => $paths['source'], 'require_package_index' => true]];
        }

        return $steps;
    }

    private static function foreignFile(): ResourceOperationException
    {
        return new ResourceOperationException('tool.repository_conflict', 'A managed repository path contains an unexpected file.', 409);
    }

    private function keyring(string $url, string $fingerprint): ?string
    {
        if (! in_array(parse_url($url, PHP_URL_HOST), config()->array('orbit.rust_tool_key_hosts'), true)) {
            return null;
        }
        try {
            $candidate = BoundedArtifact::fetch($url, self::KeyLimit);
            if ($candidate === null) {
                return null;
            }
            if (str_starts_with($candidate, '-----BEGIN PGP PUBLIC KEY BLOCK-----')) {
                $decoded = Process::timeout(5)->input($candidate)->run(['gpg', '--no-options', '--batch', '--dearmor']);
                $candidate = $decoded->successful() ? $decoded->output() : '';
            }

            return OpenPgpPrimaryKeys::fingerprints($candidate) === [$fingerprint] ? $candidate : null;
        } catch (RuntimeException) {
            return null;
        }
    }

    /** @param array<string, mixed> $actual
     * @param  array<string, mixed>  $expected
     */
    private static function matches(array $actual, array $expected): bool
    {
        return array_all($expected, static fn (mixed $value, string $key): bool => ($actual[$key] ?? null) === $value);
    }
}

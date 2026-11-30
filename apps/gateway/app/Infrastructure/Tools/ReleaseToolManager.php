<?php

declare(strict_types=1);

namespace App\Infrastructure\Tools;

use App\Domain\Tools\InstalledToolInventory;
use App\Domain\Tools\ToolManager;
use App\Domain\Tools\ToolManagerException;
use App\Domain\Tools\ToolManagerName;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\MachineSoftware\FolderPin;
use App\Models\Node;

/**
 * The Tool manager of a CLI that ships only as a checksummed release tarball, such as `agy`
 * (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#release-tool-manager). A package is a pin of the recipe's agent
 * folder with one binary, at the pin's version alone. Its own phase, `operation-tool-release`, downloads the tarball, checks its
 * SHA-256, unpacks it into a version folder under self::Root and switches the binary's link in self::Bin with one rename.
 */
final readonly class ReleaseToolManager implements ToolManager
{
    /** The Operation of a release Tool's install, update or removal: its own phase, not the shared Tool write. */
    public const string Kind = 'tool.release';

    public const string Root = '/opt/orbit-clients';

    public const string Bin = self::Root.'/bin';

    public function __construct(private CurrentRecipe $recipes) {}

    public function name(): ToolManagerName
    {
        return ToolManagerName::Release;
    }

    public function supportsNode(Node $node): bool
    {
        return $node->platform === 'linux' && $node->architecture === 'x86_64';
    }

    /** The Conn Server is the protected rollout's own; any other agent-folder pin with one binary is a release package. */
    public function validatePackage(string $package): bool
    {
        return $package !== 'conn-server' && $this->pin($package) !== null;
    }

    public function installedInventory(Node $node): InstalledToolInventory
    {
        throw new ToolManagerException('installed-version', 'Only the release phase reads the version a release Tool links to.');
    }

    public function normalizeVersion(string $rawVersion): ?string
    {
        return preg_match('/\A[0-9][0-9A-Za-z.+-]{0,254}\z/D', $rawVersion) === 1 ? $rawVersion : null;
    }

    public function pin(string $package): ?FolderPin
    {
        $pin = $this->recipes->currentRecipe()->instances?->agent[$package] ?? null;

        return $pin instanceof FolderPin && count($pin->bin) === 1 ? $pin : null;
    }

    /**
     * What the release phase installs: the pin's tarball and digest, the binary's name and its path in the tarball, and the link.
     *
     * @return array{url: string, checksum: string, bin: string, source: string, root: string, link: string}
     */
    public function artifact(string $package): array
    {
        $pin = $this->pin($package) ?? throw new ToolManagerException('package', "No release pin for [{$package}].");
        // The pin's own digest, as the containers' agent folder checks it: SHA-256 for a release tarball, SHA-512 for an npm one.
        if (! in_array($pin->artifact->algorithm, ['sha256', 'sha512'], true)) {
            throw new ToolManagerException('package', "The release pin of [{$package}] has no SHA-256 or SHA-512.");
        }
        $bin = (string) array_key_first($pin->bin);

        return ['url' => $pin->artifact->location, 'checksum' => $pin->artifact->algorithm.':'.$pin->artifact->digest, 'bin' => $bin, 'source' => $pin->bin[$bin],
            'root' => self::Root.'/'.$package, 'link' => self::Bin.'/'.$bin];
    }
}

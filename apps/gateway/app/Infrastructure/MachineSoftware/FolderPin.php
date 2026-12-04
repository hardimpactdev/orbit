<?php

declare(strict_types=1);

namespace App\Infrastructure\MachineSoftware;

/**
 * One part of a shared Instance folder (docs/reference/development-containers.md#shared-folders): a pinned artifact and
 * the programs it gives the folder's `bin`, each a path inside the unpacked artifact. The one part with a `trustModule` gives the
 * folder the PKCS#11 trust module that Chromium loads (docs/reference/development-containers.md#trust). A `nodeOnly` part of the agent
 * folder pins a CLI that only agent Nodes install, through its Tool (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r4-cli-installs):
 * the container agent folder leaves it out. A `devOnly` part serves
 * development containers only: the production runtime folder of an app-prod Node leaves it out, with its programs.
 * A part with an `install` command ships an installer, not its programs: the host unpacks the archive into a scratch folder, runs the
 * command there, and keeps only what the command wrote into the part's folder (docs/reference/development-containers.md#parts-that-ship-an-installer).
 */
final readonly class FolderPin
{
    /**
     * @param  array<string, string>  $bin  Program name => path inside the part's folder: inside the unpacked artifact, or, for a part
     *                                      with an `install` command, wherever that command puts it.
     * @param  array{path: string, library: string}|null  $trustModule  The module's path inside the unpacked package, and the
     *                                                                  container's package that the module needs at exactly this part's version.
     * @param  list<string>  $mirrors  HTTPS URLs for the same bytes, tried before the pin's URL; the pin's digest decides for each.
     * @param  int|null  $maxSeconds  The part's whole fetch budget (RecipeLoader::MinFetchSeconds to MaxFetchSeconds): every attempt of the
     *                                fetch task shares it, and a part without one has 600 seconds. A large part, such as a 200 MB toolchain, sets it;
     *                                an attempt that fails in transport resumes where it stopped.
     * @param  array{argv: list<string>, remove: list<string>}|null  $install  The installer's argument vector, run in the unpacked artifact, where `{part}`
     *                                                                         names the part's folder, and the records of the installer to delete afterwards.
     */
    public function __construct(
        public string $version,
        public ArtifactPin $artifact,
        public array $bin,
        public ?array $trustModule = null,
        public bool $devOnly = false,
        public bool $nodeOnly = false,
        public ?array $install = null,
        public array $mirrors = [],
        public ?int $maxSeconds = null,
    ) {}
}

<?php

declare(strict_types=1);

namespace App\Infrastructure\MachineSoftware;

use App\Domain\Nodes\RoleName;
use App\Infrastructure\AgentCommands\AgentDelivery;
use DateTimeImmutable;
use InvalidArgumentException;
use JsonException;
use stdClass;

/** A closed data contract, deliberately independent of enrollment and image building. */
final readonly class RecipeLoader
{
    public const array IncusPackages = ['incus', 'incus-base', 'incus-client'];

    /** A process sees the source and the resolved text of one release, and of two during a release change. */
    private const int KeptRecipes = 8;

    /** @return array<string, string> */
    public static function catalog(): array
    {
        $catalog = array_fill_keys([
            'dnsmasq', 'ca-certificates', 'curl', 'gnupg', 'libnss-resolve', 'openssh-client', 'sudo', 'ufw', 'wireguard',
            'acl', 'apparmor', 'attr', 'composer', 'containerd', 'docker.io', 'openssl', 'php-curl', 'php-xml', 'unzip', 'dpkg-repack',
            'openssh-server', 'rsync', 'bind9-dnsutils', 'gcc', 'libc6-dev', 'logrotate',
            'dnsmasq-base', 'btrfs-progs', 'nftables', 'fcgiwrap',
            'libasound2t64', 'libatk-bridge2.0-0t64', 'libatk1.0-0t64', 'libatspi2.0-0t64', 'libcairo2',
            'libcups2t64', 'libdbus-1-3', 'libdrm2', 'libgbm1', 'libglib2.0-0t64', 'libnspr4', 'libnss3',
            'libpango-1.0-0', 'libx11-6', 'libxcb1', 'libxcomposite1', 'libxdamage1', 'libxext6',
            'libxfixes3', 'libxkbcommon0', 'libxrandr2',
            'sqlite3', 'mysql-client', 'postgresql-client',
        ], 'ubuntu');
        foreach ([...self::IncusPackages, 'git', 'git-man', 'caddy', 'chrome-headless-shell', 'vp', 'vp-cli', 'node', 'pnpm', 'bun', 'deno', 'swamp', 'rust', 'cargo', 'rust-std', 'clippy', 'rustfmt', 'libgd3', 'php-common'] as $name) {
            $catalog[$name] = 'artifact';
        }
        // The `php<version>-*` pins are artifacts too. The recipe's `php` object lists them, so they have no copy here.

        return $catalog;
    }

    public function load(?string $path = null, ?AgentDelivery $delivery = null): MachineRecipe
    {
        return $this->read($path, fn (string $bytes): MachineRecipe => $this->resolve($bytes, $delivery ?? app(AgentDelivery::class)));
    }

    /** The recipe as written, with no agent pin: enough for checks that do not depend on this release's agent. */
    public function source(?string $path = null): MachineRecipe
    {
        return $this->read($path, $this->decode(...));
    }

    /** @param  callable(string): MachineRecipe  $build */
    private function read(?string $path, callable $build): MachineRecipe
    {
        $path ??= resource_path('machine-software/core.yaml');
        $bytes = @file_get_contents($path);
        if ($bytes === false) {
            throw new InvalidArgumentException("Recipe [{$path}]: file is missing or unreadable.");
        }
        try {
            return $build($bytes);
        } catch (InvalidArgumentException|JsonException $exception) {
            throw new InvalidArgumentException("Recipe [{$path}]: {$exception->getMessage()}", previous: $exception);
        }
    }

    /** Resolve source intent for this release; decode() alone preserves a stored build snapshot. */
    public function resolve(string $json, AgentDelivery $delivery): MachineRecipe
    {
        $this->decode($json);
        $document = $this->object(json_decode($json, false, 64, JSON_THROW_ON_ERROR), '$');
        $digests = [];
        foreach ($delivery->artifacts() as $platform => $artifact) {
            if ($platform === 'linux-x86_64') {
                $digests[$platform] = $artifact['sha256'];
            }
        }
        $this->require($digests !== [], 'agent: the delivery has no Linux x86_64 artifact.');
        $document->agent = (object) $digests;

        return $this->decode(json_encode($document, JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));
    }

    /**
     * A recipe is an immutable value that depends on its bytes alone, so one process parses and checks each
     * distinct text once. A request reads the current recipe many times; a refused text is never kept.
     */
    public function decode(string $json): MachineRecipe
    {
        /** @var array<string, MachineRecipe> $decoded */
        static $decoded = [];
        $key = hash('xxh128', $json);
        if (isset($decoded[$key])) {
            return $decoded[$key];
        }
        if (count($decoded) >= self::KeptRecipes) {
            array_shift($decoded);
        }

        return $decoded[$key] = $this->parse($json);
    }

    private function parse(string $json): MachineRecipe
    {
        $data = json_decode($json, false, 64, JSON_THROW_ON_ERROR);
        $this->rejectDuplicateKeys($json);
        $root = $this->object($data, '$', ['schema_version', 'ubuntu', 'architectures', 'tools', 'common', 'php', 'roles', 'base', 'artifact_mirror', 'git', 'agent', 'instances']);
        $rawAgent = $root->agent === null ? [] : get_object_vars($this->object($root->agent, 'agent'));
        $this->require($root->agent === null || $rawAgent !== [], 'agent: expected the resolved Linux x86_64 digest or null source intent.');
        $agent = [];
        foreach ($rawAgent as $platform => $rawDigest) {
            $digest = $this->text($rawDigest, 'agent digest');
            $this->require($platform === 'linux-x86_64'
                && preg_match('/\A[0-9a-f]{64}\z/D', $digest) === 1, 'agent: expected a Linux x86_64 SHA-256 digest.');
            $agent[$this->text($platform, 'agent platform')] = $digest;
        }
        $mirror = $this->text($root->artifact_mirror, 'artifact_mirror');
        $url = parse_url($mirror);
        $this->require(is_array($url) && ($url['scheme'] ?? '') === 'https' && isset($url['host']) && ! isset($url['user']) && ! isset($url['query']) && ! isset($url['fragment']) && ! str_ends_with($mirror, '/'), 'artifact_mirror: expected an HTTPS base URL without a final slash.');
        $git = $this->object($root->git, 'git', ['packages', 'usn_since']);
        $gitPackages = $this->strings($git->packages, 'git.packages');
        $this->require($gitPackages !== [] && in_array('git', $gitPackages, true) && in_array('git-man', $gitPackages, true), 'git.packages: expected git and its companion git-man.');
        $noticeDate = DateTimeImmutable::createFromFormat('!Y-m-d', $this->text($git->usn_since, 'git.usn_since'));
        $this->require($noticeDate !== false && $noticeDate->format('Y-m-d') === $git->usn_since, 'git.usn_since: expected a real date YYYY-MM-DD.');
        $this->require($root->schema_version === 1, 'schema_version: expected integer 1.');
        $ubuntu = $this->object($root->ubuntu, 'ubuntu', ['release', 'snapshot']);
        $this->require($ubuntu->release === '26.04', 'ubuntu.release: expected supported release 26.04.');
        $snapshot = $this->text($ubuntu->snapshot, 'ubuntu.snapshot');
        $date = DateTimeImmutable::createFromFormat('!Ymd\THis\Z', $snapshot);
        $this->require($date !== false && $date->format('Ymd\THis\Z') === $snapshot, 'ubuntu.snapshot: expected a real UTC date YYYYMMDDTHHMMSSZ.');
        $architectures = $this->strings($root->architectures, 'architectures');
        // Linux Nodes are x86_64 only, so the recipe pins amd64 software only.
        $this->require($architectures === ['amd64'], 'architectures: expected [amd64]; Linux Nodes are x86_64 only.');
        $rawTools = $this->object($root->tools, 'tools');
        $tools = [];
        $catalog = self::catalog();
        $phpSets = $this->phpSets($root->php, $catalog);
        foreach ($phpSets['versions'] as $set) {
            $catalog = [...$catalog, ...array_fill_keys($set['packages'], 'artifact')];
        }
        foreach (get_object_vars($rawTools) as $name => $raw) {
            $this->require(isset($catalog[$name]), "tools.{$name}: unknown tool.");
            $pin = $this->object($raw, "tools.{$name}");
            $source = $this->text($pin->source ?? null, "tools.{$name}.source");
            $this->require($source === $catalog[$name], "tools.{$name}.source: expected {$catalog[$name]}.");
            $this->object($pin, "tools.{$name}", match ($source) {
                'ubuntu' => ['source', 'version', 'package'],
                'internal' => ['source', 'version', 'source_commit', 'artifacts'],
                default => $name === 'vp' ? ['source', 'version', 'artifacts', 'lock_sha256'] : ['source', 'version', 'artifacts'],
            });
            $version = $this->text($pin->version, "tools.{$name}.version");
            $this->require(preg_match('/^[0-9][0-9A-Za-z.+:~_-]*$/D', $version) === 1 || ($source === 'internal' && preg_match('/^[0-9a-f]{12,40}$/D', $version) === 1), "tools.{$name}.version: expected an exact version, not a channel or constraint.");
            if ($source === 'ubuntu') {
                $this->require($pin->package === $name, "tools.{$name}.package: expected catalog package {$name}.");
                $tools[$name] = new ToolPin($source, $version, $name);

                continue;
            }
            if ($source === 'internal') {
                $commit = $this->text($pin->source_commit, "tools.{$name}.source_commit");
                $this->require(preg_match('/^[0-9a-f]{12,40}$/D', $commit) === 1, "tools.{$name}.source_commit: expected 12 to 40 lowercase hexadecimal characters.");
            }
            $rawArtifacts = $this->object($pin->artifacts, "tools.{$name}.artifacts");
            $keys = array_keys(get_object_vars($rawArtifacts));
            $this->require($keys === $architectures, "tools.{$name}.artifacts: expected exactly one amd64 pin.");
            $artifacts = [];
            foreach (get_object_vars($rawArtifacts) as $architecture => $rawArtifact) {
                $artifacts[$architecture] = $this->artifact($rawArtifact, "tools.{$name}.artifacts.{$architecture}", $name, $source, $version);
            }
            $lock = $name === 'vp' ? $this->text($pin->lock_sha256, 'tools.vp.lock_sha256') : null;
            $this->require($lock === null || preg_match('/\A[0-9a-f]{64}\z/', $lock) === 1, 'tools.vp.lock_sha256: expected a SHA-256 digest.');
            $tools[$name] = new ToolPin($source, $version, artifacts: $artifacts, lockSha256: $lock);
        }
        $this->require(array_diff(array_keys($catalog), array_keys($tools)) === [], 'tools: missing catalog tools: '.implode(', ', array_diff(array_keys($catalog), array_keys($tools))));
        $php = $this->phpBuilds($phpSets, $tools, $ubuntu->release);
        $this->require(($tools[$phpSets['rollback']] ?? null)?->source === 'ubuntu', 'php.rollback: expected an Ubuntu tool that repacks installed packages, such as dpkg-repack.');
        $common = $this->references($root->common, 'common', $tools, $php, $phpSets['rollback']);
        $this->gitBuild($tools, $common, $ubuntu->release, $gitPackages);
        $this->incusBuild($tools, $ubuntu->release);
        $roles = $this->object($root->roles, 'roles');
        $roleNames = array_keys(get_object_vars($roles));
        $required = ['gateway', 'app-dev', 'app-prod', 'operator'];
        $allowed = [...$required, 'vpn', 'router', 'ingress', 'metrics', 'database', 'websocket', 'analytics', RoleName::CiRunner->value, RoleName::Swamp->value];
        $this->require(array_diff($required, $roleNames) === [] && array_diff($roleNames, $allowed) === [], 'roles: expected the four required profiles and only known Node roles.');
        $this->require(array_diff($phpSets['pcov'], [...$roleNames, 'base']) === [], 'php.pcov: expected recipe profiles.');
        $this->require(array_diff($phpSets['opentelemetry'], ['app-dev']) === [], 'php.opentelemetry: only the app-dev profile may load OpenTelemetry.');
        $profiles = [];
        $used = $common;
        $usedPhp = [];
        foreach ([...get_object_vars($roles), 'base' => $root->base] as $role => $raw) {
            $extra = $this->references($raw, "profiles.{$role}", $tools, $php, $phpSets['rollback']);
            $this->require(! in_array('incus', $extra, true) || array_diff(self::IncusPackages, $extra) === [], "profiles.{$role}: the complete Incus package set is required.");
            $this->require(array_intersect($common, $extra) === [], "profiles.{$role}: repeats a common tool.");
            foreach ($this->strings($raw, "profiles.{$role}") as $entry) {
                if (str_starts_with($entry, 'php:')) {
                    $usedPhp[] = substr($entry, 4);
                }
            }
            $used = [...$used, ...$extra];
            $effective = array_values(array_unique([...$common, ...$extra]));
            if (! in_array($role, $phpSets['opentelemetry'], true)) {
                $effective = array_values(array_filter($effective, static fn (string $name): bool => preg_match('/^php\d+\.\d+-opentelemetry$/D', $name) !== 1));
            }
            sort($effective, SORT_STRING);
            $profiles[$role] = $effective;
        }
        foreach (array_keys($php) as $version) {
            $this->require(in_array((string) $version, $usedPhp, true), "php.versions.{$version}: no profile names php:{$version}.");
        }
        $this->require(array_diff(array_keys($tools), $used) === [], 'tools: unused tool entries.');
        $instances = $this->instanceFolders($root->instances, $tools, $architectures, $phpSets['versions']);
        // Locations of internal bytes and the Orbit agent are deliberately not software identity: a task image holds no agent.
        // Nor does it hold the shared Instance folders, so a new T3 or Claude Code rebuilds no image.
        $identityData = $root;
        unset($identityData->agent, $identityData->instances);
        foreach ($identityData->tools as $pin) {
            if ($pin->source === 'internal') {
                foreach ($pin->artifacts as $artifact) {
                    unset($artifact->filename);
                }
            }
        }
        $canonical = json_encode($this->canonical($identityData), JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR);

        return new MachineRecipe('sha256:'.hash('sha256', $canonical), $snapshot, $architectures, $tools, $profiles, $canonical, $json, $php, $phpSets['ci'],
            new PhpPolicy($phpSets['rollback'], $phpSets['pcov'], $phpSets['opentelemetry']), $mirror, $gitPackages, $agent, $instances);
    }

    /**
     * The static PHP builds of the runtime folder (docs/reference/compute-drivers.md#static-php-build). Each build links its PHP version's extensions, less the ones that
     * `without` names and the `cli_extensions`, which it builds shared for the PHP CLI only. `bin/static-php-build verify-pins` alone checks that `build` and `url` name the current definition;
     * this reads their shape. A null `sha256` is a build that main has not published yet.
     *
     * @param  array<string, array{packages: list<string>, extensions: list<string>}>  $php
     * @return array<string, StaticPhpBuild>
     */
    private function staticPhpBuilds(mixed $value, array $php): array
    {
        $raw = $this->object($value, 'instances.php', ['static_php_cli', 'frankenphp', 'without', 'cli_extensions', 'versions']);
        $this->require(preg_match('/\A[0-9a-f]{40}\z/', $this->text($raw->static_php_cli, 'instances.php.static_php_cli')) === 1, 'instances.php.static_php_cli: expected a full static-php-cli commit SHA.');
        $frankenphp = $this->text($raw->frankenphp, 'instances.php.frankenphp');
        $this->require(preg_match('/\A[0-9]+\.[0-9]+\.[0-9]+\z/', $frankenphp) === 1, 'instances.php.frankenphp: expected an exact FrankenPHP release, such as 1.13.5.');
        $without = $this->strings($raw->without, 'instances.php.without');
        $cliExtensions = $this->strings($raw->cli_extensions, 'instances.php.cli_extensions');
        $this->require(array_intersect($cliExtensions, $without) === [], 'instances.php.cli_extensions: ['.implode(', ', array_intersect($cliExtensions, $without)).'] are also in instances.php.without.');
        $builds = [];
        foreach (get_object_vars($this->object($raw->versions, 'instances.php.versions')) as $version => $rawBuild) {
            $field = "instances.php.versions.{$version}";
            $this->require(isset($php[$version]), "{$field}: expected a PHP version of the recipe.");
            $pin = $this->object($rawBuild, $field, ['php_version', 'build', 'url', 'sha256']);
            $phpVersion = $this->text($pin->php_version, "{$field}.php_version");
            $this->require(preg_match('/\A'.preg_quote((string) $version, '/').'\.[0-9]+\z/', $phpVersion) === 1, "{$field}.php_version: expected a PHP {$version} release, such as {$version}.12.");
            $build = $this->text($pin->build, "{$field}.build");
            $this->require(preg_match('/\A[0-9a-f]{64}\z/', $build) === 1, "{$field}.build: expected the build id that bin/static-php-build definition prints.");
            $url = $this->text($pin->url, "{$field}.url");
            $this->require(str_starts_with($url, 'https://'), "{$field}.url: expected an HTTPS release URL.");
            $this->require($pin->sha256 === null || (is_string($pin->sha256) && preg_match('/\A[0-9a-f]{64}\z/', $pin->sha256) === 1), "{$field}.sha256: expected the published SHA-256, or null before publication.");
            $extensions = $php[$version]['extensions'];
            $this->require(array_diff($without, $extensions) === [], 'instances.php.without: ['.implode(', ', array_diff($without, $extensions))."] are not PHP {$version} extensions.");
            $this->require(array_diff($cliExtensions, $extensions) === [], 'instances.php.cli_extensions: ['.implode(', ', array_diff($cliExtensions, $extensions))."] are not PHP {$version} extensions.");
            $builds[(string) $version] = new StaticPhpBuild((string) $version, $phpVersion, $frankenphp, array_values(array_diff($extensions, $without, $cliExtensions)), $cliExtensions,
                $build, $url, $pin->sha256 === null ? null : new ArtifactPin($url, 'sha256', $pin->sha256, $phpVersion));
        }
        $this->require($builds !== [], 'instances.php.versions: expected at least one PHP version.');

        return $builds;
    }

    /**
     * Structure of the `php` object, before the pins exist. See ADR 0216.
     *
     * @param  array<string, string>  $catalog
     * @return array{ci: string, shared: list<string>, rollback: string, pcov: list<string>, opentelemetry: list<string>, versions: array<string, array{packages: list<string>, extensions: list<string>}>}
     */
    private function phpSets(mixed $value, array $catalog): array
    {
        $raw = $this->object($value, 'php', ['ci', 'shared', 'rollback', 'pcov', 'opentelemetry', 'versions']);
        $rollback = $this->text($raw->rollback, 'php.rollback');
        $this->require(($catalog[$rollback] ?? null) === 'ubuntu', 'php.rollback: expected an Ubuntu tool that repacks installed packages, such as dpkg-repack.');
        $pcov = $this->strings($raw->pcov, 'php.pcov');
        $opentelemetry = $this->strings($raw->opentelemetry, 'php.opentelemetry');
        $shared = $this->strings($raw->shared, 'php.shared');
        $this->require($shared !== [], 'php.shared: expected the shared PHP pins.');
        foreach ($shared as $name) {
            $this->require(($catalog[$name] ?? null) === 'artifact' && preg_match('/^php\d+\.\d+-/', $name) !== 1, "php.shared: [{$name}] is not a shared artifact pin.");
        }
        $versions = [];
        foreach (get_object_vars($this->object($raw->versions, 'php.versions')) as $version => $rawSet) {
            $field = "php.versions.{$version}";
            $this->require(preg_match('/^[0-9]+\.[0-9]+$/D', (string) $version) === 1, "{$field}: expected a PHP version such as 8.5.");
            $set = $this->object($rawSet, $field, ['packages', 'extensions']);
            $packages = $this->strings($set->packages, "{$field}.packages");
            foreach ($packages as $name) {
                $this->require(preg_match('/^php'.preg_quote((string) $version, '/').'-[a-z0-9]+$/D', $name) === 1, "{$field}.packages: [{$name}] is not a php{$version}- package.");
            }
            foreach (['cli', 'common', 'fpm'] as $required) {
                $this->require(in_array("php{$version}-{$required}", $packages, true), "{$field}.packages: missing php{$version}-{$required}.");
            }
            $extensions = $this->strings($set->extensions, "{$field}.extensions");
            $sorted = $extensions;
            sort($sorted, SORT_STRING);
            $this->require($sorted === $extensions, "{$field}.extensions: expected a sorted list.");
            foreach ($extensions as $extension) {
                $this->require(preg_match('/^[a-z0-9_]+(?: [a-z0-9_]+)?$/D', $extension) === 1, "{$field}.extensions: [{$extension}] is not a lower-case module name.");
            }
            $this->require(in_array('core', $extensions, true) && in_array('pcov', $extensions, true), "{$field}.extensions: expected core and pcov.");
            $this->require(in_array('opentelemetry', $extensions, true) === in_array("php{$version}-opentelemetry", $packages, true), "{$field}: OpenTelemetry package and extension must match.");
            $versions[(string) $version] = ['packages' => $packages, 'extensions' => $extensions];
        }
        $this->require($versions !== [], 'php.versions: expected at least one PHP version.');
        $ci = $this->text($raw->ci, 'php.ci');
        $this->require(isset($versions[$ci]), "php.ci: [{$ci}] is not a declared PHP version.");

        return ['ci' => $ci, 'shared' => $shared, 'rollback' => $rollback, 'pcov' => $pcov, 'opentelemetry' => $opentelemetry, 'versions' => $versions];
    }

    /**
     * One exact build per version: the PHP core pins share the `php<version>-common` version, and every pin is built
     * for the recipe's Ubuntu release.
     *
     * @param  array{ci: string, shared: list<string>, rollback: string, pcov: list<string>, opentelemetry: list<string>, versions: array<string, array{packages: list<string>, extensions: list<string>}>}  $sets
     * @param  array<string, ToolPin>  $tools
     * @return array<string, PhpBuild>
     */
    private function phpBuilds(array $sets, array $tools, string $release): array
    {
        $builds = [];
        foreach ($sets['versions'] as $version => $set) {
            $field = "php.versions.{$version}";
            $core = $tools["php{$version}-common"]->version;
            $upstream = explode('-', preg_replace('/^[0-9]+:/', '', $core) ?? $core, 2)[0];
            $this->require(preg_match('/^'.preg_quote($version, '/').'\.[0-9]+$/D', $upstream) === 1, "{$field}: php{$version}-common [{$core}] is not a PHP {$version} build.");
            foreach ($set['packages'] as $name) {
                $pinned = $tools[$name]->version;
                $this->require(! str_starts_with($pinned, $version.'.') || $pinned === $core, "{$field}: [{$name}] is version [{$pinned}], but the PHP {$version} core pins are [{$core}]. Change every pin of one PHP version together.");
            }
            $packages = [...$set['packages'], ...$sets['shared']];
            sort($packages, SORT_STRING);
            foreach ($packages as $name) {
                $pinned = $tools[$name]->version;
                $this->require(str_contains($pinned, '+ubuntu'.$release) || str_contains($pinned, '+debsuryorg'.$release.'.'), "{$field}: [{$name}] version [{$pinned}] is not built for Ubuntu {$release}.");
            }
            $builds[$version] = new PhpBuild($version, $upstream, $packages, $set['extensions']);
        }

        return $builds;
    }

    /**
     * The two shared Instance folders. A part pins its own artifact, or names a recipe tool so that Node and its container share
     * one pin. `bin` maps each program the part gives the folder to a relative path inside the unpacked artifact; no program name
     * repeats in a folder. A part that pins its own artifact may leave `bin` out: it gives the folder files that a container reads
     * by path, and no program.
     *
     * @param  array<string, ToolPin>  $tools
     * @param  list<string>  $architectures
     * @param  array<string, array{packages: list<string>, extensions: list<string>}>  $php
     */
    private function instanceFolders(mixed $value, array $tools, array $architectures, array $php): InstanceFolders
    {
        $raw = $this->object($value, 'instances', ['runtime', 'agent', 'php']);
        $folders = [];
        $vitePlus = null;
        foreach (['runtime', 'agent'] as $folder) {
            $parts = [];
            $programs = [];
            foreach (get_object_vars($this->object($raw->{$folder}, "instances.{$folder}")) as $name => $rawPart) {
                $field = "instances.{$folder}.{$name}";
                $this->require(preg_match('/^[a-z][a-z0-9-]*$/D', (string) $name) === 1, "{$field}: expected a lower-case part name.");
                $part = $this->object($rawPart, $field);
                $programless = ! isset($part->tool) && ! property_exists($part, 'bin');
                $rawBin = $programless ? [] : get_object_vars($this->object($part->bin ?? null, "{$field}.bin"));
                $this->require($programless || $rawBin !== [], "{$field}.bin: expected at least one program.");
                $bin = [];
                foreach ($rawBin as $program => $rawPath) {
                    $program = (string) $program;
                    $path = $this->text($rawPath, "{$field}.bin.{$program}");
                    $this->require(preg_match('/^[a-z][a-z0-9-]*$/D', (string) $program) === 1 && ! isset($programs[$program]), "{$field}.bin: [{$program}] is not a new lower-case program name.");
                    $this->require(preg_match('~^[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*$~D', $path) === 1 && ! in_array('..', explode('/', $path), true), "{$field}.bin.{$program}: expected a relative path inside the artifact.");
                    $programs[$program] = true;
                    $bin[$program] = $path;
                }
                if (isset($part->tool)) {
                    $this->object($part, $field, ['tool', 'bin']);
                    $tool = $tools[$this->text($part->tool, "{$field}.tool")] ?? null;
                    $this->require($tool instanceof ToolPin && $tool->source === 'artifact', "{$field}.tool: expected an artifact tool of the recipe.");
                    if (! $tool instanceof ToolPin) {
                        continue;
                    }
                    $parts[$name] = new FolderPin($tool->version, $tool->artifacts[$architectures[0]], $bin);
                    if ($part->tool === 'vp-cli') {
                        $this->require($folder === 'runtime' && array_keys($bin) === ['vp'] && $vitePlus === null, "{$field}: expected the runtime folder's one Vite+ part, with the one program vp.");
                        $vitePlus = new VitePlusHome((string) $name, $bin['vp'], $tools['vp'], $tools['node']->version);
                    }

                    continue;
                }
                $this->object($part, $field, [...($programless ? ['version', 'artifacts'] : ['version', 'artifacts', 'bin']),
                    ...(property_exists($part, 'trust_module') ? ['trust_module'] : []), ...(property_exists($part, 'dev_only') ? ['dev_only'] : []),
                    ...(property_exists($part, 'node_only') ? ['node_only'] : []), ...(property_exists($part, 'install') ? ['install'] : []),
                    ...(property_exists($part, 'mirrors') ? ['mirrors'] : []), ...(property_exists($part, 'max_seconds') ? ['max_seconds'] : []),
                ]);
                // A CLI that only agent Nodes install, through its Tool: the container agent folder leaves it out.
                $this->require(! property_exists($part, 'node_only') || ($part->node_only === true && $folder === 'agent'), "{$field}.node_only: expected true in the agent folder, or no field.");
                // A development tool, such as a language server, that the production runtime folder leaves out.
                $this->require(! property_exists($part, 'dev_only') || $part->dev_only === true, "{$field}.dev_only: expected true, or no field.");
                $version = $this->text($part->version, "{$field}.version");
                $this->require(preg_match('/^[0-9][0-9A-Za-z.+:~_-]*$/D', $version) === 1, "{$field}.version: expected an exact version, not a channel or constraint.");
                $artifacts = $this->object($part->artifacts, "{$field}.artifacts");
                $this->require(array_keys(get_object_vars($artifacts)) === $architectures, "{$field}.artifacts: expected exactly one amd64 pin.");
                $artifact = $this->artifact($artifacts->{$architectures[0]}, "{$field}.artifacts.{$architectures[0]}", $name, 'artifact', $version);
                $trustModule = property_exists($part, 'trust_module') ? $this->trustModule($part->trust_module, $folder, $artifact, $field) : null;
                $install = property_exists($part, 'install') ? $this->install($part->install, $artifact, $field) : null;
                $mirrors = property_exists($part, 'mirrors') ? $this->mirrors($part->mirrors, $artifact, $field) : [];
                $maxSeconds = property_exists($part, 'max_seconds') ? $this->maxSeconds($part->max_seconds, $field) : null;
                $parts[$name] = new FolderPin($version, $artifact, $bin, $trustModule, property_exists($part, 'dev_only'), property_exists($part, 'node_only'), $install,
                    $mirrors, $maxSeconds);
            }
            $this->require($parts !== [], "instances.{$folder}: expected at least one part.");
            // Chromium in every container loads the runtime folder's one trust module (docs/reference/development-containers.md#trust).
            $trusted = array_filter($parts, static fn (FolderPin $part): bool => $part->trustModule !== null);
            $this->require($folder !== 'runtime' || count($trusted) === 1, 'instances.runtime: expected exactly one part with a trust_module.');
            // Every container's environment names the Vite+ home, so the runtime folder always has one.
            $this->require($folder !== 'runtime' || $vitePlus instanceof VitePlusHome, 'instances.runtime: expected a Vite+ part, the recipe tool vp-cli.');
            $folders[$folder] = $parts;
        }

        // Production containers have no agent folder, so the runtime folder carries the same headless Chrome for their apps
        // (docs/reference/production-containers.md#host-paths). Both copies are one pin and one cached download on a Node.
        $this->require(isset($folders['runtime']['chrome-headless-shell']) && $folders['runtime']['chrome-headless-shell'] == ($folders['agent']['chrome-headless-shell'] ?? null),
            'instances.runtime.chrome-headless-shell: expected the agent folder\'s headless Chrome pin.');

        return new InstanceFolders($folders['runtime'], $folders['agent'], $this->staticPhpBuilds($raw->php, $php), $vitePlus);
    }

    /**
     * The PKCS#11 trust module of a Debian package part of the runtime folder: its path inside the package, and the container package
     * it needs at exactly the part's version, as a package of one source pins its own library (docs/reference/development-containers.md#trust).
     *
     * @return array{path: string, library: string}
     */
    private function trustModule(mixed $value, string $folder, ArtifactPin $artifact, string $field): array
    {
        $module = $this->object($value, "{$field}.trust_module", ['path', 'library']);
        $path = $this->text($module->path, "{$field}.trust_module.path");
        $library = $this->text($module->library, "{$field}.trust_module.library");
        $this->require($folder === 'runtime' && str_ends_with((string) parse_url($artifact->location, PHP_URL_PATH), '.deb'), "{$field}.trust_module: expected a Debian package part of the runtime folder.");
        $this->require(preg_match('~^[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*\.so$~D', $path) === 1 && ! in_array('..', explode('/', $path), true), "{$field}.trust_module.path: expected a relative path to a module inside the package.");
        $this->require(preg_match('/^[a-z0-9][a-z0-9.+-]+$/D', $library) === 1, "{$field}.trust_module.library: expected a Debian package name.");

        return ['path' => $path, 'library' => $library];
    }

    /**
     * The installer of a part that ships one, such as a Rust release's `install.sh` (docs/reference/development-containers.md#parts-that-ship-an-installer):
     * `argv`, an argument vector that the host runs in the unpacked tarball or ZIP with a program from its own PATH, such as `sh`, first,
     * and `remove`, the installer's own records that the host deletes afterwards, because they hold the staging path and would make
     * every build of the same pin differ.
     *
     * Only the scratch folder that the installer runs in and the part's folder are for it to write. So `{part}`, the part's folder, is
     * the only absolute location an argument names, and the vector must use it; every other path in an argument, a `--name=` value
     * included, is relative to the scratch folder. An argument is a flag, a plain word or such a path, never one with a space, quote,
     * `..`, an absolute path, or a path attached to a short option.
     *
     * @return array{argv: list<string>, remove: list<string>}
     */
    private function install(mixed $value, ArtifactPin $artifact, string $field): array
    {
        $install = $this->object($value, "{$field}.install", ['argv', 'remove']);
        $argv = $this->strings($install->argv, "{$field}.install.argv");
        $this->require($argv !== [] && preg_match('/^[a-z][a-z0-9-]*$/D', $argv[0]) === 1, "{$field}.install.argv: expected a program name first, such as sh.");
        $this->require(preg_match('/\.(?:tar\.gz|tgz|tar\.xz|zip)$/', (string) parse_url($artifact->location, PHP_URL_PATH)) === 1, "{$field}.install: expected a tarball or ZIP part.");
        $segment = '[A-Za-z0-9._,+:-]+';
        $word = '[A-Za-z0-9._][A-Za-z0-9._,+:-]*';
        $flag = '--?[A-Za-z0-9][A-Za-z0-9-]*';
        $placeholder = false;
        foreach ($argv as $position => $argument) {
            $this->require($position === 0 || (preg_match("~^(?:{$flag}|(?:{$flag}=)?(?:\\{part\\}|{$word})(?:/{$segment})*)\$~D", $argument) === 1
                && preg_match('~(?:^|[/=,:])\.\.(?:/|$)|[=,:]/~', $argument) !== 1), "{$field}.install.argv: [{$argument}] is not a flag, a word or a path below the scratch folder or {part}.");
            $placeholder = $placeholder || str_contains($argument, '{part}');
        }
        $this->require($placeholder, "{$field}.install.argv: expected {part}, the folder that the installer fills.");
        $remove = $this->strings($install->remove, "{$field}.install.remove");
        foreach ($remove as $path) {
            $this->require(preg_match('~^(?:[A-Za-z0-9._-]+/)*[A-Za-z0-9._*-]*[A-Za-z0-9._-][A-Za-z0-9._*-]*$~D', $path) === 1 && ! in_array('..', explode('/', $path), true),
                "{$field}.install.remove: [{$path}] is not a path inside the part that holds a name, with a * only in its last segment.");
        }

        return ['argv' => $argv, 'remove' => $remove];
    }

    /**
     * The mirrors of a part: HTTPS URLs for the same bytes, which the host tries before the pin's own URL and which fall back to it on a
     * transport failure only. The pin's digest decides for every URL, so a mirror is trusted with nothing.
     *
     * @return list<string>
     */
    private function mirrors(mixed $value, ArtifactPin $artifact, string $field): array
    {
        $mirrors = $this->strings($value, "{$field}.mirrors");
        $this->require($mirrors !== [], "{$field}.mirrors: expected at least one URL, or no field.");
        foreach ($mirrors as $mirror) {
            $url = parse_url($mirror);
            $this->require(is_array($url) && ($url['scheme'] ?? '') === 'https' && isset($url['host']) && ! isset($url['user']) && ! isset($url['pass']) && ! isset($url['fragment'])
                && $mirror !== $artifact->location, "{$field}.mirrors: [{$mirror}] is not an HTTPS URL other than the pin's own.");
        }

        return $mirrors;
    }

    /**
     * The whole fetch budget of a part, in seconds: every attempt, every URL and the delays between attempts. The fetch task gives each of its
     * four runs a quarter of it and adds three delays of five seconds, so a part at the ceiling takes at most 1,615 seconds, which the roles
     * phase of an Instance host holds (NodeDesiredConvergeInput::InstanceHostRolesSeconds, 1,800). All parts together also stay within the
     * time left in the phase, less what the unpacking and installers keep (swamp/ansible/tasks/instance-folder.yml). The floor is the
     * 30 seconds that a run must have to try a URL, four times over.
     */
    public const int MinFetchSeconds = 120;

    public const int MaxFetchSeconds = 1600;

    private function maxSeconds(mixed $value, string $field): int
    {
        if (! is_int($value) || $value < self::MinFetchSeconds || $value > self::MaxFetchSeconds) {
            throw new InvalidArgumentException("{$field}.max_seconds: expected whole seconds from ".self::MinFetchSeconds.' to '.self::MaxFetchSeconds.'.');
        }

        return $value;
    }

    /** @param array<string, ToolPin> $tools */
    private function incusBuild(array $tools, string $release): void
    {
        $version = $tools['incus']->version;
        $this->require(preg_match('/^7\.0\.[0-9]+$/D', $version) === 1, 'incus: expected a Zabbly 7.0 LTS build for this Ubuntu release.');
        foreach (self::IncusPackages as $name) {
            $this->require($tools[$name]->version === $version, 'incus: all packages must pin the same build.');
            foreach ($tools[$name]->artifacts as $architecture => $artifact) {
                $build = $artifact->version ?? '';
                $this->require(preg_match('/^1:'.preg_quote($version, '/').'-ubuntu'.preg_quote($release, '/').'-[0-9]+$/D', $build) === 1, "tools.{$name}: expected an exact architecture package version.");
                $this->require($build === $tools['incus']->artifacts[$architecture]->version, 'incus: architecture packages must pin the same build.');
                $expected = 'https://pkgs.zabbly.com/incus/lts-7.0/pool/main/i/incus/'.$name.'_'.substr($build, 2).'_'.$architecture.'.deb';
                $this->require($artifact->algorithm === 'sha256' && $artifact->location === $expected, "tools.{$name}: expected a SHA-256-pinned Zabbly LTS Debian artifact.");
            }
        }
    }

    /**
     * @param  array<string, ToolPin>  $tools
     * @param  list<string>  $packages
     * @param  list<string>  $common
     */
    private function gitBuild(array $tools, array $common, string $release, array $packages): void
    {
        foreach ($packages as $name) {
            $this->require(isset($tools[$name]) && $tools[$name]->source === 'artifact', "git.packages: missing artifact tool [{$name}].");
        }
        $version = $tools['git']->version;
        $this->require(str_contains($version, '~ubuntu'.$release.'.'), "git: expected a git-core build for Ubuntu {$release}.");
        $filenameVersion = preg_replace('/^[0-9]+:/', '', $version) ?? $version;
        foreach ($packages as $name) {
            $this->require($tools[$name]->version === $version, 'git: all Git packages must pin the same build.');
            $this->require(in_array($name, $common, true), "common: missing {$name}.");
            foreach ($tools[$name]->artifacts as $architecture => $artifact) {
                $debArchitecture = $name === 'git-man' ? 'all' : $architecture;
                $expected = 'https://ppa.launchpadcontent.net/git-core/ppa/ubuntu/pool/main/g/git/'.$name.'_'.$filenameVersion.'_'.$debArchitecture.'.deb';
                $this->require($artifact->algorithm === 'sha256' && $artifact->location === $expected, "tools.{$name}: expected a SHA-256-pinned git-core PPA Debian artifact.");
            }
        }
    }

    private function require(bool $condition, string $message): void
    {
        if (! $condition) {
            throw new InvalidArgumentException($message);
        }
    }

    /** One architecture's pin of an artifact or internal tool: its location, digest and the exact version in an immutable URL. */
    private function artifact(mixed $raw, string $field, string $name, string $source, string $version): ArtifactPin
    {
        $artifact = $this->object($raw, $field);
        $algorithm = isset($artifact->sha256) ? 'sha256' : 'sha512';
        $locationKey = $source === 'internal' ? 'filename' : 'url';
        $this->object($artifact, $field, [$locationKey, $algorithm, ...(isset($artifact->version) ? ['version'] : [])]);
        $artifactVersion = isset($artifact->version) ? $this->text($artifact->version, "{$field}.version") : null;
        $this->require($artifactVersion === null || preg_match('/^[0-9][0-9A-Za-z.+:~_-]*$/D', $artifactVersion) === 1, "{$field}.version: expected an exact version.");
        $this->require($source !== 'internal' || $algorithm === 'sha256', "{$field}: internal pins require sha256.");
        $digest = $this->text($artifact->{$algorithm}, "{$field}.{$algorithm}");
        $length = $algorithm === 'sha256' ? 64 : 128;
        $this->require(preg_match('/^[a-f0-9]{'.$length.'}$/D', $digest) === 1, "{$field}.{$algorithm}: expected {$length} lowercase hexadecimal characters.");
        $location = $this->text($artifact->{$locationKey}, "{$field}.{$locationKey}");
        if ($name === 'chrome-headless-shell') {
            $this->require(preg_match('/\A[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+\z/D', $version) === 1
                && $algorithm === 'sha256' && $artifactVersion === null
                && $location === "https://storage.googleapis.com/chrome-for-testing-public/{$version}/linux64/chrome-headless-shell-linux64.zip",
                "{$field}: expected the exact official Chrome headless-shell version, URL and SHA-256 pin.");
        }
        if ($source === 'internal') {
            $this->require(preg_match('/^[A-Za-z0-9][A-Za-z0-9._-]*$/D', $location) === 1, "{$field}.filename: expected a simple filename, not a path.");
        } else {
            $url = parse_url($location);
            $this->require(is_array($url) && ($url['scheme'] ?? '') === 'https' && isset($url['host']) && ! isset($url['user']) && ! isset($url['pass']) && ! isset($url['fragment']), "{$field}.url: expected an HTTPS release URL.");
            $this->require(preg_match('~(?:latest|stable|/lts(?:/|$)|/install(?:[./]|$))~i', $location) !== 1 && preg_match('~(?:^|[/_-])v?'.preg_quote(str_ends_with($location, '.deb') ? (preg_replace('/^[0-9]+:/', '', $artifactVersion ?? $version) ?? $version) : ($artifactVersion ?? $version), '~').'(?=$|[/_]|-(?:linux|x86_64)(?:[-./]|$)|\\.tar\\.|\\.tgz$|\\.zip$|\\.deb$)~D', rawurldecode($location)) === 1, "{$field}.url: expected the exact version in an immutable release URL, not an installer/channel.");
        }

        return new ArtifactPin($location, $algorithm, $digest, $artifactVersion);
    }

    /** @param ?list<string> $keys */
    private function object(mixed $value, string $field, ?array $keys = null): stdClass
    {
        $this->require($value instanceof stdClass, "{$field}: expected an object.");
        if (! $value instanceof stdClass) {
            throw new InvalidArgumentException("{$field}: expected an object.");
        }
        if ($keys !== null) {
            $actual = array_keys(get_object_vars($value));
            $this->require(array_diff($keys, $actual) === [] && array_diff($actual, $keys) === [], "{$field}: expected exactly fields ".implode(', ', $keys).'; got '.implode(', ', $actual).'.');
        }

        return $value;
    }

    private function text(mixed $value, string $field): string
    {
        if (! is_string($value) || $value === '') {
            throw new InvalidArgumentException("{$field}: expected a non-empty string.");
        }

        return $value;
    }

    /** @return list<string> */
    private function strings(mixed $value, string $field): array
    {
        if (! is_array($value) || ! array_is_list($value)) {
            throw new InvalidArgumentException("{$field}: expected a list.");
        }
        $result = [];
        foreach ($value as $item) {
            $result[] = $this->text($item, $field);
        }
        $this->require(count(array_unique($result)) === count($result), "{$field}: duplicate list entry.");

        return $result;
    }

    /**
     * A `php:<version>` entry expands to that version's PHP set. A PHP pin is never named on its own.
     *
     * @param  array<string, ToolPin>  $tools
     * @param  array<string, PhpBuild>  $php
     * @return list<string>
     */
    private function references(mixed $value, string $field, array $tools, array $php, string $rollback): array
    {
        $phpPins = [];
        foreach ($php as $build) {
            $phpPins = [...$phpPins, ...$build->packages];
        }
        $names = [];
        foreach ($this->strings($value, $field) as $name) {
            if (str_starts_with($name, 'php:')) {
                $build = $php[substr($name, 4)] ?? null;
                $this->require($build instanceof PhpBuild, "{$field}: unknown PHP set [{$name}].");
                if ($build instanceof PhpBuild) {
                    // Every machine with a PHP set can repack its installed build for a rollback.
                    $names = [...$names, ...$build->packages, $rollback];
                }

                continue;
            }
            $this->require(isset($tools[$name]), "{$field}: unknown or missing tool [{$name}].");
            $this->require(! in_array($name, $phpPins, true) && preg_match('/^php\d+\.\d+-/', $name) !== 1, "{$field}: names the PHP pin [{$name}]; name its set, php:<version>, instead.");
            $names[] = $name;
        }

        return array_values(array_unique($names));
    }

    private function canonical(mixed $value): mixed
    {
        if ($value instanceof stdClass) {
            $properties = get_object_vars($value);
            ksort($properties, SORT_STRING);
            $result = new stdClass;
            foreach ($properties as $key => $property) {
                $result->{$key} = $this->canonical($property);
            }

            return $result;
        }
        if (is_array($value)) {
            return array_map($this->canonical(...), $value);
        }
        $this->require(! is_float($value), 'Floating-point numbers are not allowed.');

        return $value;
    }

    /** json_decode accepts duplicate keys, so scan the already syntax-checked tokens before using its result. */
    private function rejectDuplicateKeys(string $json): void
    {
        preg_match_all('/"(?:[^"\\\\]|\\\\.)*"|[{}\\[\\]:,]/s', $json, $matches);
        $stack = [];
        $tokens = $matches[0];
        foreach ($tokens as $index => $token) {
            if ($token === '{' || $token === '[') {
                $stack[] = [];
            } elseif ($token === '}' || $token === ']') {
                array_pop($stack);
            } elseif (str_starts_with($token, '"') && ($tokens[$index + 1] ?? '') === ':') {
                $key = $this->text(json_decode($token, true, flags: JSON_THROW_ON_ERROR), 'object key');
                $last = count($stack) - 1;
                $this->require(! isset($stack[$last][$key]), "Duplicate object key [{$key}].");
                $stack[$last][$key] = true;
            }
        }
    }
}

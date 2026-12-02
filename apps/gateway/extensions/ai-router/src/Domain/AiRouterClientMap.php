<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Actions\Nodes\RecordAgentClientsAction;
use App\Domain\Instances\InstanceContainer;
use App\Domain\RoutedClients\CodexLaunchArgs;
use App\Domain\RoutedClients\RoutedAgentClients;
use App\Domain\RoutedClients\RoutedClientProfile;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Infrastructure\Tools\ReleaseToolManager;
use App\Models\Node;
use RuntimeException;

/**
 * The one mapping from a router provider to the Conn client that uses it (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r1-one-mapping-in-the-ai-router-extension):
 * its Conn driver, the CLI pin of the machine-software recipe, its auth method, where its base URL goes and in what shape, and how
 * it gets its key. A router provider with no entry has no Conn client and is skipped. Every key in an instance is the placeholder
 * InstanceContainer::ModelKeyValue, which the writer replaces with the real key.
 */
final readonly class AiRouterClientMap implements RoutedAgentClients
{
    /**
     * The router providers that have a Conn client: driver, the agent-folder pin of the machine-software recipe, binary, and the
     * ORB-6246 Tool that installs it on an agent Node. Every CLI is a `release` Tool of its agent-folder pin, the artifact the containers
     * run, linked at /opt/orbit-clients/bin, which root owns and every account runs, the Conn service's too
     * (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r4-cli-installs).
     *
     * @var array<string, array{driver: string, tool: string, bin: string, manager: string, package: string}>
     */
    public const array Clients = [
        'claude' => ['driver' => 'claudeAgent', 'tool' => 'claude-code', 'bin' => 'claude', 'manager' => 'release', 'package' => 'claude-code'],
        'codex' => ['driver' => 'codex', 'tool' => 'codex', 'bin' => 'codex', 'manager' => 'release', 'package' => 'codex'],
        'antigravity' => ['driver' => 'antigravity', 'tool' => 'antigravity', 'bin' => 'agy', 'manager' => 'release', 'package' => 'antigravity'],
        'grok' => ['driver' => 'grok', 'tool' => 'grok', 'bin' => 'grok', 'manager' => 'release', 'package' => 'grok'],
    ];

    /**
     * Grok's linux-x64 package ships its binary only brotli-compressed, `bin/grok.br`, which the npm package's postinstall unpacks: a
     * release Tool unpacks a tarball and decompresses nothing, so a selected grok is skipped with this reason until a release ships
     * the binary itself.
     */
    public const string GrokCompressed = 'grok_binary_compressed';

    /** The Node setting that holds the `clients` input of the `agent` role: a JSON list of self::Clients keys. */
    public const string ClientsSetting = RecordAgentClientsAction::Setting;

    public function __construct(private AiRouterState $state, private AiRouterSnapshotStore $snapshots, private AiRouterSecrets $secrets, private CurrentRecipe $recipes,
        private SettingRepository $settings,
        private ReleaseToolManager $releases) {}

    public function containerInstances(bool $copy, bool $conn, string $key): array
    {
        return [...($copy ? [...self::claudeEffortInstances(), ...self::codexEffortInstances()] : []),
            ...($conn ? [InstanceContainer::AntigravityInstance => self::antigravity($key, [])] : [])];
    }

    /** The Codex model provider's name in Codex's settings. */
    public const string CodexProvider = 'orbit';

    /** The variable that carries the key to Codex. */
    public const string CodexKeyVariable = 'ORBIT_MODEL_KEY';

    public function codexProvider(string $origin, string $envKey): array
    {
        return ['name' => 'Orbit', 'base_url' => $origin.'/v1', 'env_key' => $envKey, 'wire_api' => 'responses', 'supports_websockets' => false];
    }

    public function claudeEnvironment(string $origin, string $key): array
    {
        return ['ANTHROPIC_BASE_URL' => $origin, 'ANTHROPIC_AUTH_TOKEN' => $key];
    }

    public function containerGeminiEnvironment(string $origin): string
    {
        return "GOOGLE_GEMINI_BASE_URL={$origin}\n";
    }

    public function profile(Node $node): RoutedClientProfile
    {
        $origin = $this->origin();
        // No snapshot is no evidence that a provider left the router: a converge on it would disable every owned instance.
        // A snapshot the collector never wrote, such as `{}`, has no collection time: it is as missing, not an empty router.
        $snapshot = $this->snapshots->authoritative();
        if ($snapshot === null) {
            throw new ResourceOperationException('ai_router.snapshot_missing', 'The AI router has no collected snapshot yet, so no routed provider is known.', 409);
        }
        $routed = array_values(array_unique(array_map(static fn (AiRouterProviderPool $pool): string => $pool->provider, $snapshot->providers)));
        sort($routed);
        // The CLIs the role selects, or by default every routed one that has a mapping entry. A selected CLI the router does not serve
        // now is skipped with `not_routed`.
        $wanted = $this->selected($node) ?? array_values(array_filter($routed, static fn (string $provider): bool => isset(self::Clients[$provider])));
        $unavailable = [];
        foreach ($wanted as $provider) {
            if (! in_array($provider, $routed, true)) {
                $unavailable[$provider] = 'not_routed';
            } elseif ($provider === 'grok') {
                $unavailable[$provider] = self::GrokCompressed;
            } elseif (isset(self::Clients[$provider]) && ! isset($this->recipes->currentRecipe()->instances?->agent[self::Clients[$provider]['tool']])) {
                // A CLI the machine-software recipe does not pin has no version to install.
                $unavailable[$provider] = 'cli_not_pinned';
            }
        }
        $served = array_values(array_intersect($wanted, $routed));
        $providers = array_values(array_diff($served, array_keys($unavailable)));
        $key = InstanceContainer::ModelKeyValue;
        $instances = [];
        $clis = [];
        foreach ($providers as $provider) {
            $client = self::Clients[$provider];
            $path = $this->path($node, $client);
            // A CLI no Tool manager installs on this platform skips its provider alone.
            if ($path === null) {
                $unavailable[$provider] = 'cli_unavailable_on_platform';

                continue;
            }
            $clis[] = ['tool' => $client['tool'], 'bin' => $client['bin'], 'path' => $path, 'manager' => $client['manager'], 'package' => $client['package'],
                'version' => $this->recipes->currentRecipe()->instances?->agent[$client['tool']]->version];
            $instances[$client['driver']] = $this->nodeInstance($provider, $origin, $key, ['binaryPath' => $path]);
        }
        $providers = array_values(array_diff($providers, array_keys($unavailable)));
        // An owned instance whose CLI the role no longer selects, or whose provider leaves the router, is disabled whole, its key
        // included: Conn's view shows no secret to send back. Its CLI path is not needed for that: without one, the plan keeps the path
        // the instance holds. A selected, routed CLI this Node cannot run now, such as one whose scope is gone, is no removal.
        $retired = [];
        foreach (array_diff(array_keys(self::Clients), $served) as $provider) {
            $client = self::Clients[$provider];
            $path = $this->path($node, $client);
            $retired[$client['driver']] = [...$this->nodeInstance($provider, $origin, $key, $path === null ? [] : ['binaryPath' => $path]), 'enabled' => false];
        }

        return new RoutedClientProfile($origin, self::KeyReference, $providers, $clis, $instances,
            array_values(array_diff($routed, array_keys(self::Clients))), $retired, $unavailable);
    }

    /** The reference of the key the instances carry: the router's direct-client key (AiRouterSettings::ClientKey). */
    public const string KeyReference = AiRouterSettings::ClientKey;

    public function selected(Node $node): ?array
    {
        $value = json_decode($this->settings->get(new SettingScope(SettingScopeType::Node, $node->id), self::ClientsSetting) ?? 'null', true);
        $clients = is_array($value) && array_is_list($value) ? array_values(array_filter($value, static fn (mixed $client): bool => is_string($client) && isset(self::Clients[$client]))) : [];

        return $clients === [] ? null : $clients;
    }

    public function clientKey(): ?string
    {
        return $this->secrets->client();
    }

    /**
     * Where the client's release Tool links its CLI, or null when the `release` manager does not run on the Node's platform.
     *
     * @param  array{bin: string, manager: string}  $client
     */
    private function path(Node $node, array $client): ?string
    {
        return $this->releases->supportsNode($node) ? ReleaseToolManager::Bin.'/'.$client['bin'] : null;
    }

    /**
     * The Conn instance of a provider on an agent Node: the router origin and the key from the shared rules (self::claudeEnvironment,
     * self::codexProvider), the key in a sensitive variable or a secret config field, and the CLI's fixed path.
     *
     * @param  array{binaryPath?: string}  $binary
     * @return array<string, mixed>
     */
    private function nodeInstance(string $provider, string $origin, string $key, array $binary): array
    {
        if ($provider === 'antigravity') {
            return self::antigravity($key, $binary, $origin);
        }
        if ($provider === 'grok') {
            // Conn's grok driver passes the instance's environment to the CLI (CONN-6349): the router's base URL with `/v1`, unlike
            // Antigravity's, and the key as `XAI_API_KEY`.
            return ['driver' => 'grok', 'enabled' => true, 'environment' => [['name' => 'GROK_MODELS_BASE_URL', 'value' => $origin.'/v1', 'sensitive' => false],
                ['name' => 'XAI_API_KEY', 'value' => $key, 'sensitive' => true]], 'config' => $binary];
        }
        if ($provider === 'claude') {
            $environment = [];
            foreach ($this->claudeEnvironment($origin, $key) as $name => $value) {
                $environment[] = ['name' => $name, 'value' => $value, ...($value === $key ? ['sensitive' => true] : [])];
            }

            return ['driver' => 'claudeAgent', 'enabled' => true, 'environment' => $environment, 'config' => $binary];
        }
        // Codex reads its model provider from `-c` overrides; without `env_key` it sends no bearer.
        $arguments = ['-c', 'model_provider="'.self::CodexProvider.'"'];
        foreach ($this->codexProvider($origin, self::CodexKeyVariable) as $field => $value) {
            $arguments = [...$arguments, '-c', 'model_providers.'.self::CodexProvider.'.'.$field.'='.(is_bool($value) ? ($value ? 'true' : 'false') : '"'.$value.'"')];
        }

        // Conn reads `launchArgs` as one string and ignores a list (CodexLaunchArgs).
        return ['driver' => 'codex', 'enabled' => true, 'environment' => [['name' => self::CodexKeyVariable, 'value' => $key, 'sensitive' => true]],
            'config' => [...$binary, 'launchArgs' => CodexLaunchArgs::join($arguments)]];
    }

    public function routingDigest(): string
    {
        // The same authority the profile reads: a snapshot that is not whole moves no digest of its own.
        $snapshot = $this->snapshots->authoritative();
        // The pools and the models' providers apart: a pool can leave while its models' IDs stay, and the reverse.
        $pools = array_values(array_unique(array_map(static fn (AiRouterProviderPool $pool): string => $pool->provider, $snapshot->providers ?? [])));
        sort($pools);
        $models = [];
        foreach ($snapshot->models ?? [] as $model) {
            $models[$model->provider][] = $model->id;
        }
        ksort($models);
        $models = array_map(static function (array $ids): array {
            sort($ids);

            return array_values(array_unique($ids));
        }, $models);

        return hash('sha256', json_encode(['collected' => $snapshot?->collectedAt !== null, 'pools' => $pools, 'models' => $models], JSON_THROW_ON_ERROR));
    }

    public function offeredModels(): ?array
    {
        try {
            $snapshot = $this->snapshots->authoritative();
        } catch (RuntimeException) {
            return null;
        }
        if ($snapshot === null) {
            return null;
        }
        if ($snapshot->offered !== null) {
            return $snapshot->offered;
        }
        // Only providers with at least one enabled account in the snapshot are offered; disabled pools and stale models are excluded.
        $offered = [];
        foreach ($snapshot->accounts as $account) {
            if (! $account->disabled) {
                $offered[$account->provider] ??= [];
            }
        }
        $antigravityModels = [];
        foreach (InstanceContainer::AntigravityModels as $base => $efforts) {
            $antigravityModels[$base] = true;
            foreach ($efforts as $effort) {
                $antigravityModels[$base.'-'.$effort] = true;
            }
        }
        foreach ($snapshot->models as $model) {
            if (array_key_exists($model->provider, $offered)) {
                $offered[$model->provider][] = $model->id;
            }
            // CLIProxyAPI reports Antigravity's Gemini models with owned_by `google`; map only Antigravity models onto the active `antigravity` pool.
            if ($model->provider === 'google' && array_key_exists('antigravity', $offered) && isset($antigravityModels[$model->id])) {
                $offered['antigravity'][] = $model->id;
            }
        }
        foreach ($offered as $provider => $ids) {
            $ids = array_values(array_unique($ids));
            sort($ids);
            $offered[$provider] = $ids;
        }
        ksort($offered);

        return $offered;
    }

    /** The router's origin as the Node reaches it (AiRouterState::reachableOrigin). */
    private function origin(): string
    {
        return $this->state->reachableOrigin();
    }

    /**
     * `agy` with the key as its Gemini API key: Conn moves it into its own secret store and hands it to `agy` as `GEMINI_API_KEY`.
     * In a container the model environment's `GOOGLE_GEMINI_BASE_URL` (self::containerGeminiEnvironment) names the origin; on a Node
     * the instance's own environment does.
     *
     * @param  array<string, string>  $config
     * @return array<string, mixed>
     */
    private static function antigravity(string $key, array $config, ?string $origin = null): array
    {
        return ['driver' => 'antigravity', 'enabled' => true,
            ...($origin === null ? [] : ['environment' => [['name' => 'GOOGLE_GEMINI_BASE_URL', 'value' => $origin]]]),
            'config' => [...$config, 'authMethod' => 'gemini-api-key', 'apiKey' => $key]];
    }

    /**
     * One `claudeAgent` provider instance per effort, each with `CLAUDE_CODE_EFFORT_LEVEL` in its environment. Claude Code takes that
     * variable over the `--effort` T3 passes from its model catalog, so a thread runs at the effort of the instance it starts on.
     *
     * @return array<string, array<string, mixed>>
     */
    private static function claudeEffortInstances(): array
    {
        return array_combine(array_map(static fn (string $effort): string => InstanceContainer::providerInstance('claude', $effort), InstanceContainer::ClaudeEfforts),
            array_map(static fn (string $effort): array => [
                'driver' => self::Clients['claude']['driver'], 'displayName' => 'Claude, '.$effort.' effort',
                'environment' => [['name' => 'CLAUDE_CODE_EFFORT_LEVEL', 'value' => $effort]],
            ], InstanceContainer::ClaudeEfforts));
    }

    /**
     * One `codex` provider instance per effort. The instance names the thread's effort; the effort reaches Codex through the thread's
     * model options (InstanceContainer::providerOptions).
     *
     * @return array<string, array<string, mixed>>
     */
    private static function codexEffortInstances(): array
    {
        return array_combine(array_map(static fn (string $effort): string => InstanceContainer::providerInstance('codex', $effort), InstanceContainer::CodexEfforts),
            array_map(static fn (string $effort): array => ['driver' => self::Clients['codex']['driver'], 'displayName' => 'Codex, '.$effort.' effort'],
                InstanceContainer::CodexEfforts));
    }
}

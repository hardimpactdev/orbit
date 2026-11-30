<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

use App\Domain\Instances\InstanceContainer;

/**
 * The Conn `server.updateSettings` provider-instance mutations that bring one agent Node to its client profile, and the ownership
 * record after them (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r5-ownership-of-conn-instances).
 *
 * The converge owns the instances it applied. It upserts a profile instance whose applied digest, over the instance and the router key's
 * revision, differs, or whose managed fields Conn no longer holds as set. It never adopts an instance it has no record of, whatever
 * it routes to: one at a profile ID stays as it is, and the managed instance goes beside it as `<id>_orbit`. It disables an owned
 * instance that is no longer selected or routed, and keeps its record so a later profile restores it. It never names any other instance. Conn keeps a key out of the
 * settings it returns, so the applied digest, not a comparison with them, says whether an instance is current: a second converge
 * with the same profile plans nothing.
 */
final readonly class RoutedClientPlan
{
    /** The suffix of a managed instance's ID beside a user's own instance at its canonical ID. */
    public const string Beside = '_orbit';

    /**
     * @param  list<array{operation: 'upsert', instanceId: string, instance: array<string, mixed>, secrets: array{environment: list<string>, config: list<string>}}>  $mutations
     *                                                                                                                                                                            `secrets` names the fields of the mapping's own instance that take the key: never a field kept from the held one.
     * @param  array<string, string|null>  $owned  Instance ID to its applied digest, null when disabled.
     * @param  list<string>  $conflicts  Profile instance IDs that a user's own instance holds; the converge leaves them alone.
     */
    public function __construct(public array $mutations, public array $owned, public array $conflicts = []) {}

    /**
     * @param  array<string, mixed>  $current  The `providerInstances` of Conn's settings now, as its client view returns them.
     * @param  array<string, string|null>  $owned  The ownership record before the converge.
     * @param  string  $keyRevision  The digest of the router key the instances carry: a new key makes every owned instance stale.
     */
    public static function for(RoutedClientProfile $profile, array $current, array $owned, string $keyRevision): self
    {
        $mutations = [];
        $conflicts = [];
        $next = $owned;
        $targets = [];
        foreach ($profile->instances as $id => $instance) {
            // A managed instance keeps the ID it has: one beside a user's own instance stays there when that instance goes, so the
            // provider never ends with two.
            $beside = $id.self::Beside;
            $target = array_key_exists($beside, $owned) && ! array_key_exists($id, $owned) ? $beside : $id;
            // An instance at the ID that the converge has no record of is the user's, whatever it routes to: it stays, and the managed
            // one takes the ID beside it.
            if ($target === $id && ! self::adoptable($id, $current, $owned, $instance)) {
                $target = $beside;
                if (! self::adoptable($target, $current, $owned, $instance)) {
                    $conflicts[] = $id;

                    continue;
                }
            }
            $targets[$target] = true;
            $held = is_array($current[$target] ?? null) ? $current[$target] : null;
            // Every write keeps what the held instance has of its own: the adoption, a key rotation and a profile change alike.
            $payload = $held === null ? $instance : self::keep($held, $instance);
            if ($payload === null) {
                // An owned instance to which its user added a secret of their own, which Conn does not show: a write would lose it.
                $conflicts[] = $id;

                continue;
            }
            $digest = hash('sha256', json_encode($instance, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n".$keyRevision);
            // An owned instance is current only when its effective route is the managed one too: an argument appended after the
            // managed ones, such as another `model_provider`, changes where it sends its calls.
            // Conn reads Codex's `launchArgs` only as a string and ignores a list (CodexLaunchArgs): a held list is no route, however
            // its arguments read.
            if (($owned[$target] ?? null) !== $digest || self::ignoredLaunchArgs($held, $instance)
                || ! self::covers(self::tokenized($held), self::tokenized(self::observable($instance)))
                || ($held !== null && self::origin($held, $instance['driver']) !== self::origin($instance, $instance['driver']))) {
                $mutations[] = ['operation' => 'upsert', 'instanceId' => $target, 'instance' => $payload, 'secrets' => self::secrets($instance)];
            }
            $next[$target] = $digest;
        }
        foreach ($owned as $id => $digest) {
            $canonical = str_ends_with($id, self::Beside) ? substr($id, 0, -strlen(self::Beside)) : $id;
            if (isset($targets[$id]) || ! isset($profile->retired[$canonical])) {
                continue;
            }
            // The whole instance again, disabled, with its key: Conn's client view holds no secret to send back. What the held
            // instance has of its own stays, its CLI path too when the profile no longer knows it.
            $held = $current[$id] ?? null;
            if (is_array($held) && ($held['enabled'] ?? true) !== false) {
                $payload = self::keep($held, $profile->retired[$canonical]);
                if ($payload === null) {
                    $conflicts[] = $canonical;

                    continue;
                }
                $mutations[] = ['operation' => 'upsert', 'instanceId' => $id, 'instance' => $payload, 'secrets' => self::secrets($profile->retired[$canonical])];
            }
            $next[$id] = null;
        }
        ksort($next);

        return new self($mutations, $next, $conflicts);
    }

    /**
     * Whether the instance at an ID may take the profile instance: none is there, or the converge owns it by its record. An instance
     * the converge has no record of is never adopted, whatever it routes to.
     *
     * @param  array<string, mixed>  $current
     * @param  array<string, string|null>  $owned
     * @param  array<string, mixed>  $instance
     */
    private static function adoptable(string $id, array $current, array $owned, array $instance): bool
    {
        $held = $current[$id] ?? null;

        return array_key_exists($id, $owned) || ! is_array($held);
    }

    /**
     * The managed instance with every top-level field, variable and `config` field of the held one that the managed one does not set,
     * so nothing of the user's own is lost; null when that cannot be done: a variable of the user's own that Conn shows without its
     * value, such as a sensitive one, cannot be sent back.
     *
     * @param  array<array-key, mixed>  $held
     * @param  array<string, mixed>  $instance
     * @return array<string, mixed>|null
     */
    private static function keep(array $held, array $instance): ?array
    {
        $names = array_column(is_array($instance['environment'] ?? null) ? $instance['environment'] : [], 'name');
        $environment = [];
        foreach (is_array($held['environment'] ?? null) ? $held['environment'] : [] as $variable) {
            if (! is_array($variable) || ! is_string($variable['name'] ?? null)) {
                return null;
            }
            if (in_array($variable['name'], $names, true)) {
                continue;
            }
            if (! array_key_exists('value', $variable)) {
                return null;
            }
            $environment[] = $variable;
        }
        $config = is_array($held['config'] ?? null) ? $held['config'] : [];
        $managed = is_array($instance['config'] ?? null) ? $instance['config'] : [];
        $merged = [...$instance, ...array_diff_key($held, $instance)];
        if ($environment !== []) {
            $merged['environment'] = [...(is_array($instance['environment'] ?? null) ? $instance['environment'] : []), ...$environment];
        }
        if (array_diff_key($config, $managed) !== []) {
            $merged['config'] = [...$managed, ...array_diff_key($config, $managed)];
        }
        // Codex's launch arguments: the managed ones set the route, and every other argument of the held instance stays after them. One
        // whose route cannot be read for sure is not kept whole.
        if (($instance['driver'] ?? null) === 'codex' && array_key_exists('launchArgs', $config) && array_key_exists('launchArgs', $managed)) {
            $arguments = self::codexArguments($config['launchArgs']);
            if ($arguments === null) {
                return null;
            }
            // Only a setting the managed arguments set, or the route selection, gives way: any other, such as a retry setting of the
            // Orbit provider, stays.
            $owned = array_column(self::codexArguments($managed['launchArgs'])['assignments'] ?? [], 0);
            $kept = [...$arguments['other']];
            foreach ($arguments['assignments'] as [$key, , $tokens]) {
                if (! in_array($key, $owned, true) && $key !== 'model_provider' && $key !== 'openai_base_url') {
                    $kept = [...$kept, ...$tokens];
                }
            }
            $merged['config'] = [...(is_array($merged['config'] ?? null) ? $merged['config'] : []),
                'launchArgs' => CodexLaunchArgs::join([...self::codexTokens($managed['launchArgs']) ?? [], ...$kept])];
        }

        return $merged;
    }

    /**
     * The router origin an instance of the driver sends its calls to, by that driver's own route: Claude's `ANTHROPIC_BASE_URL`,
     * Antigravity's `GOOGLE_GEMINI_BASE_URL`, Codex's provider `base_url` or `openai_base_url` launch argument. Any other variable is
     * no evidence.
     *
     * @param  array<array-key, mixed>  $instance
     */
    private static function origin(array $instance, mixed $driver): ?string
    {
        $variable = match ($driver) {
            'claudeAgent' => 'ANTHROPIC_BASE_URL',
            'antigravity' => 'GOOGLE_GEMINI_BASE_URL',
            default => null,
        };
        if ($variable !== null) {
            foreach (is_array($instance['environment'] ?? null) ? $instance['environment'] : [] as $entry) {
                if (is_array($entry) && ($entry['name'] ?? null) === $variable && is_string($entry['value'] ?? null)) {
                    return rtrim($entry['value'], '/');
                }
            }

            return null;
        }
        if ($driver !== 'codex') {
            return null;
        }
        // Codex sends its calls to the model provider it selects: `model_provider`, else `openai` with `openai_base_url`. A provider
        // it defines but does not select is no evidence, and neither is a selection that its arguments do not make for sure.
        $config = is_array($instance['config'] ?? null) ? $instance['config'] : [];
        $arguments = self::codexArguments($config['launchArgs'] ?? null);
        if ($arguments === null) {
            return null;
        }
        $settings = [];
        foreach ($arguments['assignments'] as [$key, $value]) {
            if (self::routing($key) && array_key_exists($key, $settings) && $settings[$key] !== $value) {
                return null;
            }
            $settings[$key] = $value;
        }
        $selected = $settings['model_provider'] ?? 'openai';
        $url = $selected === 'openai' ? ($settings['openai_base_url'] ?? null) : ($settings['model_providers.'.$selected.'.base_url'] ?? null);

        return $url === null || $url === '' ? null : (string) preg_replace('~(?:/v1)?/?$~', '', $url);
    }

    /**
     * Codex's launch arguments as its `-c` and `--config` overrides, in each of their spellings, and the other arguments; null when
     * an argument could select another provider or profile in a way not read here, such as `--profile`, or is not a string.
     *
     * @return array{assignments: list<array{0: string, 1: string, 2: list<string>}>, other: list<string>}|null
     */
    private static function codexArguments(mixed $launchArgs): ?array
    {
        if ($launchArgs === null) {
            return ['assignments' => [], 'other' => []];
        }
        $launchArgs = self::codexTokens($launchArgs);
        if ($launchArgs === null) {
            return null;
        }
        $assignments = [];
        $other = [];
        for ($index = 0; $index < count($launchArgs); $index++) {
            $argument = $launchArgs[$index];
            if ($argument === '-c' || $argument === '--config') {
                $value = $launchArgs[$index + 1] ?? null;
                if ($value === null) {
                    return null;
                }
                [$assignment, $tokens] = [$value, [$argument, $value]];
                $index++;
            } elseif (preg_match('~^(?:--config=|-c=?)(.+)$~s', $argument, $match) === 1) {
                [$assignment, $tokens] = [$match[1], [$argument]];
            } else {
                if (preg_match('~model_provider|base_url|^(?:--profile|-p|--oss)(?:=|$)~', $argument) === 1) {
                    return null;
                }
                $other[] = $argument;

                continue;
            }
            if (preg_match('~^([A-Za-z0-9_.-]+)=(.*)$~s', $assignment, $match) !== 1) {
                return null;
            }
            $assignments[] = [$match[1], trim($match[2], '"'), $tokens];
        }

        return ['assignments' => $assignments, 'other' => $other];
    }

    /**
     * Whether the held instance carries `launchArgs` in a shape Conn ignores where the managed instance sets the string Conn reads.
     *
     * @param  array<array-key, mixed>|null  $held
     * @param  array<string, mixed>  $instance
     */
    private static function ignoredLaunchArgs(?array $held, array $instance): bool
    {
        $config = is_array($held['config'] ?? null) ? $held['config'] : [];
        $managed = is_array($instance['config'] ?? null) ? $instance['config'] : [];

        return is_string($managed['launchArgs'] ?? null) && array_key_exists('launchArgs', $config) && ! is_string($config['launchArgs']);
    }

    /**
     * The instance with a `launchArgs` string as the arguments Conn splits it into, so self::covers compares them argument by argument.
     */
    private static function tokenized(mixed $instance): mixed
    {
        if (! is_array($instance) || ! is_array($instance['config'] ?? null) || ! is_string($instance['config']['launchArgs'] ?? null)) {
            return $instance;
        }
        $instance['config']['launchArgs'] = CodexLaunchArgs::split($instance['config']['launchArgs']) ?? $instance['config']['launchArgs'];

        return $instance;
    }

    /**
     * The arguments of Codex's `launchArgs`: the string Conn reads, split as Conn splits it, or a list, which Conn ignores but a
     * hand-made instance may hold. Null for anything else, such as a list with an argument that is not a string.
     *
     * @return list<string>|null
     */
    private static function codexTokens(mixed $launchArgs): ?array
    {
        if (is_string($launchArgs)) {
            return CodexLaunchArgs::split($launchArgs);
        }

        return is_array($launchArgs) && array_is_list($launchArgs) && array_all($launchArgs, static fn (mixed $argument): bool => is_string($argument)) ? $launchArgs : null;
    }

    /** Whether a Codex setting is part of its route: the provider it selects and every provider's own settings. */
    private static function routing(string $key): bool
    {
        return $key === 'model_provider' || $key === 'openai_base_url' || str_starts_with($key, 'model_providers.');
    }

    /**
     * The fields of the mapping's own instance that take the Node key: its sensitive variables and `config` fields that hold the
     * placeholder (InstanceContainer::ModelKeyValue).
     *
     * @param  array<string, mixed>  $instance
     * @return array{environment: list<string>, config: list<string>}
     */
    private static function secrets(array $instance): array
    {
        $environment = [];
        foreach (is_array($instance['environment'] ?? null) ? $instance['environment'] : [] as $variable) {
            if (is_array($variable) && ($variable['sensitive'] ?? false) === true && ($variable['value'] ?? null) === InstanceContainer::ModelKeyValue && is_string($variable['name'] ?? null)) {
                $environment[] = $variable['name'];
            }
        }
        $config = [];
        foreach (is_array($instance['config'] ?? null) ? $instance['config'] : [] as $field => $value) {
            if ($value === InstanceContainer::ModelKeyValue) {
                $config[] = (string) $field;
            }
        }

        return ['environment' => $environment, 'config' => $config];
    }

    /**
     * What Conn's client view shows of an instance: no secret `config` field and no value of a sensitive variable.
     *
     * @param  array<string, mixed>  $instance
     * @return array<string, mixed>
     */
    private static function observable(array $instance): array
    {
        if (is_array($instance['config'] ?? null)) {
            unset($instance['config']['apiKey']);
        }
        if (is_array($instance['environment'] ?? null)) {
            $instance['environment'] = array_map(static fn (mixed $variable): mixed => is_array($variable) && ($variable['sensitive'] ?? false) === true
                ? array_diff_key($variable, ['value' => true]) : $variable, $instance['environment']);
        }

        return $instance;
    }

    /**
     * Whether Conn holds every field the converge set, as it set it; fields Conn adds of its own, and variables the user added beside
     * the managed ones, are no difference.
     */
    private static function covers(mixed $held, mixed $expected): bool
    {
        if (! is_array($expected)) {
            return $held === $expected;
        }
        if (is_array($held) && self::named($expected) && self::named($held)) {
            $byName = array_column($held, null, 'name');
            foreach ($expected as $variable) {
                $name = is_array($variable) && is_string($variable['name'] ?? null) ? $variable['name'] : '';
                if (! isset($byName[$name]) || ! self::covers($byName[$name], $variable)) {
                    return false;
                }
            }

            return true;
        }
        // Launch arguments: the managed ones lead, and arguments the user kept after them are no difference.
        if (is_array($held) && $expected !== [] && array_is_list($expected) && array_is_list($held) && array_all($expected, static fn (mixed $value): bool => is_string($value))) {
            return array_slice($held, 0, count($expected)) === $expected;
        }
        if (! is_array($held) || (array_is_list($expected) && count($held) !== count($expected))) {
            return false;
        }
        foreach ($expected as $key => $value) {
            if (! array_key_exists($key, $held) || ! self::covers($held[$key], $value)) {
                return false;
            }
        }

        return true;
    }

    /**
     * Whether a value is a non-empty list of variables, each with a name: an `environment`.
     *
     * @param  array<array-key, mixed>  $value
     */
    private static function named(array $value): bool
    {
        return $value !== [] && array_is_list($value) && array_all($value, static fn (mixed $entry): bool => is_array($entry) && is_string($entry['name'] ?? null));
    }
}

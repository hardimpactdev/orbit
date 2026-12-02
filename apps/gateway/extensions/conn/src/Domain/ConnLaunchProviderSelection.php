<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

/** Selects a model from the provider catalogue for the verified workspace. */
final class ConnLaunchProviderSelection
{
    /** The Conn driver defaults for a selectable provider with an empty catalogue. */
    private const array Defaults = [
        'codex' => 'gpt-6-astra', 'claudeAgent' => 'claude-opus-5-5', 'cursor' => 'auto', 'grok' => 'grok-build',
        'fx' => 'default', 'kiro' => 'default', 'muse' => 'default', 'acpRegistry' => 'default', 'pi' => 'default',
        'opencode' => 'openai/gpt-5', 'antigravity' => 'antigravity-default',
    ];

    /** @param array<string,mixed> $catalog
     * @return array{requested_provider_available:bool,model_selection:array<string,mixed>|null}|null
     */
    public static function select(array $catalog, ?string $requested): ?array
    {
        $groups = [];
        $providers = is_array($catalog['providers'] ?? null) ? $catalog['providers'] : [];
        foreach ($providers as $provider) {
            if (! is_array($provider) || ! is_string($id = $provider['instanceId'] ?? null)
                || ! is_string($driver = $provider['driver'] ?? null) || ! is_array($provider['models'] ?? null)) {
                return null;
            }
            $enabled = self::enabled($provider);
            if ($id === $requested && $enabled) {
                return ['requested_provider_available' => true, 'model_selection' => null];
            }
            $groups[$driver] ??= [];
            if ($enabled && ($provider['availability'] ?? null) !== 'unavailable') {
                if ($id === $driver) {
                    array_unshift($groups[$driver], $provider);
                } else {
                    $groups[$driver][] = $provider;
                }
            }
        }

        $selection = $catalog['defaultModelSelection'] ?? null;
        if ($selection === null && $groups !== []) {
            $provider = self::selectable(reset($groups)) ?? self::selectable(array_merge(...array_values($groups)));
            if ($provider !== null) {
                $selection = ['instanceId' => $provider['instanceId'], 'model' => self::model($provider)];
            }
        }
        if (! is_array($selection) || ! is_string($selection['instanceId'] ?? null) || ! is_string($selection['model'] ?? null)) {
            return null;
        }
        if (($selection['options'] ?? null) === null) {
            unset($selection['options']);
        }

        return ['requested_provider_available' => false, 'model_selection' => $selection];
    }

    /** @param array<string,mixed> $provider */
    private static function enabled(array $provider): bool
    {
        $override = $provider['override_enabled'] ?? null;
        if (is_bool($override)) {
            return $override;
        }

        return ($provider['configured_enabled'] ?? null) !== false && ($provider['configured_inner_enabled'] ?? null) !== false
            && ($provider['configured_enabled'] ?? $provider['configured_inner_enabled'] ?? $provider['enabled'] ?? false) === true;
    }

    /** @param list<array<string,mixed>> $providers
     * @return array<string,mixed>|null
     */
    private static function selectable(array $providers): ?array
    {
        $fallback = null;
        foreach ($providers as $provider) {
            if (($provider['status'] ?? null) === 'ready') {
                return $provider;
            }
            if (($provider['status'] ?? null) !== 'error') {
                $fallback ??= $provider;
            }
        }

        return $fallback;
    }

    /** @param array<string,mixed> $provider */
    private static function model(array $provider): ?string
    {
        $models = $provider['models'] ?? null;
        $driver = $provider['driver'] ?? null;
        if (! is_array($models) || ! is_string($driver)) {
            return null;
        }
        $firstCustom = $firstStandard = null;
        foreach ($models as $model) {
            if (! is_array($model) || ! is_string($slug = $model['slug'] ?? null)) {
                continue;
            }
            if (($model['isCustom'] ?? false) !== true) {
                if (($model['isDefault'] ?? false) === true) {
                    return $slug;
                }
                $firstStandard ??= $slug;
            }
            $firstCustom ??= $slug;
        }

        return $firstStandard ?? $firstCustom ?? self::Defaults[$driver] ?? null;
    }
}

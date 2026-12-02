<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use Closure;
use Illuminate\Validation\Validator;
use Orbit\Extensions\Conn\Domain\ConnAttachedThreads;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;

/**
 * The rules for each section of a profile's settings document, shared by the replace and the patch
 * request. A caller passes the dotted path where the section value sits in its request. The keys of the
 * document follow Conn's stores, so they stay camelCase. A map must hold at least one entry: PHP cannot
 * tell `{}` from `[]`, so an empty map would come back as a list. Leave out the key instead.
 */
final class ConnProfileSettingsRules
{
    /** The longest workspace picture Conn keeps (`WORKSPACE_IMAGE_MAX_CHARS`). */
    private const int ImageMaxChars = 200_000;

    private const string ThemeColorKey = '/\A[a-zA-Z][a-zA-Z0-9]{0,63}\z/';

    private const string ThemeColorValue = '/\A[#A-Za-z0-9(),.%\/ -]+\z/';

    private const string DeviceValueKey = '/\A[a-zA-Z][a-zA-Z0-9]{0,63}\z/';

    private const int MaxThemeColors = 80;

    private const int MaxCustomThemes = 50;

    private const int MaxDeviceValues = 128;

    private const int MaxDeviceListItems = 32;

    private const int MaxDeviceStringChars = 512;

    /** An environment id has no colon, as in a workspace's `projectRefs`. */
    private const string EnvironmentId = '/\A[^\s:]{1,255}\z/';

    private const string ThreadId = '/\A\S{1,255}\z/';

    public const string PanelId = '/\A[a-z0-9][a-z0-9-]{0,47}\z/';

    /** @var list<string> */
    public const array PanelKeys = ['id', 'name', 'url', 'previewUrl', 'orbitProject', 'icon', 'needsProject', 'platforms', 'capabilities', 'tools'];

    private const string OrbitProjectSlug = '/\A[a-z0-9][a-z0-9-]{0,99}\z/';

    private const string PanelToolName = '/\A[a-zA-Z0-9][a-zA-Z0-9_.-]{0,99}\z/';

    private const int MaxPanelUrlChars = 1024;

    /**
     * The rules for one section value. A null value passes only where `$nullable` says the section can
     * be cleared, and never for `workspaces`.
     *
     * @return array<string, list<mixed>>
     */
    public static function forSection(string $section, string $path, mixed $value, bool $nullable): array
    {
        if ($value === null && $nullable && $section !== ConnProfileSections::Workspaces) {
            return [$path => ['present', 'nullable']];
        }

        return match (true) {
            $section === ConnProfileSections::Workspaces => self::workspaces($path),
            $section === ConnProfileSections::Appearance => self::appearance($path),
            $section === ConnProfileSections::AttachedThreads => self::attachedThreads($path),
            $section === ConnProfileSections::SidebarHiddenThreads => self::sidebarHiddenThreads($path),
            $section === ConnProfileSections::Panels => self::panels($path),
            default => self::deviceSection($path),
        };
    }

    /** @return array<string, list<mixed>> */
    public static function workspaces(string $path): array
    {
        return [
            $path => ['present', 'list', 'max:200'],
            "{$path}.*" => ['array:id,name,color,icon,image,projectRefs,projectKeys'],
            "{$path}.*.id" => ['required', 'string', 'max:100', 'distinct'],
            "{$path}.*.name" => ['required', 'string', 'max:100'],
            "{$path}.*.color" => ['required', 'string', 'max:32'],
            "{$path}.*.icon" => ['present', 'nullable', 'string', 'max:64'],
            "{$path}.*.image" => ['sometimes', 'nullable', 'string', 'max:'.self::ImageMaxChars, 'regex:/\Adata:image\/(png|jpeg|webp);base64,[A-Za-z0-9+\/]+=*\z/'],
            "{$path}.*.projectRefs" => ['sometimes', 'list', 'max:500'],
            "{$path}.*.projectRefs.*" => ['string', 'max:512', 'regex:/\A[^:\s]+:\S+\z/'],
            "{$path}.*.projectKeys" => ['sometimes', 'list', 'max:500'],
            "{$path}.*.projectKeys.*" => ['string', 'max:512'],
        ];
    }

    /** @return array<string, list<mixed>> */
    public static function appearance(string $path): array
    {
        $slotKeys = 'id,source,name,appearance,colors';

        return [
            $path => ['array:schema,mode,contrast,themes,customThemes'],
            "{$path}.schema" => ['required', 'integer:strict', 'min:1', 'max:1000'],
            "{$path}.mode" => ['required', 'string', 'in:light,dark,system'],
            // The range of Conn's `appearanceContrast` setting.
            "{$path}.contrast" => ['required', 'integer:strict', 'between:50,200'],
            "{$path}.themes" => ['sometimes', 'array:light,dark', 'min:1'],
            ...self::themeSlot("{$path}.themes.light", $slotKeys),
            ...self::themeSlot("{$path}.themes.dark", $slotKeys),
            "{$path}.customThemes" => ['sometimes', 'list', 'max:'.self::MaxCustomThemes],
            "{$path}.customThemes.*" => ['array:id,name,appearance,colors,variants'],
            "{$path}.customThemes.*.id" => ['required', 'string', 'max:100', 'distinct'],
            "{$path}.customThemes.*.name" => ['required', 'string', 'max:100'],
            "{$path}.customThemes.*.appearance" => ['required', 'string', 'in:light,dark'],
            ...self::colorMap("{$path}.customThemes.*.colors", required: true),
            "{$path}.customThemes.*.variants" => ['sometimes', 'array:light,dark', 'min:1'],
            ...self::colorMap("{$path}.customThemes.*.variants.light"),
            ...self::colorMap("{$path}.customThemes.*.variants.dark"),
        ];
    }

    /**
     * The attached set: `{"schema": 1, "threads": [{"environmentId": "...", "threadId": "..."}]}`. The list sits in an
     * object, so an empty set keeps its shape. Whether each environment may be named is checked on the locked profile
     * ({@see ConnAttachedThreads}).
     *
     * @return array<string, list<mixed>>
     */
    public static function attachedThreads(string $path): array
    {
        return [
            $path => ['array:schema,threads'],
            "{$path}.schema" => ['required', 'integer:strict', 'min:1', 'max:1000'],
            "{$path}.threads" => ['present', 'list', 'max:'.ConnProfileSections::MaxAttachedThreads, self::distinctThreads(...)],
            "{$path}.threads.*" => ['array:environmentId,threadId'],
            "{$path}.threads.*.environmentId" => ['required', 'string', 'regex:'.self::EnvironmentId],
            "{$path}.threads.*.threadId" => ['required', 'string', 'regex:'.self::ThreadId],
        ];
    }

    /**
     * The sidebar's hidden threads take the form of the attached set. Only the form is checked: an entry names no
     * environment that must exist or be visible, because hiding a thread opens nothing.
     *
     * @return array<string, list<mixed>>
     */
    public static function sidebarHiddenThreads(string $path): array
    {
        return self::attachedThreads($path);
    }

    /**
     * Synced Orbit-hosted web panels shared across Conn clients bound to this profile:
     * `{"schema": 1, "items": [{"id": "orbit", "name": "Orbit", "url": "https://orbit-panel.orbit", "previewUrl": null, "orbitProject": "orbit-panel", ...}]}`.
     *
     * @return array<string, list<mixed>>
     */
    public static function panels(string $path): array
    {
        return [
            $path => ['array:schema,items'],
            "{$path}.schema" => ['required', 'integer:strict', 'min:1', 'max:1000'],
            "{$path}.items" => ['present', 'list', 'max:'.ConnProfileSections::MaxPanels],
            "{$path}.items.*" => ['array:'.implode(',', self::PanelKeys)],
            ...self::panelFields("{$path}.items.*"),
        ];
    }

    /**
     * Validation rules for a single panel entry, either nested inside `panels.items.*` or at the root of an atomic upsert.
     *
     * @return array<string, list<mixed>>
     */
    public static function panelFields(string $prefix = '', bool $idRequired = true, bool $distinctId = true): array
    {
        $p = $prefix === '' ? '' : "{$prefix}.";
        $idRules = [$idRequired ? 'required' : 'sometimes', 'string', 'regex:'.self::PanelId];
        if ($distinctId) {
            $idRules[] = 'distinct:strict';
        }

        return [
            "{$p}id" => $idRules,
            "{$p}name" => ['required', 'string', 'min:1', 'max:100'],
            "{$p}url" => ['required', 'string', 'max:'.self::MaxPanelUrlChars, self::panelUrl(...)],
            "{$p}previewUrl" => ['sometimes', 'nullable', 'string', 'max:'.self::MaxPanelUrlChars, self::panelUrl(...)],
            "{$p}orbitProject" => ['sometimes', 'nullable', 'string', 'regex:'.self::OrbitProjectSlug],
            "{$p}icon" => ['sometimes', 'nullable', 'string', 'max:64'],
            "{$p}needsProject" => ['sometimes', 'boolean'],
            "{$p}platforms" => ['sometimes', 'list', 'max:4', self::distinctStrings(...)],
            "{$p}platforms.*" => ['required', 'string', 'in:desktop,mobile'],
            "{$p}capabilities" => ['sometimes', 'list', 'max:8', self::distinctStrings(...)],
            "{$p}capabilities.*" => ['required', 'string', 'in:orbit.gateway'],
            "{$p}tools" => ['sometimes', 'list', 'max:'.ConnProfileSections::MaxPanelTools, self::distinctToolNames(...)],
            "{$p}tools.*" => ['array:name,description,inputSchema'],
            "{$p}tools.*.name" => ['required', 'string', 'regex:'.self::PanelToolName],
            "{$p}tools.*.description" => ['sometimes', 'string', 'max:500'],
            "{$p}tools.*.inputSchema" => ['sometimes', 'nullable', 'array'],
        ];
    }

    /** @return array<string, list<mixed>> */
    public static function deviceSection(string $path): array
    {
        return [
            $path => ['array:schema,values'],
            "{$path}.schema" => ['required', 'integer:strict', 'min:1', 'max:1000'],
            "{$path}.values" => ['required', 'array', 'min:1', 'max:'.self::MaxDeviceValues, self::keysMatch(self::DeviceValueKey, 'camelCase names of at most 64 characters')],
            "{$path}.values.*" => [self::deviceValue(...)],
        ];
    }

    /**
     * The `devices` map of a replace: one to eight device types. An empty map is refused, so a client bug
     * cannot remove every device type; a patch removes a type with a null value. The sections inside use
     * {@see self::deviceSection()} at their own path.
     *
     * @return array<string, list<mixed>>
     */
    public static function devices(string $path): array
    {
        return [$path => ['present', 'array', 'min:1', 'max:'.ConnProfileSections::MaxDeviceTypes, self::keysMatch(ConnProfileSections::DeviceTypePattern, 'device types of 2 to 24 lowercase letters, digits, and hyphens')]];
    }

    /**
     * Adds an error for a section that is larger than its limit. Call it after the rules passed.
     */
    public static function checkSize(Validator $validator, string $section, string $path, mixed $value): void
    {
        $limit = match (true) {
            $section === ConnProfileSections::Appearance => ConnProfileSections::MaxAppearanceBytes,
            $section === ConnProfileSections::AttachedThreads, $section === ConnProfileSections::SidebarHiddenThreads => ConnProfileSections::MaxAttachedThreadsBytes,
            $section === ConnProfileSections::Panels => ConnProfileSections::MaxPanelsBytes,
            ConnProfileSections::deviceType($section) !== null => ConnProfileSections::MaxDeviceBytes,
            default => null,
        };

        if ($limit !== null && ConnProfileSections::encodedSize($value) > $limit) {
            $validator->errors()->add($path, 'The section is larger than '.($limit / 1024).' KB.');
        }
    }

    /** @return array<string, list<mixed>> */
    private static function themeSlot(string $path, string $keys): array
    {
        return [
            $path => ['sometimes', "array:{$keys}", 'min:1'],
            "{$path}.id" => ["required_with:{$path}", 'string', 'max:100'],
            "{$path}.source" => ["required_with:{$path}", 'string', 'in:stock,builtin,custom,published'],
            "{$path}.name" => ['sometimes', 'string', 'max:100'],
            "{$path}.appearance" => ['sometimes', 'string', 'in:light,dark'],
            ...self::colorMap("{$path}.colors"),
        ];
    }

    /**
     * A map from color role to a CSS color. The charset keeps out anything that could carry markup or a url.
     *
     * @return array<string, list<mixed>>
     */
    private static function colorMap(string $path, bool $required = false): array
    {
        return [
            $path => [$required ? 'required' : 'sometimes', 'array', 'min:1', 'max:'.self::MaxThemeColors, self::keysMatch(self::ThemeColorKey, 'color roles of at most 64 letters and digits')],
            "{$path}.*" => ['string', 'max:64', 'regex:'.self::ThemeColorValue],
        ];
    }

    /**
     * @return Closure(string, mixed, Closure(string): mixed): void
     */
    private static function keysMatch(string $pattern, string $description): Closure
    {
        return static function (string $attribute, mixed $value, Closure $fail) use ($pattern, $description): void {
            if (! is_array($value)) {
                return;
            }

            foreach (array_keys($value) as $key) {
                if (! is_string($key) || preg_match($pattern, $key) !== 1) {
                    $fail("The {$attribute} keys must be {$description}.");

                    return;
                }
            }
        };
    }

    /** A thread set names each thread once. */
    private static function distinctThreads(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_array($value)) {
            return;
        }

        $seen = [];

        foreach ($value as $thread) {
            if (! is_array($thread) || ! is_string($thread['environmentId'] ?? null) || ! is_string($thread['threadId'] ?? null)) {
                continue;
            }

            $key = $thread['environmentId'].':'.$thread['threadId'];

            if (isset($seen[$key])) {
                $fail("The {$attribute} field names the thread {$key} more than once.");

                return;
            }

            $seen[$key] = true;
        }
    }

    /** A panel URL must be HTTPS or loopback HTTP (`127.0.0.1`, `localhost`, `[::1]`) without embedded credentials. */
    private static function panelUrl(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_string($value)) {
            return;
        }

        $trimmed = trim($value);

        if ($trimmed === '' || $trimmed !== $value || preg_match('/\s/', $trimmed) === 1) {
            $fail("The {$attribute} field must be an https:// or loopback http:// URL without whitespace.");

            return;
        }

        $parts = parse_url($trimmed);

        if (! is_array($parts) || isset($parts['user']) || isset($parts['pass'])) {
            $fail("The {$attribute} field must be an https:// or loopback http:// URL without embedded credentials.");

            return;
        }

        $scheme = strtolower((string) ($parts['scheme'] ?? ''));
        $host = strtolower((string) ($parts['host'] ?? ''));

        if ($host === '' || str_starts_with($host, '.') || str_ends_with($host, '.')) {
            $fail("The {$attribute} field must include a valid host.");

            return;
        }

        if ($scheme === 'https') {
            return;
        }

        if ($scheme === 'http' && in_array($host, ['localhost', '127.0.0.1', '[::1]', '::1'], true)) {
            return;
        }

        $fail("The {$attribute} field must use https:// (or http:// for localhost/127.0.0.1/[::1]).");
    }

    /** Ensures each platform entry in one panel's `platforms` list is unique. */
    private static function distinctStrings(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_array($value)) {
            return;
        }

        $seen = [];

        foreach ($value as $entry) {
            if (! is_string($entry)) {
                continue;
            }

            if (isset($seen[$entry])) {
                $fail("The {$attribute} field lists {$entry} more than once.");

                return;
            }

            $seen[$entry] = true;
        }
    }

    /** Ensures each tool name inside one panel's `tools` list is unique. */
    private static function distinctToolNames(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_array($value)) {
            return;
        }

        $seen = [];

        foreach ($value as $tool) {
            if (! is_array($tool) || ! is_string($tool['name'] ?? null)) {
                continue;
            }

            $name = $tool['name'];

            if (isset($seen[$name])) {
                $fail("The {$attribute} field declares tool {$name} more than once.");

                return;
            }

            $seen[$name] = true;
        }
    }

    /** A device value is a scalar, null, or a short list of scalars, with strings of at most 512 characters. */
    private static function deviceValue(string $attribute, mixed $value, Closure $fail): void
    {
        $scalar = static fn (mixed $item): bool => is_bool($item) || is_int($item) || is_float($item)
            || (is_string($item) && mb_strlen($item) <= self::MaxDeviceStringChars);

        if ($value === null || $scalar($value)) {
            return;
        }

        if (is_array($value) && array_is_list($value) && count($value) <= self::MaxDeviceListItems && array_all($value, $scalar)) {
            return;
        }

        $fail("The {$attribute} value must be a boolean, number, string of at most ".self::MaxDeviceStringChars.' characters, null, or a list of up to '.self::MaxDeviceListItems.' of those scalars.');
    }
}

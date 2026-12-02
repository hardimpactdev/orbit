<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use App\Models\Project;
use Illuminate\Support\Facades\Validator;
use Illuminate\Validation\ValidationException;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use stdClass;

/** Validate the JSON sent by the client, before Laravel trims strings or turns empty objects into lists. */
final class ConnPanelRules
{
    public const string Id = '/\A[a-z0-9-]{1,64}\z/';

    /** @return array<string, mixed> */
    public static function item(mixed $raw, string $path): array
    {
        if (! $raw instanceof stdClass) {
            throw ValidationException::withMessages([$path => 'A panel must be an object.']);
        }

        $item = get_object_vars($raw);
        $rules = [
            'id' => ['required', 'string', 'regex:'.self::Id],
            'driver' => ['required', 'string', 'in:builtin,orbit'],
        ];
        $driver = $item['driver'] ?? null;
        if ($driver === 'builtin' || $driver === 'orbit') {
            $rules += [
                'name' => [$driver === 'orbit' ? 'required' : 'sometimes', 'string'],
                'icon' => ['sometimes', 'string'],
                'enabled' => ['sometimes', 'filled', 'boolean:strict'],
                'needsProject' => ['sometimes', 'filled', 'boolean:strict'],
                'order' => ['sometimes', 'filled', 'integer:strict'],
            ];
            if (array_key_exists('settings', $item) && ! $raw->settings instanceof stdClass) {
                throw ValidationException::withMessages(["{$path}.settings" => 'Panel settings must be a JSON object.']);
            }
        }

        if ($driver === 'builtin') {
            foreach (['url', 'previewUrl', 'orbitProject', 'tools', 'dev'] as $field) {
                $rules[$field] = ['missing'];
            }
        }

        if ($driver === 'orbit') {
            $rules += [
                'orbitProject' => ['required', 'string'],
                'url' => ['required', 'string'],
                'previewUrl' => ['sometimes', 'required', 'string'],
                'tools' => ['sometimes', 'list', 'max:'.ConnProfileSections::MaxPanelTools],
                'tools.*' => ['array:name,description,inputSchema'],
                'tools.*.name' => ['required', 'string', 'distinct:strict', 'regex:/\A[a-zA-Z0-9][a-zA-Z0-9_.-]{0,99}\z/'],
                'tools.*.description' => ['sometimes', 'string', 'max:500'],
            ];
            if (array_key_exists('dev', $item)) {
                if (! $raw->dev instanceof stdClass) {
                    throw ValidationException::withMessages(["{$path}.dev" => 'Panel dev must be a JSON object.']);
                }
                $rules += [
                    'dev.node' => ['bail', 'required', 'string', 'exists:nodes,name'],
                    'dev.path' => ['required', 'string', 'regex:~\A/[^\x00]*\z~'],
                    'dev.url' => ['required', 'string'],
                ];
            }
            if (array_key_exists('tools', $item) && ! is_array($raw->tools)) {
                throw ValidationException::withMessages(["{$path}.tools" => 'Panel tools must be a list.']);
            }
            foreach ($raw->tools ?? [] as $index => $tool) {
                $schema = $tool->inputSchema ?? null;
                if ($schema !== null && ! is_array($schema) && ! $schema instanceof stdClass) {
                    throw ValidationException::withMessages(["{$path}.tools.{$index}.inputSchema" => 'The input schema must be a JSON object, list or null.']);
                }
            }
        }

        // Laravel validates tool descriptors as associative arrays. Persist the original JSON values.
        $data = json_decode(json_encode($raw, JSON_THROW_ON_ERROR), true, flags: JSON_THROW_ON_ERROR);
        $validator = Validator::make((array) $data, $rules);
        if ($validator->fails()) {
            $errors = [];
            foreach ($validator->errors()->messages() as $key => $messages) {
                $errors["{$path}.{$key}"] = $messages;
            }
            throw ValidationException::withMessages($errors);
        }

        if ($driver === 'orbit') {
            self::validateRoutes($raw, $path);
            if (isset($raw->dev) && ! self::isLoopbackUrl($raw->dev->url, requirePort: true)) {
                throw ValidationException::withMessages(["{$path}.dev.url" => 'Use an HTTP loopback URL with an explicit port and no credentials.']);
            }
        }

        return $item;
    }

    private static function validateRoutes(stdClass $item, string $path): void
    {
        $project = Project::query()->where('slug', $item->orbitProject)->first();
        if ($project === null) {
            throw ValidationException::withMessages(["{$path}.orbitProject" => 'The Orbit Project slug does not exist.']);
        }

        foreach (['url', 'previewUrl'] as $field) {
            if (! property_exists($item, $field)) {
                continue;
            }

            $url = $item->{$field};
            if ($field === 'previewUrl' && self::isLoopbackUrl($url, requirePort: false)) {
                continue;
            }
            $parts = parse_url($url);
            if (filter_var($url, FILTER_VALIDATE_URL) === false || ! is_array($parts) || strtolower($parts['scheme'] ?? '') !== 'https'
                || ! isset($parts['host']) || isset($parts['user']) || str_contains($url, '\\')) {
                throw ValidationException::withMessages(["{$path}.{$field}" => $field === 'previewUrl'
                    ? 'Use an HTTPS Instance route or an HTTP loopback URL without credentials.'
                    : 'Use an HTTPS URL without embedded credentials.']);
            }

            if (! $project->instances()->whereHas('routes', fn ($query) => $query->where('domain', strtolower($parts['host'])))->exists()) {
                throw ValidationException::withMessages(["{$path}.{$field}" => "The host must be a route domain of an Instance of Project {$project->slug}."]);
            }
        }
    }

    private static function isLoopbackUrl(string $url, bool $requirePort): bool
    {
        if (filter_var($url, FILTER_VALIDATE_URL) === false || str_contains($url, '\\')
            || ! preg_match('~\Ahttp://(?:localhost|127\.0\.0\.1|\[::1\])(?::([0-9]+))?(?=[/?#]|\z)~i', $url, $matches)) {
            return false;
        }

        return isset($matches[1]) ? (int) $matches[1] > 0 && (int) $matches[1] <= 65535 : ! $requirePort;
    }
}

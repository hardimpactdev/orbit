<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use Illuminate\Support\Facades\Config;
use Orbit\Extensions\Conn\Data\ConnPanelData;
use Orbit\Extensions\Conn\Data\ConnPanelToolData;

/**
 * Resolves the Conn panels advertised by this Gateway: the built-in Orbit management
 * web panel plus any operator-configured panels from `orbit.conn_panels`.
 */
final readonly class ListConnPanelsAction
{
    /** @return list<ConnPanelData> */
    public function execute(): array
    {
        $panels = [
            'orbit' => $this->orbitWebPanel(),
        ];

        foreach ($this->configuredPanels() as $panel) {
            $panels[$panel->id] = $panel;
        }

        return array_values($panels);
    }

    private function orbitWebPanel(): ConnPanelData
    {
        return new ConnPanelData(
            id: 'orbit',
            name: 'Orbit',
            icon: 'server',
            url: $this->resolveOrbitWebUrl(),
            needsProject: false,
            tools: [
                new ConnPanelToolData(
                    name: 'orbit_navigate',
                    description: 'Navigate the Orbit management panel to a route path (e.g. /, /nodes, /projects, /tasks, /instances).',
                    inputSchema: [
                        'type' => 'object',
                        'properties' => [
                            'path' => [
                                'type' => 'string',
                                'description' => 'Target route path inside Orbit Web (must start with /)',
                            ],
                        ],
                        'required' => ['path'],
                    ],
                ),
            ],
        );
    }

    private function resolveOrbitWebUrl(): string
    {
        $webUrl = Config::get('orbit.web_url');

        if (is_string($webUrl) && trim($webUrl) !== '') {
            return rtrim(trim($webUrl), '/');
        }

        $appUrl = Config::get('app.url');

        if (is_string($appUrl) && trim($appUrl) !== '') {
            return rtrim(trim($appUrl), '/');
        }

        $verifyOrigin = Config::get('orbit.gateway_verify_origin');

        if (is_string($verifyOrigin) && trim($verifyOrigin) !== '') {
            return rtrim(trim($verifyOrigin), '/');
        }

        return 'https://gateway.orbit';
    }

    /** @return list<ConnPanelData> */
    private function configuredPanels(): array
    {
        $raw = Config::get('orbit.conn_panels', []);

        if (is_string($raw)) {
            $trimmed = trim($raw);
            $raw = $trimmed === '' ? [] : json_decode($trimmed, associative: true);
        }

        if (! is_array($raw)) {
            return [];
        }

        $panels = [];

        foreach ($raw as $entry) {
            if (! is_array($entry)) {
                continue;
            }

            $panel = $this->normalizePanel($entry);

            if ($panel !== null) {
                $panels[] = $panel;
            }
        }

        return $panels;
    }

    /**
     * @param  array<mixed, mixed>  $entry
     */
    private function normalizePanel(array $entry): ?ConnPanelData
    {
        $id = $entry['id'] ?? null;
        $name = $entry['name'] ?? null;
        $url = $entry['url'] ?? null;

        if (! is_string($id) || trim($id) === '' || ! is_string($name) || trim($name) === '' || ! is_string($url) || trim($url) === '') {
            return null;
        }

        $icon = $entry['icon'] ?? 'globe';
        $needsProject = $entry['needsProject'] ?? false;
        $rawTools = $entry['tools'] ?? [];

        return new ConnPanelData(
            id: trim($id),
            name: trim($name),
            icon: is_string($icon) && trim($icon) !== '' ? trim($icon) : 'globe',
            url: rtrim(trim($url), '/'),
            needsProject: is_bool($needsProject) ? $needsProject : false,
            tools: is_array($rawTools) ? $this->normalizeTools($rawTools) : [],
        );
    }

    /**
     * @param  array<mixed, mixed>  $rawTools
     * @return list<ConnPanelToolData>
     */
    private function normalizeTools(array $rawTools): array
    {
        $tools = [];

        foreach ($rawTools as $entry) {
            if (! is_array($entry)) {
                continue;
            }

            $name = $entry['name'] ?? null;
            $description = $entry['description'] ?? '';
            $inputSchema = $entry['inputSchema'] ?? ['type' => 'object', 'properties' => []];

            if (! is_string($name) || trim($name) === '') {
                continue;
            }

            $schema = ['type' => 'object', 'properties' => []];

            if (is_array($inputSchema)) {
                $normalizedSchema = [];
                foreach ($inputSchema as $key => $value) {
                    if (is_string($key)) {
                        $normalizedSchema[$key] = $value;
                    }
                }
                if ($normalizedSchema !== []) {
                    $schema = $normalizedSchema;
                }
            }

            $tools[] = new ConnPanelToolData(
                name: trim($name),
                description: is_string($description) ? $description : '',
                inputSchema: $schema,
            );
        }

        return $tools;
    }
}

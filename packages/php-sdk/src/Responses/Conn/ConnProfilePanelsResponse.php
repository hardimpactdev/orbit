<?php

declare(strict_types=1);

namespace Orbit\Sdk\Responses\Conn;

use InvalidArgumentException;

final readonly class ConnProfilePanelsResponse
{
    /** @param list<array{id: string, driver: string, ...}> $items */
    private function __construct(public array $items, public ?int $version, public string $requestId) {}

    /** @param array<string, mixed> $data */
    public static function fromList(array $data, string $requestId): self
    {
        $items = $data['items'] ?? null;
        if (! is_array($items) || ! array_is_list($items) || ! array_key_exists('version', $data)
            || ($data['version'] !== null && ! is_int($data['version']))) {
            throw new InvalidArgumentException('Invalid Conn profile panel list.');
        }
        $panels = [];
        foreach ($items as $item) {
            if (! is_array($item) || ! is_string($item['id'] ?? null) || ! is_string($item['driver'] ?? null)) {
                throw new InvalidArgumentException('Invalid Conn profile panel item.');
            }
            $panels[] = $item;
        }

        return new self($panels, $data['version'], $requestId);
    }

    /** @param array<string, mixed> $data */
    public static function fromSettings(array $data, string $requestId): self
    {
        $settings = $data['settings'] ?? null;
        $sections = $data['sections'] ?? null;
        $panels = is_array($settings) ? ($settings['panels'] ?? null) : null;
        $meta = is_array($sections) ? ($sections['panels'] ?? null) : null;
        if (! is_array($panels) || ! is_array($meta) || ! is_int($meta['version'] ?? null)) {
            throw new InvalidArgumentException('Invalid Conn profile panels in settings.');
        }

        return self::fromList(['items' => $panels['items'] ?? null, 'version' => $meta['version']], $requestId);
    }
}

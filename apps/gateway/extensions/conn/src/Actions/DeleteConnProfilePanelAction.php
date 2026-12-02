<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;

/**
 * Atomically deletes one synced panel from a profile's `panels` section under the profile row lock,
 * delegating persistence, versioning, and realtime events to {@see ApplyConnProfileSectionsAction}.
 */
final readonly class DeleteConnProfilePanelAction
{
    public function __construct(private ApplyConnProfileSectionsAction $apply) {}

    public function execute(ConnProfile $profile, Node $caller, string $panelId): ConnProfile
    {
        return DB::transaction(function () use ($profile, $caller, $panelId): ConnProfile {
            $locked = ConnProfile::query()->lockForUpdate()->findOrFail($profile->id);
            $existing = $locked->settings[ConnProfileSections::Panels] ?? null;
            $schema = is_array($existing) && is_int($existing['schema'] ?? null) ? $existing['schema'] : 1;
            $items = is_array($existing) && is_array($existing['items'] ?? null) ? array_values($existing['items']) : [];

            $remaining = [];
            $found = false;

            foreach ($items as $item) {
                if (is_array($item) && ($item['id'] ?? null) === $panelId) {
                    $found = true;

                    continue;
                }

                $remaining[] = $item;
            }

            if (! $found) {
                throw new ResourceOperationException(
                    'conn.panel_not_found',
                    "Panel '{$panelId}' was not found on this profile.",
                    404,
                );
            }

            $nextPanels = ['schema' => $schema, 'items' => $remaining];

            return $this->apply->execute($locked, $caller, [ConnProfileSections::Panels => $nextPanels]);
        });
    }
}

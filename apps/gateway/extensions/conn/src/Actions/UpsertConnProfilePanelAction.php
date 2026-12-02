<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Models\Node;
use Illuminate\Support\Facades\DB;
use Illuminate\Validation\ValidationException;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Models\ConnProfile;

/**
 * Atomically upserts one synced panel in a profile's `panels` section under the profile row lock,
 * delegating persistence, versioning, limit checks, and realtime events to {@see ApplyConnProfileSectionsAction}.
 */
final readonly class UpsertConnProfilePanelAction
{
    public function __construct(private ApplyConnProfileSectionsAction $apply) {}

    /**
     * @param  array<string, mixed>  $panel
     */
    public function execute(ConnProfile $profile, Node $caller, string $panelId, array $panel): ConnProfile
    {
        return DB::transaction(function () use ($profile, $caller, $panelId, $panel): ConnProfile {
            $locked = ConnProfile::query()->lockForUpdate()->findOrFail($profile->id);
            $existing = $locked->settings[ConnProfileSections::Panels] ?? null;
            $schema = is_array($existing) && is_int($existing['schema'] ?? null) ? $existing['schema'] : 1;
            $items = is_array($existing) && is_array($existing['items'] ?? null) ? array_values($existing['items']) : [];

            $panel['id'] = $panelId;
            $replaced = false;

            foreach ($items as $index => $item) {
                if (is_array($item) && ($item['id'] ?? null) === $panelId) {
                    $items[$index] = $panel;
                    $replaced = true;
                    break;
                }
            }

            if (! $replaced) {
                $items[] = $panel;
            }

            if (count($items) > ConnProfileSections::MaxPanels) {
                throw ValidationException::withMessages([
                    'panels' => ['A profile holds at most '.ConnProfileSections::MaxPanels.' panels.'],
                ]);
            }

            $nextPanels = ['schema' => $schema, 'items' => $items];

            if (ConnProfileSections::encodedSize($nextPanels) > ConnProfileSections::MaxPanelsBytes) {
                throw ValidationException::withMessages([
                    'panels' => ['The section is larger than '.(ConnProfileSections::MaxPanelsBytes / 1024).' KB.'],
                ]);
            }

            return $this->apply->execute($locked, $caller, [ConnProfileSections::Panels => $nextPanels]);
        });
    }
}

<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Infrastructure;

use App\Domain\Activity\ActivityInputRedaction;
use Closure;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use Orbit\Extensions\Conn\Http\Requests\ConnPanelRules;

/** Keeps admin sessions, APNs tokens, settings documents and thread titles out of Activity ([Activity](/cli/activity)). */
final readonly class ConnActivityInputRedaction implements ActivityInputRedaction
{
    public function commands(): array
    {
        return [
            'conn:environment:register',
            'conn:profile:settings:update',
            'conn:profile:settings:patch',
            'conn:profile:panel:upsert',
            'conn:profile:panel:delete',
            'conn:thread:record',
            'conn:me:push-device:upsert',
            'conn:attention:record',
            'conn:push-credentials:set',
        ];
    }

    public function input(string $command, Closure $input): array
    {
        $values = $input();

        if ($command === 'conn:environment:register') {
            // The admin session never enters Activity.
            return array_intersect_key($values, array_flip(['environment_id', 'label', 'url']));
        }
        if ($command === 'conn:thread:record') {
            // A title can name a customer, a bug or a secret: the index keeps it, Activity does not.
            return array_intersect_key($values, ['thread_id' => true]);
        }
        if ($command === 'conn:me:push-device:upsert') {
            // The APNs device token never enters Activity.
            return array_intersect_key($values, array_flip([
                'device_id', 'apns_environment', 'bundle_id', 'app_version', 'ios_version', 'locale', 'preferences',
            ]));
        }
        if ($command === 'conn:attention:record') {
            // The thread title never enters Activity.
            return array_intersect_key($values, array_flip([
                'event_id', 'type', 'kind', 'environment_id', 'thread_id', 'request_id', 'occurred_at',
            ]));
        }
        if ($command === 'conn:push-credentials:set') {
            // The APNs .p8 private key never enters Activity.
            return array_intersect_key($values, array_flip(['key_id', 'team_id']));
        }
        if ($command === 'conn:profile:panel:upsert' || $command === 'conn:profile:panel:delete') {
            $panelId = $command === 'conn:profile:panel:upsert' ? data_get($values, 'item.id') : request()->route('panel_id');

            return [
                ...(is_string($panelId) && preg_match(ConnPanelRules::Id, $panelId) === 1 ? ['panel_id' => $panelId] : []),
                'action' => $command === 'conn:profile:panel:upsert' ? 'upsert' : 'delete',
            ];
        }

        return $this->settingsInput($command, $values);
    }

    /**
     * A settings document holds workspace pictures, themes, and device values. Activity keeps the section
     * names and the versions the client sent, and nothing of the sections themselves.
     *
     * @param  array<array-key, mixed>  $input
     * @return array<string, mixed>
     */
    private function settingsInput(string $command, array $input): array
    {
        if ($command === 'conn:profile:settings:update') {
            $settings = $input['settings'] ?? null;

            return [
                ...array_intersect_key($input, ['version' => true]),
                'sections' => is_array($settings) ? array_values(array_intersect(array_keys($settings), ['workspaces', 'appearance', 'devices'])) : [],
            ];
        }

        $sections = $input['sections'] ?? null;
        $versions = [];

        foreach (is_array($sections) ? $sections : [] as $name => $change) {
            if (is_string($name) && ConnProfileSections::isKnown($name) && is_array($change) && is_int($change['version'] ?? null)) {
                $versions[$name] = $change['version'];
            }
        }

        return ['sections' => $versions];
    }
}

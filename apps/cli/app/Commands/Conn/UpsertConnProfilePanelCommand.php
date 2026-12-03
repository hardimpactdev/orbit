<?php

declare(strict_types=1);

namespace App\Commands\Conn;

use Orbit\Sdk\Requests\Conn\UpsertConnProfilePanelRequest;

final class UpsertConnProfilePanelCommand extends ConnProfilePanelCommand
{
    #[\Override]
    protected $signature = 'conn:profile:panel:upsert
        {profile : Conn profile name or numeric ID}
        {item : Panel item as a JSON object}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'Insert or replace a panel in a Conn profile';

    protected function panelRequest(string $profile): ?UpsertConnProfilePanelRequest
    {
        $item = json_decode((string) $this->argument('item'));
        if (! $item instanceof \stdClass) {
            $this->renderGatewayFailure('conn.panel_invalid', 'Supply the panel item as a JSON object.');

            return null;
        }

        return new UpsertConnProfilePanelRequest($profile, $item);
    }
}

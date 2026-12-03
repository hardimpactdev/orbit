<?php

declare(strict_types=1);

namespace App\Commands\Conn;

use Orbit\Sdk\Requests\Conn\DeleteConnProfilePanelRequest;

final class DeleteConnProfilePanelCommand extends ConnProfilePanelCommand
{
    #[\Override]
    protected $signature = 'conn:profile:panel:delete
        {profile : Conn profile name or numeric ID}
        {panel_id : Panel ID}
        {--yes : Confirm removal}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'Remove a panel from a Conn profile';

    protected function panelRequest(string $profile): ?DeleteConnProfilePanelRequest
    {
        $panelId = (string) $this->argument('panel_id');
        if (trim($panelId) === '') {
            $this->renderGatewayFailure('conn.panel_id_required', 'Supply the panel ID.');

            return null;
        }
        if (! $this->confirmAction("Remove panel {$panelId} from profile {$profile}?", 'Panel removal cancelled.')) {
            return null;
        }

        return new DeleteConnProfilePanelRequest($profile, $panelId);
    }
}

<?php

declare(strict_types=1);

namespace App\Commands\Conn;

use Orbit\Sdk\Requests\Conn\ListConnProfilePanelsRequest;

final class ListConnProfilePanelsCommand extends ConnProfilePanelCommand
{
    #[\Override]
    protected $signature = 'conn:profile:panel:list
        {profile : Conn profile name or numeric ID}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'List the panels in a Conn profile';

    protected function panelRequest(string $profile): ListConnProfilePanelsRequest
    {
        return new ListConnProfilePanelsRequest($profile);
    }
}

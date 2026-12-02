<?php

declare(strict_types=1);

namespace App\Commands\Conn;

use App\Commands\GatewayCommand;
use App\Repositories\GatewayConfigRepository;
use App\Services\GatewayConnectorFactory;
use App\Support\Console\ConsoleWriter;
use App\Support\GatedExtensionCommand;
use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Conn\ConnProfilePanelsResponse;

abstract class ConnProfilePanelCommand extends GatewayCommand implements GatedExtensionCommand
{
    public function extensionSlug(): string
    {
        return 'conn';
    }

    abstract protected function panelRequest(string $profile): ?GatewayRequest;

    public function handle(GatewayConfigRepository $repository, GatewayConnectorFactory $factory): int
    {
        $profile = (string) $this->argument('profile');
        if (trim($profile) === '') {
            return $this->renderGatewayFailure('conn.profile_required', 'Supply a profile name or numeric ID.');
        }
        $request = $this->panelRequest($profile);
        if ($request === null) {
            return self::FAILURE;
        }
        $connector = $this->gatewayConnector($repository, $factory);
        if ($connector === null) {
            return self::FAILURE;
        }
        $response = $this->send($connector, $request, ConnProfilePanelsResponse::class);
        if (! $response instanceof ConnProfilePanelsResponse) {
            return self::FAILURE;
        }
        if ($this->option('json') === true) {
            $this->writeJson(['items' => $response->items, 'version' => $response->version]);

            return self::SUCCESS;
        }

        $rows = [];
        foreach ($response->items as $item) {
            $rows[] = [$item['id'], $item['driver'], is_string($item['name'] ?? null) ? $item['name'] : ''];
        }
        ConsoleWriter::write($this->output, $this->humanRenderer()->table(['ID', 'Driver', 'Name'], $rows, 'No panels.'));
        $this->writeHumanMessage('Section version: '.($response->version ?? 'unwritten'));

        return self::SUCCESS;
    }
}

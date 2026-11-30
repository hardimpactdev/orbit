<?php

declare(strict_types=1);

namespace App\Actions\Nodes;

use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Models\Node;

/**
 * Records the `clients` input of a Node's `agent` role (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r3-clients-input-and-client-profile):
 * the CLIs the routed client converge installs and wires to the AI router. An empty list selects every routed one again.
 */
final readonly class RecordAgentClientsAction
{
    /** The Node setting the routed client mapping reads (RoutedAgentClients::selected). */
    public const string Setting = 'agent.clients';

    public function __construct(private SettingRepository $settings) {}

    /** @param list<string> $clients */
    public function execute(Node $node, array $clients): void
    {
        $scope = new SettingScope(SettingScopeType::Node, $node->id);
        if ($clients === []) {
            $this->settings->delete($scope, self::Setting);

            return;
        }
        $this->settings->put($scope, self::Setting, json_encode(array_values(array_unique($clients)), JSON_THROW_ON_ERROR), SettingValueProtection::Plain);
    }
}

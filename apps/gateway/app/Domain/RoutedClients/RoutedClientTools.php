<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

use App\Actions\Tools\StartToolOperationAction;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\ToolOperation;
use App\Domain\Tools\ToolPolicy;
use App\Domain\Tools\ToolStatus;
use App\Models\Node;
use App\Models\Tool;

/**
 * The CLIs of an agent Node's client profile as ORB-6246 Tool memberships (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r4-cli-installs):
 * each CLI with a Tool manager gets its Tool at the recipe's version, through `tool.install` or `tool.update`, which the Tool
 * converge keeps; a `release` Tool's own phase keeps it. A CLI the recipe does not pin is left out. Its Tool stays when its provider leaves the router: only the Conn instance
 * is disabled.
 */
final readonly class RoutedClientTools
{
    public function __construct(private StartToolOperationAction $tools, private ToolPolicy $policy) {}

    /**
     * Starts the Tool operation of each CLI whose membership is missing, failed, or desires or links another version, and names the
     * CLIs still waiting for a verified install: the instances name a CLI only once its Tool is installed at the version it desires.
     * In file mode the catalog sets the version, so the request names none; a catalog that names another version than the recipe, or
     * none, is a policy conflict, which the CLI's name reports and no operation follows.
     *
     * @return array{started: list<string>, busy: list<string>, waiting: list<string>, conflicts: list<string>}
     */
    public function converge(Node $node, RoutedClientProfile $profile): array
    {
        $active = $this->policy->active();
        $file = $active->mode === 'file';
        $started = [];
        $busy = [];
        $waiting = [];
        $conflicts = [];
        foreach ($profile->clis as $cli) {
            if ($cli['version'] === null) {
                continue;
            }
            if ($file && $active->definition($cli['manager'], $cli['package'])?->version !== $cli['version']) {
                $conflicts[] = $cli['bin'];

                continue;
            }
            $tool = Tool::query()->where('node_id', $node->id)->where('package', $cli['package'])->whereRelation('manager', 'name', $cli['manager'])->first();
            $verb = match (true) {
                $tool === null => 'install',
                $tool->status === ToolStatus::Failed && in_array($tool->failed_operation, [ToolOperation::Install, ToolOperation::Update], true) => $tool->failed_operation->value,
                $tool->status === ToolStatus::Installed && ($tool->desired_version !== $cli['version'] || $tool->installed_version !== $cli['version']) => 'update',
                default => null,
            };
            if ($verb === null) {
                if ($tool->status !== ToolStatus::Installed || $tool->installed_version !== $tool->desired_version) {
                    $waiting[] = $cli['bin'];
                }

                continue;
            }
            try {
                $this->tools->execute($verb, $node->id, $cli['manager'], $cli['package'], null, $tool, version: $file ? null : $cli['version']);
                $started[] = $cli['bin'];
            } catch (ResourceOperationException $error) {
                // One Tool operation per Node and manager runs at a time; the next pass starts the rest.
                if ($error->errorCode !== 'operation.target_busy') {
                    throw $error;
                }
                $busy[] = $cli['bin'];
            }
        }

        return ['started' => $started, 'busy' => $busy, 'waiting' => $waiting, 'conflicts' => $conflicts];
    }
}

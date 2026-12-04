<?php

declare(strict_types=1);

namespace App\Domain\Firewall;

use App\Infrastructure\Firewall\NodeFirewallDesiredRules;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\FirewallRule;

/** Capture complete public intent before the native run starts. */
final readonly class FirewallMutationInput
{
    public function __construct(private SwampSshExecutionInput $ssh) {}

    /** @return array<string,mixed> */
    public function capture(FirewallRule $rule, bool $removing = false): array
    {
        $rule->loadMissing('node');
        $intent = ['node_id' => $rule->node_id, 'action' => $rule->action->value, 'port' => $rule->port,
            'protocol' => $rule->protocol, 'source' => $rule->source, 'comment' => $rule->comment()];
        $intent['retain'] = false;
        if ($removing) {
            $unowned = array_fill_keys($rule->protocols(), true);
            foreach (app(NodeFirewallDesiredRules::class)->forNode($rule->node) as $other) {
                $shape = $other->shape;
                if ($shape->action === $rule->action->value && $shape->source === $rule->source && $shape->port === $rule->port
                    && $shape->direction === 'in' && $shape->destination === 'any' && $shape->inInterface === null && $shape->outInterface === null) {
                    unset($unowned[$shape->protocol]);
                }
            }
            // Narrow a partial removal so both executors can use the same boolean retain field.
            if ($rule->protocol === 'any' && count($unowned) === 1) {
                $intent['protocol'] = array_key_first($unowned);
            }
            $intent['retain'] = $unowned === [];
        }

        return ['ssh' => $this->ssh->forNode($rule->node), 'rule' => $intent, 'ensure' => $removing ? 'absent' : 'present'];
    }
}

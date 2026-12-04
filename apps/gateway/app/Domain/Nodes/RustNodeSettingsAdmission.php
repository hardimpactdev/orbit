<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;

final readonly class RustNodeSettingsAdmission
{
    public const string Kind = 'node.update';

    public function __construct(private RustReceiptPlan $worker, private ManagedNodeEligibility $eligibility) {}

    /** @return array<string, array<string, mixed>>|null */
    public function plan(Node $node, string $root, ManagedUserAccount $account): ?array
    {
        if (! $this->eligibility->allows($node)
            || ! $this->worker->available(self::Kind, $node->id, ['account.read', 'file.ensure', 'file.read'], [])) {
            return null;
        }
        $requests = ['account' => ['account.read', ['user' => $account->user]]];
        $parent = dirname($root);
        while ($parent !== '/') {
            $requests['parent-'.$parent] = ['file.read', ['path' => $parent]];
            $parent = dirname($parent);
        }
        $observed = $this->worker->read($node->id, $requests);
        $identity = $observed['account'] ?? [];
        if (($identity['state'] ?? null) !== 'present'
            || ($identity['user'] ?? null) !== $account->user
            || ($identity['group'] ?? null) !== $account->group
            || ($identity['home'] ?? null) !== $account->home
            || ! is_int($identity['uid'] ?? null)
            || ! is_int($identity['gid'] ?? null)) {
            return null;
        }

        $steps = [];
        foreach (array_reverse($requests, true) as $key => [$action, $input]) {
            if ($key === 'account') {
                $steps['verify-account'] = ['action' => $action, 'input' => $input, 'expect' => $identity];

                continue;
            }
            $metadata = $observed[$key] ?? [];
            if (($metadata['state'] ?? null) !== 'present' || ($metadata['type'] ?? null) !== 'directory'
                || ($metadata['uid'] ?? null) !== 0 || ! in_array($metadata['mode'] ?? null, ['0755', '0750', '0700'], true)) {
                return null;
            }
            $steps['verify-parent-'.count($steps)] = ['action' => $action, 'input' => $input,
                'expect' => array_intersect_key($metadata, array_flip(['state', 'type', 'uid', 'gid', 'mode']))];
        }
        $steps['prepare-apps-root'] = ['action' => 'file.ensure', 'input' => [
            'path' => $root, 'state' => 'directory',
            'owner' => ['user' => $account->user, 'group' => $account->group, 'mode' => '0755'],
        ]];
        $steps['verify-apps-root'] = ['action' => 'file.read', 'input' => ['path' => $root], 'expect' => [
            'state' => 'present', 'type' => 'directory', 'mode' => '0755',
            'uid' => $identity['uid'], 'gid' => $identity['gid'],
        ]];

        return $steps;
    }

    public static function held(int $node): bool
    {
        return Operation::query()->where('node_id', $node)->where('kind', self::Kind)
            ->whereNotNull('lock_key')->where('state->engine->receipt_plan->kind', self::Kind)->exists();
    }
}

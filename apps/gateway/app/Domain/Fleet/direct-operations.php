<?php

declare(strict_types=1);

use App\Domain\Fleet\FleetRebootGitHubTokens;
use App\Domain\Fleet\FleetRebootProjection;
use App\Domain\Fleet\FleetReleaseProjection;
use App\Domain\Fleet\PeerDnsProjection;

return [
    'fleet.rollout' => [
        'workflow' => 'operation-fleet-rollout',
        'projection' => FleetReleaseProjection::class,
        'workflow_inputs' => true,
        'terminal_result' => ['job' => 'finish', 'step' => 'finish', 'native' => true, 'captures' => [
            'nodes' => ['job' => 'finish', 'step' => 'finish', 'field' => 'nodes'],
            'error_code' => ['job' => 'finish', 'step' => 'finish', 'field' => 'error_code'],
        ]],
    ],
    'fleet.reboot' => [
        'workflow' => 'operation-fleet-reboot',
        'projection' => FleetRebootProjection::class,
        'workflow_inputs' => true,
        'terminal_result' => ['job' => 'pass', 'step' => 'Report the pass', 'data' => 'fleet-reboot-report'],
        'github_token_issuer' => FleetRebootGitHubTokens::class,
        'execution_copies' => [['vault' => 'orbit-control-inputs', 'key_pattern' => '^fleet-reboot-github-operation-[1-9][0-9]*$']],
    ],
    // fleet:cli:converge runs only on the Gateway engine over NATS and each Node's executor (AdmitFleetCliAction binds a
    // receipt plan; the workflow file is gone and no admission starts Swamp). The entry declares the kind and its receipt
    // projection, and still settles a run Swamp started before this change.
    'fleet.cli_converge' => [
        'workflow' => 'operation-fleet-cli-converge',
        'projection' => FleetReleaseProjection::class,
        'workflow_inputs' => true,
        'terminal_result' => ['job' => 'finish', 'step' => 'finish', 'native' => true, 'captures' => [
            'nodes' => ['job' => 'finish', 'step' => 'finish', 'field' => 'nodes'],
            'error_code' => ['job' => 'finish', 'step' => 'finish', 'field' => 'error_code'],
        ]],
    ],
    'fleet.peer_dns' => [
        'workflow' => 'operation-fleet-peer-dns',
        'projection' => PeerDnsProjection::class,
        'workflow_inputs' => true,
        'terminal_result' => ['job' => 'dns', 'step' => 'Check resolution', 'native' => true],
    ],

];

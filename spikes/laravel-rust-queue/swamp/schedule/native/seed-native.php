<?php

declare(strict_types=1);

use App\Domain\NodeFacts\NodeFactKind;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\NodeFact;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$view = app(CacheAgentStateView::class);
$view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);
$view->putSubscriber(true, true, 1);
NodeFact::query()->create([
    'node_id' => 2, 'kind' => NodeFactKind::Accounts, 'subject' => '',
    'digest' => str_repeat('a', 64), 'observed_at' => now(), 'received_at' => now(),
    'data' => ['accounts' => [['user' => 'orbit', 'group' => 'orbit', 'home' => '/home/orbit', 'shell' => '/bin/bash']]],
]);

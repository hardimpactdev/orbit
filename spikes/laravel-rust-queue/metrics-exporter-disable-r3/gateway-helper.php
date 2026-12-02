<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Domain\Metrics\ExporterPreferenceRepository;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Swamp\SwampRunSubscriber;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;

require_once getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

switch ($argv[1]) {
    case 'preference':
        echo json_encode([
            'preference' => app(ExporterPreferenceRepository::class)->get(2)?->value,
            'managed' => app(ManagedNodeEligibility::class)->allows(Node::findOrFail(2)),
            'metrics_assignments' => Illuminate\Support\Facades\DB::table('node_roles')->where('role', 'metrics')->count(),
            'in_flight_metrics' => Operation::whereIn('kind', ['metrics.enable', 'metrics.disable'])
                ->whereNotIn('status', ['succeeded', 'failed', 'cancelled'])->count(),
        ], JSON_THROW_ON_ERROR)."\n";
        break;
    case 'bus-seed':
        $seed = NatsCredentials::newSeed();
        file_put_contents($argv[2].'/account', $seed);
        file_put_contents($argv[2].'/user', NatsCredentials::userSeed($seed, 'gateway'));
        break;
    case 'bus-config':
        echo GatewayBus::config();
        break;
    case 'jetstream':
        $client = EngineBus::connect(false);
        $reply = $client->dispatch('$JS.API.CONSUMER.INFO.ENGINE.gateway-engine', '');
        $data = json_decode((string) $reply->body, true, flags: JSON_THROW_ON_ERROR);
        echo json_encode(array_intersect_key($data, array_flip(['delivered', 'ack_floor',
            'num_ack_pending', 'num_redelivered', 'num_pending'])), JSON_THROW_ON_ERROR)."\n";
        break;
    case 'watch':
        $subscriber = app(SwampRunSubscriber::class);
        $until = microtime(true) + 60;
        try {
            do {
                $subscriber->follow(1);
                $subscriber->pass();
                if (Operation::find(1)?->status->terminal()) {
                    break;
                }
                usleep(75_000);
            } while (microtime(true) < $until);
        } finally {
            $subscriber->close();
        }
        if (! Operation::find(1)?->status->terminal()) {
            throw new RuntimeException('No terminal stock projection');
        }
        break;
    default:
        exit(2);
}

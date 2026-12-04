<?php

declare(strict_types=1);

use App\Domain\Routes\ContributedPrivateHostnames;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\Routes\RoutePublicationSites;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

$gateway = dirname(__DIR__, 3).'/gateway';
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
config(['database.default' => 'sqlite', 'database.connections.sqlite.database' => ':memory:']);
DB::purge('sqlite');
DB::unprepared(file_get_contents(__DIR__.'/private-dns-publication.sql'));

$app->tag([FixturePrivateHostnames::class], ContributedPrivateHostnames::class);

final readonly class FixturePrivateHostnames implements ContributedPrivateHostnames
{
    public function hostnames(): array
    {
        return ['collector.example' => '10.44.0.6', 'disabled.example' => null];
    }
}

$base = [
    new DevelopmentSite(3, '10.44.0.3', 'app-3', '', '', null, 'shop.dev.test'),
    new DevelopmentSite(2, '10.44.0.2', 'route-1-router', '', '', null, 'shop.dev.test', upstreamAddress: '10.44.0.3'),
    new DevelopmentSite(5, '10.44.0.5', 'route-1-candidate', '', '', null, 'shop.dev.test', upstreamAddress: '10.44.0.3', secondary: true),
    new DevelopmentSite(1, '10.44.0.1', 'route-2-ingress', '', '', null, 'public.example', publicListener: true),
];
$tracking = new DevelopmentSite(5, '10.44.0.5', 'route-3-router', '', '', null, 'stats.example', analyticsUpstream: '10.44.0.6:8000');
$results = [];
foreach (['before' => $base, 'after' => [...$base, $tracking]] as $stage => $sites) {
    $results[$stage] = app(RoutePublicationSites::class)->render(collect($sites),
        static fn (): array => app(NativeRoutePublicationInput::class)->dns(Node::query()->findOrFail(1)));
}
echo json_encode($results, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR)."\n";

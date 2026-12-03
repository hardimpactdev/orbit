<?php

declare(strict_types=1);

use App\Infrastructure\Caddy\Build\CaddyContributions;
use App\Infrastructure\Caddy\Build\CaddyListenerRule;
use App\Infrastructure\Caddy\Build\CaddySite;
use App\Infrastructure\Caddy\Build\ContributedCaddySiteSource;
use App\Models\Node;
use Illuminate\Container\Container;

it('uses the registered extension sources in publication order for any node', function (): void {
    $makeSource = static fn (int $order, string $name): ContributedCaddySiteSource => new class($order, $name) implements ContributedCaddySiteSource
    {
        public function __construct(private int $priority, private string $name) {}

        public function certificateSlug(): string
        {
            return $this->name;
        }

        public function order(): int
        {
            return $this->priority;
        }

        public function sites(Node $node): array
        {
            $host = $this->name.'.test';
            $site = new CaddySite('third-party', $this->name, CaddyListenerRule::WireGuard, [$host], 8443, "{$host}:8443 { respond {$node->id} }");

            return [$site];
        }
    };
    $registry = new Container;
    foreach (['late' => 80, 'early' => 10] as $name => $order) {
        $key = 'test.caddy.extension.'.$name;
        $registry->instance($key, $makeSource($order, $name));
        $registry->tag($key, ContributedCaddySiteSource::class);
    }
    $node = new Node;
    $node->id = 41;
    $sites = array_values(array_filter(
        $registry->make(CaddyContributions::class)->sites($node),
        static fn (CaddySite $site): bool => $site->source === 'third-party',
    ));

    expect(array_column($sites, 'name'))->toBe(['early', 'late'])
        ->and(array_column($sites, 'body'))->toBe([
            'early.test:8443 { respond 41 }',
            'late.test:8443 { respond 41 }',
        ]);
});

<?php

declare(strict_types=1);

namespace App\Providers\Domains;

use App\Domain\ConnServer\ConnServerToolManager;
use App\Domain\Tools\ToolManagerRegistry;
use App\Infrastructure\Tools\AptToolManager;
use App\Infrastructure\Tools\ComposerToolManager;
use App\Infrastructure\Tools\HomebrewCaskToolManager;
use App\Infrastructure\Tools\HomebrewToolManager;
use App\Infrastructure\Tools\ReleaseToolManager;
use App\Infrastructure\Tools\ToolCommandBudget;
use App\Infrastructure\Tools\VpToolManager;
use Illuminate\Support\ServiceProvider;

final class ToolsServiceProvider extends ServiceProvider
{
    /** @var array<class-string, class-string> */
    public array $bindings = [
    ];

    public function register(): void
    {
        $this->app->singleton(ToolCommandBudget::class);
        $this->app->singleton(
            ToolManagerRegistry::class,
            static fn (): ToolManagerRegistry => new ToolManagerRegistry([
                app(AptToolManager::class),
                app(VpToolManager::class),
                app(ComposerToolManager::class),
                app(HomebrewToolManager::class),
                app(HomebrewCaskToolManager::class),
                app(ConnServerToolManager::class),
                app(ReleaseToolManager::class),
            ]),
        );
    }
}

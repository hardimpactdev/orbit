<?php

namespace App;

use Symfony\Bundle\FrameworkBundle\FrameworkBundle;
use Symfony\Bundle\FrameworkBundle\Kernel\MicroKernelTrait;
use Symfony\Component\DependencyInjection\Loader\Configurator\ContainerConfigurator;
use Symfony\Component\HttpFoundation\Response;
use Symfony\Component\HttpKernel\Kernel as BaseKernel;
use Symfony\Component\Routing\Loader\Configurator\RoutingConfigurator;

final class Kernel extends BaseKernel
{
    use MicroKernelTrait;

    public function registerBundles(): iterable
    {
        yield new FrameworkBundle();
    }

    protected function configureContainer(ContainerConfigurator $container): void
    {
        $container->extension('framework', []);
    }

    protected function configureRoutes(RoutingConfigurator $routes): void
    {
        $routes->add('orbit_proof', '/')->controller([$this, 'home'])->methods(['GET', 'HEAD']);
    }

    public function home(): Response
    {
        // The prepend PHP ran before this request, as the web SAPI saw it.
        $files = get_included_files();
        $guard = count(array_filter($files, fn (string $file): bool => basename($file) === 'orbit-bridge.php'));
        $bridge = count(array_filter($files, fn (string $file): bool => str_ends_with($file, '/bridge/prepend.php')));

        return new Response(
            '<!doctype html><html><head><title>Orbit proof</title></head><body>'
            .'<main id="orbit-proof" data-app="symfony" data-version="'.self::VERSION.'"'
            .' data-guard="'.$guard.'" data-bridge="'.$bridge.'">symfony ok</main></body></html>',
            200,
            ['Content-Type' => 'text/html; charset=UTF-8', 'Content-Security-Policy' => "default-src 'self'"],
        );
    }
}

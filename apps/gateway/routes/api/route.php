<?php

declare(strict_types=1);

use App\Http\Controllers\Api\RoutesController;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireNodeAccess;
use App\Http\Middleware\RouteRustFamily;
use Illuminate\Support\Facades\Route;

Route::middleware([
    RequireActiveWireGuardPeer::class,
    RequireNodeAccess::class,
])->group(function (): void {
    Route::get('routes', [RoutesController::class, 'index'])->name('route:list');
    Route::post('routes', [RoutesController::class, 'store'])->middleware(RouteRustFamily::class.':route')->name('route:create');
    Route::get('routes/{route}', [RoutesController::class, 'show'])
        ->whereNumber('route')
        ->name('route:show');
    Route::patch('routes/{route}', [RoutesController::class, 'update'])
        ->whereNumber('route')
        ->middleware(RouteRustFamily::class.':route')
        ->name('route:update');
    Route::put('routes/{route}/target', [RoutesController::class, 'setTarget'])
        ->whereNumber('route')
        ->middleware(RouteRustFamily::class.':route')
        ->name('route:target:set');
    Route::delete('routes/{route}/target', [RoutesController::class, 'clearTarget'])
        ->whereNumber('route')
        ->name('route:target:unset');
    Route::delete('routes/{route}', [RoutesController::class, 'destroy'])
        ->whereNumber('route')
        ->middleware(RouteRustFamily::class.':route')
        ->name('route:destroy');
});

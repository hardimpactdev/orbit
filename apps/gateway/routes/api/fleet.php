<?php

declare(strict_types=1);

use App\Http\Controllers\Api\FleetMaintenanceController;
use App\Http\Controllers\Api\FleetPeerDnsController;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireNodeAccess;
use App\Http\Middleware\RouteRustFamily;
use Illuminate\Support\Facades\Route;

Route::middleware([
    RequireActiveWireGuardPeer::class,
    RequireNodeAccess::class,
    RouteRustFamily::class.':fleet',
])->group(function (): void {
    Route::post('fleet/rollout', [FleetMaintenanceController::class, 'rollout'])->name('fleet:rollout');
    Route::post('fleet/reboot', [FleetMaintenanceController::class, 'reboot'])->name('fleet:reboot');
    Route::post('fleet/conn-server/rollout', [FleetMaintenanceController::class, 'connServer'])->name('fleet:conn-server:rollout');
    Route::post('fleet/cli/converge', [FleetMaintenanceController::class, 'cli'])->name('fleet:cli:converge');
    Route::post('fleet/nodes/{node}/peer-dns', [FleetPeerDnsController::class, 'store'])->name('fleet:peer-dns:reconcile');
});

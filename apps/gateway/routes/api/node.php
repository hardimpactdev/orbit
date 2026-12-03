<?php

declare(strict_types=1);

use App\Http\Controllers\Api\NodeAccessController;
use App\Http\Controllers\Api\NodeBaseInventoryController;
use App\Http\Controllers\Api\NodeExecutorProofController;
use App\Http\Controllers\Api\NodeFootprintsController;
use App\Http\Controllers\Api\NodeMetricsController;
use App\Http\Controllers\Api\NodeRolesController;
use App\Http\Controllers\Api\NodesController;
use App\Http\Controllers\Api\NodeSshHostKeysController;
use App\Http\Middleware\HandleOperationIdempotency;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireNodeAccess;
use App\Http\Middleware\RouteRustFamily;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Route;

Route::middleware([
    RequireActiveWireGuardPeer::class,
    RequireNodeAccess::class,
])->group(function (): void {
    Route::get('nodes', [NodesController::class, 'index'])
        ->name('node:list');
    Route::get('nodes/{node}', [NodesController::class, 'show'])
        ->name('node:show');
    Route::post('nodes/{node}/executor/proof', [NodeExecutorProofController::class, 'store'])
        ->whereNumber('node')
        ->name('node:executor:proof');
    Route::post('nodes/{node}/ssh-host-key', [NodeSshHostKeysController::class, 'store'])
        ->whereNumber('node')
        ->name('node:ssh-host-key:record');
    Route::post('nodes/{node}/ssh-access/converge', [NodeFootprintsController::class, 'sshAccess'])
        ->whereNumber('node')
        ->name('node:ssh-access:converge');
    Route::post('nodes/{node}/converge', [NodeFootprintsController::class, 'converge'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:converge');
    Route::get('nodes/{node}/roles', [NodeRolesController::class, 'index'])
        ->whereNumber('node')
        ->name('node:role:list');
    Route::post('nodes/{node}/roles', [NodeRolesController::class, 'store'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:role:add');
    Route::post('nodes/{node}/roles/{role}/relocate', [NodeRolesController::class, 'relocate'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:role:relocate');
    Route::delete('nodes/{node}/roles/{role}', [NodeRolesController::class, 'destroy'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:role:remove');
    Route::post('nodes/{node}/base-inventory', [NodeBaseInventoryController::class, 'store'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:base-inventory');
    Route::get('nodes/{node}/metrics', [NodeMetricsController::class, 'show'])
        ->name('node:metrics');
    Route::post('nodes', [NodesController::class, 'store'])
        ->name('node:add');
    Route::patch('nodes/{node}', [NodesController::class, 'update'])
        ->whereNumber('node')
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:update');
    Route::patch('nodes/{node}/wireguard-key', [NodesController::class, 'wireguardKey'])
        ->whereNumber('node')
        ->name('node:wireguard-key');
    Route::delete('nodes/{node}', [NodesController::class, 'destroy'])
        ->middleware(RouteRustFamily::class.':node')
        ->name('node:remove')
        ->missing(static fn (Request $request) => app(HandleOperationIdempotency::class)->replayRemovedNode($request));
    Route::put(
        'nodes/{servingNode}/access/{consumerNode}',
        [NodeAccessController::class, 'store'],
    )->name('node:access:add');
    Route::delete(
        'nodes/{servingNode}/access/{consumerNode}',
        [NodeAccessController::class, 'destroy'],
    )->name('node:access:remove');
});

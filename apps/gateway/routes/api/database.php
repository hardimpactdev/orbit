<?php

declare(strict_types=1);

use App\Http\Controllers\Api\DatabaseConnectionsController;
use App\Http\Controllers\Api\DatabaseServersController;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireNodeAccess;
use App\Http\Middleware\RouteRustFamily;
use Illuminate\Support\Facades\Route;

Route::middleware([
    RequireActiveWireGuardPeer::class,
    RequireNodeAccess::class,
])->group(function (): void {
    // Direct PHP admission for database creation, user creation and server creation.
    // These routes call their domain actions even when a Rust family socket is configured.
    Route::get('database-connections', [DatabaseConnectionsController::class, 'index'])
        ->middleware(RouteRustFamily::class.':database')->name('database:list');
    Route::post('database-connections', [DatabaseConnectionsController::class, 'store'])
        ->name('database:create');
    Route::get('database-connections/{database_connection}', [DatabaseConnectionsController::class, 'show'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:show');
    Route::get('database-connections/{database_connection}/users', [DatabaseConnectionsController::class, 'users'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database_user')->name('database:user:list');
    Route::post('database-connections/{database_connection}/users', [DatabaseConnectionsController::class, 'storeUser'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->name('database:user:create');
    Route::patch('database-connections/{database_connection}', [DatabaseConnectionsController::class, 'update'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:update');
    Route::delete('database-connections/{database_connection}', [DatabaseConnectionsController::class, 'destroy'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:destroy');
    Route::post('database-connections/{database_connection}/query', [DatabaseConnectionsController::class, 'query'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:query');
    Route::post('database-connections/{database_connection}/import', [DatabaseConnectionsController::class, 'import'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database_import')->name('database:import');
    Route::get('database-connections/{database_connection}/tables', [DatabaseConnectionsController::class, 'tables'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:tables');
    Route::get('database-connections/{database_connection}/schema', [DatabaseConnectionsController::class, 'schema'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database')->name('database:schema');
    Route::get('database-connections/{database_connection}/describe/{table}', [DatabaseConnectionsController::class, 'describe'])
        ->where('database_connection', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->where('table', '[A-Za-z_][A-Za-z0-9_]*')
        ->middleware(RouteRustFamily::class.':database')->name('database:describe');
    Route::get('database-servers', [DatabaseServersController::class, 'index'])
        ->middleware(RouteRustFamily::class.':database_server')->name('database:server:list');
    Route::post('database-servers', [DatabaseServersController::class, 'store'])
        ->name('database:server:create');
    Route::get('database-servers/{database_server}', [DatabaseServersController::class, 'show'])
        ->where('database_server', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database_server')->name('database:server:show');
    Route::patch('database-servers/{database_server}', [DatabaseServersController::class, 'update'])
        ->where('database_server', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database_server')->name('database:server:update');
    Route::delete('database-servers/{database_server}', [DatabaseServersController::class, 'destroy'])
        ->where('database_server', '[a-z0-9]+(?:-[a-z0-9]+)*')
        ->middleware(RouteRustFamily::class.':database_server')->name('database:server:destroy');
});

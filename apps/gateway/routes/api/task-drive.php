<?php

declare(strict_types=1);

use App\Http\Controllers\Api\TaskDriveController;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Middleware\RequireEnabledExtension;
use App\Http\Middleware\RequireNodeAccess;
use Illuminate\Support\Facades\Route;

Route::middleware([
    RequireActiveWireGuardPeer::class,
    RequireNodeAccess::class,
    RequireEnabledExtension::class.':tasks',
])->group(function (): void {
    Route::post('tasks/drive/claim', [TaskDriveController::class, 'claim'])->name('task:drive:claim');
});

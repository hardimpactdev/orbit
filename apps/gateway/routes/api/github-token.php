<?php

declare(strict_types=1);

use App\Http\Controllers\Api\InstanceGitHubTokenController;
use App\Http\Middleware\RecordCommandActivity;
use App\Http\Middleware\RequireInstanceGitHubKey;
use Illuminate\Support\Facades\Route;

// A development container's public GitHub read token through its Node's forwarder (docs/reference/development-containers.md#github-read-token).
// It accepts the container's own GitHub key from its own Node, never a Node alone: RequireActiveWireGuardPeer and RequireNodeAccess do not apply.
Route::middleware(RequireInstanceGitHubKey::class)->withoutMiddleware(RecordCommandActivity::class)
    ->get('github/token', [InstanceGitHubTokenController::class, 'show'])->name('github:token');

<?php

declare(strict_types=1);

use App\Http\Middleware\ValidateRequestBodySize;
use Illuminate\Foundation\Application;
use Illuminate\Http\Request;

define('LARAVEL_START', microtime(true));

// Determine if the application is in maintenance mode...
if (file_exists($maintenance = __DIR__.'/../storage/framework/maintenance.php')) {
    require $maintenance;
}

// Register the Composer autoloader...
require __DIR__.'/../vendor/autoload.php';

// Bootstrap Laravel and handle the request...
/** @var Application $app */
$app = require_once __DIR__.'/../bootstrap/app.php';

// A web-layer refusal keeps only the metadata needed to match and audit the command.
if (($_SERVER['ORBIT_BODY_TOO_LARGE'] ?? null) === '1' || ValidateRequestBodySize::exceedsLimit($_SERVER['CONTENT_LENGTH'] ?? null)) {
    $request = new Request(server: [...$_SERVER, 'ORBIT_BODY_TOO_LARGE' => '1'], content: '');
} else {
    $request = Request::capture();
}

$app->handleRequest($request);

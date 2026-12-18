<?php

use Illuminate\Foundation\Application;
use Illuminate\Support\Facades\Route;

Route::get('/', function () {
    // The prepend PHP ran before this request, as the web SAPI saw it.
    $files = get_included_files();
    $guard = count(array_filter($files, fn (string $file): bool => basename($file) === 'orbit-bridge.php'));
    $bridge = count(array_filter($files, fn (string $file): bool => str_ends_with($file, '/bridge/prepend.php')));

    return response(
        '<!doctype html><html><head><title>Orbit proof</title></head><body>'
        .'<main id="orbit-proof" data-app="laravel" data-version="'.Application::VERSION.'"'
        .' data-guard="'.$guard.'" data-bridge="'.$bridge.'">laravel ok</main></body></html>',
        200,
        ['Content-Type' => 'text/html; charset=UTF-8', 'Content-Security-Policy' => "default-src 'self'"],
    );
});

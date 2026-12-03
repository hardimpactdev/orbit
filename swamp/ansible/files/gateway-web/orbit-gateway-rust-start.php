<?php

declare(strict_types=1);

use App\Domain\Operations\RustGatewayRouting;
use App\Infrastructure\Engine\GatewayBus;
use Illuminate\Contracts\Console\Kernel;

try {
    $command = $argv[1] ?? '';
    if (! in_array($command, ['serve', 'engine:worker', 'check-release'], true)) {
        throw new RuntimeException('Invalid Rust Gateway service command.');
    }

    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($command === 'check-release' && RustGatewayRouting::enabledFamilies() === []) {
        echo "optional\n";
        exit(0);
    }

    $signingKey = config('orbit.executor.signing_key');
    if (! is_string($signingKey) || $signingKey === '') {
        fwrite(STDERR, "Gateway Rust needs ORBIT_EXECUTOR_SIGNING_KEY.\n");
        exit(1);
    }
    if (GatewayBus::seed() === '') {
        fwrite(STDERR, "Gateway Rust needs ORBIT_NATS_SEED.\n");
        exit(1);
    }
    if ($command === 'check-release') {
        echo "required\n";
        exit(0);
    }

    $address = GatewayBus::address();
    if ($address === null) {
        fwrite(STDERR, "Gateway Rust needs an active Gateway WireGuard address.\n");
        exit(1);
    }
    $runtime = getenv('RUNTIME_DIRECTORY');
    if ($runtime === false) {
        throw new RuntimeException('Gateway Rust runtime directory is missing.');
    }
    $peer = posix_getpwnam('orbit');
    if ($peer === false) {
        throw new RuntimeException('Gateway web worker account is missing.');
    }

    $seedFile = tempnam($runtime, 'nats-');
    if ($seedFile === false || file_put_contents($seedFile, GatewayBus::gatewaySeed(), LOCK_EX) === false
        || ! rename($seedFile, $runtime.'/nats.seed')) {
        throw new RuntimeException('Gateway bus credential could not be staged.');
    }

    $environment = getenv();
    // Public WebSocket admission receives ciphertext prepared by PHP and runs without the encryption keys.
    unset($environment['APP_KEY'], $environment['APP_PREVIOUS_KEYS']);
    $environment = array_replace($environment, [
        'DB_DATABASE' => config()->string('database.connections.sqlite.database'),
        'ORBIT_RUST_FAMILIES' => config()->string('orbit.rust_families'),
        'ORBIT_RUST_ENGINE_SOCKET' => config()->string('orbit.rust_engine_socket'),
        'ORBIT_RUST_PHP_UID' => (string) $peer['uid'],
        'ORBIT_EXECUTOR_SIGNING_KEY' => $signingKey,
        'SPIKE_NATS_URL' => 'nats://'.$address.':'.GatewayBus::port(),
        'SPIKE_NATS_SEED_FILE' => $runtime.'/nats.seed',
        'SPIKE_NATIVE_DB' => $runtime.'/native.sqlite',
    ]);
    if ($command === 'serve') {
        $environment['ORBIT_RUST_LISTEN_SOCKET'] = config()->string('orbit.rust_socket');
    } else {
        $environment['APP_KEY'] = config()->string('app.key');
        $environment['APP_PREVIOUS_KEYS'] = implode(',', config()->array('app.previous_keys'));
    }

    pcntl_exec('/usr/local/libexec/orbit-gateway-rust', [$command], $environment);
    throw new RuntimeException('Gateway Rust binary could not be executed.');
} catch (Throwable) {
    // Bootstrap exceptions can include configuration or secret contents.
    fwrite(STDERR, "Gateway Rust service could not load its Gateway configuration or start.\n");
    exit(1);
}

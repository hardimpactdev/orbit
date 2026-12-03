<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $phase, $fixture] = $argv;
if (preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) !== 1 || $base !== "/home/orbit/mig-seed-copy-$fixture") {
    exit(2);
}
umask(0077);
chdir("$base/source/apps/gateway");
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
if (config('database.default') !== 'sqlite' || DB::connection()->getDatabaseName() !== "$base/gateway.sqlite") {
    exit(2);
}

switch ($phase) {
    case 'seed':
        $signing = sodium_crypto_sign_keypair();
        file_put_contents("$base/keys/executor-key", base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents("$base/keys/executor-public", base64_encode(sodium_crypto_sign_publickey($signing))."\n");
        file_put_contents("$base/keys/nats-account", NatsCredentials::newSeed());
        break;
    case 'config':
        DB::table('nodes')->where('id', 1)->where('name', 'proof-gateway')->update(['wireguard_ip' => '10.45.0.1']);
        $config = GatewayBus::config() ?? throw new RuntimeException('Fixture bus configuration missing');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/keys/nats-worker", GatewayBus::gatewaySeed());
        break;
    case 'report':
        $target = 1000000000 + (int) hexdec(substr($fixture, 3, 7));
        $bus = app(EngineBus::class);
        $source = ['incus.instance.read', 'incus.instance.push', 'incus.remote.read', 'incus.snapshot.ensure',
            'incus.volume.read', 'incus.volume.push', 'incus.volume.snapshot.ensure'];
        $destination = ['incus.listener.read', 'incus.instance.read', 'incus.snapshot.rename',
            'incus.volume.read', 'incus.volume.snapshot.rename'];
        exit($bus->supportsNodePlan(2, $source, []) && $bus->supportsNodePlan($target, $destination, []) ? 0 : 1);
    default:
        exit(2);
}

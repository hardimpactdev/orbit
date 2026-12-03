<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $phase, $fixture] = $argv;
if (preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) !== 1 || $base !== "/var/tmp/mig-migrate-$fixture") {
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
        $config = GatewayBus::config() ?? throw new RuntimeException('Fixture bus configuration missing');
        file_put_contents("$base/nats.conf", str_replace('/var/lib/nats', "$base/jetstream", $config));
        file_put_contents("$base/keys/nats-worker", GatewayBus::gatewaySeed());
        break;
    case 'report':
        $bus = app(EngineBus::class);
        $features = ['config.caddy_staged_publication', 'archive.pack.source_identity', 'archive.unpack.new.replace_empty'];
        $actions = ['account.read', 'archive.checkout.read', 'archive.pack', 'archive.unpack.new',
            'config.apply', 'directory.create.private', 'directory.discard', 'systemd.unit.ensure', 'incus.instance.launch', 'incus.snapshot.ensure'];
        foreach ([2] as $node) {
            $missingActions = array_diff($actions, $bus->nodeTargetActions($node));
            $missingFeatures = array_diff($features, $bus->nodeFeatures($node));
            if ($missingActions !== [] || $missingFeatures !== []) {
                fprintf(STDERR, "Migrate executor %d missing %s\n", $node, implode(', ', [...$missingActions, ...$missingFeatures]));
                exit(1);
            }
        }
        exit(0);
    default:
        exit(2);
}

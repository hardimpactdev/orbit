<?php

declare(strict_types=1);

use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$base = $argv[2];
$data = $base.'/runtime-state/data';
$keys = $base.'/runtime-state/keys';
umask(0077);

switch ($argv[1]) {
    case 'keys':
        $seed = NatsCredentials::newSeed();
        file_put_contents($keys.'/nats-account', $seed);
        file_put_contents($keys.'/nats-user', NatsCredentials::userSeed($seed, 'gateway'));
        $signing = sodium_crypto_sign_keypair();
        file_put_contents($keys.'/signing-key', base64_encode(sodium_crypto_sign_secretkey($signing)));
        file_put_contents($keys.'/signing-public', base64_encode(sodium_crypto_sign_publickey($signing))."\n");
        exit;
    case 'nats':
        Node::query()->where('name', 'gateway')->update(['wireguard_ip' => $argv[3] ?? '127.0.0.4']);
        echo str_replace('/var/lib/nats', $data.'/nats', GatewayBus::config());
        exit;
    case 'report':
        $bus = app(EngineBus::class);
        $required = ['file.ensure', 'file.read'];
        if (getenv('PROOF_SCENARIO') === 'peer_dns') {
            array_push($required, 'wireguard.link.read', 'wireguard.dns_hook.ensure', 'resolved.link.ensure', 'resolved.query.read');
        }
        exit(array_diff($required, $bus->nodeTargetActions(1)) === [] && array_diff($required, $bus->nodeActions(1)) === [] ? 0 : 1);
    case 'diagnose-admission':
        try {
            app(\App\Actions\Fleet\AdmitPeerDnsAction::class)->execute(Node::query()->findOrFail(1), 'gateway');
        } catch (Throwable $error) {
            echo $error::class, ' in ', basename($error->getFile()), ':', $error->getLine(), "\n";
        }
        exit;
    case 'id':
        $id = json_decode(file_get_contents($data.'/http.json'), true, flags: JSON_THROW_ON_ERROR)['data']['id'] ?? null;
        if (! is_int($id) || $id <= 0) {
            exit(1);
        }
        echo $id;
        exit;
}

exit(2);

<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$base = getenv('PROOF_BASE');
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
        Node::query()->where('name', 'gateway')->update(['wireguard_ip' => '127.0.0.4']);
        echo str_replace('/var/lib/nats', $data.'/nats', GatewayBus::config());
        exit;
    case 'report':
        exit(in_array('file.ensure_metadata', app(MachineBus::class)->nodeFeatures(1), true) ? 0 : 1);
}

$reply = json_decode(file_get_contents($data.'/http.json'), true, flags: JSON_THROW_ON_ERROR);
$operation = Operation::query()->findOrFail($reply['data']['id']);
if ($operation->kind !== 'instance.register') {
    exit(1);
}
switch ($argv[1]) {
    case 'id':
        echo $operation->id;
        exit;
    case 'public':
        $public = json_decode(file_get_contents($data.'/public-operation.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
        exit($public['id'] === $operation->id && $public['status'] === 'succeeded'
            && ($operation->state['engine']['owner'] ?? null) === 'rust'
            && $public['result'] === $operation->result ? 0 : 1);

}
exit(2);

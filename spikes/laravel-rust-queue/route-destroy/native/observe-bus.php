<?php
use Basis\Nats\Client;
use Basis\Nats\Configuration;
use Basis\Nats\Message\Payload;

require getcwd().'/vendor/autoload.php';
$dir = getenv('ORBIT_HOME');
$public = base64_decode(trim(file_get_contents("$dir/keys/gateway.pub")), true);
$client = new Client(new Configuration(host:'10.231.0.1', port:14222, nkey:file_get_contents("$dir/keys/user"), timeout:2));
foreach (['orders', 'reads'] as $channel) {
    $client->subscribe("orbit.node.*.$channel", function (Payload $message) use ($public, $channel) {
        [$payload, $signature] = array_map(base64_decode(...), explode('.', $message->body, 2));
        $order = json_decode($payload, true, flags: JSON_THROW_ON_ERROR);
        $staged = $order['input']['caddy_publication'] ?? null;
        echo json_encode(['channel'=>$channel,'subject'=>$message->subject,
            'signed'=>sodium_crypto_sign_verify_detached($signature,$payload,$public),
            'action'=>$order['action'],'operation'=>$order['operation'],'node'=>$order['node'],
            'path'=>$order['input']['path'] ?? $staged['path'] ?? null,
            'staged_caddy'=>$staged === null ? null : array_intersect_key($staged, array_flip(['guard','owner','replace','validator_user','unit'])),
            'link_revision'=>$order['input']['link_revision'] ?? false,'range'=>$order['input']['content'] ?? null,'at_ms'=>(int) floor(microtime(true)*1000)]).PHP_EOL;
    });
}
$client->subscribe('orbit.receipts.*', function (Payload $message) {
    $line = json_decode($message->body, true, flags: JSON_THROW_ON_ERROR)['line'];
    echo json_encode(['channel'=>'receipts', 'subject'=>$message->subject,
        ...array_intersect_key($line, array_flip(['operation','node','action','status','changes','code'])),
        'at_ms'=>(int) floor(microtime(true)*1000)]).PHP_EOL;
});
$client->ping();
touch("$dir/observer-ready");
while (true) {
    $client->process(1, reply:false);
}

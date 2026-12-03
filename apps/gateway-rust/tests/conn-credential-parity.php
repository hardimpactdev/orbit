<?php

declare(strict_types=1);

use App\Domain\Operations\OperationRequestFingerprint;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use Illuminate\Encryption\Encrypter;
use Orbit\Extensions\Conn\Models\ConnLaunchIntent;
use Orbit\Extensions\Conn\Models\ConnPairing;

require __DIR__.'/../../gateway/vendor/autoload.php';

$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$key = base64_decode($input['fixture_key'], true);
$oldKey = base64_decode($input['fixture_previous_key'], true);
$encrypter = new Encrypter($key, 'AES-256-CBC');
$encrypter->previousKeys([$oldKey]);
if (isset($input['rust_ciphertext'])) {
    ConnLaunchIntent::encryptUsing($encrypter);
    $intent = new ConnLaunchIntent;
    $intent->setRawAttributes(['request' => $input['rust_ciphertext']]);
    echo json_encode(['rollback_matches' => $intent->request === $input['private_request']], JSON_THROW_ON_ERROR);

    return;
}

$caller = new Node;
$caller->forceFill(['id' => $input['caller']]);
$inner = new OperationRequestFingerprint()->make($caller, 'conn:launch:create', [], $input['private_request'], new StartsOperation('conn.launch', bindCaller: true));
ConnPairing::encryptUsing(new Encrypter($oldKey, 'AES-256-CBC'));
$pairing = new ConnPairing(['session' => $input['session']]);
echo json_encode([
    'fingerprint' => hash_hmac('sha256', 'conn.launch:v1.1:'.$inner, $encrypter->getKey()),
    'existing_session' => $pairing->getAttributes()['session'],
], JSON_THROW_ON_ERROR);

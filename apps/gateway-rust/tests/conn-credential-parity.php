<?php

declare(strict_types=1);

use Illuminate\Encryption\Encrypter;
use Orbit\Extensions\Conn\Models\ConnPairing;

require __DIR__.'/../../gateway/vendor/autoload.php';

$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
$oldKey = base64_decode($input['fixture_previous_key'], true);

ConnPairing::encryptUsing(new Encrypter($oldKey, 'AES-256-CBC'));
$pairing = new ConnPairing(['session' => $input['session']]);
echo json_encode(['existing_session' => $pairing->getAttributes()['session']], JSON_THROW_ON_ERROR);

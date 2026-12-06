<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `renew_facts`).
//
// Reads what the Gateway holds for one Conn server and whether the admin session it stores works at the server. One JSON document
// on stdin:
//
//   {"environment": "<environment id>"}                         the server row and a check of its stored session
//   {"environment": "<id>", "after": "<ISO time>"}               also whether the stored session ends later than that time
//   {"environment": "<id>", "cleanup_seconds": <n>}              first waits up to n seconds until the cleanup that a renewal
//                                                                admits has revoked the older sessions (cleanup_completed_version
//                                                                reaches cleanup_version)
//
// The stored end keeps whole seconds, so the session's end matches it to the second. The session check reads `/.well-known/t3/environment` and `/api/auth/session` at the recorded URL with the stored session, the
// path a pairing takes. One JSON line on stdout. No session leaves this program: it prints facts only.
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Carbon;
use Orbit\Extensions\Conn\Domain\T3ServerClient;
use Orbit\Extensions\Conn\Domain\T3ServerException;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

$id = (string) $input['environment'];
$deadline = microtime(true) + (int) ($input['cleanup_seconds'] ?? 0);
do {
    $environment = ConnEnvironment::query()->where('environment_id', $id)->first();
    $cleaned = $environment instanceof ConnEnvironment && $environment->cleanup_completed_version >= $environment->cleanup_version;
    if ($cleaned || microtime(true) >= $deadline) {
        break;
    }
    usleep(500_000);
} while (true);

if (! $environment instanceof ConnEnvironment) {
    echo json_encode(['recorded' => false])."\n";
    exit(0);
}

$facts = ['recorded' => true, 'instance_id' => $environment->instance_id, 'cleanup_version' => $environment->cleanup_version,
    'cleanup_completed_version' => $environment->cleanup_completed_version, 'cleaned' => $cleaned,
    'renewal_error_code' => $environment->renewal_error_code, 'expires_at' => $environment->admin_session_expires_at->toIso8601String(),
    'server_version' => $environment->server_version];
if (isset($input['after'])) {
    $facts['ends_later'] = $environment->admin_session_expires_at->greaterThan(Carbon::parse((string) $input['after']));
}
$server = app(T3ServerClient::class);
try {
    $descriptor = $server->describe($environment->url);
    $facts['serves_environment'] = $descriptor->environmentId === $environment->environment_id;
    $session = $server->session($environment->url, (string) $environment->admin_session);
    $facts['session'] = ['accepted' => true, 'ends_as_recorded' => $session->expiresAt->getTimestamp() === $environment->admin_session_expires_at->getTimestamp()];
} catch (T3ServerException $error) {
    $facts['session'] = ['accepted' => false, 'error_code' => $error->errorCode];
}
echo json_encode($facts, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

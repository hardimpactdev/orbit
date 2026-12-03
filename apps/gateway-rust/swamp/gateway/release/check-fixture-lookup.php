<?php

declare(strict_types=1);

use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Infrastructure\GatewayReleases\GitHubArtifactWebBuild;
use App\Infrastructure\GatewayReleases\RustReleaseFacts;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

set_exception_handler(static function (Throwable $failure): never {
    fwrite(STDERR, sprintf("Fixture lookup failed with %s on line %d\n", $failure::class, $failure->getLine()));
    exit(1);
});

[, $fixture, $revision, $repository] = $argv;
$key = openssl_pkey_new(['private_key_type' => OPENSSL_KEYTYPE_RSA, 'private_key_bits' => 2048]);
if ($key === false || ! openssl_pkey_export($key, $private)) {
    throw new RuntimeException('Cannot generate the fixture GitHub App key.');
}
app(GitHubAppStore::class)->put(new GitHubAppCredentials(
    1, 'release-proof', 'Release proof', 'release-proof', 'organization', 'https://github.com/apps/release-proof', $private,
));
$gateway = Node::query()->create([
    'name' => 'deploy-proof', 'wireguard_ip' => '192.0.2.1', 'status' => 'active',
    'platform' => 'linux', 'architecture' => 'x86_64', 'public_ssh_host' => '192.0.2.1', 'user' => 'orbit',
]);
$archive = "$fixture/web-dist-$revision.zip";
$expected = [
    'repository' => $repository, 'artifact_id' => 1,
    'size' => filesize($archive), 'digest' => 'sha256:'.hash_file('sha256', $archive),
];
$facts = app(RustReleaseFacts::class);
if (app(GitHubArtifactWebBuild::class)->select($revision) !== $expected
    || $facts->listing($revision)['listing']['artifacts'][0]['digest'] !== $expected['digest']
    || $facts->run(1)['head_sha'] !== $revision
    || $facts->delivery($revision, $gateway->id)['manifest'] !== file_get_contents("$fixture/agent-assets/manifest.json")) {
    throw new RuntimeException('Release artifact facts differ from the staged fixture.');
}

echo "Stock release selection and private Rust worker facts verified against the offline origin.\n";

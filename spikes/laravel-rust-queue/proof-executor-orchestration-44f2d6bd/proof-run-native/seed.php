<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Nodes\RoleName;
use App\Models\DatabaseConnection;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

Node::withoutEvents(static function (): void {
    foreach (['fixture-gateway' => ['127.0.0.1', RoleName::Gateway], 'fixture-swamp' => ['127.0.0.2', RoleName::Swamp]] as $name => [$ip, $role]) {
        $node = Node::query()->create([
            'name' => $name, 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'status' => 'active',
            'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
        ]);
        $node->roles()->create(['role' => $role, 'status' => 'active']);
    }
});
DatabaseConnection::query()->create(['slug' => 'fixture-queue', 'driver' => 'redis', 'host' => '127.0.0.1', 'port' => 16384]);
app(ExtensionStore::class)->set('tasks', true);
$key = openssl_pkey_new(['private_key_type' => OPENSSL_KEYTYPE_RSA, 'private_key_bits' => 2048]);
if ($key === false || ! openssl_pkey_export($key, $private)) {
    throw new RuntimeException('Could not generate the isolated App credential.');
}
app(GitHubAppStore::class)->put(new GitHubAppCredentials(4225, 'proof-fixture', 'Proof fixture', 'hardimpactdev', 'organization', 'https://github.com/apps/proof-fixture', $private));

<?php

declare(strict_types=1);

use App\Actions\Gateway\BootstrapGatewayAction;
use App\Actions\Nodes\AssignRoleAction;
use App\Data\Gateway\BootstrapGatewayData;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\NodeProvisioningException;
use App\Domain\Nodes\SwampNode;
use App\Domain\Routes\RouteStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Processes\ProcessInvocation;
use App\Infrastructure\Processes\ProcessRunner;
use App\Models\Node;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Config;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

function bootstrapFixture(): array
{
    $home = sys_get_temp_dir().'/'.TestOrbitHome::Prefix.'bootstrap-'.bin2hex(random_bytes(4));
    mkdir($home, 0o700);
    Config::set('orbit.home', $home);
    $bytes = pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32);
    file_put_contents($home.'.hostkey.pub', 'ssh-ed25519 '.base64_encode($bytes)." root@fixture\n");

    // The bootstrap runs three programs. Each is answered in this process, with the exact arguments checked, so the test spends
    // no wall-clock time on a child process: on a CI runner the first exec of `ssh-keygen` and `openssl` (this is the only test
    // that runs `ssh-keygen`) took seconds and pushed the test past its 5-second limit. The CA key stays a real 4096-bit key and
    // the root certificate a real signature over it, which the action validates.
    $processes = new class($home) implements ProcessRunner
    {
        public int $keyGenerations = 0;

        public function __construct(private string $home) {}

        public function run(ProcessInvocation $invocation): CommandResult
        {
            match ($invocation->arguments[0]) {
                'ssh-keygen' => $this->sshKey($invocation->arguments),
                'openssl' => $invocation->arguments[1] === 'genrsa' ? $this->caKey($invocation->arguments) : $this->caCertificate($invocation->arguments),
                default => throw new RuntimeException('Unexpected bootstrap command: '.implode(' ', $invocation->arguments)),
            };

            return new CommandResult(0, '', '', 0, false);
        }

        /** @param list<string> $arguments */
        private function sshKey(array $arguments): void
        {
            $key = $this->home.'/ssh/id_ed25519';
            expect($arguments)->toBe(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-C', 'orbit-gateway', '-f', $key]);
            [$private, $public] = bootstrapOpenSshKey('orbit-gateway');
            // Written 0644, so the action's own chmod is what makes the private key 0600.
            file_put_contents($key, $private);
            chmod($key, 0o644);
            file_put_contents($key.'.pub', $public);
        }

        /** @param list<string> $arguments */
        private function caKey(array $arguments): void
        {
            // Prime search has unbounded runtime: use a fixed real 4096-bit key.
            expect($arguments)->toBe(['openssl', 'genrsa', '-out', $this->home.'/ca/root.key', '4096']);
            if (! copy(__DIR__.'/../../../Fixtures/gateway-bootstrap-root.key', $this->home.'/ca/root.key')) {
                throw new RuntimeException('Could not copy the test-only Gateway CA key.');
            }
            $this->keyGenerations++;
        }

        /** @param list<string> $arguments */
        private function caCertificate(array $arguments): void
        {
            $key = $this->home.'/ca/root.key';
            $certificate = $this->home.'/ca/root.pem';
            expect($arguments)->toBe([
                'openssl', 'req', '-x509', '-new', '-key', $key, '-out', $certificate, '-days', '3650', '-subj', '/CN=Orbit Root CA',
                '-addext', 'basicConstraints=critical,CA:TRUE', '-addext', 'keyUsage=critical,keyCertSign,cRLSign',
            ]);
            $configuration = $this->home.'/ca/openssl.cnf';
            file_put_contents($configuration, "[req]\ndistinguished_name = dn\n[dn]\n[ca]\n"
                ."basicConstraints = critical,CA:TRUE\nkeyUsage = critical,keyCertSign,cRLSign\n");
            $privateKey = openssl_pkey_get_private((string) file_get_contents($key));
            $options = ['config' => $configuration, 'digest_alg' => 'sha256'];
            $request = openssl_csr_new(['commonName' => 'Orbit Root CA'], $privateKey, $options);
            $signed = $request instanceof OpenSSLCertificateSigningRequest
                ? openssl_csr_sign($request, null, $privateKey, 3650, [...$options, 'x509_extensions' => 'ca'], random_int(1, PHP_INT_MAX))
                : false;
            unlink($configuration);
            if ($signed === false || ! openssl_x509_export_to_file($signed, $certificate)) {
                throw new RuntimeException('Could not sign the test Gateway root certificate.');
            }
        }
    };
    app()->instance(ProcessRunner::class, $processes);

    return [$home, 'SHA256:'.rtrim(base64_encode(hash('sha256', $bytes, true)), '='), $processes];
}

/**
 * A new ed25519 key pair in the files `ssh-keygen -N ''` writes: an unencrypted `openssh-key-v1` private key and its public line.
 *
 * @return array{string, string}
 */
function bootstrapOpenSshKey(string $comment): array
{
    $pair = sodium_crypto_sign_keypair();
    $public = sodium_crypto_sign_publickey($pair);
    $field = static fn (string $value): string => pack('N', strlen($value)).$value;
    $publicBlob = $field('ssh-ed25519').$field($public);
    $check = random_bytes(4);
    $private = $check.$check.$field('ssh-ed25519').$field($public).$field(sodium_crypto_sign_secretkey($pair)).$field($comment);
    $private .= substr("\1\2\3\4\5\6\7", 0, (8 - strlen($private) % 8) % 8);
    $body = "openssh-key-v1\0".$field('none').$field('none').$field('').pack('N', 1).$field($publicBlob).$field($private);

    return [
        "-----BEGIN OPENSSH PRIVATE KEY-----\n".chunk_split(base64_encode($body), 70, "\n")."-----END OPENSSH PRIVATE KEY-----\n",
        'ssh-ed25519 '.base64_encode($publicBlob)." {$comment}\n",
    ];
}

function bootstrapData(string $ip = '10.45.0.1', ?string $operator = null): BootstrapGatewayData
{
    return new BootstrapGatewayData(publicHost: '10.232.2.9', wireguardIp: $ip, wireguardSubnet: '10.45.0.0/24',
        wireguardEndpoint: '10.232.2.9:51820', dnsServer: $ip, domain: 'orbit', operatorIp: $operator);
}

it('records the Gateway, makes its CA and SSH key, and keeps them on a second run', function (): void {
    [$home, $fingerprint, $processes] = bootstrapFixture();
    $action = new BootstrapGatewayAction(app(AssignRoleAction::class), app(VpnSettings::class),
        app(ProcessRunner::class), app(GatewayServingHost::class), $home.'.hostkey.pub');

    $node = $action->execute(bootstrapData());

    expect($processes->keyGenerations)->toBe(1)
        ->and(openssl_pkey_get_details(openssl_pkey_get_private(file_get_contents($home.'/ca/root.key')))['bits'])->toBe(4096);
    expect($node->name)->toBe('gateway')
        ->and(SwampNode::id())->toBe($node->id)
        ->and($node->status)->toBe(LifecycleStatus::Active)
        ->and($node->wireguard_ip)->toBe('10.45.0.1')
        ->and($node->ssh_host_fingerprint)->toBe($fingerprint)
        ->and($node->roles->mapWithKeys(fn ($role): array => [$role->role->value => $role->status->value])->all())
        ->toEqual(['gateway' => 'active', 'vpn' => 'provisioning', 'swamp' => 'provisioning'])
        ->and(app(VpnSettings::class)->subnet())->toBe('10.45.0.0/24')
        ->and(fileperms($home.'/ca/root.key') & 0o777)->toBe(0o600)
        ->and(fileperms($home.'/ssh/id_ed25519') & 0o777)->toBe(0o600)
        ->and(is_file($home.'/ssh/id_ed25519.pub'))->toBeTrue()
        ->and(Route::query()->where('domain', 'swamp.orbit')->sole()->only(['node_id', 'status']))->toEqual(['node_id' => $node->id, 'status' => RouteStatus::Active])
        ->and(Route::query()->where('domain', 'swamp.orbit')->sole()->customProxy->upstream)->toBe('http://127.0.0.1:9418');
    $ca = file_get_contents($home.'/ca/root.pem');
    $key = file_get_contents($home.'/ssh/id_ed25519.pub');

    $action->execute(bootstrapData());

    expect(file_get_contents($home.'/ca/root.pem'))->toBe($ca)
        ->and(file_get_contents($home.'/ssh/id_ed25519.pub'))->toBe($key)
        ->and($processes->keyGenerations)->toBe(1)
        ->and(Node::query()->count())->toBe(1)
        ->and(Route::query()->count())->toBe(1);
});

it('refuses an address outside the WireGuard subnet before it changes anything', function (): void {
    [$home] = bootstrapFixture();
    $action = new BootstrapGatewayAction(app(AssignRoleAction::class), app(VpnSettings::class),
        app(ProcessRunner::class), app(GatewayServingHost::class), $home.'.hostkey.pub');

    expect(fn () => $action->execute(bootstrapData('10.46.0.1')))->toThrow(NodeProvisioningException::class);
    expect(Node::query()->count())->toBe(0)->and(is_dir($home.'/ca'))->toBeFalse();
});

it('records the operator without roles or key, with access to the Gateway, once', function (): void {
    [$home] = bootstrapFixture();
    $action = new BootstrapGatewayAction(app(AssignRoleAction::class), app(VpnSettings::class),
        app(ProcessRunner::class), app(GatewayServingHost::class), $home.'.hostkey.pub');

    $gateway = $action->execute(bootstrapData(operator: '10.45.0.10'));
    $action->execute(bootstrapData(operator: '10.45.0.10'));

    $operator = Node::query()->where('name', 'operator')->sole();
    expect($operator->only(['status', 'wireguard_ip', 'wireguard_public_key']))->toEqual(['status' => LifecycleStatus::Active, 'wireguard_ip' => '10.45.0.10', 'wireguard_public_key' => null])
        ->and($operator->roles()->count())->toBe(0)
        ->and($operator->accessibleNodes()->pluck('nodes.id')->all())->toBe([$gateway->id]);
});

it('refuses an operator address outside the subnet or on the Gateway', function (string $operator): void {
    [$home] = bootstrapFixture();
    $action = new BootstrapGatewayAction(app(AssignRoleAction::class), app(VpnSettings::class),
        app(ProcessRunner::class), app(GatewayServingHost::class), $home.'.hostkey.pub');

    expect(fn () => $action->execute(bootstrapData(operator: $operator)))->toThrow(NodeProvisioningException::class)
        ->and(Node::query()->count())->toBe(0);
})->with(['outside' => '10.46.0.10', 'gateway' => '10.45.0.1']);

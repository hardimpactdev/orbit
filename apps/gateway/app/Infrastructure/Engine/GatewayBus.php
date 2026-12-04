<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Nodes\RoleName;
use App\Models\Node;

/**
 * The machine bus's server on the Gateway host (ADR 0271; docs/reference/gateway-engine.md#the-machine-bus): `nats-server` with
 * JetStream accounts for the machine bus and realtime delivery. Each Gateway nkey joins its own account. Peer connections go to the auth
 * callout, which admits only an active Node's WireGuard address. The server listens on the Gateway's WireGuard address alone, so
 * the bus is never reachable from the Internet, whatever the host's firewall. The configuration holds only public keys; the seed
 * stays in the Gateway's environment. Only a Gateway with the engine's key and a WireGuard address runs it.
 */
final readonly class GatewayBus
{
    public const string ConfigPath = '/etc/nats/nats.conf';

    public const string Binary = '/usr/local/bin/nats-server';

    public const string Version = '2.15.2';

    /**
     * The service subject prefixes a WebSocket client may use. `nats` is the canonical prefix of `orbit-nats`. `relay` is a
     * temporary alias for `conn-server 0.6.6`, which opens and pulls consumers on `relay.*`; the alias mirrors every `nats.*`
     * subject. Remove it once no Node runs `conn-server 0.6.6`.
     */
    public const array ClientPrefixes = ['nats', 'relay'];

    /**
     * The account that holds the EVENTS and TARGET_NOTICES streams, and the JetStream-less account of WebSocket clients. Their
     * names, and the Gateway user derived as `gateway-relay`, predate `orbit-nats` and stay: JetStream stores streams per
     * account, so the retained streams survive an upgrade or a rollback of the Gateway and `nats-server` in either order.
     */
    public const string RealtimeAccount = 'RELAY';

    public const string RealtimeClientsAccount = 'RELAY_CLIENTS';

    /** The release tarball's SHA-256, as nats-io publishes it in the release's SHA256SUMS. */
    public const string Sha256 = '67cb8e10bc6f0c4b47f75a728529a20953dbae2a4f9a4a52ae8517d65ae303ff';

    /** The configuration, or null when the Gateway has no engine key or no WireGuard address. */
    public static function config(): ?string
    {
        $address = self::address();
        if ($address === null) {
            return null;
        }
        $gateway = self::gatewayKey();

        $realtime = NatsCredentials::publicKey(self::realtimeSeed());
        [$account, $clients] = [self::RealtimeAccount, self::RealtimeClientsAccount];
        $exports = [];
        $imports = [];
        foreach (self::ClientPrefixes as $prefix) {
            $exports[] = "{ service: \"{$prefix}.open.>\", accounts: [{$clients}] }";
            $imports[] = "{ service: { account: {$account}, subject: \"{$prefix}.open.>\" } }";
        }
        foreach (['EVENTS', 'TARGET_NOTICES', 'PROFILE_NOTICES'] as $stream) {
            foreach (['INFO' => 'singleton', 'MSG.NEXT' => 'stream'] as $operation => $response) {
                $subject = "\$JS.API.CONSUMER.{$operation}.{$stream}.*";
                $exports[] = "{ service: \"{$subject}\", accounts: [{$clients}], response_type: {$response} }";
                // nats-server 2.15.2 accepts one remote subject imported under several local subjects.
                foreach (self::ClientPrefixes as $prefix) {
                    $imports[] = "{ service: { account: {$account}, subject: \"{$subject}\" }, to: \"{$prefix}.{$operation}.{$stream}.*\" }";
                }
            }
        }

        $ws = '';
        if (($port = self::wsPort()) !== null) {
            $cert = json_encode(config('orbit.engine.nats.ws_cert'), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            $key = json_encode(config('orbit.engine.nats.ws_key'), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            $ws = "websocket { same_origin: true, listen: {$address}:{$port}, tls { cert_file: {$cert}, key_file: {$key} } }\n";
        }

        return "# Managed by Orbit: the machine bus (ADR 0271). Public keys only; the seed stays in the Gateway's environment.\n"
            .'listen: '.$address.':'.self::port()."\nserver_name: orbit-gateway\nmax_payload: 1MB\n"
            .$ws
            ."jetstream { store_dir: /var/lib/nats, max_memory_store: 64MB, max_file_store: 4GB }\n"
            ."accounts {\n  ORBIT { jetstream: enabled, users: [ { nkey: {$gateway}, allowed_connection_types: [ STANDARD ] } ] }\n"
            ."  {$account} { jetstream: enabled, users: [ { nkey: {$realtime}, allowed_connection_types: [ STANDARD ] } ], exports: [".implode(', ', $exports)."] }\n"
            ."  {$clients} { jetstream: disabled, imports: [".implode(', ', $imports)."] }\n}\n"
            ."# Every connection but the Gateway's asks the Gateway, which answers for an active Node's WireGuard address.\n"
            .'authorization { auth_callout { issuer: '.NatsCredentials::publicKey(self::calloutSeed())
            .", account: ORBIT, auth_users: [ {$gateway}, {$realtime} ] } }\n";
    }

    /** The Gateway runs the machine bus only once it holds the engine's key (`orbit:engine-keys`). */
    public static function enabled(): bool
    {
        return self::seed() !== '';
    }

    /**
     * The bus's one address, the Gateway's WireGuard address, or null without an engine key or a WireGuard address. The server
     * listens on it, the Gateway's own client connects to it, and every executor gets it.
     */
    public static function address(): ?string
    {
        if (! self::enabled()) {
            return null;
        }
        $address = Node::query()->whereHas('roles', static fn ($roles) => $roles->where('role', RoleName::Gateway->value))->value('wireguard_ip');

        return is_string($address) && $address !== '' ? $address : null;
    }

    public static function port(): int
    {
        $port = config('orbit.engine.nats.port');

        return is_int($port) ? $port : 4222;
    }

    public static function wsPort(): ?int
    {
        $cert = config('orbit.engine.nats.ws_cert');
        $key = config('orbit.engine.nats.ws_key');
        $port = config('orbit.engine.nats.ws_port');

        return self::enabled() && is_string($cert) && $cert !== '' && is_string($key) && $key !== ''
            && is_int($port) && $port > 0 && $port <= 65535 && $port !== self::port() ? $port : null;
    }

    /** The WebSocket URL of the bus for Conn clients, or null without a WebSocket listener. */
    public static function natsUrl(): ?string
    {
        $port = self::wsPort();
        $address = $port === null ? null : self::address();

        return $address === null ? null : "wss://{$address}:{$port}";
    }

    /** The account seed `ORBIT_NATS_SEED`, or '' when it is not set. */
    public static function seed(): string
    {
        $seed = config('orbit.engine.nats.seed');

        return is_string($seed) ? $seed : '';
    }

    public static function calloutSeed(): string
    {
        return self::wsPort() === null ? self::seed() : NatsCredentials::websocketCalloutSeed(self::seed());
    }

    /** The Gateway's own user seed, derived from the account seed. */
    public static function gatewaySeed(): string
    {
        return NatsCredentials::userSeed(self::seed(), 'gateway');
    }

    /** The Gateway's user seed in {@see self::RealtimeAccount}, derived under its original name (see there). */
    public static function realtimeSeed(): string
    {
        return NatsCredentials::userSeed(self::seed(), 'gateway-relay');
    }

    private static function gatewayKey(): string
    {
        return NatsCredentials::publicKey(self::gatewaySeed());
    }

    /** The server's unit. It names the configuration's digest, so a changed configuration restarts the server. */
    public static function serverUnit(string $config): string
    {
        return "[Unit]\nDescription=NATS JetStream: the Orbit machine bus (ADR 0271)\nAfter=network-online.target\nWants=network-online.target\n"
            .'# configuration sha256 '.hash('sha256', $config)."\n\n[Service]\nType=simple\nUser=nats\nGroup=nats\nStateDirectory=nats\nStateDirectoryMode=0700\n"
            .'ExecStart='.self::Binary.' -c '.self::ConfigPath."\nExecReload=/bin/kill -HUP \$MAINPID\nRestart=always\nRestartSec=2\nLimitNOFILE=65536\n\n"
            ."[Install]\nWantedBy=multi-user.target\n";
    }

    /** @return array{version: string, urls: list<string>, sha256: string, path: string, binary: string} */
    public static function artifact(): array
    {
        $tarball = 'nats-server-v'.self::Version.'-linux-amd64.tar.gz';

        return ['version' => self::Version, 'urls' => ['https://github.com/nats-io/nats-server/releases/download/v'.self::Version.'/'.$tarball],
            'sha256' => self::Sha256, 'path' => '/var/cache/orbit/'.$tarball, 'binary' => self::Binary];
    }
}

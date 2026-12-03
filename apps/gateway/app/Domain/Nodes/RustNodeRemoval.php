<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Routes\PrivateDnsPublicationNodes;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteFileGuards;
use App\Domain\Routes\RouteHostSteps;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\WireGuard\PeerDnsPolicy;
use App\Models\Node;
use App\Models\NodeRole;
use App\Support\ValidatedData;

final readonly class RustNodeRemoval
{
    public const string Kind = 'node.remove';

    public function __construct(private RustReceiptPlan $worker) {}

    /** @param array<string,mixed> $snapshot */
    public function hub(Node $node, array $snapshot): ?Node
    {
        if (! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || $snapshot['offline'] !== true || $node->status !== LifecycleStatus::Active
            || $node->ssh_host_key || $node->tld === null || $snapshot['roles'] !== [] || $snapshot['route_ids'] !== []
            || $snapshot['metrics'] !== null || $node->wireguard_public_key === null
            || NodeRole::query()->where('role', RoleName::Router)->exists()) {
            return null;
        }
        foreach (RouteExecutionProof::objects($snapshot['participants']) as $participant) {
            if ($participant['peer'] === true || $participant['routes'] === true || $participant['residue'] === true) {
                return null;
            }
        }
        $owners = PrivateDnsPublicationNodes::query()->limit(2)->get();
        $hub = $owners->first();
        if ($owners->count() !== 1 || $hub === null || $hub->id !== $snapshot['hub_id']
            || ! $this->worker->available(self::Kind, $hub->id, [
                'wireguard.key.read', 'wireguard.link.read', 'wireguard.peers.read', 'wireguard.peers.ensure',
                'file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'config.apply', 'dns.private.query',
            ], ['file.ensure.path_guard', 'systemd.unit.read_template'])) {
            return null;
        }

        return $hub;
    }

    /**
     * @param  array<string,mixed>  $intent
     * @return array<string,array<string,mixed>>|null
     */
    public function steps(Node $node, Node $hub, array $intent): ?array
    {
        $dnsWrites = RouteExecutionProof::objects($intent['dns']);
        $hubWrites = RouteExecutionProof::objects($intent['hub']);
        $hubKey = $hub->wireguard_public_key;
        $hubAddress = $hub->wireguard_ip;
        $departingKey = $node->wireguard_public_key;
        $departingAddress = $node->wireguard_ip;
        if ($intent['ssh'] !== null || $intent['peers'] !== [] || $intent['router_rules'] !== []
            || $intent['metrics_files'] !== [] || $intent['metrics_reload'] !== []
            || count($dnsWrites) !== 1 || count($hubWrites) !== 1
            || $hubKey === null || ! self::key($hubKey) || ! self::ipv4($hubAddress)
            || $departingKey === null || $departingAddress === null) {
            return null;
        }
        $peers = [];
        $addresses = [];
        foreach (Node::query()->whereKeyNot($hub->id)->whereNotNull('wireguard_public_key')->get() as $peer) {
            $peerKey = $peer->wireguard_public_key;
            $address = $peer->wireguard_ip;
            if ($peerKey === null || ! self::key($peerKey) || $address === null || ! self::ipv4($address)
                || $peerKey === $hubKey || isset($peers[$peerKey]) || isset($addresses[$address])) {
                return null;
            }
            $peers[$peerKey] = [$address.'/32'];
            $addresses[$address] = true;
        }
        if (! isset($peers[$departingKey]) || count($peers) < 2 || count($peers) > 24) {
            return null;
        }
        $remaining = $peers;
        unset($remaining[$departingKey]);

        $dns = $dnsWrites[0];
        $prior = ValidatedData::object($dns['before']);
        $desired = ValidatedData::object($dns['after']);
        $records = ValidatedData::string($prior['records']);
        $beforeCatalog = ValidatedData::string($prior['catalog']);
        $canonicalBefore = RouteFileGuards::canonicalCatalog($beforeCatalog);
        $afterCatalog = RouteFileGuards::canonicalCatalog(ValidatedData::string($desired['catalog']));
        $before = ValidatedData::object(json_decode($canonicalBefore, true, flags: JSON_THROW_ON_ERROR));
        $after = ValidatedData::object(json_decode($afterCatalog, true, flags: JSON_THROW_ON_ERROR));
        $requesters = ValidatedData::object($before['requesters']);
        unset($requesters[$departingAddress]);
        $before['requesters'] = $requesters;
        if ($dns['node_id'] !== $hub->id || $desired['records'] !== $records || $before !== $after) {
            return null;
        }
        $neighbor = null;
        foreach (explode("\n", $records) as $line) {
            if (str_starts_with($line, 'host-record='.PeerDnsPolicy::PRIVATE_PROBE.',')) {
                $neighbor = substr($line, strlen('host-record='.PeerDnsPolicy::PRIVATE_PROBE.','));
            }
        }
        if (! self::ipv4($neighbor)) {
            return null;
        }

        $catalogRead = $this->worker->read($hub->id, ['catalog' => ['file.read', ['path' => RouteHostSteps::Catalog]]]);
        $priorCatalog = $catalogRead['catalog']['sha256'] ?? null;
        if (! is_string($priorCatalog) || ! in_array($priorCatalog, array_map(static fn (string $content): string => hash('sha256', $content),
            [$beforeCatalog, RouteFileGuards::swampCatalog($beforeCatalog), $canonicalBefore]), true)) {
            return null;
        }

        $config = ValidatedData::string($hubWrites[0]['config']);
        $port = ValidatedData::integer($hubWrites[0]['port']);
        $path = NodeWireGuardHubInput::peerFile($node->id);
        $revision = ['uid' => 0, 'gid' => 0, 'mode' => '0600'];
        $peerRevision = [...$revision, 'sha256' => hash('sha256', NodeWireGuardHubInput::section($node->name, $departingKey, $departingAddress.'/32'))];
        $configRevision = [...$revision, 'sha256' => hash('sha256', $config)];
        $interface = ['interface' => 'orbit'];
        $key = ['public_key' => $hubKey];
        $link = [...$key, 'up' => true, 'listen_port' => $port, 'fwmark' => $port];
        $unit = ['unit' => 'wg-quick@orbit.service', 'budget_ms' => 30_000, 'template' => true];
        $unitReady = ['active_state' => 'active', 'unit_file_state' => 'enabled'];
        $socket = 'orbit-private-dns.socket';
        $query = ['server' => $hubAddress];
        $file = static fn (string $path): array => ['path' => $path];
        $present = static fn (array $revision): array => ['state' => 'present', 'type' => 'file', ...$revision];
        $read = static fn (string $action, array $input, array $expect): array => ['action' => $action, 'input' => $input, 'expect' => $expect, 'capture' => true];
        $write = static fn (string $action, array $input): array => ['action' => $action, 'input' => $input];
        $answer = ['rcode' => 'NOERROR', 'authoritative' => true, 'matches' => true];
        $missing = ['rcode' => 'NXDOMAIN', 'authoritative' => true, 'matches' => false];
        $departing = [...$query, 'name' => $node->tld, 'address' => $departingAddress];
        $neighborQuery = [...$query, 'name' => PeerDnsPolicy::PRIVATE_PROBE, 'address' => $neighbor];
        $observed = $this->worker->read($hub->id, [
            'neighbor' => ['dns.private.query', $neighborQuery],
            'departing' => ['dns.private.query', $departing],
        ]);
        if ($observed === null || $answer != $observed['neighbor']
            || $missing != $observed['departing']) {
            return null;
        }
        $steps = [
            'read-hub-unit' => $read('systemd.unit.read', $unit, $unitReady),
            'read-hub-key' => $read('wireguard.key.read', $file(NodeWireGuardHubInput::KeyFile), $key),
            'read-hub-link' => $read('wireguard.link.read', $interface, $link),
            'read-hub-peers' => $read('wireguard.peers.read', $interface, ['peers' => $peers]),
            'read-hub-config' => $read('file.read', $file('/etc/wireguard/orbit.conf'), $present($configRevision)),
            'read-peer-file' => $read('file.read', $file($path), $present($peerRevision)),
            'read-dns-records' => $read('file.read', $file(RouteHostSteps::Records), $present(['sha256' => hash('sha256', $records)])),
            'read-dns-catalog' => $read('file.read', $file(RouteHostSteps::Catalog), $present(['sha256' => $priorCatalog])),
            'read-neighbor-dns' => $read('dns.private.query', $neighborQuery, $answer),
            'read-departing-dns' => $read('dns.private.query', $departing, $missing),
            'ensure-hub-config' => $write('file.ensure', RouteHostSteps::plain('/etc/wireguard/orbit.conf', $config, 'root', 'root', '0600')),
            'remove-peer-file' => $write('file.ensure', $file($path)),
            'apply-hub-peers' => $write('wireguard.peers.ensure', ['departing_key' => $departingKey]),
            'verify-hub-unit' => $read('systemd.unit.read', $unit, $unitReady),
            'verify-hub-link' => $read('wireguard.link.read', $interface, $link),
            'verify-hub-peers' => $read('wireguard.peers.read', $interface, ['peers' => $remaining]),
            'verify-peer-file' => $read('file.read', $file($path), ['state' => 'absent']),
            'publish-dns' => $write('config.apply', RouteHostSteps::dns($records, $afterCatalog, hash('sha256', $records), $priorCatalog)),
            'enable-dns-listener' => $write('systemd.unit.ensure', RouteHostSteps::running($socket)),
            'verify-dns-records' => $read('file.read', $file(RouteHostSteps::Records), $present(['sha256' => hash('sha256', $records)])),
            'verify-dns-catalog' => $read('file.read', $file(RouteHostSteps::Catalog), $present(['sha256' => hash('sha256', $afterCatalog)])),
            'verify-dns-listener' => $read('systemd.unit.read', ['unit' => $socket, 'budget_ms' => 30_000], ['active_state' => 'active']),
            'verify-neighbor-dns' => $read('dns.private.query', $neighborQuery, $answer),
            'verify-departing-dns' => $read('dns.private.query', $departing, $missing),
        ];

        return array_map(static fn (array $step): array => ['node' => $hub->id, ...$step], $steps);
    }

    private static function key(?string $key): bool
    {
        return $key !== null && strlen($key) === 44 && strlen(base64_decode($key, true) ?: '') === 32
            && $key !== base64_encode(str_repeat("\0", 32));
    }

    private static function ipv4(?string $address): bool
    {
        return filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false;
    }
}

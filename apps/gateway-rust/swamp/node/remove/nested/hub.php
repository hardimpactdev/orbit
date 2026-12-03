<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeWireGuardHubInput;
use App\Domain\Routes\NativeRoutePublicationInput;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\AppDev\PrivateDnsListenerRelease;

$fixture = $argv[2];
app(VpnSettings::class)->configure('127.0.0.0/24');
$worker->forceFill(['wireguard_public_key' => trim(file_get_contents("$fixture/hub.pub"))])->saveQuietly();
$target->forceFill(['wireguard_public_key' => trim(file_get_contents("$fixture/departing.pub")), 'tld' => 'departing.orbit'])->saveQuietly();
$neighbor = $create('neighbor', '127.0.0.4');
$neighbor->forceFill(['wireguard_public_key' => trim(file_get_contents("$fixture/neighbor.pub"))])->saveQuietly();
file_put_contents("$fixture/hub.conf", NodeWireGuardHubInput::config($worker));
foreach (['departing' => $target, 'neighbor' => $neighbor] as $name => $peer) {
    file_put_contents("$fixture/$name.conf", NodeWireGuardHubInput::section($peer->name, $peer->wireguard_public_key, $peer->wireguard_ip.'/32'));
}
$dns = app(NativeRoutePublicationInput::class)->dns($worker);
file_put_contents("$fixture/records", $dns['records']);
file_put_contents("$fixture/catalog", $dns['catalog']);
foreach (PrivateDnsListenerRelease::fromGateway()->files() as $path => $content) {
    $file = "$fixture/dns-release/$path";
    if (! is_dir(dirname($file))) {
        mkdir(dirname($file), 0700, true);
    }
    file_put_contents($file, $content);
}

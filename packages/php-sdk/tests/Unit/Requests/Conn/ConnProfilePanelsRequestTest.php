<?php

declare(strict_types=1);

use Orbit\Sdk\GatewayConnector;
use Orbit\Sdk\Requests\Conn\DeleteConnProfilePanelRequest;
use Orbit\Sdk\Requests\Conn\ListConnProfilePanelsRequest;
use Orbit\Sdk\Requests\Conn\UpsertConnProfilePanelRequest;
use Orbit\Sdk\Responses\Conn\ConnProfilePanelsResponse;
use Saloon\Enums\Method;
use Saloon\Http\Faking\MockClient;
use Saloon\Http\Faking\MockResponse;

it('addresses profile panels by name and keeps extension JSON values across the transport', function (): void {
    $panel = (object) ['id' => 'radar', 'driver' => 'future', 'extra' => (object) ['0' => (object) []], 'empty' => ''];
    $list = new ListConnProfilePanelsRequest('Nick Smith');
    $put = new UpsertConnProfilePanelRequest('Nick Smith', $panel);
    $delete = new DeleteConnProfilePanelRequest('Nick Smith', 'radar');
    $path = '/api/v1/conn/profiles/Nick%20Smith/panels';
    $items = [$panel];
    $settings = ['settings' => ['panels' => ['schema' => 2, 'items' => $items]], 'sections' => ['panels' => ['version' => 2]]];
    $connector = new GatewayConnector('https://gateway.orbit', caPemPath: '/tmp/root.pem');
    $connector->withMockClient(new MockClient([
        ListConnProfilePanelsRequest::class => MockResponse::make(['data' => ['items' => [], 'version' => null]]),
        UpsertConnProfilePanelRequest::class => MockResponse::make(['data' => $settings]),
        DeleteConnProfilePanelRequest::class => MockResponse::make(['data' => ['settings' => ['panels' => ['items' => []]], 'sections' => ['panels' => ['version' => 3]]]]),
    ]));

    expect([$list->getMethod(), $list->resolveEndpoint()])->toBe([Method::GET, $path])
        ->and([$put->getMethod(), $put->resolveEndpoint(), $put->body()->all()])->toBe([Method::PUT, $path, ['item' => $panel]])
        ->and([$delete->getMethod(), $delete->resolveEndpoint()])->toBe([Method::DELETE, $path.'/radar']);
    expect($connector->send($list)->dto()->version)->toBeNull();
    $saved = $connector->send($put)->dto();
    expect($saved)->toBeInstanceOf(ConnProfilePanelsResponse::class)
        ->and(json_encode($saved->items))->toBe(json_encode($items))->and($saved->version)->toBe(2)
        ->and($connector->send($delete)->dto()->items)->toBe([]);
});

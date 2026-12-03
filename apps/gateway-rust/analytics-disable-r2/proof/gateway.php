<?php

declare(strict_types=1);

use App\Actions\Analytics\RecordAnalyticsIntentAction;
use App\Domain\Broadcasting\RecordBroadcast;
use App\Infrastructure\Engine\RustFirewallNotices;
use Illuminate\Contracts\Console\Kernel as ConsoleKernel;
use Illuminate\Contracts\Http\Kernel as HttpKernel;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;
use Psr\Http\Message\RequestInterface;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';

$evidence = getenv('ANALYTICS_FIXTURE_EVIDENCE');
$append = static function (string $file, array $row) use ($evidence): void {
    file_put_contents($evidence.'/'.$file.'.jsonl', json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
};

$observe = static function () use ($append): void {
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use ($append): void {
        if (str_starts_with($event->broadcastAs(), 'operation.')) {
            $append('notices', ['channel' => $event->broadcastOn()[0]->name, ...$event->broadcastWith()]);
        }
    });
    Process::preventStrayProcesses();
    Http::globalRequestMiddleware(static function (RequestInterface $request) use ($append): RequestInterface {
        $path = $request->getUri()->getPath();
        $append('outgoing', ['method' => $request->getMethod(), 'path' => $path]);
        if ((string) $request->getUri() !== 'http://127.0.0.1/api/v1/analytics-disable-r2') {
            throw new RuntimeException('Unexpected outgoing request in Analytics Disable proof.');
        }

        return $request;
    });
};

if (PHP_SAPI === 'cli') {
    $app->make(ConsoleKernel::class)->bootstrap();
    $observe();
    app(RustFirewallNotices::class)->relay();
    exit;
}

$kernel = $app->make(HttpKernel::class);
$kernel->bootstrap();
$observe();

$owner = (new ReflectionClass(RecordAnalyticsIntentAction::class))->getFileName();
$append('gateway', ['pid' => getmypid(), 'source' => $owner, 'sha256' => hash_file('sha256', $owner)]);

$request = Request::capture();
$response = $kernel->handle($request);
$response->send();
$kernel->terminate($request, $response);

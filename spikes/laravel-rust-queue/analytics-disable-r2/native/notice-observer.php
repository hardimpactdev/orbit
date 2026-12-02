<?php

declare(strict_types=1);

use App\Actions\Analytics\RecordAnalyticsIntentAction;
use App\Domain\Broadcasting\RecordBroadcast;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Process;
use Illuminate\Support\ServiceProvider;
use Psr\Http\Message\RequestInterface;

require_once dirname(__DIR__).'/releases/'.getenv('AR2_OWNER').'/apps/gateway/vendor/autoload.php';

final class AnalyticsDisableNoticeObserver extends ServiceProvider
{
    public function boot(): void
    {
        $append = static function (string $file, array $row): void {
            file_put_contents(getenv('ANALYTICS_FIXTURE_EVIDENCE').'/'.$file.'.jsonl',
                json_encode($row, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
        };
        $source = (new ReflectionClass(RecordAnalyticsIntentAction::class))->getFileName();
        $front = realpath($_SERVER['SCRIPT_FILENAME']);
        if ($front !== base_path('public/index.php')) {
            throw new RuntimeException('Request is outside the pinned Gateway front controller.');
        }
        $append('gateway', ['pid' => getmypid(), 'source' => $source, 'sha256' => hash_file('sha256', $source)]);
        $append('front', ['path' => $front, 'sha256' => hash_file('sha256', $front)]);
        $this->app->make('events')->listen(RecordBroadcast::class, static function (RecordBroadcast $event) use ($append): void {
            if (($event->data['kind'] ?? null) === 'analytics.disable') {
                $append('notices', ['channel' => $event->broadcastOn()[0]->name, ...$event->broadcastWith()]);
            }
        });
        Process::preventStrayProcesses();
        Http::globalRequestMiddleware(static function (RequestInterface $request) use ($append): RequestInterface {
            $append('outgoing', ['method' => $request->getMethod(), 'path' => $request->getUri()->getPath()]);
            if ((string) $request->getUri() !== 'http://127.0.0.1/api/v1/analytics-disable-r2') {
                throw new RuntimeException('Unexpected outgoing request in Analytics Disable proof.');
            }

            return $request;
        });
    }
}

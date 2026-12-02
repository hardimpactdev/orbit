<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use Illuminate\Support\ServiceProvider;

require_once getenv('FIXTURE_GATEWAY').'/vendor/autoload.php';

final class VaultRetentionNoticeObserver extends ServiceProvider
{
    public function boot(): void
    {
        $this->app->make('events')->listen(RecordBroadcast::class, static function (RecordBroadcast $event): void {
            if (($event->data['kind'] ?? null) === 'vault.teardown') {
                file_put_contents(getenv('FIXTURE_NOTICES'), json_encode([
                    'type' => $event->type->value,
                    'channel' => $event->channel,
                    'data' => $event->data,
                ], JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
            }
        });
    }
}

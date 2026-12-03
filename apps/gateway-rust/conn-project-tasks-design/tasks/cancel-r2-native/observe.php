<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\Node;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Database\Events\TransactionBeginning;
use Illuminate\Database\Events\TransactionCommitted;
use Illuminate\Database\Events\TransactionRolledBack;
use Illuminate\Http\Client\Events\RequestSending;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\ServiceProvider;

require_once getenv('CANCEL_GATEWAY').'/vendor/autoload.php';

final class TaskCancelProbe extends ServiceProvider
{
    /** @param array<string, mixed> $data */
    private static function observe(string $stream, array $data): void
    {
        $data['request_id'] = $_SERVER['HTTP_X_ORBIT_REQUEST_ID'] ?? null;
        file_put_contents(getenv('CANCEL_EVIDENCE')."/{$stream}.jsonl", json_encode($data, JSON_THROW_ON_ERROR)."\n", FILE_APPEND | LOCK_EX);
    }

    public function boot(): void
    {
        if (PHP_SAPI !== 'fpm-fcgi' || $_SERVER['REQUEST_METHOD'] !== 'POST'
            || preg_match('~^/api/v1/tasks/[0-9]+/cancel$~D', $_SERVER['REQUEST_URI']) !== 1) {
            return;
        }
        if (realpath($_SERVER['SCRIPT_FILENAME']) !== base_path('public/index.php')) {
            throw new RuntimeException('Request did not use the packaged PHP front controller.');
        }

        self::observe('ingress', ['peer' => $_SERVER['REMOTE_ADDR'], 'front' => hash_file('sha256', base_path('public/index.php'))]);
        $events = $this->app->make('events');
        $events->listen(QueryExecuted::class, static fn (QueryExecuted $query) => self::observe('sql', ['query' => $query->sql, 'ms' => $query->time]));
        foreach ([TransactionBeginning::class, TransactionCommitted::class, TransactionRolledBack::class] as $transaction) {
            $events->listen($transaction, static fn () => self::observe('transactions', ['event' => class_basename($transaction)]));
        }
        $events->listen(RecordBroadcast::class, static fn (RecordBroadcast $notice) => self::observe('notices', ['channel' => $notice->channel, 'notice' => $notice->broadcastWith()]));
        $events->listen(RequestSending::class, static fn () => self::observe('outbound', ['transport' => 'http']));
        $events->listen(JobQueueing::class, static fn () => self::observe('outbound', ['transport' => 'queue']));
    }
}

if (realpath($_SERVER['SCRIPT_FILENAME']) !== __FILE__) {
    return;
}

$app = require getcwd().'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
DB::table('nodes')->insert([
    ['id' => 1, 'name' => 'fixture-gateway', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.45.0.1', 'public_ssh_host' => '10.45.0.1'],
    ['id' => 2, 'name' => 'fixture-caller', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.45.0.2', 'public_ssh_host' => '10.45.0.2'],
]);
foreach ([RoleName::Gateway, RoleName::Swamp] as $role) {
    DB::table('node_roles')->insert(['node_id' => 1, 'role' => $role->value, 'status' => 'active']);
}
Node::query()->findOrFail(2)->accessibleNodes()->attach(1);
app(TaskExtensionState::class)->enable();
$project = Project::query()->create(['name' => 'Orbit', 'slug' => 'orbit', 'repository_url' => 'https://github.com/hardimpactdev/orbit.git',
    'default_branch' => 'main', 'root' => 'public']);
$group = Task::query()->create(['project_id' => $project->id, 'title' => 'Manual group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Todo,
    'capacity_wait_reason' => 'task places full']);
$subtask = Task::query()->create(['parent_id' => $group->id, 'position' => 1, 'title' => 'Build it', 'brief' => 'Brief', 'status' => TaskStatus::Todo,
    'deliverables' => [['id' => 'plan', 'type' => 'review', 'description' => 'Reviewed.']]]);
$historical = Task::query()->create(['parent_id' => $group->id, 'position' => 2, 'title' => 'Earlier work', 'brief' => 'Brief', 'status' => TaskStatus::Completed]);
echo json_encode(['group' => $group->id, 'project' => $project->id, 'open_child' => $subtask->id, 'historical_child' => $historical->id], JSON_THROW_ON_ERROR)."\n";

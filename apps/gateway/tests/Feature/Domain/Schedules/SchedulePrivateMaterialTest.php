<?php

declare(strict_types=1);

use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

it('wraps each definition key and rejects a different definition carrying its ciphertext', function (): void {
    $file = tempnam(sys_get_temp_dir(), 'schedule-key-');
    if ($file === false) {
        throw new RuntimeException('Could not create fixture key.');
    }
    try {
        chmod($file, 0600);
        file_put_contents($file, base64_encode(random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES))."\n");
        config()->set('orbit.schedule_material_key_file', $file);
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'schedule-material', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
            'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
        ]));
        $command = 'printf fixture-material';
        $material = app(SchedulePrivateMaterial::class);
        $create = function (string $name) use ($node, $command, $material): Schedule {
            $schedule = new Schedule([
                'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id,
                'name' => $name, 'calendar' => '* * * * *', 'command' => '', 'status' => 'active', 'desired_timer_state' => 'disabled',
            ]);
            $schedule->runtime_owner = RustScheduleCron::Owner;
            $schedule->save();
            $revision = bin2hex(random_bytes(16));
            DB::table('schedule_native_definitions')->insert([
                'schedule_id' => $schedule->id, 'revision' => bin2hex(random_bytes(16)), 'material_revision' => $revision,
                'command_sha256' => hash('sha256', $command), 'placement_hash' => str_repeat('a', 64),
            ]);
            $material->put($schedule, $revision, $command);

            return $schedule;
        };

        $first = $create('first');
        $second = $create('second');
        $stored = DB::table('schedule_native_material')->where('schedule_id', $first->id)->first();
        expect($first->getRawOriginal('command'))->toBe('')
            ->and($stored?->content)->not->toContain($command)
            ->and($first->command)->toBe($command)
            ->and($second->command)->toBe($command);
        DB::table('schedule_native_material')->where('schedule_id', $second->id)->update([
            'wrapped_key' => $stored?->wrapped_key, 'content' => $stored?->content,
        ]);

        expect(fn () => $second->command)->toThrow(ResourceOperationException::class, 'The Schedule command is unavailable.');
    } finally {
        unlink($file);
    }
});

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

/** A fresh directory standing in for ORBIT_HOME. */
function schedule_material_home(): string
{
    $home = sys_get_temp_dir().'/schedule-home-'.bin2hex(random_bytes(6));
    mkdir($home, 0700);
    config()->set('orbit.schedule_material_key_file', $home.'/gateway.schedule-material-key');

    return $home;
}

function schedule_material_cleanup(string $home): void
{
    foreach (glob($home.'/{,.}*', GLOB_BRACE) ?: [] as $file) {
        if (is_file($file)) {
            unlink($file);
        }
    }
    rmdir($home);
}

it('makes the material key once in ORBIT_HOME, private and linked into place, and records its fingerprint', function (): void {
    $home = schedule_material_home();
    try {
        $material = app(SchedulePrivateMaterial::class);
        expect($material->ensure())->toBeNull();
        $path = $home.'/gateway.schedule-material-key';
        $stat = stat($path);
        $first = file_get_contents($path);
        expect($stat['mode'] & 0777)->toBe(0600)
            ->and($stat['nlink'])->toBe(1)
            ->and(glob($home.'/.gateway.schedule-material-key.*'))->toBe([])
            ->and(strlen(base64_decode(rtrim((string) $first), true) ?: ''))->toBe(SODIUM_CRYPTO_SECRETBOX_KEYBYTES)
            ->and(DB::table(SchedulePrivateMaterial::KeyTable)->value('key_id'))->toMatch('/\A[0-9a-f]{64}\z/')
            ->and(DB::table(SchedulePrivateMaterial::KeyTable)->value('key_id'))->not->toContain((string) $first);

        // A second start keeps the key it made.
        expect($material->ensure())->toBeNull()->and(file_get_contents($path))->toBe($first);
    } finally {
        schedule_material_cleanup($home);
    }
});

it('never makes a key while sealed commands or a recorded fingerprint exist, and refuses a swapped key', function (): void {
    $home = schedule_material_home();
    try {
        $material = app(SchedulePrivateMaterial::class);
        expect($material->ensure())->toBeNull();
        $path = $home.'/gateway.schedule-material-key';

        // Lost key: a recorded fingerprint means stored commands may need it, so nothing is made.
        unlink($path);
        expect($material->ensure())->toBe('missing')->and(file_exists($path))->toBeFalse();

        // A different key in its place is refused, never adopted.
        $swapped = fopen($path, 'x');
        fwrite($swapped, base64_encode(random_bytes(SODIUM_CRYPTO_SECRETBOX_KEYBYTES))."\n");
        fclose($swapped);
        chmod($path, 0600);
        expect($material->ensure())->toBe('invalid')->and($material->ready())->toBeFalse();

        // Sealed rows from before the fingerprint table, with no fingerprint recorded: still never made.
        unlink($path);
        DB::table(SchedulePrivateMaterial::KeyTable)->delete();
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'schedule-legacy', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.4',
            'public_ssh_host' => '10.44.0.4', 'user' => 'orbit',
        ]));
        $legacy = new Schedule(['target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'legacy',
            'calendar' => '* * * * *', 'command' => '', 'status' => 'active', 'desired_timer_state' => 'disabled']);
        $legacy->runtime_owner = RustScheduleCron::Owner;
        $legacy->save();
        DB::table('schedule_native_definitions')->insert(['schedule_id' => $legacy->id, 'revision' => 'legacy-definition',
            'material_revision' => 'legacy', 'command_sha256' => str_repeat('b', 64), 'placement_hash' => str_repeat('a', 64)]);
        DB::table('schedule_native_material')->insert(['schedule_id' => $legacy->id, 'revision' => 'legacy', 'wrapped_key' => 'x', 'content' => 'x']);
        expect($material->ensure())->toBe('missing')->and(file_exists($path))->toBeFalse();
    } finally {
        schedule_material_cleanup($home);
    }
});

it('seals each row with the fingerprint of the key that sealed it', function (): void {
    $home = schedule_material_home();
    try {
        $material = app(SchedulePrivateMaterial::class);
        expect($material->ensure())->toBeNull();
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'schedule-key-id', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.3',
            'public_ssh_host' => '10.44.0.3', 'user' => 'orbit',
        ]));
        $schedule = new Schedule(['target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'keyed',
            'calendar' => '* * * * *', 'command' => '', 'status' => 'active', 'desired_timer_state' => 'disabled']);
        $schedule->runtime_owner = RustScheduleCron::Owner;
        $schedule->save();
        $revision = bin2hex(random_bytes(16));
        DB::table('schedule_native_definitions')->insert(['schedule_id' => $schedule->id, 'revision' => bin2hex(random_bytes(16)),
            'material_revision' => $revision, 'command_sha256' => hash('sha256', 'true'), 'placement_hash' => str_repeat('a', 64)]);
        $material->put($schedule, $revision, 'true');

        expect(DB::table('schedule_native_material')->value('key_id'))->toBe(DB::table(SchedulePrivateMaterial::KeyTable)->value('key_id'));
    } finally {
        schedule_material_cleanup($home);
    }
});

it('defaults the material key to ORBIT_HOME unless ORBIT_SCHEDULE_MATERIAL_KEY_FILE is set', function (): void {
    $config = file_get_contents(config_path('orbit.php'));
    expect($config)->toContain("'/gateway.schedule-material-key'")->toContain("env('ORBIT_SCHEDULE_MATERIAL_KEY_FILE')");
});

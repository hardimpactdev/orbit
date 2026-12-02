<?php

declare(strict_types=1);

use App\Domain\Tasks\TaskWorkspaceWaiting;
use App\Infrastructure\Tasks\NativeTaskExecutionLock;
use Illuminate\Support\Facades\File;

it('holds the group lock through a transferred descriptor after the PHP scope fails', function (): void {
    $directory = sys_get_temp_dir().'/task-lock-'.bin2hex(random_bytes(12));
    $sender = new NativeTaskExecutionLock($directory);
    $contender = new NativeTaskExecutionLock($directory);
    $pair = [];
    expect(socket_create_pair(AF_UNIX, SOCK_STREAM, 0, $pair))->toBeTrue();
    [$left, $right] = $pair;
    $received = null;
    try {
        expect(fn () => $sender->synchronized(17, function () use ($sender, $left): void {
            expect(socket_sendmsg($left, [
                'iov' => ['x'],
                'control' => [['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$sender->share(17)]]],
            ]))->toBe(1);

            throw new RuntimeException('Request disconnected.');
        }))->toThrow(RuntimeException::class, 'Request disconnected.');

        $frame = ['buffer_size' => 1, 'controllen' => socket_cmsg_space(SOL_SOCKET, SCM_RIGHTS, 1)];
        expect(socket_recvmsg($right, $frame))->toBe(1);
        $received = $frame['control'][0]['data'][0];
        unset($frame);

        expect(fn () => $contender->synchronized(17, fn () => null, wait: false))->toThrow(TaskWorkspaceWaiting::class);
        fclose($received);
        $received = null;
        expect($contender->synchronized(17, fn () => 'acquired', wait: false))->toBe('acquired');
    } finally {
        if (is_resource($received)) {
            fclose($received);
        }
        socket_close($left);
        socket_close($right);
        File::deleteDirectory($directory);
    }
});

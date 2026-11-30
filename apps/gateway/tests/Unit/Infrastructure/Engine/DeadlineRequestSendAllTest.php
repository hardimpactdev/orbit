<?php

declare(strict_types=1);

use App\Infrastructure\Engine\DeadlineRequest;

/*
 * DeadlineRequest::sendAll against a local stand-in NATS server in a child process: the requests go out together on one
 * connection, the replies come back in any order and are matched to their requests, and a missing reply is null at the deadline.
 */

const SendAllSeed = 'SUANHX7HCQRNFZF74KIQOS6AS7WMUG6O3EZLRAJSQ2QM4EUANLQRL24XAA';

/**
 * A server that greets, answers PING, and replies to each PUB with `reply:<payload>` once every request is in, last request
 * first; a payload `silent` gets no reply. Answers the port, and the child's pid.
 *
 * @return array{int, int}
 */
function sendAllServer(int $requests): array
{
    $server = stream_socket_server('tcp://127.0.0.1:0', $errno, $error);
    expect($server)->not->toBeFalse();
    $port = (int) substr((string) strrchr((string) stream_socket_get_name($server, false), ':'), 1);
    $pid = pcntl_fork();
    if ($pid === 0) {
        $client = stream_socket_accept($server, 5);
        fwrite($client, "INFO {\"server_id\":\"stand-in\"}\r\n");
        $buffer = '';
        $published = [];
        while (count($published) < $requests && ($chunk = fread($client, 65536)) !== false && $chunk !== '') {
            $buffer .= $chunk;
            while (($end = strpos($buffer, "\r\n")) !== false) {
                $line = substr($buffer, 0, $end);
                if (str_starts_with($line, 'PUB ')) {
                    [, , $inbox, $size] = explode(' ', $line);
                    if (strlen($buffer) < $end + 2 + (int) $size + 2) {
                        break;
                    }
                    $published[] = [$inbox, substr($buffer, $end + 2, (int) $size)];
                    $buffer = substr($buffer, $end + 2 + (int) $size + 2);

                    continue;
                }
                $buffer = substr($buffer, $end + 2);
                if ($line === 'PING') {
                    fwrite($client, "PONG\r\n");
                }
            }
        }
        foreach (array_reverse($published) as [$inbox, $payload]) {
            if ($payload !== 'silent') {
                $sid = substr((string) strrchr($inbox, '.'), 1);
                $body = 'reply:'.$payload;
                fwrite($client, "MSG {$inbox} {$sid} ".strlen($body)."\r\n{$body}\r\n");
            }
        }
        usleep(500_000);
        exit(0);
    }
    fclose($server);

    return [$port, $pid];
}

it('sends every request on one connection and matches each reply to its request, whatever order they come in', function (): void {
    [$port, $pid] = sendAllServer(3);
    $replies = DeadlineRequest::sendAll('127.0.0.1', $port, SendAllSeed, 'orbit.node.3.reads', ['one', 'two', 'three'], hrtime(true) / 1e9 + 2);
    pcntl_waitpid($pid, $status);

    expect($replies)->toBe(['reply:one', 'reply:two', 'reply:three']);
});

it('answers null for a request whose reply did not come by the deadline, and keeps the others', function (): void {
    [$port, $pid] = sendAllServer(2);
    $started = hrtime(true);
    $replies = DeadlineRequest::sendAll('127.0.0.1', $port, SendAllSeed, 'orbit.node.3.reads', ['silent', 'two'], hrtime(true) / 1e9 + 0.4);
    pcntl_waitpid($pid, $status);

    expect($replies)->toBe([null, 'reply:two'])->and((hrtime(true) - $started) / 1e9)->toBeLessThan(1.0);
});

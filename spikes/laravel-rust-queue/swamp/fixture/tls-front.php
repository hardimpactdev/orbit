<?php
// The fixture's TLS front for the Orbit CLI, which accepts only an https Gateway URL. Production Gateways sit behind a
// TLS-terminating web server; here this stands in for it. It relays bytes between TLS clients on LISTEN and the Rust
// Gateway on UPSTREAM, both inside the fixture's network namespace, and decides nothing.
//   php tls-front.php LISTEN UPSTREAM CERT_PEM KEY_PEM [UPSTREAM_SOURCE]      e.g. 127.0.0.1:18443 127.0.0.1:18431
[, $listen, $upstream, $cert, $key] = $argv;
$transport = stream_context_create(isset($argv[5]) ? ['socket' => ['bindto' => $argv[5].':0']] : []);
$context = stream_context_create(['ssl' => ['local_cert' => $cert, 'local_pk' => $key, 'verify_peer' => false]]);
$server = stream_socket_server("tls://$listen", $errno, $error, STREAM_SERVER_BIND | STREAM_SERVER_LISTEN, $context)
    or exit("listen: $error\n");
fwrite(STDOUT, "listening $listen\n");
$peers = [];  // (int) socket => its partner
$sockets = [];
for (;;) {
    $read = array_values($sockets);
    $read[] = $server;
    $write = $except = null;
    if (stream_select($read, $write, $except, null) === false) {
        continue;
    }
    foreach ($read as $socket) {
        if ($socket === $server) {
            $client = @stream_socket_accept($server, 5);
            $backend = $client ? @stream_socket_client("tcp://$upstream", $errno, $error, 5, STREAM_CLIENT_CONNECT, $transport) : false;
            if (! $client || ! $backend) {
                $client && fclose($client);
                continue;
            }
            stream_set_blocking($client, false);
            stream_set_blocking($backend, false);
            $sockets[(int) $client] = $client;
            $sockets[(int) $backend] = $backend;
            $peers[(int) $client] = $backend;
            $peers[(int) $backend] = $client;
            continue;
        }
        $data = fread($socket, 65536);
        $partner = $peers[(int) $socket] ?? null;
        if ($data === '' || $data === false) {
            if (feof($socket)) {
                foreach ([$socket, $partner] as $end) {
                    if ($end) {
                        unset($sockets[(int) $end], $peers[(int) $end]);
                        fclose($end);
                    }
                }
            }
            continue;
        }
        stream_set_blocking($partner, true);
        fwrite($partner, $data);
        stream_set_blocking($partner, false);
    }
}

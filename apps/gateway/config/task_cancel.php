<?php

declare(strict_types=1);

return [
    // The engine worker serves the private writer on this socket (orbit-gateway-rust-start.php sets it for the worker only).
    'rust_socket' => env('ORBIT_RUST_TASK_CANCEL_SOCKET', is_file('/etc/systemd/system/orbit-gateway-rust-worker.service')
        ? '/run/orbit-gateway-rust-worker/task-cancel.sock' : ''),
    // Empty: the pin is the open Gateway database file's own device:inode (RustTaskCancel::store), which the writer compares
    // with the file it opened.
    'rust_store' => env('ORBIT_RUST_TASK_CANCEL_STORE', ''),
];

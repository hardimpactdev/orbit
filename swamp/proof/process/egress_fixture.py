"""Echo and DNS listeners and packet assertions for the disposable process:update fleet."""
import errno
import os
import selectors
import socket
import struct
import subprocess
import sys

PUBLIC, DNS, GATEWAY = '11.254.254.254', '10.253.243.53', '10.253.243.2'
OTHER = '10.253.243.54'
ENDPOINTS = [(PUBLIC, 443, False), (PUBLIC, 444, False), (DNS, 53, False), (DNS, 53, True),
             (GATEWAY, 443, False), (OTHER, 443, False), (OTHER, 53, True)]
QUERY = bytes.fromhex('6f7201000001000000000000') + b'\x05proof\x05orbit\0\0\x01\0\x01'
ANSWER = (QUERY[:2] + bytes.fromhex('81800001000100000000') + QUERY[12:]
          + bytes.fromhex('c00c00010001000000000004') + socket.inet_aton(GATEWAY))


def message(port, udp):
    if port != 53:
        return b'proof', b'reply'
    framed = lambda data: struct.pack('!H', len(data)) + data
    return (QUERY, ANSWER) if udp else (framed(QUERY), framed(ANSWER))


def receive(stream, length):
    data = b''
    while len(data) < length:
        chunk = stream.recv(length - len(data))
        if not chunk:
            raise RuntimeError('premature EOF')
        data += chunk
    return data


def serve():
    events = selectors.DefaultSelector()
    for addr, port, udp in ENDPOINTS:
        sock = socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM)
        sock.bind((addr, port))
        if not udp:
            sock.listen()
        events.register(sock, selectors.EVENT_READ, (port, udp))
    if address := os.environ.get('NOTIFY_SOCKET'):
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.sendto(b'READY=1', '\0' + address[1:] if address.startswith('@') else address)
    while True:
        for key, _ in events.select():
            port, udp = key.data
            ask, answer = message(port, udp)
            if udp:
                data, peer = key.fileobj.recvfrom(1024)
                if data == ask:
                    key.fileobj.sendto(answer, peer)
            else:
                conn, _ = key.fileobj.accept()
                with conn:
                    conn.settimeout(2)
                    if receive(conn, len(ask)) == ask:
                        conn.sendall(answer)


def probe(addr, port, udp, allowed):
    ask, answer = message(port, udp)
    with socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM) as sock:
        sock.settimeout(1)
        try:
            sock.connect((addr, port))
            if not udp and not allowed:
                raise RuntimeError(f'unexpected TCP connection to {addr}:{port}')
            sock.sendall(ask)
            actual = sock.recv(1024) if udp else receive(sock, len(answer))
        except OSError as error:
            # nft output drops can return EPERM locally. Forward drops time out.
            if not isinstance(error, TimeoutError) and error.errno != errno.EPERM:
                raise
            if allowed:
                raise
            return
        if not allowed or actual != answer:
            raise RuntimeError(f'unexpected reply from {addr}:{port} UDP={udp}')


def check(mode):
    for addr, port, udp in ENDPOINTS:
        allowed = (mode == 'host' or (mode == 'unmanaged' and addr == PUBLIC)
                   or (mode == 'grant' and addr != OTHER and port != 444))
        probe(addr, port, udp, allowed)


if __name__ == '__main__':
    if sys.argv[1] == 'serve':
        serve()
    elif sys.argv[1] == 'container':
        _, _, name, mode = sys.argv
        pid = int(subprocess.check_output(['docker', 'inspect', '-f', '{{.State.Pid}}', name]))
        if pid <= 1:
            raise RuntimeError(f'{name} has no running init')
        subprocess.run(['nsenter', '-t', str(pid), '-n', sys.executable, __file__, mode], check=True)
    else:
        check(sys.argv[1])

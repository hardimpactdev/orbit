"""Echo and DNS listeners, and the packet assertions of Docker Process egress, for one proof guest.

The listeners stand for four places a container may or may not reach: a public address, a private resolver, a private
service and a private address nobody grants. The proof routes them into a network namespace of its own, so no packet
leaves the guest, and names them for its own slot's subnet:

  egress_fixture.py [--public IP] [--dns IP] [--gateway IP] [--other IP] serve
  egress_fixture.py [...] container NAME MODE   probe from inside a running container's network
  egress_fixture.py [...] MODE                  probe from here

MODE says who asks: `host` reaches everything, `unmanaged` only the public address, `grant` what the proof grants, and
`deny` nothing. Every mode checks all endpoints, the refused ones included.
"""
import argparse
import concurrent.futures
import errno
import ipaddress
import os
import selectors
import socket
import struct
import subprocess
import sys

# Addresses no proof world and no host uses, for a run that names none.
DEFAULTS = {'public': '11.254.254.254', 'dns': '10.253.243.53', 'gateway': '10.253.243.2', 'other': '10.253.243.54'}
QUERY = bytes.fromhex('6f7201000001000000000000') + b'\x05proof\x07example\0\0\x01\0\x01'


class Places:
    """The four addresses of one world, and the endpoints on them as `(address, port, udp)`."""

    def __init__(self, public, dns, gateway, other):
        self.public, self.dns, self.gateway, self.other = public, dns, gateway, other
        self.endpoints = [(public, 443, False), (public, 444, False), (dns, 53, False), (dns, 53, True),
                          (gateway, 443, False), (other, 443, False), (other, 53, True)]

    def flags(self):
        return ['--public', self.public, '--dns', self.dns, '--gateway', self.gateway, '--other', self.other]

    def message(self, port, udp):
        """What a client sends to `port`, and the answer that proves a real reply came back."""
        if port != 53:
            return b'proof', b'reply'
        answer = (QUERY[:2] + bytes.fromhex('81800001000100000000') + QUERY[12:]
                  + bytes.fromhex('c00c00010001000000000004') + socket.inet_aton(self.gateway))
        if udp:
            return QUERY, answer
        return tuple(struct.pack('!H', len(data)) + data for data in (QUERY, answer))

    def allowed(self, mode, address, port):
        return (mode == 'host' or (mode == 'unmanaged' and address == self.public)
                or (mode == 'grant' and address != self.other and port != 444))


def receive(stream, length):
    data = b''
    while len(data) < length:
        chunk = stream.recv(length - len(data))
        if not chunk:
            raise RuntimeError('premature EOF')
        data += chunk
    return data


def serve(places):
    events = selectors.DefaultSelector()
    for addr, port, udp in places.endpoints:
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
            ask, answer = places.message(port, udp)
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


def probe(places, addr, port, udp, allowed):
    ask, answer = places.message(port, udp)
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


def main(argv):
    parser = argparse.ArgumentParser()
    for name, default in DEFAULTS.items():
        parser.add_argument('--' + name, default=default, type=lambda value: str(ipaddress.IPv4Address(value)))
    parser.add_argument('command', choices=['serve', 'container', 'host', 'unmanaged', 'grant', 'deny'])
    parser.add_argument('rest', nargs='*')
    args = parser.parse_args(argv)
    places = Places(args.public, args.dns, args.gateway, args.other)
    if args.command == 'serve':
        serve(places)
    elif args.command == 'container':
        name, mode = args.rest
        pid = int(subprocess.check_output(['docker', 'inspect', '-f', '{{.State.Pid}}', name]))
        if pid <= 1:
            raise RuntimeError(f'{name} has no running init')
        subprocess.run(['nsenter', '-t', str(pid), '-n', sys.executable, '-I', __file__, *places.flags(), mode], check=True)
    else:
        # A refused endpoint shows itself by a timeout, so wait for all of them at once.
        with concurrent.futures.ThreadPoolExecutor(len(places.endpoints)) as pool:
            for done in [pool.submit(probe, places, *endpoint, places.allowed(args.command, *endpoint[:2]))
                         for endpoint in places.endpoints]:
                done.result()


if __name__ == '__main__':
    main(sys.argv[1:])

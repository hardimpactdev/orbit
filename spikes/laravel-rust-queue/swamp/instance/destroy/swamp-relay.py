"""Relay only this fixture's TLS connection across the app-dev network namespace."""
import asyncio
import re
import sys
from pathlib import Path


async def transfer(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    if writer.can_write_eof():
        writer.write_eof()


async def proxy(incoming, outgoing, connect):
    peer = None
    try:
        reader, peer = await connect()
        await asyncio.gather(transfer(incoming, peer), transfer(reader, outgoing))
    except ConnectionError:
        pass
    finally:
        outgoing.close()
        if peer is not None:
            peer.close()


async def main():
    mode, raw_base = sys.argv[1:]
    base = Path(raw_base)
    assert base.parent == Path("/var/lib") and re.fullmatch("mig-[a-f0-9]{24}", base.name)
    socket_path = base / "vault-relay.sock"
    if mode == "outer":
        port = int((base / "vault-port").read_text())
        assert 30000 <= port < 55000

        async def open_peer():
            return await asyncio.open_connection("10.45.0.1", port)

        server = await asyncio.start_unix_server(
            lambda read, write: proxy(read, write, open_peer), str(socket_path)
        )
    else:
        assert mode == "inner"

        async def open_peer():
            return await asyncio.open_unix_connection(str(socket_path))

        server = await asyncio.start_server(
            lambda read, write: proxy(read, write, open_peer), "127.0.0.3", 443
        )
    async with server:
        await server.serve_forever()


asyncio.run(main())

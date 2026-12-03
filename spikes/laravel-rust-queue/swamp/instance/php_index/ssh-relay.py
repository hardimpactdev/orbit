"""Join a fixture-private loopback socket to the disposable Node SSH port."""

import asyncio
import sys
from pathlib import Path


async def transfer(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    writer.write_eof()


async def main():
    mode, base, port = sys.argv[1:]
    path = str(Path(base) / ("node-ssh.sock" if mode in ("outer", "inner") else "node-nats.sock"))

    async def accept(client, response):
        upstream = None
        try:
            if mode == "nats-outer" and response.get_extra_info("peername")[0] != "10.45.0.2":
                return
            if mode == "outer":
                remote, upstream = await asyncio.open_connection("10.45.0.2", int(port))
            elif mode == "nats-inner":
                remote, upstream = await asyncio.open_connection("127.0.0.1", int(port))
            else:
                remote, upstream = await asyncio.open_unix_connection(path)
            await asyncio.gather(transfer(client, upstream), transfer(remote, response))
        finally:
            response.close()
            if upstream is not None:
                upstream.close()

    if mode in ("outer", "nats-inner"):
        server = await asyncio.start_unix_server(accept, path)
    elif mode == "nats-outer":
        server = await asyncio.start_server(accept, "10.45.0.1", int(port))
    else:
        server = await asyncio.start_server(accept, "127.0.0.2", 22)
    async with server:
        await server.serve_forever()


asyncio.run(main())

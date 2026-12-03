"""Relay only the fixture guest's web port across the proof network namespace."""
import asyncio
import ipaddress
import sys
from pathlib import Path


async def pump(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    writer.write_eof()


async def main():
    mode, directory, address = sys.argv[1:]
    ip = ipaddress.IPv4Address(address)
    if ip not in ipaddress.IPv4Network("10.253.1.0/24"):
        raise ValueError("unexpected fixture bridge")
    socket = str(Path(directory) / "web.sock")

    async def accept(client, response):
        upstream = None
        try:
            if mode == "host":
                remote, upstream = await asyncio.open_connection(address, 8080)
            else:
                remote, upstream = await asyncio.open_unix_connection(socket)
            await asyncio.gather(pump(client, upstream), pump(remote, response))
        finally:
            response.close()
            if upstream:
                upstream.close()

    if mode == "host":
        server = await asyncio.start_unix_server(accept, socket)
    elif mode == "private":
        server = await asyncio.start_server(accept, address, 8080)
    else:
        raise ValueError("unexpected relay mode")
    async with server:
        await server.serve_forever()


asyncio.run(main())

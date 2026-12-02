"""Bridge only the configured egress proxy into the fixture's private network."""
import asyncio
import sys


async def pump(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    if writer.can_write_eof():
        writer.write_eof()


async def proxy(reader, writer, connect):
    try:
        upstream, downstream = await connect()
        try:
            await asyncio.gather(pump(reader, downstream), pump(upstream, writer))
        finally:
            downstream.close()
    except OSError:
        pass
    finally:
        writer.close()


async def main():
    phase, socket, *proxy_address = sys.argv[1:]
    if phase == "outside":
        host, port = proxy_address

        async def handler(reader, writer):
            await proxy(reader, writer, lambda: asyncio.open_connection(host, int(port)))

        server = await asyncio.start_unix_server(handler, socket)
    elif phase == "inside":
        async def handler(reader, writer):
            await proxy(reader, writer, lambda: asyncio.open_unix_connection(socket))

        server = await asyncio.start_server(handler, "127.0.0.1", 38081)
    else:
        raise ValueError("invalid egress phase")

    async with server:
        await server.serve_forever()


asyncio.run(main())

"""Give the isolated executor its own local address on the fixture Gateway's bus."""
import asyncio


async def copy(source, destination):
    try:
        while chunk := await source.read(65536):
            destination.write(chunk)
            await destination.drain()
    finally:
        destination.close()


async def proxy(node_input, node_output):
    gateway_input, gateway_output = await asyncio.open_connection(
        "127.0.0.1", 4222, local_addr=("127.0.0.2", 0)
    )
    await asyncio.gather(copy(node_input, gateway_output), copy(gateway_input, node_output))


async def main():
    async with await asyncio.start_server(proxy, "127.0.0.2", 4222) as server:
        await server.serve_forever()


asyncio.run(main())

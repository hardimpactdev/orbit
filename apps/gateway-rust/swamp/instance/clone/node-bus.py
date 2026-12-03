"""Give the isolated executor its own local address on the fixture Gateway's bus."""
import asyncio
import sys
from contextlib import AsyncExitStack


async def copy(source, destination):
    try:
        while chunk := await source.read(65536):
            destination.write(chunk)
            await destination.drain()
    finally:
        destination.close()


async def proxy(node_input, node_output):
    gateway_input, gateway_output = await asyncio.open_connection(
        "127.0.0.1", 4222, local_addr=(node_output.get_extra_info("sockname")[0], 0)
    )
    await asyncio.gather(copy(node_input, gateway_output), copy(gateway_input, node_output))


async def main():
    async with AsyncExitStack() as stack:
        for address in sys.argv[1:]:
            await stack.enter_async_context(await asyncio.start_server(proxy, address, 4222))
        await asyncio.Future()


asyncio.run(main())

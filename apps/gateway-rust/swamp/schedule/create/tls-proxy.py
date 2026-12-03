"""Terminate TLS on 127.0.0.1:443 and forward to the disposable Swamp serve instance."""

import asyncio
import ssl


async def relay(source, target):
    while chunk := await source.read(65536):
        target.write(chunk)
        await target.drain()


async def proxy(client, client_writer):
    peer, peer_writer = await asyncio.open_connection("127.0.0.1", 14443)
    tasks = (
        asyncio.create_task(relay(client, peer_writer)),
        asyncio.create_task(relay(peer, client_writer)),
    )
    try:
        await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        client_writer.close()
        peer_writer.close()


async def main():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("cert.pem", "key.pem")
    async with await asyncio.start_server(proxy, "127.0.0.1", 443, ssl=context) as server:
        await server.serve_forever()


if __name__ == "__main__":
    asyncio.run(main())

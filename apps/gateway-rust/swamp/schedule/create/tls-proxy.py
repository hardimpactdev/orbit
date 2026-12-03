"""Terminate TLS on 127.0.0.1:443 and forward to the disposable Swamp serve instance."""

import asyncio
import ssl
import os
from pathlib import Path


def create_waits_for_disable():
    lock = Path("hold-disable").read_text().strip()
    holders = 0
    for fd in Path("/proc").glob("[0-9]*/fd/*"):
        try:
            holders += os.readlink(fd) == lock
        except OSError:
            continue
        if holders == 2:
            return True
    return False


async def relay(source, target, responses=False):
    while chunk := await source.read(65536):
        if responses and Path("hold-disable").exists() and b'"type":"workflow.trigger.remove"' in chunk:
            Path("disable-awaiting-reply").touch()
            async with asyncio.timeout(15):
                while not create_waits_for_disable():
                    await asyncio.sleep(.02)
            Path("hold-disable").unlink()
            Path("create-contended").touch()
        target.write(chunk)
        await target.drain()


async def proxy(client, client_writer):
    peer, peer_writer = await asyncio.open_connection("127.0.0.1", 14443)
    tasks = (
        asyncio.create_task(relay(client, peer_writer)),
        asyncio.create_task(relay(peer, client_writer, responses=True)),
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

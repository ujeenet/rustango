#!/usr/bin/env python3
"""A TCP proxy the chaos script can pause, and a port that never answers.

`tcp_proxy.py 3306=my:3306 4318=hang`: each argument is a port to listen on
and where it goes. The SaaS registry goes through one, so the registry can
be away while the tenants' databases are not. `hang` accepts and stays
silent: a telemetry collector that is down in the worst way.
"""

from __future__ import annotations

import asyncio
import sys


async def pump(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except OSError:
        pass
    finally:
        writer.close()


def forward(host, port):
    async def handle(reader, writer):
        try:
            up_reader, up_writer = await asyncio.open_connection(host, int(port))
        except OSError:
            writer.close()
            return
        await asyncio.gather(pump(reader, up_writer), pump(up_reader, writer))
    return handle


async def hang(reader, writer):
    try:
        while await reader.read(65536):
            pass
    except OSError:
        pass
    finally:
        writer.close()


async def main(routes):
    servers = []
    for route in routes:
        port, target = route.split("=", 1)
        handler = hang if target == "hang" else forward(*target.rsplit(":", 1))
        servers.append(await asyncio.start_server(handler, "0.0.0.0", int(port)))
        print(f"{port} -> {target}")
    await asyncio.gather(*(s.serve_forever() for s in servers))


if __name__ == "__main__":
    asyncio.run(main(sys.argv[1:]))

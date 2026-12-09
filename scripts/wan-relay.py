"""Local ruVNC test relay. Forward TLS unchanged with bounded bandwidth and added RTT."""

import argparse
import asyncio
from contextlib import suppress


async def pipe(reader, writer, delay, rate):
    loop = asyncio.get_running_loop()
    pending = asyncio.Queue(maxsize=32)

    async def read():
        while data := await reader.read(8192):
            await pending.put((loop.time() + delay, data))
        await pending.put(None)

    async def write():
        next_send = 0.0
        while (entry := await pending.get()) is not None:
            ready, data = entry
            next_send = max(ready, next_send) + len(data) * 8 / rate
            await asyncio.sleep(max(0, next_send - loop.time()))
            writer.write(data)
            await writer.drain()
        writer.write_eof()

    async with asyncio.TaskGroup() as group:
        group.create_task(read())
        group.create_task(write())


async def serve(args):
    async def connect(local_reader, local_writer):
        remote_writer = None
        try:
            remote_reader, remote_writer = await asyncio.open_connection(args.host, args.port)
            delay = args.rtt_ms / 2000
            async with asyncio.TaskGroup() as group:
                group.create_task(pipe(local_reader, remote_writer, delay, args.up_kbps * 1000))
                group.create_task(pipe(remote_reader, local_writer, delay, args.down_kbps * 1000))
        except* OSError as errors:
            print(f"Relay connection closed: {errors}", flush=True)
        finally:
            for writer in (local_writer, remote_writer):
                if writer is not None:
                    writer.close()
                    with suppress(OSError):
                        await writer.wait_closed()

    server = await asyncio.start_server(connect, "127.0.0.1", args.local_port)
    print(f"Relay 127.0.0.1:{args.local_port} -> {args.host}:{args.port}", flush=True)
    async with server:
        await server.serve_forever()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("port", type=int)
    parser.add_argument("--local-port", type=int, default=15902)
    parser.add_argument("--rtt-ms", type=int, default=40)
    parser.add_argument("--down-kbps", type=int, default=10_000)
    parser.add_argument("--up-kbps", type=int, default=2_000)
    args = parser.parse_args()
    if not (1 <= args.port <= 65535 and 1 <= args.local_port <= 65535):
        parser.error("ports must be between 1 and 65535")
    if args.rtt_ms < 0 or min(args.down_kbps, args.up_kbps) <= 0:
        parser.error("RTT must be nonnegative and rates must be positive")
    try:
        asyncio.run(serve(args))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()

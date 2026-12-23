"""The two ends of the lab's traffic: a website, and someone using it.

    traffic.py serve <host> <port>
    traffic.py use <socks port> <host> <port> <seconds>   -> one JSON line

The user has a long download, two connections that say something ten times a
second and wait for the echo (a call, a terminal), and opens a page of 200 KB
every second. Every byte is checked.
"""

import asyncio
import json
import random
import statistics
import struct
import sys
import time

BLOCK = random.Random(1).randbytes((1 << 20) + 7)
PAGE = 200_000
FOREVER = 1 << 40


def expected(offset, length):
    at = offset % len(BLOCK)
    out = BLOCK[at : at + length]
    while len(out) < length:
        out += BLOCK[: length - len(out)]
    return out


async def serve_one(reader, writer):
    try:
        kind, size = struct.unpack("!cQ", await reader.readexactly(9))
        if kind == b"D":
            sent = 0
            while sent < size:
                n = min(65536, size - sent)
                writer.write(expected(sent, n))
                sent += n
                await writer.drain()
        else:
            while data := await reader.read(65536):
                writer.write(data)
                await writer.drain()
    except (OSError, asyncio.IncompleteReadError):
        pass
    finally:
        writer.close()


async def serve(host, port):
    server = await asyncio.start_server(serve_one, host, port)
    async with server:
        await server.serve_forever()


class User:
    def __init__(self, socks, host, port, seconds):
        self.socks, self.host, self.port = socks, host, port
        self.seconds = seconds
        self.start = time.monotonic()
        self.end = self.start + seconds
        self.bytes = 0
        self.arrivals = []
        self.wrong = 0
        self.breaks = {"download": 0, "echo": 0}
        self.echo_ms = []
        self.echo_gaps = []
        self.pages = []
        self.pages_failed = 0
        self.per_second = [0] * (int(seconds) + 1)

    def left(self):
        return self.end - time.monotonic()

    async def open(self, kind, size):
        reader, writer = await asyncio.open_connection("127.0.0.1", self.socks)
        try:
            writer.write(b"\5\1\0")
            await reader.readexactly(2)
            ip = bytes(int(p) for p in self.host.split("."))
            writer.write(b"\5\1\0\1" + ip + struct.pack("!H", self.port))
            reply = await reader.readexactly(10)
            if reply[1] != 0:
                raise OSError(f"SOCKS error {reply[1]}")
            writer.write(struct.pack("!cQ", kind, size))
            return reader, writer
        except BaseException:
            writer.close()
            raise

    async def download(self):
        while self.left() > 0:
            writer = None
            try:
                reader, writer = await self.open(b"D", FOREVER)
                at = 0
                while True:
                    data = await reader.read(65536)
                    if not data:
                        raise OSError("closed")
                    if data != expected(at, len(data)):
                        self.wrong += 1
                    at += len(data)
                    now = time.monotonic()
                    self.bytes += len(data)
                    self.arrivals.append(now)
                    self.per_second[min(int(now - self.start), int(self.seconds))] += len(data)
            except (OSError, asyncio.IncompleteReadError):
                self.breaks["download"] += 1
                await asyncio.sleep(0.2)
            finally:
                if writer:
                    writer.close()

    async def echo(self):
        last = self.start
        try:
            while self.left() > 0:
                writer = None
                try:
                    reader, writer = await self.open(b"E", 0)

                    async def speak():
                        while True:
                            writer.write(struct.pack("!d", time.monotonic()) + b"." * 72)
                            await writer.drain()
                            await asyncio.sleep(0.1)

                    speaking = asyncio.create_task(speak())
                    try:
                        while True:
                            data = await reader.readexactly(80)
                            now = time.monotonic()
                            self.echo_ms.append((now - struct.unpack("!d", data[:8])[0]) * 1000)
                            self.echo_gaps.append(now - last)
                            last = now
                    finally:
                        speaking.cancel()
                except (OSError, asyncio.IncompleteReadError):
                    self.breaks["echo"] += 1
                    await asyncio.sleep(0.2)
                finally:
                    if writer:
                        writer.close()
        finally:
            self.echo_gaps.append(self.end - last)

    async def page(self):
        start = time.monotonic()
        writer = None
        try:
            reader, writer = await self.open(b"D", PAGE)
            data = await reader.readexactly(PAGE)
            self.wrong += data != expected(0, PAGE)
            self.pages.append(time.monotonic() - start)
        except (OSError, asyncio.IncompleteReadError):
            self.pages_failed += 1
        except asyncio.CancelledError:
            # not there after ten seconds, or by the end: nobody waits longer
            if time.monotonic() - start > 9:
                self.pages_failed += 1
            raise
        finally:
            if writer:
                writer.close()

    async def browse(self):
        async def visit():
            try:
                await asyncio.wait_for(self.page(), 10)
            except asyncio.TimeoutError:
                pass

        async with asyncio.TaskGroup() as group:
            while self.left() > 0:
                group.create_task(visit())
                await asyncio.sleep(1)

    async def run(self):
        jobs = [self.download(), self.echo(), self.echo(), self.browse()]
        tasks = [asyncio.create_task(j) for j in jobs]
        await asyncio.sleep(self.seconds)
        for t in tasks:
            t.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        times = [self.start, *self.arrivals, self.end]
        ms = sorted(self.echo_ms) or [None]
        return {
            "mbit_s": round(self.bytes * 8 / self.seconds / 1e6, 2),
            "download_longest_pause_s": round(max(b - a for a, b in zip(times, times[1:])), 2),
            "connections_broken": sum(self.breaks.values()),
            "broken": self.breaks,
            "echo_ms_median": ms[0] and round(statistics.median(ms), 1),
            "echo_ms_p99": ms[0] and round(ms[int(len(ms) * 0.99)], 1),
            "echo_longest_silence_s": round(max(self.echo_gaps), 2),
            "pages": len(self.pages),
            "pages_failed": self.pages_failed,
            "page_s_median": round(statistics.median(self.pages), 2) if self.pages else None,
            "wrong_bytes": self.wrong,
            "mbit_per_second": [round(b * 8 / 1e6, 1) for b in self.per_second[:-1]],
        }


def main():
    if sys.argv[1] == "serve":
        asyncio.run(serve(sys.argv[2], int(sys.argv[3])))
    else:
        async def use():
            return await User(int(sys.argv[2]), sys.argv[3], int(sys.argv[4]), float(sys.argv[5])).run()

        print(json.dumps(asyncio.run(use())), flush=True)


if __name__ == "__main__":
    main()

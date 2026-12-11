"""S5R length-prefixed framing: `"<decimal length>\\n<JSON>"`.

Mirrors `astrcode_extension_sdk::wire::frame`: the length is the byte count of
the JSON body, frames are capped at 16 MiB, headers at 32 bytes, and empty /
signed / space-padded / oversized headers are rejected.
"""

from __future__ import annotations

import asyncio
import os
import queue
import sys
import threading
from typing import BinaryIO, Protocol

from .errors import FrameError

MAX_FRAME_BYTES = 16 * 1024 * 1024
MAX_FRAME_HEADER_BYTES = 32
_WINDOWS_WRITE_QUEUE_CAPACITY = 256


def encode_frame(payload: bytes) -> bytes:
    if len(payload) > MAX_FRAME_BYTES:
        raise FrameError(
            f"frame size {len(payload)} exceeds max {MAX_FRAME_BYTES}"
        )
    return str(len(payload)).encode("ascii") + b"\n" + payload


def parse_frame_header(header: bytes) -> int:
    """Parse a header without its trailing newline."""
    if not header:
        raise FrameError("empty frame header")
    if len(header) > MAX_FRAME_HEADER_BYTES:
        raise FrameError(f"frame header exceeds {MAX_FRAME_HEADER_BYTES} bytes")
    if not all(0x30 <= byte <= 0x39 for byte in header):
        raise FrameError("frame header must contain decimal digits only")
    size = int(header)
    if size > MAX_FRAME_BYTES:
        raise FrameError(f"frame size {size} exceeds max {MAX_FRAME_BYTES}")
    return size


class FrameTransport(Protocol):
    """Byte-frame transport seam (stdio in production, memory in tests).

    `read_frame` raises `EOFError` on a clean end of stream — including EOF in
    the middle of a frame, mirroring the Rust worker, which treats
    `UnexpectedEof` as a clean shutdown.
    """

    async def read_frame(self) -> bytes: ...

    async def write_frame(self, payload: bytes) -> None: ...

    async def aclose(self) -> None: ...


class StdioTransport:
    """Worker-side transport over stdin/stdout.

    stdout carries protocol frames only; log to stderr.
    """

    def __init__(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        write_transport: asyncio.WriteTransport,
    ):
        self._reader = reader
        self._writer = writer
        self._write_transport = write_transport

    @classmethod
    async def connect(cls) -> FrameTransport:
        if sys.platform == "win32":
            return _ThreadedBinaryStdioTransport.connect_stdio()
        loop = asyncio.get_running_loop()
        reader = asyncio.StreamReader()
        await loop.connect_read_pipe(
            lambda: asyncio.StreamReaderProtocol(reader), sys.stdin
        )
        write_transport, protocol = await loop.connect_write_pipe(
            asyncio.streams.FlowControlMixin, sys.stdout
        )
        writer = asyncio.StreamWriter(write_transport, protocol, reader, loop)
        return cls(reader, writer, write_transport)

    async def read_frame(self) -> bytes:
        header = bytearray()
        while True:
            byte = await self._reader.read(1)
            if not byte:
                raise EOFError
            if byte == b"\n":
                break
            if len(header) == MAX_FRAME_HEADER_BYTES:
                raise FrameError(
                    f"frame header exceeds {MAX_FRAME_HEADER_BYTES} bytes"
                )
            header += byte
        size = parse_frame_header(bytes(header))
        try:
            return await self._reader.readexactly(size)
        except asyncio.IncompleteReadError:
            raise EOFError from None

    async def write_frame(self, payload: bytes) -> None:
        self._writer.write(encode_frame(payload))
        await self._writer.drain()

    async def aclose(self) -> None:
        self._write_transport.close()


def _read_exact_sync(stream: BinaryIO, size: int) -> bytes:
    buf = bytearray()
    while len(buf) < size:
        chunk = stream.read(size - len(buf))
        if not chunk:
            raise EOFError
        buf.extend(chunk)
    return bytes(buf)


def _read_frame_sync(stream: BinaryIO) -> bytes:
    header = bytearray()
    while True:
        byte = stream.read(1)
        if not byte:
            raise EOFError
        if byte == b"\n":
            break
        if len(header) == MAX_FRAME_HEADER_BYTES:
            raise FrameError(
                f"frame header exceeds {MAX_FRAME_HEADER_BYTES} bytes"
            )
        header += byte
    size = parse_frame_header(bytes(header))
    return _read_exact_sync(stream, size)


def _set_result_if_open(fut: asyncio.Future[bytes | None], value: bytes | None) -> None:
    if not fut.done():
        fut.set_result(value)


def _set_exception_if_open(
    fut: asyncio.Future[bytes | None], exc: BaseException
) -> None:
    if not fut.done():
        fut.set_exception(exc)


class _ThreadedBinaryStdioTransport:
    """Windows binary pipe transport backed by daemon I/O threads.

    Windows `ProactorEventLoop` cannot register anonymous pipe handles created
    by `CreatePipe` onto IOCP (`WinError 6`). Using dedicated daemon threads
    avoids blocking the event loop and avoids `ThreadPoolExecutor` atexit hangs.
    """

    def __init__(self, in_stream: BinaryIO, out_stream: BinaryIO):
        self._in_stream = in_stream
        self._out_stream = out_stream
        self._closed = False
        self._read_req_q: queue.Queue[
            tuple[asyncio.AbstractEventLoop, asyncio.Future[bytes]] | None
        ] = queue.Queue()
        self._write_q: queue.Queue[
            tuple[bytes, asyncio.AbstractEventLoop, asyncio.Future[None]] | None
        ] = queue.Queue(maxsize=_WINDOWS_WRITE_QUEUE_CAPACITY)
        self._reader_thread = threading.Thread(
            target=self._reader_loop, name="s5r-win-stdin", daemon=True
        )
        self._writer_thread = threading.Thread(
            target=self._writer_loop, name="s5r-win-stdout", daemon=True
        )
        self._reader_thread.start()
        self._writer_thread.start()

    @classmethod
    def connect_stdio(cls) -> _ThreadedBinaryStdioTransport:
        in_stream: BinaryIO = getattr(sys.stdin, "buffer", sys.stdin)  # type: ignore[assignment]
        out_stream: BinaryIO = getattr(sys.stdout, "buffer", sys.stdout)  # type: ignore[assignment]
        if sys.platform == "win32":
            import msvcrt

            for stream in (in_stream, out_stream):
                try:
                    msvcrt.setmode(stream.fileno(), os.O_BINARY)
                except (OSError, ValueError, AttributeError):
                    pass
        return cls(in_stream, out_stream)

    def _reader_loop(self) -> None:
        while True:
            req = self._read_req_q.get()
            if req is None:
                return
            loop, fut = req
            try:
                frame = _read_frame_sync(self._in_stream)
            except BaseException as exc:
                try:
                    loop.call_soon_threadsafe(_set_exception_if_open, fut, exc)
                except RuntimeError:
                    return
                if isinstance(exc, EOFError):
                    return
            else:
                try:
                    loop.call_soon_threadsafe(_set_result_if_open, fut, frame)
                except RuntimeError:
                    return

    def _writer_loop(self) -> None:
        while True:
            item = self._write_q.get()
            if item is None:
                try:
                    self._out_stream.flush()
                except Exception:
                    pass
                return
            frame, loop, fut = item
            try:
                self._out_stream.write(frame)
                self._out_stream.flush()
            except BaseException as exc:
                try:
                    loop.call_soon_threadsafe(_set_exception_if_open, fut, exc)
                except RuntimeError:
                    return
            else:
                try:
                    loop.call_soon_threadsafe(_set_result_if_open, fut, None)
                except RuntimeError:
                    return

    async def read_frame(self) -> bytes:
        if self._closed:
            raise EOFError
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[bytes] = loop.create_future()
        self._read_req_q.put((loop, fut))
        return await fut

    async def write_frame(self, payload: bytes) -> None:
        if self._closed:
            raise BrokenPipeError("stdio transport closed")
        frame = encode_frame(payload)
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[None] = loop.create_future()
        item = (frame, loop, fut)
        try:
            self._write_q.put_nowait(item)
        except queue.Full:
            await asyncio.to_thread(self._write_q.put, item)
        await fut

    async def aclose(self) -> None:
        if not self._closed:
            self._closed = True
            self._read_req_q.put(None)
            try:
                self._write_q.put_nowait(None)
            except queue.Full:
                try:
                    dropped = self._write_q.get_nowait()
                    if dropped is not None:
                        _, loop, fut = dropped
                        loop.call_soon_threadsafe(
                            _set_exception_if_open,
                            fut,
                            BrokenPipeError("stdio transport closed"),
                        )
                except queue.Empty:
                    pass
                try:
                    self._write_q.put_nowait(None)
                except queue.Full:
                    pass

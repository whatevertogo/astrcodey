"""Frame codec tests (mirrors wire::frame invariants)."""

from __future__ import annotations

import asyncio
import io
import unittest

from s5r.errors import FrameError
from s5r.frames import (
    MAX_FRAME_BYTES,
    MAX_FRAME_HEADER_BYTES,
    StdioTransport,
    _ThreadedBinaryStdioTransport,
    encode_frame,
    parse_frame_header,
)


def _reader_transport(data: bytes) -> StdioTransport:
    reader = asyncio.StreamReader()
    reader.feed_data(data)
    reader.feed_eof()
    return StdioTransport(reader, None, None)  # type: ignore[arg-type]


class FrameHeaderTest(unittest.TestCase):
    def test_round_trip(self) -> None:
        payload = b'{"type":"result"}'
        frame = encode_frame(payload)
        header, body = frame.split(b"\n", 1)
        self.assertEqual(parse_frame_header(header), len(payload))
        self.assertEqual(body, payload)

    def test_zero_length_is_valid(self) -> None:
        self.assertEqual(parse_frame_header(b"0"), 0)

    def test_rejects_empty_signed_and_spaced_headers(self) -> None:
        for header in (b"", b"+12", b" 12", b"12 "):
            with self.assertRaises(FrameError, msg=header):
                parse_frame_header(header)

    def test_rejects_oversized_and_overlong_headers(self) -> None:
        with self.assertRaises(FrameError):
            parse_frame_header(str(MAX_FRAME_BYTES + 1).encode())
        with self.assertRaises(FrameError):
            parse_frame_header(b"1" * (MAX_FRAME_HEADER_BYTES + 1))

    def test_encode_rejects_oversized_payload(self) -> None:
        with self.assertRaises(FrameError):
            encode_frame(b"x" * (MAX_FRAME_BYTES + 1))


class FrameReadTest(unittest.IsolatedAsyncioTestCase):
    async def test_read_frame(self) -> None:
        transport = _reader_transport(b"5\nhello2\nhi")
        self.assertEqual(await transport.read_frame(), b"hello")
        self.assertEqual(await transport.read_frame(), b"hi")
        with self.assertRaises(EOFError):
            await transport.read_frame()

    async def test_eof_mid_payload_is_eof(self) -> None:
        transport = _reader_transport(b"5\nhe")
        with self.assertRaises(EOFError):
            await transport.read_frame()

    async def test_rejects_bad_header(self) -> None:
        transport = _reader_transport(b"+5\nhello")
        with self.assertRaises(FrameError):
            await transport.read_frame()

    async def test_rejects_overlong_header(self) -> None:
        transport = _reader_transport(b"1" * (MAX_FRAME_HEADER_BYTES + 1) + b"\n")
        with self.assertRaises(FrameError):
            await transport.read_frame()


class ThreadedBinaryStdioTransportTest(unittest.IsolatedAsyncioTestCase):
    async def test_round_trip_read_write_eof_and_aclose(self) -> None:
        in_buf = io.BytesIO(b"5\nhello2\nhi")
        out_buf = io.BytesIO()
        transport = _ThreadedBinaryStdioTransport(in_buf, out_buf)
        try:
            self.assertEqual(await transport.read_frame(), b"hello")
            self.assertEqual(await transport.read_frame(), b"hi")
            await transport.write_frame(b'{"ok":true}')
            self.assertEqual(out_buf.getvalue(), b'11\n{"ok":true}')
            with self.assertRaises(EOFError):
                await transport.read_frame()
        finally:
            await transport.aclose()

        with self.assertRaises(EOFError):
            await transport.read_frame()

    async def test_eof_mid_payload_and_bad_headers(self) -> None:
        truncated = _ThreadedBinaryStdioTransport(io.BytesIO(b"5\nhe"), io.BytesIO())
        try:
            with self.assertRaises(EOFError):
                await truncated.read_frame()
        finally:
            await truncated.aclose()

        bad_header = _ThreadedBinaryStdioTransport(io.BytesIO(b"+5\nhello"), io.BytesIO())
        try:
            with self.assertRaises(FrameError):
                await bad_header.read_frame()
        finally:
            await bad_header.aclose()

        too_long = _ThreadedBinaryStdioTransport(
            io.BytesIO(b"1" * (MAX_FRAME_HEADER_BYTES + 1) + b"\n"),
            io.BytesIO(),
        )
        try:
            with self.assertRaises(FrameError):
                await too_long.read_frame()
        finally:
            await too_long.aclose()

    async def test_write_queue_is_bounded_and_aclose_does_not_deadlock(self) -> None:
        transport = _ThreadedBinaryStdioTransport(io.BytesIO(b""), io.BytesIO())
        try:
            self.assertEqual(transport._write_q.maxsize, 256)
        finally:
            await asyncio.wait_for(transport.aclose(), timeout=5)


if __name__ == "__main__":
    unittest.main()

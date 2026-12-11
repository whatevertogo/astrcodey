"""Handshake and feature-negotiation tests over a memory transport."""

from __future__ import annotations

import unittest

from harness import FakeHostBase
from s5r.errors import ProtocolError, S5rError, WireErrorCode
from s5r.manifest import (
    CustomEventDeclaration,
    CustomEventDelivery,
    CustomEventSubscription,
)
from s5r.protocol import (
    FEATURE_CUSTOM_EVENT_V1,
    FEATURE_EXTENSION_SERVICES_V1,
    FEATURE_MODEL_STREAM_V1,
    FEATURE_NESTED_INVOKE_V1,
    FEATURE_PROVIDER_REWRITE_V1,
    decode_message,
    encode_message,
    validate_stream_event,
)
from s5r.results import HandlerResult
from s5r.worker import Worker

ALL_FEATURES = [
    FEATURE_NESTED_INVOKE_V1,
    FEATURE_MODEL_STREAM_V1,
    FEATURE_CUSTOM_EVENT_V1,
    FEATURE_EXTENSION_SERVICES_V1,
    FEATURE_PROVIDER_REWRITE_V1,
]
EXT_ID = "test-extension"


class Handshake(FakeHostBase):
    """Minimal fake host driver used by the worker tests."""

    supported_features = ALL_FEATURES
    required_features = ALL_FEATURES


class HandshakeTest(unittest.IsolatedAsyncioTestCase):
    async def test_initialize_activate_and_clean_eof(self) -> None:
        host = Handshake(Worker(EXT_ID, "1.2.3"))
        init = await host.initialize()
        self.assertTrue(init.is_success)
        output = init.output
        self.assertEqual(output["protocol_version"], "3.0")
        self.assertEqual(
            output["worker"], {"name": EXT_ID, "version": "1.2.3"}
        )
        self.assertEqual(sorted(output["negotiated_features"]), sorted(ALL_FEATURES))
        self.assertEqual(sorted(output["supported_features"]), sorted(ALL_FEATURES))
        self.assertEqual(output["required_features"], [])
        manifest = output["manifest"]
        self.assertEqual(manifest["required_transport_features"], [])
        self.assertEqual(manifest["tools"], [])
        activate = await host.activate()
        self.assertTrue(activate.is_success)
        self.assertEqual(activate.output, {})
        await host.shutdown()

    async def test_unsupported_protocol_version_fails(self) -> None:
        host = Handshake(Worker(EXT_ID, "0.1.0"))
        result = await host.initialize(protocol_version="2.0")
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.UNSUPPORTED_PROTOCOL_VERSION)
        with self.assertRaises(S5rError):
            await host.worker_task

    async def test_extension_id_mismatch_fails(self) -> None:
        host = Handshake(Worker(EXT_ID, "0.1.0"))
        result = await host.initialize(extension_id="other-extension")
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.INVALID_REQUEST)
        with self.assertRaises(S5rError):
            await host.worker_task

    async def test_unsupported_required_feature_fails(self) -> None:
        host = Handshake(Worker(EXT_ID, "0.1.0"))
        result = await host.initialize(
            supported=["future_feature_v1"], required=["future_feature_v1"]
        )
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.UNSUPPORTED_FEATURE)
        with self.assertRaises(S5rError):
            await host.worker_task

    async def test_business_message_before_activate_is_rejected(self) -> None:
        host = Handshake(Worker(EXT_ID, "0.1.0"))
        await host.initialize()
        await host.send(
            {"type": "invoke", "id": "x-1", "operation": "s5r.runtime.ping"}
        )
        with self.assertRaises(ProtocolError):
            await host.worker_task

    async def test_eof_during_runtime_is_clean(self) -> None:
        host = Handshake(Worker(EXT_ID, "0.1.0"))
        await host.handshake()
        await host.shutdown()

    async def test_missing_worker_required_provider_rewrite_fails_with_unsupported_feature(
        self,
    ) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.on_provider_request_error(max_retries=2)
        async def on_err(event, ctx):
            return HandlerResult.ok()

        host = Handshake(worker)
        result = await host.initialize(
            supported=[FEATURE_NESTED_INVOKE_V1], required=[FEATURE_NESTED_INVOKE_V1]
        )
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.UNSUPPORTED_FEATURE)
        self.assertIn(FEATURE_PROVIDER_REWRITE_V1, result.error.message)
        with self.assertRaises(S5rError):
            await host.worker_task

    async def test_custom_events_require_custom_event_feature(self) -> None:
        for mode in ("declaration", "subscription"):
            with self.subTest(mode=mode):
                worker = Worker(EXT_ID, "0.1.0")
                if mode == "declaration":
                    worker.custom_event(
                        CustomEventDeclaration(
                            event_type="demo.done",
                            schema_version=1,
                            delivery=CustomEventDelivery.SESSION_LIVE,
                            max_payload_bytes=1024,
                        )
                    )
                else:
                    @worker.on_custom_event(
                        CustomEventSubscription(
                            id="sub-1", consumer_version=1, event_type="demo.done"
                        )
                    )
                    async def on_event(event, ctx):
                        return HandlerResult.ok()

                # Without custom_event_v1, initialize must fail with UNSUPPORTED_FEATURE.
                reject_host = Handshake(worker)
                rejected = await reject_host.initialize(
                    supported=[FEATURE_NESTED_INVOKE_V1],
                    required=[FEATURE_NESTED_INVOKE_V1],
                )
                self.assertFalse(rejected.is_success)
                self.assertEqual(rejected.error.code, WireErrorCode.UNSUPPORTED_FEATURE)
                self.assertIn(FEATURE_CUSTOM_EVENT_V1, rejected.error.message)
                with self.assertRaises(S5rError):
                    await reject_host.worker_task

        # With custom_event_v1 supported, worker advertises it as required.
        ok_worker = Worker(EXT_ID, "0.1.0")
        ok_worker.custom_event(
            CustomEventDeclaration(
                event_type="demo.done",
                schema_version=1,
                delivery=CustomEventDelivery.SESSION_LIVE,
                max_payload_bytes=1024,
            )
        )
        ok_host = Handshake(ok_worker)
        init = await ok_host.initialize()
        self.assertTrue(init.is_success)
        self.assertEqual(init.output["required_features"], [FEATURE_CUSTOM_EVENT_V1])
        await ok_host.activate()
        await ok_host.shutdown()

    def test_activate_requires_config_field(self) -> None:
        with self.assertRaises(ProtocolError):
            decode_message(encode_message({"type": "activate", "id": "act-1"}))
        decoded = decode_message(
            encode_message({"type": "activate", "id": "act-1", "config": None})
        )
        self.assertIsNone(decoded.config)

    def test_validate_stream_event_checks_field_types(self) -> None:
        for valid in (
            {"type": "started"},
            {"type": "retrying", "attempt": 1, "delay_ms": 250},
            {"type": "recovered", "attempt": 1},
            {"type": "content_delta", "content": "hi"},
            {"type": "thinking_delta", "content": "hmm"},
            {
                "type": "tool_call_start",
                "tool_call_id": "c1",
                "name": "read",
                "arguments": "{}",
            },
            {"type": "tool_call_delta", "tool_call_id": "c1", "delta": "x"},
            {"type": "tool_call_completed", "tool_call_id": "c1"},
            {"type": "usage", "input_tokens": 10, "output_tokens": 20},
            {"type": "completed", "output": {"ok": True}},
            {"type": "failed", "error": {"code": "internal_error", "message": "boom"}},
        ):
            validate_stream_event(valid)

        for invalid in (
            {"type": "retrying", "attempt": True, "delay_ms": 100},
            {"type": "retrying", "attempt": -1, "delay_ms": 100},
            {"type": "retrying", "attempt": 1, "delay_ms": "100"},
            {"type": "recovered", "attempt": "1"},
            {"type": "content_delta", "content": 123},
            {"type": "thinking_delta", "content": None},
            {
                "type": "tool_call_start",
                "tool_call_id": 1,
                "name": "read",
                "arguments": "{}",
            },
            {"type": "tool_call_delta", "tool_call_id": "c1", "delta": 42},
            {"type": "tool_call_completed", "tool_call_id": None},
            {"type": "usage", "input_tokens": True, "output_tokens": 5},
            {"type": "usage", "input_tokens": 5, "output_tokens": -1},
        ):
            with self.subTest(event=invalid):
                with self.assertRaises(ProtocolError):
                    validate_stream_event(invalid)


if __name__ == "__main__":
    unittest.main()

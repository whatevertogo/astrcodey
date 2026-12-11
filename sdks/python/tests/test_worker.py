"""Tool/hook/command round-trip, host-API, cancel, and conformance tests."""

from __future__ import annotations

import asyncio
import unittest
from dataclasses import dataclass
from unittest import mock

from harness import FakeHostBase
from memory import MemoryTransport
from test_handshake import ALL_FEATURES
from s5r import (
    CustomEventDeclaration,
    CustomEventDelivery,
    CustomEventSubscription,
    DependencyKind,
    ExtensionCapability,
    HandlerResult,
    HostClient,
    HostOperation,
    ExtensionHttpRoute,
    ProtocolError,
    ResourceAccess,
    ServiceKey,
    SlashCommand,
    S5rError,
    ToolDefinition,
    ToolPlan,
    TransportFeature,
    WireErrorCode,
    Worker,
    parse_tool_arguments,
    tool_text,
)
from s5r import worker as worker_module
from s5r.context import CancelToken
from s5r.protocol import (
    CAP_HANDLER_INVOKE,
    CAP_RUNTIME_PING,
    CONFORMANCE_HOST_ECHO,
    CONFORMANCE_NESTED,
    CONFORMANCE_STREAM,
    CONFORMANCE_UNKNOWN_ERROR,
    CONFORMANCE_UNARY,
    CONFORMANCE_WAIT_FOR_CANCEL,
    FEATURE_MODEL_STREAM_V1,
    StreamMsg,
    decode_message,
    encode_message,
)
from s5r.results import FileOperation, HostResource
from s5r.worker import (
    _MAX_IN_FLIGHT_REQUESTS,
    _STREAM_BUFFER_CAPACITY,
    _STREAM_FORWARD_BUFFER_CAPACITY,
    _WRITE_QUEUE_CAPACITY,
    _Driver,
    _OutboundPermits,
    _StreamPending,
)

EXT_ID = "test-extension"
SCOPE = {"session_id": "session-1", "working_dir": "/workspace"}


class FakeHost(FakeHostBase):
    supported_features = ALL_FEATURES
    required_features = ["nested_invoke_v1"]

    async def invoke(self, request_id: str, operation: str, input, stream: bool = False):
        await self.send(
            {
                "type": "invoke",
                "id": request_id,
                "operation": operation,
                "input": input,
                "stream": stream,
            }
        )

    async def invoke_handler(self, request_id: str, handler_id: str, event: dict):
        await self.invoke(
            request_id,
            CAP_HANDLER_INVOKE,
            {"handler_id": handler_id, "event": event},
        )


def tool_event(arguments, phase: str = "execute", **scope_extra) -> dict:
    return {
        "phase": phase,
        "arguments": arguments,
        "scope": {**SCOPE, **scope_extra},
    }


class ToolRoundTripTest(unittest.IsolatedAsyncioTestCase):
    def test_tool_timeout_is_optional_manifest_policy(self) -> None:
        plain = ToolDefinition(name="plain", description="", parameters={})
        bounded = ToolDefinition(
            name="bounded", description="", parameters={}, timeout_ms=5_000
        )

        self.assertNotIn("timeout_ms", plain.to_manifest())
        self.assertEqual(bounded.to_manifest()["timeout_ms"], 5_000)

    async def test_tool_execute_and_plan(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def planner(arguments, ctx):
            self.assertEqual(ctx.session_id, "session-1")
            return ToolPlan(
                [
                    ResourceAccess.file(FileOperation.READ, "/workspace/probe.txt"),
                    ResourceAccess.host(HostResource.MODEL),
                ]
            )

        @worker.tool(
            ToolDefinition(
                name="echo",
                description="Echo text",
                parameters={"type": "object"},
            ),
            planner=planner,
        )
        async def echo(arguments, ctx):
            self.assertEqual(ctx.extension_id, EXT_ID)
            self.assertEqual(ctx.working_dir, "/workspace")
            return tool_text(f"echo:{arguments['text']}")

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler(
            "r-1", f"{EXT_ID}:tool:echo", tool_event({"text": "hi"})
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(
            result.output,
            {
                "effect": "tool_outcome",
                "data": {"content": "echo:hi", "is_error": False},
            },
        )
        await host.invoke_handler(
            "r-2", f"{EXT_ID}:tool:echo", tool_event({"text": "hi"}, phase="plan")
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["effect"], "tool_plan")
        self.assertEqual(
            result.output["data"]["resources"],
            [
                {
                    "kind": "file",
                    "operation": "read",
                    "path": "/workspace/probe.txt",
                    "recursive": False,
                },
                {"kind": "host", "resource": "model"},
            ],
        )
        await host.shutdown()

    async def test_unknown_handler_and_bad_phase_fail(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:ghost", tool_event({}))
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.UNKNOWN_HANDLER)
        await host.invoke_handler("r-2", "other-extension:tool:echo", tool_event({}))
        result = await host.recv()
        self.assertEqual(result.error.code, WireErrorCode.UNKNOWN_HANDLER)
        await host.invoke_handler("r-3", f"{EXT_ID}:hook:ghost", {})
        result = await host.recv()
        self.assertEqual(result.error.code, WireErrorCode.UNKNOWN_HANDLER)
        await host.shutdown()

    async def test_handler_error_becomes_failure_result(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="fail", description="", parameters={}))
        async def fail(arguments, ctx):
            raise S5rError.of(WireErrorCode.INVALID_INPUT, "bad arguments")

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:fail", tool_event({}))
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.INVALID_INPUT)
        self.assertEqual(result.error.message, "bad arguments")
        await host.shutdown()

    async def test_hook_and_command_round_trip(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.on_pre_tool_use
        async def pre_tool_use(event, ctx):
            self.assertEqual(ctx.tool_call_id, "call-1")
            return HandlerResult.ok()

        @worker.command(SlashCommand(name="inspect", description="Inspect"))
        async def inspect_command(ctx):
            self.assertEqual(ctx.argument, "--verbose")
            self.assertEqual(ctx.invocation.kind, "execute")
            return HandlerResult.of("ok", {"done": True})

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler(
            "r-1",
            f"{EXT_ID}:hook:pre_tool_use",
            {"input": {**SCOPE, "tool_call_id": "call-1"}},
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output, {"effect": "ok"})

        await host.invoke_handler(
            "r-2",
            f"{EXT_ID}:command:inspect",
            {
                "on": "command",
                "input": {
                    **SCOPE,
                    "command_name": "inspect",
                    "argument": "--verbose",
                    "model": {"profile_name": "p", "model": "m", "provider_kind": "k"},
                },
            },
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"], {"done": True})
        await host.shutdown()

    async def test_hook_missing_scope_facts_fails(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.on_pre_tool_use
        async def pre_tool_use(event, ctx):
            return HandlerResult.ok()

        @worker.tool(ToolDefinition(name="echo", description="", parameters={}))
        async def echo(arguments, ctx):
            return tool_text("ok")

        host = FakeHost(worker)
        await host.handshake()
        for hook_input in ({}, {"session_id": "", "working_dir": "/workspace"}):
            await host.invoke_handler(
                "r-1", f"{EXT_ID}:hook:pre_tool_use", {"input": hook_input}
            )
            result = await host.recv()
            self.assertFalse(result.is_success)
            self.assertEqual(result.error.code, WireErrorCode.CONTEXT_UNAVAILABLE)

        await host.invoke_handler(
            "r-2",
            f"{EXT_ID}:tool:echo",
            {
                "phase": "execute",
                "arguments": {},
                "scope": {"session_id": "", "working_dir": "/workspace"},
            },
        )
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.CONTEXT_UNAVAILABLE)
        await host.shutdown()


class HostApiTest(unittest.IsolatedAsyncioTestCase):
    async def test_host_client_round_trip_with_parent(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="lookup", description="", parameters={}))
        async def lookup(arguments, ctx):
            self.assertTrue(HostClient.host_supports(HostOperation.SESSION_STATE_READ))
            state = await HostClient.session_state().read({"key": "goal"})
            return tool_text(f"goal:{state['content']}")

        host = FakeHost(worker, host_operations=[HostOperation.SESSION_STATE_READ])
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:lookup", tool_event({}))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_STATE_READ)
        self.assertEqual(nested.parent_invoke_id, "r-1")
        self.assertEqual(nested.input, {"key": "goal"})
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"content": "active"},
            }
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"]["content"], "goal:active")
        await host.shutdown()

    async def test_unsupported_operation_fails_locally(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="lookup", description="", parameters={}))
        async def lookup(arguments, ctx):
            await HostClient.session_state().read({"key": "goal"})
            return HandlerResult.ok()

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:lookup", tool_event({}))
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.UNSUPPORTED)
        await host.shutdown()

    async def test_host_client_outside_invocation_is_unavailable(self) -> None:
        with self.assertRaises(S5rError) as raised:
            HostClient.host_supports(HostOperation.SESSION_STATE_READ)
        self.assertEqual(raised.exception.code, WireErrorCode.CONTEXT_UNAVAILABLE)

    async def test_queue_or_start_and_defer_context(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="steer", description="", parameters={}))
        async def steer(arguments, ctx):
            queued = await HostClient.session_control().queue_or_start(
                {"target_session_id": ctx.session_id, "content": "later"}
            )
            deferred = await ctx.defer_context("remember this")
            return tool_text(f"{queued['status']}:{deferred['status']}")

        host = FakeHost(
            worker,
            host_operations=[
                HostOperation.SESSION_CONTROL_QUEUE_OR_START,
                HostOperation.SESSION_CONTROL_DEFER_CONTEXT,
            ],
        )
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:steer", tool_event({}))

        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_CONTROL_QUEUE_OR_START)
        self.assertEqual(nested.parent_invoke_id, "r-1")
        self.assertEqual(
            nested.input, {"target_session_id": "session-1", "content": "later"}
        )
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"status": "queued", "queue_len": 1},
            }
        )

        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_CONTROL_DEFER_CONTEXT)
        self.assertEqual(
            nested.input,
            {"target_session_id": "session-1", "content": "remember this"},
        )
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"status": "injected", "turn_id": "turn-1"},
            }
        )

        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"]["content"], "queued:injected")
        await host.shutdown()

    async def test_no_active_turn_error_passes_through(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="steer", description="", parameters={}))
        async def steer(arguments, ctx):
            await ctx.defer_context("remember this")
            return HandlerResult.ok()

        host = FakeHost(
            worker, host_operations=[HostOperation.SESSION_CONTROL_DEFER_CONTEXT]
        )
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:steer", tool_event({}))
        nested = await host.recv()
        await host.send(
            {
                "type": "result",
                "status": "failure",
                "id": nested.id,
                "kind": "invoke",
                "error": {
                    "code": "no_active_turn",
                    "message": "session has no active turn",
                },
            }
        )
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.NO_ACTIVE_TURN)
        await host.shutdown()

    async def test_model_stream_round_trip(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="chat", description="", parameters={}))
        async def chat(arguments, ctx):
            output = await HostClient.models().chat_collected(
                {"messages": [{"role": "user", "content": "hi"}]}
            )
            return tool_text(output["content"])

        host = FakeHost(worker, host_operations=[HostOperation.LLM_CHAT])
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:chat", tool_event({}))
        stream_request = await host.recv()
        self.assertEqual(stream_request.operation, HostOperation.LLM_CHAT)
        self.assertTrue(stream_request.stream)
        for event in (
            {"type": "started"},
            {"type": "content_delta", "content": "he"},
            {"type": "content_delta", "content": "llo"},
            {"type": "completed", "output": {"content": "hello"}},
        ):
            await host.send({"type": "stream", "id": stream_request.id, "event": event})
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"]["content"], "hello")
        await host.shutdown()


class CancelTest(unittest.IsolatedAsyncioTestCase):
    async def test_cancel_stops_handler_and_worker_stays_responsive(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        started = asyncio.Event()

        @worker.tool(ToolDefinition(name="slow", description="", parameters={}))
        async def slow(arguments, ctx):
            started.set()
            await ctx.cancel_token.wait_cancelled()
            raise S5rError.of(WireErrorCode.CANCELLED, "slow tool cancelled")

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:slow", tool_event({}))
        await asyncio.wait_for(started.wait(), timeout=5)
        await host.send({"type": "cancel", "id": "r-1", "reason": "caller_dropped"})
        await host.invoke("r-2", CAP_RUNTIME_PING, None)
        result = await host.recv()
        # The cancelled invocation produces no result; the next frame is the ping.
        self.assertEqual(result.id, "r-2")
        self.assertEqual(result.output, {"ok": True})
        await host.shutdown()

    async def test_handler_suppressing_cancelled_error_emits_no_spurious_success(
        self,
    ) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        started = asyncio.Event()

        @worker.tool(ToolDefinition(name="swallow", description="", parameters={}))
        async def swallow(arguments, ctx):
            started.set()
            try:
                await ctx.cancel_token.wait_cancelled()
            except asyncio.CancelledError:
                return tool_text("spurious")
            return tool_text("spurious")

        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:swallow", tool_event({}))
        await asyncio.wait_for(started.wait(), timeout=5)
        await host.send({"type": "cancel", "id": "r-1", "reason": "caller_dropped"})
        await host.invoke("r-2", CAP_RUNTIME_PING, None)
        result = await host.recv()
        self.assertEqual(result.id, "r-2")
        self.assertEqual(result.output, {"ok": True})
        await host.shutdown()

    async def test_inbound_stream_cancel_stops_active_producer_and_stays_responsive(
        self,
    ) -> None:
        producer_closed = asyncio.Event()
        yielded_first = asyncio.Event()

        class StreamingWorker(Worker):
            async def _dispatch(self, message, token, driver):
                if message.operation == "test.slow_stream":
                    async def producer():
                        try:
                            yield {"type": "started"}
                            yielded_first.set()
                            await asyncio.Future()
                        finally:
                            producer_closed.set()

                    return "stream", producer()
                return await super()._dispatch(message, token, driver)

        worker = StreamingWorker(EXT_ID, "0.1.0")
        host = FakeHost(worker)
        await host.handshake()
        await host.invoke("s-1", "test.slow_stream", None, stream=True)
        first = await host.recv()
        self.assertEqual(first.id, "s-1")
        self.assertEqual(first.event, {"type": "started"})
        await asyncio.wait_for(yielded_first.wait(), timeout=5)

        await host.send({"type": "cancel", "id": "s-1", "reason": "caller_dropped"})
        await asyncio.wait_for(producer_closed.wait(), timeout=5)

        await host.invoke("p-1", CAP_RUNTIME_PING, None)
        ping = await host.recv()
        self.assertEqual(ping.id, "p-1")
        self.assertEqual(ping.output, {"ok": True})
        await host.shutdown()

    async def test_inbound_stream_producer_exception_sends_terminal_failed(
        self,
    ) -> None:
        class FailingStreamWorker(Worker):
            async def _dispatch(self, message, token, driver):
                if message.operation == "test.s5r_fail":
                    async def s5r_fail():
                        yield {"type": "started"}
                        raise S5rError.of(WireErrorCode.RATE_LIMITED, "slow down")

                    return "stream", s5r_fail()
                if message.operation == "test.runtime_fail":
                    async def runtime_fail():
                        yield {"type": "started"}
                        raise RuntimeError("producer exploded")

                    return "stream", runtime_fail()
                return await super()._dispatch(message, token, driver)

        worker = FailingStreamWorker(EXT_ID, "0.1.0")
        host = FakeHost(worker)
        await host.handshake()

        await host.invoke("s-1", "test.s5r_fail", None, stream=True)
        self.assertEqual((await host.recv()).event, {"type": "started"})
        failed_1 = await host.recv()
        self.assertEqual(failed_1.event["type"], "failed")
        self.assertEqual(failed_1.event["error"]["code"], WireErrorCode.RATE_LIMITED)

        await host.invoke("s-2", "test.runtime_fail", None, stream=True)
        self.assertEqual((await host.recv()).event, {"type": "started"})
        failed_2 = await host.recv()
        self.assertEqual(failed_2.event["type"], "failed")
        self.assertEqual(failed_2.event["error"]["code"], WireErrorCode.INTERNAL_ERROR)
        self.assertIn("producer exploded", failed_2.event["error"]["message"])
        await host.shutdown()


class ConformanceOpsTest(unittest.IsolatedAsyncioTestCase):
    async def test_builtin_conformance_operations(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(worker, host_operations=[CONFORMANCE_HOST_ECHO])
        await host.handshake()

        await host.invoke("r-1", CAP_RUNTIME_PING, None)
        self.assertEqual((await host.recv()).output, {"ok": True})

        fixture = {"fixture": "echo"}
        await host.invoke("r-2", CONFORMANCE_UNARY, fixture)
        self.assertEqual((await host.recv()).output, fixture)

        await host.invoke("r-3", CONFORMANCE_STREAM, fixture, stream=True)
        events = []
        while True:
            message = await host.recv()
            events.append(message.event)
            if message.event["type"] in ("completed", "failed"):
                break
        self.assertEqual(
            events,
            [
                {"type": "started"},
                {"type": "content_delta", "content": "first"},
                {"type": "content_delta", "content": "second"},
                {"type": "completed", "output": fixture},
            ],
        )

        await host.invoke("r-4", CONFORMANCE_NESTED, fixture)
        nested = await host.recv()
        self.assertEqual(nested.operation, CONFORMANCE_HOST_ECHO)
        self.assertEqual(nested.parent_invoke_id, "r-4")
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": fixture,
            }
        )
        self.assertEqual((await host.recv()).output, fixture)

        await host.invoke("r-5", CONFORMANCE_UNKNOWN_ERROR, None)
        result = await host.recv()
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, "future_conformance_error")

        await host.invoke("r-6", CONFORMANCE_WAIT_FOR_CANCEL, None)
        # FIFO ping ensures the driver has registered r-6 before we cancel it.
        await host.invoke("r-6-sync", CAP_RUNTIME_PING, None)
        self.assertEqual((await host.recv()).id, "r-6-sync")
        await host.send({"type": "cancel", "id": "r-6", "reason": "caller_dropped"})
        await host.invoke("r-7", CAP_RUNTIME_PING, None)
        self.assertEqual((await host.recv()).id, "r-7")
        await host.shutdown()


class DisposeRootTest(unittest.IsolatedAsyncioTestCase):
    async def test_dispose_root_ack_round_trip(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="cleanup", description="", parameters={}))
        async def cleanup(arguments, ctx):
            await HostClient.session_control().dispose_root("root-1")
            return tool_text("disposed")

        host = FakeHost(worker, host_operations=[HostOperation.SESSION_ROOT_DISPOSE])
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:cleanup", tool_event({}))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_DISPOSE)
        self.assertEqual(nested.parent_invoke_id, "r-1")
        self.assertEqual(nested.input, {"target_session_id": "root-1"})
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"ok": True},
            }
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"]["content"], "disposed")
        await host.shutdown()

    async def test_dispose_root_rejects_bad_ack(self) -> None:
        for output in ({"ok": False}, {"ok": True, "unexpected": 1}, {}):
            with self.subTest(output=output):
                worker = Worker(EXT_ID, "0.1.0")

                @worker.tool(
                    ToolDefinition(name="cleanup", description="", parameters={})
                )
                async def cleanup(arguments, ctx):
                    await HostClient.session_control().dispose_root("root-1")
                    return tool_text("unreachable")

                host = FakeHost(
                    worker, host_operations=[HostOperation.SESSION_ROOT_DISPOSE]
                )
                await host.handshake()
                await host.invoke_handler(
                    "r-1", f"{EXT_ID}:tool:cleanup", tool_event({})
                )
                nested = await host.recv()
                await host.send(
                    {
                        "type": "result",
                        "status": "success",
                        "id": nested.id,
                        "kind": "invoke",
                        "output": output,
                    }
                )
                result = await host.recv()
                self.assertFalse(result.is_success)
                self.assertEqual(result.error.code, WireErrorCode.INVALID_RESPONSE)
                await host.shutdown()


class RootCustomizeForkTest(unittest.IsolatedAsyncioTestCase):
    async def test_create_root_sends_only_set_fields(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.tool(ToolDefinition(name="spawn", description="", parameters={}))
        async def spawn(arguments, ctx):
            await HostClient.session_control().create_root(
                system_prompt="nightly reviewer",
                tool_selection={"mode": "only", "names": ["read"]},
            )
            return tool_text("spawned")

        host = FakeHost(worker, host_operations=[HostOperation.SESSION_ROOT_CREATE])
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:spawn", tool_event({}))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_CREATE)
        self.assertEqual(
            nested.input,
            {
                "system_prompt": "nightly reviewer",
                "tool_selection": {"mode": "only", "names": ["read"]},
            },
        )
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"session_id": "root-1"},
            }
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(result.output["data"]["content"], "spawned")
        await host.shutdown()

    async def test_fork_root_round_trip(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        observed = []

        @worker.tool(ToolDefinition(name="branch", description="", parameters={}))
        async def branch(arguments, ctx):
            observed.append(
                await HostClient.session_control().fork_root("root-1", at_cursor="7")
            )
            return tool_text("branched")

        host = FakeHost(worker, host_operations=[HostOperation.SESSION_ROOT_FORK])
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:tool:branch", tool_event({}))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_FORK)
        self.assertEqual(
            nested.input, {"source_session_id": "root-1", "at_cursor": "7"}
        )
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"session_id": "fork-1"},
            }
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(observed, [{"session_id": "fork-1"}])
        await host.shutdown()

    async def test_background_host_customized_create_and_fork(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(
            worker,
            host_operations=[
                HostOperation.SESSION_ROOT_CREATE,
                HostOperation.SESSION_ROOT_FORK,
            ],
        )
        background = worker.background_host()
        await host.handshake()
        background_host = await asyncio.wait_for(background, timeout=5)
        roots = background_host.root_sessions()

        create = asyncio.create_task(roots.create_root("/workspace", model_preference="small"))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_CREATE)
        self.assertEqual(
            nested.input,
            {"working_dir": "/workspace", "model_preference": "small"},
        )
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"session_id": "root-1"},
            }
        )
        self.assertEqual((await create)["session_id"], "root-1")

        fork = asyncio.create_task(roots.fork_root("root-1"))
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_FORK)
        self.assertIsNone(nested.parent_invoke_id)
        self.assertEqual(nested.input, {"source_session_id": "root-1"})
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"session_id": "fork-1"},
            }
        )
        self.assertEqual((await fork)["session_id"], "fork-1")
        await host.shutdown()


class HttpRouteTest(unittest.IsolatedAsyncioTestCase):
    def test_route_validation(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def noop(request, ctx):
            return {"status": 200, "body": None}

        for route in (
            ExtensionHttpRoute.public("FETCH", "/health"),
            ExtensionHttpRoute(method="GET", path="/health", access="anonymous"),
            ExtensionHttpRoute.public("GET", "/files/../secret"),
            ExtensionHttpRoute.public("GET", "/trailing/"),
            ExtensionHttpRoute.public("GET", "/double//slash"),
            ExtensionHttpRoute.public("GET", "/{id}/{id}"),
            ExtensionHttpRoute.public("GET", "/bad-{param}"),
            ExtensionHttpRoute(method="POST", path="/body", max_body_bytes=0),
            ExtensionHttpRoute(method="POST", path="/body", max_body_bytes=1024 * 1024 + 1),
        ):
            with self.subTest(route=route):
                with self.assertRaises(S5rError) as raised:
                    worker.http_route(route, noop)
                self.assertEqual(raised.exception.code, WireErrorCode.INVALID_HTTP_ROUTE)

    def test_conflicting_route_registration(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def noop(request, ctx):
            return {"status": 200, "body": None}

        worker.http_route(ExtensionHttpRoute.public("GET", "/future-tasks/{id}"), noop)
        with self.assertRaises(S5rError) as raised:
            worker.http_route(ExtensionHttpRoute.public("GET", "/future-tasks/{jobId}"), noop)
        self.assertEqual(raised.exception.code, WireErrorCode.DUPLICATE_REGISTRATION)
        # Different access or method does not conflict.
        worker.http_route(ExtensionHttpRoute.authenticated("GET", "/future-tasks/{jobId}"), noop)
        worker.http_route(ExtensionHttpRoute.public("POST", "/future-tasks/{jobId}"), noop)
        # Same shape but non-overlapping patterns coexist.
        worker.http_route(ExtensionHttpRoute.public("GET", "/notes/{id}"), noop)
        self.assertEqual(len(worker._http_route_manifest), 4)

    async def test_manifest_and_dispatch_round_trip(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.http_route(ExtensionHttpRoute.public("GET", "/health"))
        async def health(request, ctx):
            self.assertEqual(ctx.extension_id, EXT_ID)
            self.assertEqual(
                request,
                {
                    "method": "GET",
                    "path": "/health",
                    "path_params": {},
                    "query": "verbose=1",
                    "body": None,
                },
            )
            return {"status": 200, "body": {"ok": True}}

        host = FakeHost(worker)
        init = await host.initialize()
        self.assertEqual(
            init.output["manifest"]["http_routes"],
            [
                {
                    "route": {
                        "method": "GET",
                        "path": "/health",
                        "access": "public",
                        "description": "",
                        "max_body_bytes": 64 * 1024,
                    },
                    "handler_id": f"{EXT_ID}:http:route_0",
                }
            ],
        )
        await host.activate()
        await host.invoke_handler(
            "r-1",
            f"{EXT_ID}:http:route_0",
            {"method": "GET", "path": "/health", "query": "verbose=1"},
        )
        result = await host.recv()
        self.assertTrue(result.is_success)
        self.assertEqual(
            result.output,
            {"effect": "http_response", "data": {"status": 200, "body": {"ok": True}}},
        )
        await host.shutdown()

    async def test_unknown_route_and_invalid_payload(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def health(request, ctx):
            return {"status": 200, "body": None}

        worker.http_route(ExtensionHttpRoute.public("GET", "/health"), health)
        host = FakeHost(worker)
        await host.handshake()
        await host.invoke_handler("r-1", f"{EXT_ID}:http:route_9", {})
        result = await host.recv()
        self.assertEqual(result.error.code, WireErrorCode.UNKNOWN_HANDLER)
        for event in (
            "not-an-object",
            {"method": "FETCH", "path": "/health"},
            {"method": "GET", "path": "/health", "headers": {}},
            {"method": "GET", "path": "/health", "path_params": {"id": 42}},
        ):
            await host.invoke_handler("r-2", f"{EXT_ID}:http:route_0", event)
            result = await host.recv()
            self.assertEqual(result.error.code, WireErrorCode.INVALID_INPUT)
        await host.shutdown()

    async def test_invalid_response_fails(self) -> None:
        for response in ({"status": 99, "body": None}, {"status": 200}, "oops"):
            with self.subTest(response=response):
                worker = Worker(EXT_ID, "0.1.0")

                async def broken(request, ctx):
                    return response

                worker.http_route(ExtensionHttpRoute.public("GET", "/health"), broken)
                host = FakeHost(worker)
                await host.handshake()
                await host.invoke_handler(
                    "r-1",
                    f"{EXT_ID}:http:route_0",
                    {"method": "GET", "path": "/health"},
                )
                result = await host.recv()
                self.assertFalse(result.is_success)
                self.assertEqual(
                    result.error.code, WireErrorCode.SERIALIZATION_FAILED
                )
                await host.shutdown()


class ShutdownHookTest(unittest.IsolatedAsyncioTestCase):
    async def test_hook_runs_on_clean_eof_without_host_access(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        observed = []

        async def cleanup():
            with self.assertRaises(S5rError) as raised:
                HostClient.host_supports(HostOperation.SESSION_STATE_READ)
            observed.append(raised.exception.code)

        worker.on_shutdown(cleanup)
        host = FakeHost(worker)
        await host.handshake()
        await host.shutdown()
        self.assertEqual(observed, [WireErrorCode.CONTEXT_UNAVAILABLE])

    async def test_hook_error_surfaces_after_clean_driver_exit(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def cleanup():
            raise S5rError.of(WireErrorCode.STORAGE_IO_ERROR, "flush failed")

        worker.on_shutdown(cleanup)
        host = FakeHost(worker)
        await host.handshake()
        host.transport.close_write()
        with self.assertRaises(S5rError) as raised:
            await host.worker_task
        self.assertEqual(raised.exception.code, WireErrorCode.STORAGE_IO_ERROR)

    async def test_plain_hook_error_is_wrapped(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def cleanup():
            raise RuntimeError("boom")

        worker.on_shutdown(cleanup)
        host = FakeHost(worker)
        await host.handshake()
        host.transport.close_write()
        with self.assertRaises(S5rError) as raised:
            await host.worker_task
        self.assertEqual(raised.exception.code, WireErrorCode.INTERNAL_ERROR)
        self.assertIn("boom", raised.exception.payload.message)

    async def test_hook_runs_but_driver_error_stays_authoritative(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        observed = []

        async def cleanup():
            observed.append("ran")
            raise S5rError.of(WireErrorCode.STORAGE_IO_ERROR, "flush failed")

        worker.on_shutdown(cleanup)
        host = FakeHost(worker)
        await host.handshake()
        # A result for an unknown request is a local protocol violation.
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": "ghost",
                "kind": "invoke",
                "output": None,
            }
        )
        with self.assertRaises(ProtocolError):
            await host.worker_task
        self.assertEqual(observed, ["ran"])

    async def test_hook_does_not_run_when_activation_fails(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        observed = []

        async def activate(config):
            raise S5rError.of(WireErrorCode.INVALID_INPUT, "bad config")

        async def cleanup():
            observed.append("ran")

        worker.on_activate(activate)
        worker.on_shutdown(cleanup)
        host = FakeHost(worker)
        await host.initialize()
        result = await host.activate()
        self.assertFalse(result.is_success)
        with self.assertRaises(S5rError):
            await host.worker_task
        self.assertEqual(observed, [])


class BackgroundHostTest(unittest.IsolatedAsyncioTestCase):
    async def test_delivered_after_activation_with_root_scope(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(
            worker,
            host_operations=[
                HostOperation.SESSION_ROOT_CREATE,
                HostOperation.SESSION_ROOT_DISPOSE,
            ],
        )
        background = worker.background_host()
        await host.handshake()
        background_host = await asyncio.wait_for(background, timeout=5)
        self.assertTrue(background_host.host_supports(HostOperation.SESSION_ROOT_CREATE))
        self.assertFalse(background_host.host_supports(HostOperation.SESSION_STATE_READ))

        create = asyncio.create_task(background_host.root_sessions().create_root())
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_CREATE)
        self.assertIsNone(nested.parent_invoke_id)
        self.assertEqual(nested.input, {})
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"session_id": "root-1"},
            }
        )
        self.assertEqual((await create)["session_id"], "root-1")

        dispose = asyncio.create_task(
            background_host.root_sessions().dispose_root("root-1")
        )
        nested = await host.recv()
        self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_DISPOSE)
        self.assertIsNone(nested.parent_invoke_id)
        self.assertEqual(nested.input, {"target_session_id": "root-1"})
        await host.send(
            {
                "type": "result",
                "status": "success",
                "id": nested.id,
                "kind": "invoke",
                "output": {"ok": True},
            }
        )
        await dispose
        await host.shutdown()

    async def test_dispose_root_rejects_bad_ack(self) -> None:
        for output in ({"ok": False}, {"ok": True, "unexpected": 1}, {}):
            with self.subTest(output=output):
                worker = Worker(EXT_ID, "0.1.0")
                host = FakeHost(
                    worker, host_operations=[HostOperation.SESSION_ROOT_DISPOSE]
                )
                background = worker.background_host()
                await host.handshake()
                background_host = await asyncio.wait_for(background, timeout=5)

                dispose = asyncio.create_task(
                    background_host.root_sessions().dispose_root("root-1")
                )
                nested = await host.recv()
                self.assertEqual(nested.operation, HostOperation.SESSION_ROOT_DISPOSE)
                self.assertIsNone(nested.parent_invoke_id)
                self.assertEqual(nested.input, {"target_session_id": "root-1"})
                await host.send(
                    {
                        "type": "result",
                        "status": "success",
                        "id": nested.id,
                        "kind": "invoke",
                        "output": output,
                    }
                )
                with self.assertRaises(S5rError) as raised:
                    await dispose
                self.assertEqual(
                    raised.exception.code, WireErrorCode.INVALID_RESPONSE
                )
                await host.shutdown()

    async def test_repeated_registration_supersedes_previous_future(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        first = worker.background_host()
        second = worker.background_host()
        self.assertTrue(first.cancelled())
        self.assertFalse(second.done())
        host = FakeHost(worker)
        await host.handshake()
        background_host = await asyncio.wait_for(second, timeout=5)
        self.assertFalse(background_host.host_supports(HostOperation.SESSION_ROOT_CREATE))
        await host.shutdown()

    async def test_registration_after_serve_start_fails(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(worker)
        await host.handshake()
        with self.assertRaises(S5rError) as raised:
            worker.background_host()
        self.assertEqual(raised.exception.code, WireErrorCode.INVALID_INPUT)
        await host.shutdown()

    async def test_future_fails_when_handshake_fails(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def activate(config):
            raise S5rError.of(WireErrorCode.INVALID_INPUT, "bad config")

        worker.on_activate(activate)
        background = worker.background_host()
        host = FakeHost(worker)
        await host.initialize()
        result = await host.activate()
        self.assertFalse(result.is_success)
        with self.assertRaises(S5rError):
            await background
        with self.assertRaises(S5rError):
            await host.worker_task

    async def test_calls_fail_closed_after_the_driver_stops(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        host = FakeHost(worker, host_operations=[HostOperation.SESSION_ROOT_CREATE])
        background = worker.background_host()
        await host.handshake()
        background_host = await asyncio.wait_for(background, timeout=5)
        await host.shutdown()
        with self.assertRaises(S5rError) as raised:
            await background_host.root_sessions().create_root()
        self.assertEqual(raised.exception.code, WireErrorCode.PEER_CLOSED)


class ParseHelperTest(unittest.TestCase):
    def test_parse_tool_arguments_dataclass(self) -> None:
        @dataclass
        class GreetArgs:
            name: str

        args = parse_tool_arguments({"name": "world"}, GreetArgs)
        self.assertEqual(args.name, "world")
        with self.assertRaises(S5rError):
            parse_tool_arguments({"unknown": 1}, GreetArgs)
        with self.assertRaises(S5rError):
            parse_tool_arguments({}, GreetArgs)

    def test_parse_tool_arguments_raw(self) -> None:
        self.assertEqual(parse_tool_arguments({"a": 1}), {"a": 1})


class DriverBackpressureTest(unittest.IsolatedAsyncioTestCase):
    async def test_saturated_stream_queue_retains_the_terminal_failure(self) -> None:
        transport, _ = MemoryTransport.pair()
        driver = _Driver(transport, Worker(EXT_ID, "0.1.0"), set(), [])
        pending = _StreamPending()
        driver._pending["stream-1"] = pending
        for index in range(_STREAM_BUFFER_CAPACITY):
            pending.queue.put_nowait({"type": "content_delta", "content": str(index)})

        driver._fail_stream(
            "stream-1",
            pending,
            S5rError.of(WireErrorCode.PEER_OVERLOADED, "queue full"),
            cancel_reason=None,
        )

        items = [pending.queue.get_nowait() for _ in range(_STREAM_BUFFER_CAPACITY)]
        self.assertIsInstance(items[-1], S5rError)

    async def test_shutdown_does_not_wait_on_a_full_queue_after_writer_exit(self) -> None:
        transport, _ = MemoryTransport.pair()
        driver = _Driver(transport, Worker(EXT_ID, "0.1.0"), set(), [])
        for index in range(_WRITE_QUEUE_CAPACITY):
            driver._write_queue.put_nowait({"index": index})
        writer = asyncio.create_task(asyncio.sleep(0))
        await writer

        await asyncio.wait_for(driver._shutdown(writer), timeout=0.1)


def make_driver(features=()) -> _Driver:
    transport, _ = MemoryTransport.pair()
    return _Driver(transport, Worker(EXT_ID, "0.1.0"), set(features), [])


class OutboundWriteFailureTest(unittest.IsolatedAsyncioTestCase):
    def fill_write_queue(self, driver: _Driver) -> None:
        for index in range(_WRITE_QUEUE_CAPACITY):
            driver._write_queue.put_nowait({"index": index})

    async def test_write_is_fail_fast_when_the_queue_is_full(self) -> None:
        driver = make_driver()
        self.fill_write_queue(driver)
        with self.assertRaises(ProtocolError):
            await driver._write({"type": "noop"})

    async def test_invoke_write_failure_releases_the_pending_entry(self) -> None:
        driver = make_driver()
        self.fill_write_queue(driver)
        with self.assertRaises(S5rError) as raised:
            await driver.invoke("astrcode.session.state.read", {})
        self.assertEqual(raised.exception.code, WireErrorCode.PEER_OVERLOADED)
        self.assertEqual(raised.exception.payload.message, "peer write queue is full")
        self.assertEqual(driver._pending, {})
        self.assertEqual(driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS)

    async def test_invoke_stream_write_failure_releases_the_pending_entry(self) -> None:
        driver = make_driver(features={FEATURE_MODEL_STREAM_V1})
        self.fill_write_queue(driver)
        with self.assertRaises(S5rError) as raised:
            driver.invoke_stream("astrcode.llm.chat", {})
        self.assertEqual(raised.exception.code, WireErrorCode.PEER_OVERLOADED)
        self.assertEqual(raised.exception.payload.message, "peer write queue is full")
        self.assertEqual(driver._pending, {})
        self.assertEqual(driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS)


class OutboundAdmissionAndTombstoneTest(unittest.IsolatedAsyncioTestCase):
    async def test_nested_outbound_requests_enforce_max_in_flight(self) -> None:
        from s5r.protocol import FEATURE_NESTED_INVOKE_V1, ResultMsg

        driver = make_driver(features={FEATURE_NESTED_INVOKE_V1, FEATURE_MODEL_STREAM_V1})
        driver._inbound["parent-1"] = (asyncio.create_task(asyncio.sleep(10)), CancelToken())
        tasks = [
            asyncio.create_task(
                driver.invoke("astrcode.session.state.read", {}, parent_invoke_id="parent-1")
            )
            for _ in range(_MAX_IN_FLIGHT_REQUESTS)
        ]
        await asyncio.sleep(0)

        with self.assertRaises(S5rError) as raised:
            await driver.invoke("astrcode.session.state.read", {}, parent_invoke_id="parent-1")
        self.assertEqual(raised.exception.code, WireErrorCode.PEER_OVERLOADED)
        self.assertEqual(
            raised.exception.payload.message,
            "peer has reached its in-flight request limit",
        )

        # Completing one pending request (and draining its outbound frame) frees its permit.
        driver._write_queue.get_nowait()
        first_id = next(iter(driver._pending))
        driver._route_result(ResultMsg(id=first_id, kind="invoke", output={"ok": True}))
        self.assertEqual(await tasks[0], {"ok": True})

        replacement = asyncio.create_task(
            driver.invoke("astrcode.session.state.read", {}, parent_invoke_id="parent-1")
        )
        await asyncio.sleep(0)
        self.assertEqual(len(driver._pending), _MAX_IN_FLIGHT_REQUESTS)

        for task in [*tasks[1:], replacement]:
            task.cancel()
        driver._inbound["parent-1"][0].cancel()
        await asyncio.gather(
            *tasks[1:],
            replacement,
            driver._inbound["parent-1"][0],
            return_exceptions=True,
        )

    async def test_cancelled_stream_terminal_event_evicts_tombstone(self) -> None:
        driver = make_driver(features={FEATURE_MODEL_STREAM_V1})
        stream = driver.invoke_stream("astrcode.llm.chat", {})
        request_id = next(iter(driver._pending))
        pending = driver._pending[request_id]
        driver._route_stream(StreamMsg(id=request_id, event={"type": "started"}))
        self.assertEqual(await anext(stream), {"type": "started"})
        await stream.aclose()
        if isinstance(pending, _StreamPending) and pending.forward_task is not None:
            await asyncio.gather(pending.forward_task, return_exceptions=True)
        self.assertIn(request_id, driver._tombstones)

        driver._route_stream(
            StreamMsg(id=request_id, event={"type": "content_delta", "content": "late"})
        )
        self.assertIn(request_id, driver._tombstones)

        driver._route_stream(
            StreamMsg(id=request_id, event={"type": "completed", "output": {}})
        )
        self.assertNotIn(request_id, driver._tombstones)

    async def test_outbound_permits_cancelled_woken_waiter_wakes_next_waiter(
        self,
    ) -> None:
        permits = _OutboundPermits(1)
        release_first = permits.try_acquire()
        waiter_a = asyncio.create_task(permits.acquire())
        waiter_b = asyncio.create_task(permits.acquire())
        await asyncio.sleep(0)
        self.assertEqual(len(permits._waiters), 2)

        # Release wakes waiter_a; cancel waiter_a before it runs so waiter_b must wake.
        release_first()
        waiter_a.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await waiter_a

        release_b = await asyncio.wait_for(waiter_b, timeout=1)
        self.assertEqual(permits._available, 0)
        release_b()
        self.assertEqual(permits._available, 1)

    async def test_uniterated_stream_aclose_and_async_with_release_resources(
        self,
    ) -> None:
        driver = make_driver(features={FEATURE_MODEL_STREAM_V1})
        stream = driver.invoke_stream("astrcode.llm.chat", {})
        request_id = next(iter(driver._pending))
        pending = driver._pending[request_id]
        self.assertEqual(driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS - 1)

        # Closing before iterating must still release permit, stop forwarder, and cancel.
        await stream.aclose()
        self.assertNotIn(request_id, driver._pending)
        self.assertEqual(driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS)
        self.assertIn(request_id, driver._tombstones)
        self.assertTrue(pending.forward_task is not None and pending.forward_task.done())
        # Drain invoke frame, check cancel frame follows.
        _ = driver._write_queue.get_nowait()
        self.assertEqual(
            driver._write_queue.get_nowait(),
            {"type": "cancel", "id": request_id, "reason": "stream_dropped"},
        )

        # Context manager exit cleans up identically.
        async with driver.invoke_stream("astrcode.llm.chat", {}) as ctx_stream:
            ctx_id = next(iter(driver._pending))
            self.assertEqual(
                driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS - 1
            )
            self.assertIs(aiter(ctx_stream), ctx_stream)
        self.assertNotIn(ctx_id, driver._pending)
        self.assertEqual(driver._outbound_permits._available, _MAX_IN_FLIGHT_REQUESTS)

    async def test_early_close_and_shutdown_after_terminal_do_not_stall_or_send_cancel(
        self,
    ) -> None:
        driver = make_driver(features={FEATURE_MODEL_STREAM_V1})
        stream = driver.invoke_stream("astrcode.llm.chat", {})
        request_id = next(iter(driver._pending))
        pending = driver._pending[request_id]
        # Drain initial invoke frame.
        _ = driver._write_queue.get_nowait()

        # Fill consumer queue so forward_task blocks on queue.put, then deliver terminal.
        driver._route_stream(StreamMsg(id=request_id, event={"type": "started"}))
        for index in range(_STREAM_BUFFER_CAPACITY + 5):
            driver._route_stream(
                StreamMsg(
                    id=request_id,
                    event={"type": "content_delta", "content": str(index)},
                )
            )
        driver._route_stream(
            StreamMsg(id=request_id, event={"type": "completed", "output": {}})
        )
        # Terminal popped pending, yet forward_task is still blocked on full consumer queue.
        self.assertNotIn(request_id, driver._pending)
        await asyncio.sleep(0)
        self.assertFalse(pending.forward_task.done())

        await asyncio.wait_for(stream.aclose(), timeout=1)
        self.assertTrue(pending.forward_task.done())
        self.assertTrue(driver._write_queue.empty())
        self.assertNotIn(request_id, driver._tombstones)

        # Same scenario during _shutdown: active forward_task must be cancelled cleanly.
        stream2 = driver.invoke_stream("astrcode.llm.chat", {})
        request_id_2 = next(iter(driver._pending))
        pending2 = driver._pending[request_id_2]
        _ = driver._write_queue.get_nowait()
        driver._route_stream(StreamMsg(id=request_id_2, event={"type": "started"}))
        for index in range(_STREAM_BUFFER_CAPACITY + 5):
            driver._route_stream(
                StreamMsg(
                    id=request_id_2,
                    event={"type": "content_delta", "content": str(index)},
                )
            )
        driver._route_stream(
            StreamMsg(id=request_id_2, event={"type": "completed", "output": {}})
        )
        await asyncio.sleep(0)
        self.assertFalse(pending2.forward_task.done())
        writer = asyncio.create_task(asyncio.sleep(0))
        await writer
        await asyncio.wait_for(driver._shutdown(writer), timeout=1)
        self.assertTrue(pending2.forward_task.done())
        await stream2.aclose()


class CommandRegistrationAndAckClientsTest(unittest.IsolatedAsyncioTestCase):
    def test_command_registration_normalizes_and_validates(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def handler(ctx):
            return HandlerResult.ok()

        worker.command(SlashCommand(name=" /My_Cmd-1 ", description="Test"), handler)
        self.assertIn("my_cmd-1", worker._commands)
        self.assertEqual(worker._command_manifest[0]["name"], "my_cmd-1")

        with self.assertRaises(S5rError) as dup:
            worker.command(SlashCommand(name="my_cmd-1", description="Dup"), handler)
        self.assertEqual(dup.exception.code, WireErrorCode.DUPLICATE_REGISTRATION)

        for bad_cmd in (
            SlashCommand(name="", description="empty"),
            SlashCommand(name=" / ", description="slash only"),
            SlashCommand(name="1start", description="digit start"),
            SlashCommand(name="bad space", description="space"),
            SlashCommand(name="valid", description="bad avail", availability="bogus"),
        ):
            with self.subTest(command=bad_cmd):
                with self.assertRaises(S5rError) as raised:
                    worker.command(bad_cmd, handler)
                self.assertEqual(
                    raised.exception.code, WireErrorCode.INVALID_HOOK_REGISTRATION
                )

    async def test_ack_host_clients_validate_ok_true(self) -> None:
        cases = (
            (
                HostOperation.SESSION_CONTROL_DISPOSE,
                lambda: HostClient.session_control().recycle({"target_session_id": "s1"}),
            ),
            (
                HostOperation.SESSION_STATE_WRITE,
                lambda: HostClient.session_state().write({"key": "k", "content": "v"}),
            ),
            (
                HostOperation.PROCESS_INPUT,
                lambda: HostClient.process().write("p1", "input\n"),
            ),
            (
                HostOperation.PROCESS_INPUT,
                lambda: HostClient.process().close_stdin("p1"),
            ),
            (
                HostOperation.PROCESS_PROMOTE,
                lambda: HostClient.process().promote({"id": "p1"}),
            ),
            (
                HostOperation.PROCESS_KILL,
                lambda: HostClient.process().kill({"id": "p1"}),
            ),
        )
        for operation, call in cases:
            for output, ok in (({"ok": True}, True), ({"ok": False}, False), ({}, False)):
                with self.subTest(operation=operation, output=output):
                    worker = Worker(EXT_ID, "0.1.0")

                    @worker.tool(
                        ToolDefinition(name="probe", description="", parameters={})
                    )
                    async def probe(arguments, ctx, call=call):
                        await call()
                        return tool_text("done")

                    host = FakeHost(worker, host_operations=[operation])
                    await host.handshake()
                    await host.invoke_handler(
                        "r-1", f"{EXT_ID}:tool:probe", tool_event({})
                    )
                    nested = await host.recv()
                    self.assertEqual(nested.operation, operation)
                    await host.send(
                        {
                            "type": "result",
                            "status": "success",
                            "id": nested.id,
                            "kind": "invoke",
                            "output": output,
                        }
                    )
                    result = await host.recv()
                    self.assertEqual(result.is_success, ok)
                    if not ok:
                        self.assertEqual(
                            result.error.code, WireErrorCode.INVALID_RESPONSE
                        )
                    await host.shutdown()


class InboundAdmissionTest(unittest.IsolatedAsyncioTestCase):
    async def test_overloaded_inbound_invoke_is_rejected_not_queued(self) -> None:
        transport, host = MemoryTransport.pair()
        driver = _Driver(transport, Worker(EXT_ID, "0.1.0"), set(), [])
        driver_task = asyncio.create_task(driver.run())
        for index in range(_MAX_IN_FLIGHT_REQUESTS):
            await host.write_frame(
                encode_message(
                    {
                        "type": "invoke",
                        "id": f"in-{index}",
                        "operation": CONFORMANCE_WAIT_FOR_CANCEL,
                        "input": None,
                    }
                )
            )
        await host.write_frame(
            encode_message(
                {
                    "type": "invoke",
                    "id": "overflow",
                    "operation": CAP_RUNTIME_PING,
                    "input": None,
                }
            )
        )
        result = decode_message(await asyncio.wait_for(host.read_frame(), timeout=5))
        self.assertEqual(result.id, "overflow")
        self.assertFalse(result.is_success)
        self.assertEqual(result.error.code, WireErrorCode.PEER_OVERLOADED)
        self.assertEqual(
            result.error.message, "peer has reached its in-flight request limit"
        )
        host.close_write()
        await asyncio.wait_for(driver_task, timeout=5)


class ProducerStreamEventsTest(unittest.IsolatedAsyncioTestCase):
    async def write_events(self, payload) -> list[dict]:
        driver = make_driver()
        await driver._write_stream_events("r-1", CancelToken(), payload)
        events = []
        while not driver._write_queue.empty():
            events.append(driver._write_queue.get_nowait()["event"])
        return events

    async def test_event_before_started_is_replaced_by_a_terminal_failure(self) -> None:
        events = await self.write_events([{"type": "content_delta", "content": "x"}])
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["type"], "failed")
        self.assertEqual(events[0]["error"]["code"], WireErrorCode.INVALID_RESPONSE)
        self.assertEqual(
            events[0]["error"]["message"], "stream event arrived before started"
        )

    async def test_second_started_is_replaced_by_a_terminal_failure(self) -> None:
        events = await self.write_events([{"type": "started"}, {"type": "started"}])
        self.assertEqual([event["type"] for event in events], ["started", "failed"])
        self.assertEqual(events[1]["error"]["code"], WireErrorCode.INVALID_RESPONSE)
        self.assertEqual(
            events[1]["error"]["message"], "stream started more than once"
        )

    async def test_producer_close_without_terminal_synthesizes_stream_closed(self) -> None:
        events = await self.write_events(
            [{"type": "started"}, {"type": "content_delta", "content": "x"}]
        )
        self.assertEqual(
            [event["type"] for event in events],
            ["started", "content_delta", "failed"],
        )
        self.assertEqual(events[-1]["error"]["code"], WireErrorCode.STREAM_CLOSED)

    async def test_valid_stream_passes_through_unchanged(self) -> None:
        payload = [
            {"type": "started"},
            {"type": "content_delta", "content": "x"},
            {"type": "completed", "output": {"ok": True}},
        ]
        self.assertEqual(await self.write_events(payload), payload)

    async def test_idle_producer_fails_with_stream_idle_timeout(self) -> None:
        async def slow_events():
            await asyncio.sleep(5)
            yield {"type": "started"}

        with mock.patch.object(worker_module, "_STREAM_IDLE_TIMEOUT", 0.05):
            events = await self.write_events(slow_events())
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["type"], "failed")
        self.assertEqual(events[0]["error"]["code"], WireErrorCode.STREAM_IDLE_TIMEOUT)


class StreamForwardingTest(unittest.IsolatedAsyncioTestCase):
    async def test_forward_task_delivers_events_until_the_terminal(self) -> None:
        driver = make_driver()
        pending = _StreamPending()
        driver._pending["s-1"] = pending
        task = asyncio.create_task(driver._forward_stream("s-1", pending))
        pending.forward.put_nowait({"type": "started"})
        pending.forward.put_nowait({"type": "completed", "output": {}})
        await asyncio.wait_for(task, timeout=5)
        self.assertEqual(
            [pending.queue.get_nowait() for _ in range(2)],
            [{"type": "started"}, {"type": "completed", "output": {}}],
        )

    async def test_stalled_consumer_fails_with_backpressure_timeout(self) -> None:
        driver = make_driver()
        pending = _StreamPending()
        driver._pending["s-1"] = pending
        for index in range(_STREAM_BUFFER_CAPACITY):
            pending.queue.put_nowait({"type": "content_delta", "content": str(index)})
        pending.forward.put_nowait({"type": "content_delta", "content": "overflow"})
        with mock.patch.object(worker_module, "_STREAM_BACKPRESSURE_TIMEOUT", 0.05):
            task = asyncio.create_task(driver._forward_stream("s-1", pending))
            await asyncio.wait_for(task, timeout=5)
        self.assertNotIn("s-1", driver._pending)
        items = [pending.queue.get_nowait() for _ in range(_STREAM_BUFFER_CAPACITY)]
        self.assertIsInstance(items[-1], S5rError)
        self.assertEqual(items[-1].code, WireErrorCode.BACKPRESSURE_TIMEOUT)
        cancel = driver._write_queue.get_nowait()
        self.assertEqual(
            cancel, {"type": "cancel", "id": "s-1", "reason": "backpressure_timeout"}
        )

    async def test_full_forward_buffer_fails_with_peer_overloaded(self) -> None:
        driver = make_driver()
        pending = _StreamPending()
        driver._pending["s-1"] = pending
        pending.started = True
        for index in range(_STREAM_FORWARD_BUFFER_CAPACITY):
            pending.forward.put_nowait({"type": "content_delta", "content": str(index)})
        driver._route_stream(
            StreamMsg(id="s-1", event={"type": "content_delta", "content": "x"})
        )
        self.assertNotIn("s-1", driver._pending)
        item = pending.queue.get_nowait()
        self.assertIsInstance(item, S5rError)
        self.assertEqual(item.code, WireErrorCode.PEER_OVERLOADED)
        cancel = driver._write_queue.get_nowait()
        self.assertEqual(cancel["reason"], "stream_forward_queue_full")


class HookPriorityTest(unittest.TestCase):
    def test_priority_reaches_the_emitted_manifest(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def handler(event, ctx):
            return HandlerResult.ok()

        worker.on_pre_tool_use(handler, priority=5)
        worker.on_pre_compact(handler, priority=7)
        worker.on_continue_after_stop(-1, handler, priority=1)
        worker.hook("turn_end", "non_blocking", priority=3)(handler)
        worker.on_post_compact(handler)
        worker.on_prompt_build(handler, priority=0)

        hooks = worker._manifest_json()["hooks"]
        self.assertEqual(
            [hook.get("priority") for hook in hooks], [5, 7, 1, 3, None, None]
        )
        self.assertNotIn("priority", hooks[4])
        self.assertNotIn("priority", hooks[5])
        self.assertEqual(hooks[2]["options"], {"max_per_turn": -1})

    def test_parameterized_on_hook_decorators(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        @worker.on_pre_tool_use(priority=5, tools=["read"])
        async def pre_tool(event, ctx):
            return HandlerResult.ok()

        @worker.on_provider_request_error(max_retries=2, priority=3)
        async def on_err(event, ctx):
            return HandlerResult.ok()

        @worker.on_continue_after_stop(4, priority=2)
        async def on_cont(event, ctx):
            return HandlerResult.ok()

        @worker.on_pre_compact(priority=1)
        async def on_compact(event, ctx):
            return HandlerResult.ok()

        @worker.on_before_provider_request(priority=6)
        async def on_before(event, ctx):
            return HandlerResult.ok()

        @worker.on_custom_event(
            CustomEventSubscription(id="sub-1", consumer_version=1, event_type="demo")
        )
        async def on_evt(event, ctx):
            return HandlerResult.ok()

        hooks = {h["on"]: h for h in worker._manifest_json()["hooks"]}
        self.assertEqual(hooks["pre_tool_use"]["priority"], 5)
        self.assertEqual(hooks["pre_tool_use"]["tools"], ["read"])
        self.assertEqual(hooks["provider_request_error"]["priority"], 3)
        self.assertEqual(hooks["provider_request_error"]["options"], {"max_retries": 2})
        self.assertEqual(hooks["continue_after_stop"]["priority"], 2)
        self.assertEqual(hooks["continue_after_stop"]["options"], {"max_per_turn": 4})
        self.assertEqual(hooks["pre_compact"]["priority"], 1)
        self.assertEqual(hooks["before_provider_request"]["priority"], 6)
        self.assertIn("sub-1", worker._custom_events)

    def test_negative_and_bool_priorities_and_timeouts_rejected(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def handler(event, ctx):
            return HandlerResult.ok()

        for register in (
            lambda: worker.on_pre_tool_use(handler, priority=-1),
            lambda: worker.on_pre_tool_use(handler, priority=True),  # type: ignore[arg-type]
            lambda: worker.on_pre_tool_use(priority=False),  # type: ignore[arg-type]
            lambda: worker.hook("turn_end", "non_blocking", handler, priority=-2),
            lambda: worker.hook("turn_end", "non_blocking", handler, priority=True),  # type: ignore[arg-type]
            lambda: worker.command(
                SlashCommand(name="cmd", description="", priority=True),  # type: ignore[arg-type]
                lambda ctx: HandlerResult.ok(),  # type: ignore[arg-type]
            ),
        ):
            with self.assertRaises(S5rError) as caught:
                register()
            self.assertEqual(caught.exception.code, WireErrorCode.INVALID_HOOK_REGISTRATION)

        for bad_timeout in (0, -5, True, False):
            with self.assertRaises(S5rError) as caught:
                worker.tool(
                    ToolDefinition(
                        name="bad",
                        description="",
                        parameters={},
                        timeout_ms=bad_timeout,  # type: ignore[arg-type]
                    ),
                    handler,
                )
            self.assertEqual(caught.exception.code, WireErrorCode.INVALID_INPUT)

    def test_reserved_capability_rejected_and_dataclasses_not_mutated(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")
        with self.assertRaises(S5rError) as caught:
            worker.capability(ExtensionCapability.WORKSPACE_SENSITIVE_PATHS)
        self.assertEqual(caught.exception.code, WireErrorCode.PERMISSION_DENIED)

        async def noop(*_args):
            return HandlerResult.ok()

        tool_def = ToolDefinition(name="  echo  ", description="", parameters={})
        worker.tool(tool_def, noop)
        self.assertEqual(tool_def.name, "  echo  ")
        self.assertEqual(worker._tool_manifest[0]["name"], "echo")

        cmd = SlashCommand(name=" /My_Cmd ", description="d")
        worker.command(cmd, noop)
        self.assertEqual(cmd.name, " /My_Cmd ")
        self.assertEqual(worker._command_manifest[0]["name"], "my_cmd")

        decl = CustomEventDeclaration(
            event_type="  ev.done  ",
            schema_version=1,
            delivery=CustomEventDelivery.SESSION_LIVE,
            max_payload_bytes=512,
        )
        worker.custom_event(decl)
        self.assertEqual(decl.event_type, "  ev.done  ")
        self.assertEqual(worker._custom_event_manifest[0]["event_type"], "ev.done")

        source = {"kind": "extension", "extension_id": "  prod  "}
        sub = CustomEventSubscription(
            id="  sub-1  ",
            consumer_version=1,
            event_type="  ev.done  ",
            source=source,
        )
        worker.on_custom_event(sub, noop)
        self.assertEqual(sub.id, "  sub-1  ")
        self.assertEqual(sub.event_type, "  ev.done  ")
        self.assertEqual(source["extension_id"], "  prod  ")
        self.assertEqual(worker._custom_event_subscription_manifest[0]["id"], "sub-1")
        self.assertEqual(
            worker._custom_event_subscription_manifest[0]["source"]["extension_id"],
            "prod",
        )

    def test_registrations_after_serve_starts_are_rejected(self) -> None:
        async def run() -> None:
            worker = Worker(EXT_ID, "0.1.0")
            host = FakeHost(worker)
            await host.handshake()

            async def noop(*_args):
                return HandlerResult.ok()

            for register in (
                lambda: worker.on_activate(noop),
                lambda: worker.on_shutdown(noop),
                lambda: worker.capability(ExtensionCapability.MODEL),
                lambda: worker.require_transport(TransportFeature.AUTHENTICATED_HTTP),
                lambda: worker.tool(
                    ToolDefinition(name="late", description="", parameters={}), noop
                ),
                lambda: worker.hook("turn_end", "advisory", noop),
                lambda: worker.on_pre_tool_use(noop),
                lambda: worker.on_pre_tool_use(priority=1),
                lambda: worker.on_provider_request_error(noop),
                lambda: worker.on_continue_after_stop(1, noop),
                lambda: worker.command(SlashCommand(name="late", description=""), noop),
                lambda: worker.custom_event(
                    CustomEventDeclaration(
                        event_type="late",
                        schema_version=1,
                        delivery=CustomEventDelivery.SESSION_LIVE,
                        max_payload_bytes=64,
                    )
                ),
                lambda: worker.on_custom_event(
                    CustomEventSubscription(id="s", consumer_version=1, event_type="e"),
                    noop,
                ),
                lambda: worker.service(ServiceKey.parse("a@1"), noop),
                lambda: worker.dependency(
                    ServiceKey.parse("b@1"), DependencyKind.OPTIONAL
                ),
                lambda: worker.allow_service(ServiceKey.parse("b@1")),
                lambda: worker.http_route(
                    ExtensionHttpRoute.public("GET", "/late"), noop
                ),
            ):
                with self.assertRaises(S5rError) as caught:
                    register()
                self.assertEqual(caught.exception.code, WireErrorCode.INVALID_INPUT)

            await host.shutdown()

        asyncio.run(run())

    def test_tools_target_reaches_the_emitted_manifest(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def handler(event, ctx):
            return HandlerResult.ok()

        worker.on_pre_tool_use(handler, tools=["write", "shell", "shell"])
        worker.on_tool_input_transform(handler, tools=["read"])
        worker.hook("post_tool_use", "advisory", handler, tools=["shell"])
        worker.on_prompt_build(handler)

        hooks = worker._manifest_json()["hooks"]
        self.assertEqual(hooks[0]["tools"], ["shell", "write"])
        self.assertEqual(hooks[1]["tools"], ["read"])
        self.assertEqual(hooks[2]["tools"], ["shell"])
        self.assertNotIn("tools", hooks[3])

    def test_tools_target_rejected_outside_tool_hooks(self) -> None:
        worker = Worker(EXT_ID, "0.1.0")

        async def handler(event, ctx):
            return HandlerResult.ok()

        for register in (
            lambda: worker.hook("turn_end", "non_blocking", handler, tools=["shell"]),
            lambda: worker.on_pre_tool_use(handler, tools=[]),
            lambda: worker.on_pre_tool_use(handler, tools=[""]),
        ):
            with self.assertRaises(S5rError) as caught:
                register()
            self.assertEqual(caught.exception.code, WireErrorCode.INVALID_HOOK_REGISTRATION)

class ProviderAndEnvelopeHooksTest(unittest.TestCase):
    @staticmethod
    def _hook_event(extra: dict[str, object]) -> dict[str, object]:
        return {
            "session_id": "s-1",
            "working_dir": "/workspace",
            "input": {
                "session_id": "s-1",
                "working_dir": "/workspace",
                "model": {
                    "profile_name": "default",
                    "model_id": "primary",
                    "provider_kind": "openai",
                },
                **extra,
            },
        }

    def test_typed_envelope_provider_rewrite_and_error_hooks_round_trip(self) -> None:
        from s5r.results import HandlerEffect

        worker = Worker(EXT_ID, "0.1.0")
        seen: list[dict[str, object]] = []

        async def envelope_handler(event, ctx):
            seen.append(
                {
                    "session_id": ctx.session_id,
                    "working_dir": ctx.working_dir,
                    "text": event["input"]["text"],
                }
            )
            return HandlerResult.of(
                HandlerEffect.REPLACE_TEXT, {"text": f"[wrapped] {event['input']['text']}"}
            )

        async def before_req(event, ctx):
            self.assertEqual(event["input"]["tools"][0]["name"], "read")
            return HandlerResult.of(
                HandlerEffect.OVERRIDE_MODEL,
                {"profile_name": "fast", "model_id": "mini"},
            )

        async def on_err(event, ctx):
            self.assertEqual(event["input"]["attempt"], 1)
            return HandlerResult.of(
                HandlerEffect.RETRY_WITH_EFFECT,
                {
                    "effect": {
                        "effect": HandlerEffect.OVERRIDE_MODEL,
                        "data": {"profile_name": "backup", "model_id": "fallback"},
                    }
                },
            )

        with self.assertRaises(S5rError) as caught:
            worker.hook("user_message_envelope", "blocking", envelope_handler)
        self.assertEqual(caught.exception.code, WireErrorCode.TYPED_HOOK_REQUIRED)

        for bad_call in (
            lambda: worker.on_provider_request_error(on_err, max_retries=True),  # type: ignore[arg-type]
            lambda: worker.on_provider_request_error(on_err, max_retries=-1),
            lambda: worker.on_continue_after_stop(True, on_err),  # type: ignore[arg-type]
        ):
            with self.assertRaises(S5rError) as caught:
                bad_call()
            self.assertEqual(caught.exception.code, WireErrorCode.INVALID_INPUT)

        worker.on_user_message_envelope(envelope_handler, priority=5)
        worker.on_before_provider_request(before_req, priority=3)
        worker.on_provider_request_error(on_err, max_retries=2, priority=1)

        hooks = worker._manifest_json()["hooks"]
        self.assertEqual(
            [(h["on"], h["mode"], h["priority"]) for h in hooks],
            [
                ("user_message_envelope", "blocking", 5),
                ("before_provider_request", "blocking", 3),
                ("provider_request_error", "blocking", 1),
            ],
        )
        self.assertEqual(hooks[2]["options"], {"max_retries": 2})

        async def scenario() -> None:
            host = FakeHost(worker)
            init = await host.initialize()
            self.assertTrue(init.is_success)
            self.assertEqual(init.output["required_features"], ["provider_rewrite_v1"])
            self.assertTrue((await host.activate()).is_success)

            await host.invoke_handler(
                "r-env-1",
                f"{EXT_ID}:hook:user_message_envelope",
                self._hook_event({"text": "hello", "attachments": []}),
            )
            env_res = await host.recv()
            self.assertTrue(env_res.is_success)
            self.assertEqual(env_res.output["effect"], HandlerEffect.REPLACE_TEXT)
            self.assertEqual(env_res.output["data"], {"text": "[wrapped] hello"})

            await host.invoke_handler(
                "r-req-1",
                f"{EXT_ID}:hook:before_provider_request",
                self._hook_event(
                    {
                        "request_id": "req-1",
                        "messages": [],
                        "tools": [{"name": "read", "description": "r", "parameters": {}}],
                    }
                ),
            )
            req_res = await host.recv()
            self.assertTrue(req_res.is_success)
            self.assertEqual(req_res.output["effect"], HandlerEffect.OVERRIDE_MODEL)

            await host.invoke_handler(
                "r-err-1",
                f"{EXT_ID}:hook:provider_request_error",
                self._hook_event(
                    {
                        "request_id": "req-1",
                        "attempt": 1,
                        "error": {
                            "code": "server_error",
                            "message": "503",
                            "status": 503,
                            "retryable": True,
                        },
                    }
                ),
            )
            err_res = await host.recv()
            await host.shutdown()
            self.assertTrue(err_res.is_success)
            self.assertEqual(err_res.output["effect"], HandlerEffect.RETRY_WITH_EFFECT)

        asyncio.run(scenario())
        self.assertEqual(
            seen,
            [{"session_id": "s-1", "working_dir": "/workspace", "text": "hello"}],
        )


if __name__ == "__main__":
    unittest.main()

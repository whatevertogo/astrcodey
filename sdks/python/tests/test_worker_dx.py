"""Developer-experience tests for `@worker.tool`, `ctx.host`, and `ctx.storage`."""

from __future__ import annotations

import asyncio
import json
import unittest
from typing import Any

from s5r import (
    HandlerEffect,
    HandlerResult,
    S5rError,
    ToolDefinition,
    ToolMode,
    WireErrorCode,
    Worker,
    WorkerCallContext,
    WorkerCommandContext,
    WorkerCommandInvocation,
    WorkerCustomEventContext,
    WorkerHost,
    WorkerInvocationContext,
    WorkerServiceContext,
    WorkerToolPlanContext,
    tool_text,
)
from s5r.context import CancelToken
from s5r.host import HostOperation, _HostBinding, _current_binding


class WorkerDxTest(unittest.TestCase):
    def test_auto_schema_tool_decorators_and_argument_unpacking(self) -> None:
        worker = Worker("dx-ext", "0.1.0")

        @worker.tool
        async def greet(ctx: WorkerInvocationContext, name: str, times: int = 1) -> str:
            """Greet someone politely.

            Args:
                name: Person to greet.
                times: Repeat count.
            """
            return f"{ctx.extension_id}:{name}x{times}"

        @worker.tool(name="sum_pair", description="Add two numbers", mode=ToolMode.PARALLEL)
        def add_values(a: int, b: int) -> dict[str, int]:
            return {"sum": a + b}

        @worker.tool(
            ToolDefinition(
                name="legacy_echo",
                description="Legacy explicit tool",
                parameters={
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            )
        )
        async def legacy_echo(arguments: Any, ctx: WorkerInvocationContext) -> HandlerResult:
            return tool_text(f"{ctx.session_id}:{arguments['text']}")

        by_name = {entry["name"]: entry for entry in worker._tool_manifest}
        self.assertEqual(set(by_name), {"greet", "sum_pair", "legacy_echo"})
        self.assertEqual(by_name["greet"]["description"], "Greet someone politely.")
        self.assertEqual(by_name["greet"]["parameters"]["required"], ["name"])
        self.assertEqual(by_name["sum_pair"]["mode"], ToolMode.PARALLEL)
        self.assertEqual(by_name["sum_pair"]["parameters"]["required"], ["a", "b"])

        ctx = WorkerInvocationContext(
            extension_id="dx-ext",
            session_id="sess-1",
            working_dir="/workspace",
            turn_id="turn-1",
            tool_call_id="call-1",
            cancel_token=CancelToken(),
        )

        async def run_calls() -> None:
            _, greet_handler = worker._tools["greet"]
            res = await greet_handler({"name": "Alice"}, ctx)
            self.assertEqual(res.effect, HandlerEffect.TOOL_OUTCOME)
            self.assertEqual(res.data, {"content": "dx-ext:Alicex1", "is_error": False})

            _, sum_handler = worker._tools["sum_pair"]
            res = await sum_handler({"a": 2, "b": 5}, ctx)
            self.assertEqual(json.loads(res.data["content"]), {"sum": 7})

            _, legacy_handler = worker._tools["legacy_echo"]
            res = await legacy_handler({"text": "ok"}, ctx)
            self.assertEqual(res.data["content"], "sess-1:ok")

            with self.assertRaises(S5rError) as missing:
                await greet_handler({}, ctx)
            self.assertEqual(missing.exception.code, WireErrorCode.INVALID_INPUT)

            with self.assertRaises(S5rError) as unexpected:
                await sum_handler({"a": 1, "b": 2, "c": 3}, ctx)
            self.assertEqual(unexpected.exception.code, WireErrorCode.INVALID_INPUT)

        asyncio.run(run_calls())

    def test_non_planning_contexts_expose_host_and_storage_while_planner_does_not(self) -> None:
        token = CancelToken()
        non_planning = [
            WorkerCallContext(extension_id="ext", cancel_token=token),
            WorkerServiceContext(
                extension_id="ext",
                cancel_token=token,
                caller_extension_id="caller",
                working_dir=None,
                session_id=None,
            ),
            WorkerInvocationContext(
                extension_id="ext",
                session_id="s1",
                working_dir="/w",
                turn_id=None,
                tool_call_id=None,
                cancel_token=token,
            ),
            WorkerCommandContext(
                extension_id="ext",
                session_id="s1",
                working_dir="/w",
                command_name="cmd",
                argument="",
                model={},
                invocation=WorkerCommandInvocation.execute(),
                cancel_token=token,
            ),
            WorkerCustomEventContext(
                extension_id="ext",
                session_id="s1",
                turn_id=None,
                cancel_token=token,
            ),
        ]
        for ctx in non_planning:
            self.assertIsInstance(ctx.host, WorkerHost)
            self.assertIs(ctx.storage, ctx.host.storage())

        plan_ctx = WorkerToolPlanContext(
            extension_id="ext",
            session_id="s1",
            working_dir="/w",
            turn_id=None,
            tool_call_id=None,
            cancel_token=token,
        )
        self.assertFalse(hasattr(plan_ctx, "host"))
        self.assertFalse(hasattr(plan_ctx, "storage"))

    def test_storage_client_round_trip_through_worker_host(self) -> None:
        recorded: list[tuple[str, Any]] = []

        async def fake_invoke(operation: str, payload: Any) -> Any:
            recorded.append((operation, payload))
            if operation == HostOperation.STORAGE_SET:
                return {"ok": True}
            if operation == HostOperation.STORAGE_GET:
                return {"value": {"dark": True}}
            if operation == HostOperation.STORAGE_LIST:
                return {"keys": ["prefs"]}
            if operation == HostOperation.STORAGE_DELETE:
                return {"deleted": True}
            raise AssertionError(f"unexpected op: {operation}")

        async def fake_stream(_op: str, _payload: Any):
            if False:
                yield {}

        binding = _HostBinding(
            invoke=fake_invoke,
            invoke_stream=fake_stream,
            host_operations=frozenset(
                {
                    HostOperation.STORAGE_GET,
                    HostOperation.STORAGE_SET,
                    HostOperation.STORAGE_DELETE,
                    HostOperation.STORAGE_LIST,
                }
            ),
        )
        ctx = WorkerCallContext(extension_id="ext", cancel_token=CancelToken())

        async def run() -> None:
            tok = _current_binding.set(binding)
            try:
                self.assertTrue(ctx.host.supports(HostOperation.STORAGE_GET))
                await ctx.storage.set("prefs", {"dark": True})
                self.assertEqual(await ctx.host.storage().get("prefs"), {"dark": True})
                self.assertEqual(await ctx.storage.list("pr"), ["prefs"])
                self.assertTrue(await ctx.storage.delete("prefs"))
            finally:
                _current_binding.reset(tok)

        asyncio.run(run())
        self.assertEqual(
            recorded,
            [
                (HostOperation.STORAGE_SET, {"key": "prefs", "value": {"dark": True}}),
                (HostOperation.STORAGE_GET, {"key": "prefs"}),
                (HostOperation.STORAGE_LIST, {"prefix": "pr"}),
                (HostOperation.STORAGE_DELETE, {"key": "prefs"}),
            ],
        )


if __name__ == "__main__":
    unittest.main()

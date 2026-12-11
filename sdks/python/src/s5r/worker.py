"""Worker runtime: the extension subprocess entry point.

Mirrors `astrcode_extension_worker::worker::Worker` (registration API) and the
worker side of `astrcode_extension_sdk::wire::PeerDriver` (post-handshake I/O).
The conformance operations (`s5r.conformance.*`) and `s5r.runtime.ping` are
built in, exactly as in the Rust worker, so any worker built on this SDK can
serve the `s5r-conformance` suite.
"""

from __future__ import annotations

import asyncio
from dataclasses import replace
import inspect
import json
from collections import OrderedDict
from typing import Any, AsyncIterator, Awaitable, Callable, Mapping

from .context import (
    CancelToken,
    WorkerCallContext,
    WorkerServiceContext,
    WorkerCommandContext,
    WorkerCommandInvocation,
    WorkerCustomEventContext,
    WorkerInvocationContext,
    WorkerToolPlanContext,
    _CallFacts,
)
from .errors import ErrorPayload, ProtocolError, S5rError, WireErrorCode
from .frames import FrameTransport, StdioTransport
from .host import BackgroundHost, _HostBinding, _current_binding
from .manifest import (
    ALL_CAPABILITIES,
    ALL_COMMAND_AVAILABILITIES,
    ALL_CUSTOM_EVENT_DELIVERIES,
    ALL_EXTENSION_HTTP_METHODS,
    ALL_HOOK_MODES,
    ALL_LIFECYCLE_EVENTS,
    ALL_TRANSPORT_FEATURES,
    CompactEvent,
    CustomEventDeclaration,
    CustomEventSubscription,
    ExtensionCapability,
    ExtensionHttpRoute,
    FIXED_HOOK_MODES,
    HookMode,
    LifecycleEvent,
    SlashCommand,
    ToolDefinition,
    ToolMode,
    TOOL_TARGET_HOOK_EVENTS,
    extension_http_route_patterns_conflict,
    hook_mode_is_supported,
    validate_extension_http_route,
)
from .protocol import (
    CAP_HANDLER_INVOKE,
    CAP_RUNTIME_PING,
    CONFORMANCE_HOST_ECHO,
    CONFORMANCE_NESTED,
    CONFORMANCE_STREAM,
    CONFORMANCE_UNARY,
    CONFORMANCE_UNKNOWN_ERROR,
    CONFORMANCE_WAIT_FOR_CANCEL,
    FEATURE_CUSTOM_EVENT_V1,
    FEATURE_EXTENSION_SERVICES_V1,
    FEATURE_MODEL_STREAM_V1,
    FEATURE_NESTED_INVOKE_V1,
    FEATURE_PROVIDER_REWRITE_V1,
    S5R_VERSION,
    TERMINAL_STREAM_EVENTS,
    ActivateMsg,
    CancelMsg,
    InitializeMsg,
    InvokeMsg,
    ResultMsg,
    StreamMsg,
    cancel_message,
    decode_message,
    encode_message,
    invoke_message,
    negotiate_features,
    result_failure,
    result_success,
    stream_message,
)
from .results import HandlerEffect, HandlerResult, ToolPlan, tool_text
from .schema import parse_docstring, schema_from_callable
from .service import DependencyKind, ServiceKey

ToolHandlerFn = Callable[[Any, WorkerInvocationContext], Awaitable[HandlerResult]]
ToolPlannerFn = Callable[[Any, WorkerToolPlanContext], Awaitable[ToolPlan]]
HookHandlerFn = Callable[[Any, WorkerInvocationContext], Awaitable[HandlerResult]]
CommandHandlerFn = Callable[[WorkerCommandContext], Awaitable[HandlerResult]]
CustomEventHandlerFn = Callable[[Any, WorkerCustomEventContext], Awaitable[HandlerResult]]
HttpHandlerFn = Callable[[Any, WorkerCallContext], Awaitable[Mapping[str, Any]]]
ServiceHandlerFn = Callable[[Any, WorkerServiceContext], Awaitable[Any]]
ActivationHandlerFn = Callable[[Any], Awaitable[None]]
ShutdownHandlerFn = Callable[[], Awaitable[None]]

# Feature support mirrors Rust; declarations determine the required subset.
_SUPPORTED_FEATURES = frozenset(
    {
        FEATURE_NESTED_INVOKE_V1,
        FEATURE_MODEL_STREAM_V1,
        FEATURE_CUSTOM_EVENT_V1,
        FEATURE_EXTENSION_SERVICES_V1,
        FEATURE_PROVIDER_REWRITE_V1,
    }
)

_WRITE_QUEUE_CAPACITY = 256
_STREAM_BUFFER_CAPACITY = 32
_STREAM_FORWARD_BUFFER_CAPACITY = 256
_STREAM_BACKPRESSURE_TIMEOUT = 30.0
_STREAM_IDLE_TIMEOUT = 120.0
_CANCELLED_REQUEST_CAPACITY = 256
_MAX_IN_FLIGHT_REQUESTS = 256

_HANDLER_ID_KINDS = frozenset({"tool", "hook", "command", "http", "event", "service"})

MAX_CUSTOM_EVENT_SUBSCRIPTION_ID_LEN = 64


async def _resolve(value: Any) -> Any:
    if inspect.isawaitable(value):
        return await value
    return value


async def _invoke_callable(fn: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    if inspect.iscoroutinefunction(fn) or (
        not inspect.isfunction(fn)
        and inspect.iscoroutinefunction(getattr(fn, "__call__", None))
    ):
        return await fn(*args, **kwargs)
    return await _resolve(await asyncio.to_thread(fn, *args, **kwargs))


def _wrap_auto_tool(fn: Callable[..., Any], *, takes_context: bool) -> ToolHandlerFn:
    sig = inspect.signature(fn)
    params = list(sig.parameters.values())[1 if takes_context else 0 :]
    expected_names = {param.name for param in params}

    async def _wrapped(arguments: Any, ctx: WorkerInvocationContext) -> HandlerResult:
        if arguments is None:
            arg_map: dict[str, Any] = {}
        elif isinstance(arguments, Mapping):
            arg_map = dict(arguments)
        else:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, "tool arguments must be a JSON object"
            )
        unknown = [key for key in arg_map if key not in expected_names]
        if unknown:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                f"unexpected tool argument(s): {', '.join(unknown)}",
            )

        positional: list[Any] = [ctx] if takes_context else []
        keyword: dict[str, Any] = {}
        for param in params:
            if param.name in arg_map:
                value = arg_map[param.name]
            elif param.default is not inspect.Parameter.empty:
                value = param.default
            else:
                raise S5rError.of(
                    WireErrorCode.INVALID_INPUT,
                    f"missing required tool argument: {param.name}",
                )
            if param.kind == inspect.Parameter.POSITIONAL_ONLY:
                positional.append(value)
            else:
                keyword[param.name] = value

        raw_result = await _invoke_callable(fn, *positional, **keyword)
        if isinstance(raw_result, HandlerResult):
            return raw_result
        if isinstance(raw_result, str):
            return tool_text(raw_result)
        if raw_result is None:
            return tool_text("")
        return tool_text(json.dumps(raw_result, ensure_ascii=False))

    return _wrapped


class Worker:
    """S5R 3.0 worker: registers handlers and serves them over stdio."""

    def __init__(self, extension_id: str, version: str):
        if not extension_id:
            raise ValueError("extension_id must not be empty")
        self._extension_id = extension_id
        self._version = version
        self._activation: ActivationHandlerFn | None = None
        self._shutdown: ShutdownHandlerFn | None = None
        self._background_host_future: asyncio.Future[BackgroundHost] | None = None
        self._serving = False
        self._capabilities: list[str] = []
        self._transport_features: list[str] = []
        self._tools: dict[str, tuple[ToolPlannerFn | None, ToolHandlerFn]] = {}
        self._hooks: dict[str, HookHandlerFn] = {}
        self._commands: dict[str, CommandHandlerFn] = {}
        self._custom_events: dict[str, CustomEventHandlerFn] = {}
        self._http_routes: dict[str, HttpHandlerFn] = {}
        self._services: dict[str, ServiceHandlerFn] = {}
        self._service_dependencies: list[dict[str, str]] = []
        self._service_permissions: list[str] = []
        self._tool_manifest: list[dict[str, Any]] = []
        self._hook_manifest: list[dict[str, Any]] = []
        self._command_manifest: list[dict[str, Any]] = []
        self._custom_event_manifest: list[dict[str, Any]] = []
        self._custom_event_subscription_manifest: list[dict[str, Any]] = []
        self._http_route_manifest: list[dict[str, Any]] = []

    # ── registration ────────────────────────────────────────────────────────

    def _ensure_not_serving(self, action: str) -> None:
        if self._serving:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                f"{action} must be called before serve() starts",
            )

    def on_activate(self, handler: ActivationHandlerFn) -> ActivationHandlerFn:
        """Handle the host-owned configuration before this worker goes ready."""
        self._ensure_not_serving("on_activate()")
        self._activation = handler
        return handler

    def on_shutdown(self, handler: ShutdownHandlerFn) -> ShutdownHandlerFn:
        """Register a best-effort cleanup hook that runs once after serving ends.

        The hook runs only after a successful activation and for any driver
        outcome (clean EOF or error). The host does not wait for it and
        terminates the process tree after a bounded grace period, so keep it
        fast. `HostClient` is unavailable inside the hook: use it for
        worker-local cleanup (flushing files, closing worker-owned
        connections), not for reporting results back to the host.
        """
        self._ensure_not_serving("on_shutdown()")
        self._shutdown = handler
        return handler

    def background_host(self) -> asyncio.Future[BackgroundHost]:
        """Register the receiver for the post-activation background host handle.

        The returned future resolves once activation completes, before the
        message driver starts, with a `BackgroundHost` that carries no turn
        scope and exposes only the root session domain — safe to hold in
        `asyncio` background tasks (poll loops, external agents driving root
        sessions). Must be called inside the worker's event loop before
        `serve` starts; repeated calls supersede the previous future.
        """
        self._ensure_not_serving("background_host()")
        previous = self._background_host_future
        if previous is not None and not previous.done():
            previous.cancel()
        future: asyncio.Future[BackgroundHost] = (
            asyncio.get_running_loop().create_future()
        )
        self._background_host_future = future
        return future

    def capability(self, capability: str) -> None:
        self._ensure_not_serving("capability()")
        if capability not in ALL_CAPABILITIES:
            raise ValueError(f"unknown extension capability {capability!r}")
        if capability == ExtensionCapability.WORKSPACE_SENSITIVE_PATHS:
            raise S5rError.of(
                WireErrorCode.PERMISSION_DENIED,
                f"capability {ExtensionCapability.WORKSPACE_SENSITIVE_PATHS} is"
                " reserved for bundled first-party extensions",
            )
        if capability not in self._capabilities:
            self._capabilities.append(capability)

    def require_transport(self, feature: str) -> None:
        self._ensure_not_serving("require_transport()")
        if feature not in ALL_TRANSPORT_FEATURES:
            raise ValueError(f"unknown transport feature {feature!r}")
        if feature not in self._transport_features:
            self._transport_features.append(feature)

    def tool(
        self,
        definition: ToolDefinition | Callable[..., Any] | None = None,
        handler: ToolHandlerFn | None = None,
        *,
        name: str | None = None,
        description: str | None = None,
        strict: bool = False,
        mode: str = ToolMode.SEQUENTIAL,
        timeout_ms: int | None = None,
        planner: ToolPlannerFn | None = None,
    ) -> Any:
        """Register a tool: accepts `ToolDefinition`, `@worker.tool`, or `@worker.tool(...)`."""
        self._ensure_not_serving("tool()")
        if isinstance(definition, ToolDefinition):
            if handler is None:
                return lambda fn: self.tool(definition, fn, planner=planner)  # type: ignore[return-value]
            return self._register_tool(definition, handler, planner=planner)

        if callable(definition) and handler is None:
            return self._register_auto_tool(
                definition,
                name=name,
                description=description,
                strict=strict,
                mode=mode,
                timeout_ms=timeout_ms,
                planner=planner,
            )

        if definition is None and handler is None:
            return lambda fn: self._register_auto_tool(
                fn,
                name=name,
                description=description,
                strict=strict,
                mode=mode,
                timeout_ms=timeout_ms,
                planner=planner,
            )

        raise TypeError(
            "Worker.tool expects ToolDefinition, @worker.tool, or @worker.tool(...)"
        )

    def _register_tool(
        self,
        definition: ToolDefinition,
        handler: ToolHandlerFn,
        *,
        planner: ToolPlannerFn | None = None,
    ) -> ToolHandlerFn:
        self._ensure_not_serving("tool()")
        name = definition.name.strip()
        if not name:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, "tool name must not be empty"
            )
        if name in self._tools:
            raise S5rError.of(
                WireErrorCode.DUPLICATE_REGISTRATION, f"duplicate tool registration: {name}"
            )
        if definition.mode not in (ToolMode.PARALLEL, ToolMode.SEQUENTIAL):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, f"unknown tool mode {definition.mode!r}"
            )
        if definition.timeout_ms is not None and (
            isinstance(definition.timeout_ms, bool)
            or not isinstance(definition.timeout_ms, int)
            or definition.timeout_ms <= 0
        ):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, "tool timeout_ms must be greater than zero"
            )
        normalized = replace(definition, name=name)
        self._tools[name] = (planner, handler)
        self._tool_manifest.append(normalized.to_manifest())
        return handler

    def _register_auto_tool(
        self,
        fn: Callable[..., Any],
        *,
        name: str | None = None,
        description: str | None = None,
        strict: bool = False,
        mode: str = ToolMode.SEQUENTIAL,
        timeout_ms: int | None = None,
        planner: ToolPlannerFn | None = None,
    ) -> Callable[..., Any]:
        self._ensure_not_serving("tool()")
        schema, takes_context = schema_from_callable(fn)
        doc_summary, _ = parse_docstring(inspect.getdoc(fn))
        resolved_name = (name if name is not None else fn.__name__).strip()
        resolved_description = (
            description.strip()
            if description is not None
            else (doc_summary or resolved_name)
        )
        definition = ToolDefinition(
            name=resolved_name,
            description=resolved_description,
            parameters=schema,
            strict=strict,
            mode=mode,
            timeout_ms=timeout_ms,
        )
        wrapped = _wrap_auto_tool(fn, takes_context=takes_context)
        self._register_tool(definition, wrapped, planner=planner)
        return fn

    def hook(
        self,
        on: str,
        mode: str,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
        tools: list[str] | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        """Register a mode-flexible lifecycle hook; fixed-mode events reject this.

        `priority` orders hooks across extensions (descending, registration
        order on ties); omit it to keep the default of 0. `tools` narrows a
        tool hook to exact tool names and is only valid for
        tool_input_transform / pre_tool_use / post_tool_use.
        """
        self._ensure_not_serving("hook()")
        if handler is None:
            return lambda fn: self.hook(on, mode, fn, priority=priority, tools=tools)  # type: ignore[return-value]
        if on not in ALL_LIFECYCLE_EVENTS:
            raise S5rError.of(WireErrorCode.UNSUPPORTED_HOOK, f"unknown lifecycle event {on!r}")
        if mode not in ALL_HOOK_MODES:
            raise S5rError.of(WireErrorCode.INVALID_HOOK_MODE, f"unknown hook mode {mode!r}")
        fixed = FIXED_HOOK_MODES.get(on)
        if fixed is not None:
            raise S5rError.of(
                WireErrorCode.TYPED_HOOK_REQUIRED,
                f"{on} has fixed {fixed} mode; use Worker.on_{on}(...) instead",
            )
        if not hook_mode_is_supported(on, mode):
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_MODE, f"{on} does not support {mode} mode"
            )
        return self._register_hook(on, mode, handler, priority, tools)

    def on_tool_input_transform(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
        tools: list[str] | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(
            LifecycleEvent.TOOL_INPUT_TRANSFORM, handler, priority=priority, tools=tools
        )

    def on_pre_tool_use(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
        tools: list[str] | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(
            LifecycleEvent.PRE_TOOL_USE, handler, priority=priority, tools=tools
        )

    def on_after_provider_response(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(
            LifecycleEvent.AFTER_PROVIDER_RESPONSE, handler, priority=priority
        )

    def on_provider_contribution(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(
            LifecycleEvent.PROVIDER_CONTRIBUTION, handler, priority=priority
        )

    def on_before_provider_request(
        self,
        handler: HookHandlerFn | None = None,
        *,
        mode: str = HookMode.BLOCKING,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self.hook(
            LifecycleEvent.BEFORE_PROVIDER_REQUEST,
            mode,
            handler,
            priority=priority,
        )

    def on_provider_request_error(
        self,
        handler: HookHandlerFn | None = None,
        *,
        max_retries: int = 1,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        self._ensure_not_serving("on_provider_request_error()")
        if isinstance(max_retries, bool) or not isinstance(max_retries, int) or max_retries < 0:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                "provider_request_error max_retries must be a non-negative integer",
            )
        if handler is None:
            _hook_declaration(
                LifecycleEvent.PROVIDER_REQUEST_ERROR, HookMode.BLOCKING, priority
            )
            return lambda fn: self.on_provider_request_error(  # type: ignore[return-value]
                fn, max_retries=max_retries, priority=priority
            )
        return self._register_hook(
            LifecycleEvent.PROVIDER_REQUEST_ERROR,
            HookMode.BLOCKING,
            handler,
            priority,
            options={"max_retries": max_retries},
        )

    def on_prompt_build(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(LifecycleEvent.PROMPT_BUILD, handler, priority=priority)

    def on_user_message_envelope(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._fixed_hook(
            LifecycleEvent.USER_MESSAGE_ENVELOPE, handler, priority=priority
        )

    def on_pre_compact(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._compact_hook(CompactEvent.PRE_COMPACT, handler, priority=priority)

    def on_post_compact(
        self,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        return self._compact_hook(CompactEvent.POST_COMPACT, handler, priority=priority)

    def on_continue_after_stop(
        self,
        max_per_turn: int,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        """`max_per_turn = -1` means unlimited; otherwise a non-negative cap."""
        self._ensure_not_serving("on_continue_after_stop()")
        if isinstance(max_per_turn, bool) or not isinstance(max_per_turn, int) or max_per_turn < -1:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                "continue_after_stop max_per_turn must be -1 or a non-negative integer",
            )
        if handler is None:
            _hook_declaration(
                LifecycleEvent.CONTINUE_AFTER_STOP, HookMode.BLOCKING, priority
            )
            return lambda fn: self.on_continue_after_stop(  # type: ignore[return-value]
                max_per_turn, fn, priority=priority
            )
        return self._register_hook(
            LifecycleEvent.CONTINUE_AFTER_STOP,
            HookMode.BLOCKING,
            handler,
            priority,
            options={"max_per_turn": max_per_turn},
        )

    def command(
        self,
        command: SlashCommand,
        handler: CommandHandlerFn | None = None,
    ) -> CommandHandlerFn | Callable[[CommandHandlerFn], CommandHandlerFn]:
        self._ensure_not_serving("command()")
        if handler is None:
            return lambda fn: self.command(command, fn)  # type: ignore[return-value]
        name = _canonicalize_command_name(command.name)
        if command.availability not in ALL_COMMAND_AVAILABILITIES:
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_REGISTRATION,
                f"unknown command availability {command.availability!r}",
            )
        if isinstance(command.priority, bool) or not isinstance(command.priority, int):
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_REGISTRATION,
                "command priority must be an integer",
            )
        if name in self._commands:
            raise S5rError.of(
                WireErrorCode.DUPLICATE_REGISTRATION,
                f"duplicate command registration: {name}",
            )
        normalized = replace(command, name=name)
        self._commands[name] = handler
        self._command_manifest.append(normalized.to_manifest())
        return handler

    def custom_event(self, declaration: CustomEventDeclaration) -> None:
        """Declare an emittable custom-event schema."""
        self._ensure_not_serving("custom_event()")
        if declaration.delivery not in ALL_CUSTOM_EVENT_DELIVERIES:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                f"unknown custom event delivery {declaration.delivery!r}",
            )
        if (
            isinstance(declaration.schema_version, bool)
            or not isinstance(declaration.schema_version, int)
            or declaration.schema_version <= 0
        ):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                "custom event schema_version must be a positive integer",
            )
        if (
            isinstance(declaration.max_payload_bytes, bool)
            or not isinstance(declaration.max_payload_bytes, int)
            or declaration.max_payload_bytes <= 0
        ):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                "custom event max_payload_bytes must be a positive integer",
            )
        normalized = replace(declaration, event_type=declaration.event_type.strip())
        self._custom_event_manifest.append(normalized.to_manifest())

    def on_custom_event(
        self,
        subscription: CustomEventSubscription,
        handler: CustomEventHandlerFn | None = None,
    ) -> CustomEventHandlerFn | Callable[[CustomEventHandlerFn], CustomEventHandlerFn]:
        self._ensure_not_serving("on_custom_event()")
        if handler is None:
            return lambda fn: self.on_custom_event(subscription, fn)  # type: ignore[return-value]
        source: Any = (
            dict(subscription.source)
            if isinstance(subscription.source, Mapping)
            else subscription.source
        )
        if (
            isinstance(source, dict)
            and source.get("kind") == "extension"
            and isinstance(source.get("extension_id"), str)
        ):
            source["extension_id"] = source["extension_id"].strip()
        normalized = replace(
            subscription,
            id=subscription.id.strip(),
            event_type=subscription.event_type.strip(),
            source=source,
        )
        reason = _validate_custom_event_subscription(normalized)
        if reason is not None:
            raise S5rError.of(WireErrorCode.INVALID_INPUT, reason)
        if normalized.id in self._custom_events:
            raise S5rError.of(
                WireErrorCode.DUPLICATE_REGISTRATION,
                f"duplicate custom event subscription: {normalized.id}",
            )
        self._custom_events[normalized.id] = handler
        self._custom_event_subscription_manifest.append(normalized.to_manifest())
        return handler

    def service(
        self, key: ServiceKey, handler: ServiceHandlerFn | None = None
    ) -> ServiceHandlerFn | Callable[[ServiceHandlerFn], ServiceHandlerFn]:
        self._ensure_not_serving("service()")
        if handler is None:
            return lambda fn: self.service(key, fn)
        name = str(key)
        if name in self._services or any(
            dependency["service"] == name for dependency in self._service_dependencies
        ):
            raise ValueError("duplicate service or self dependency")
        self._services[name] = handler
        return handler

    def dependency(self, key: ServiceKey, kind: DependencyKind) -> None:
        self._ensure_not_serving("dependency()")
        name = str(key)
        if name in self._services or any(
            dependency["service"] == name for dependency in self._service_dependencies
        ):
            raise ValueError("duplicate dependency or self dependency")
        self._service_dependencies.append(
            {"service": name, "kind": DependencyKind(kind).value}
        )

    def allow_service(self, key: ServiceKey) -> None:
        self._ensure_not_serving("allow_service()")
        name = str(key)
        if name not in self._service_permissions:
            self._service_permissions.append(name)

    def _uses_services(self) -> bool:
        return bool(
            self._services or self._service_dependencies or self._service_permissions
        )

    def http_route(
        self,
        route: ExtensionHttpRoute,
        handler: HttpHandlerFn | None = None,
    ) -> HttpHandlerFn | Callable[[HttpHandlerFn], HttpHandlerFn]:
        """Register an HTTP route: manifest declaration and handler in one call.

        Usable directly or as a decorator (`@worker.http_route(route)`). The
        handler receives the wire `ExtensionHttpRequest` mapping and a
        `WorkerCallContext` (no session scope), and must return an
        `ExtensionHttpResponse` mapping `{"status": int, "body": ...}`.
        """
        self._ensure_not_serving("http_route()")
        if handler is None:
            return lambda fn: self.http_route(route, fn)  # type: ignore[return-value]
        reason = validate_extension_http_route(route)
        if reason is not None:
            raise S5rError.of(WireErrorCode.INVALID_HTTP_ROUTE, reason)
        for entry in self._http_route_manifest:
            existing = entry["route"]
            if (
                existing["access"] == route.access
                and existing["method"] == route.method
                and extension_http_route_patterns_conflict(existing["path"], route.path)
            ):
                raise S5rError.of(
                    WireErrorCode.DUPLICATE_REGISTRATION,
                    f"conflicting HTTP route registration: {route.path}",
                )
        handler_name = f"route_{len(self._http_route_manifest)}"
        self._http_routes[handler_name] = handler
        self._http_route_manifest.append(
            {
                "route": route.to_manifest(),
                "handler_id": f"{self._extension_id}:http:{handler_name}",
            }
        )
        return handler

    def _fixed_hook(
        self,
        event: str,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
        tools: list[str] | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        self._ensure_not_serving(f"on_{event}()")
        if handler is None:
            _hook_declaration(event, FIXED_HOOK_MODES[event], priority, tools)
            return lambda fn: self._fixed_hook(  # type: ignore[return-value]
                event, fn, priority=priority, tools=tools
            )
        return self._register_hook(event, FIXED_HOOK_MODES[event], handler, priority, tools)

    def _compact_hook(
        self,
        event: str,
        handler: HookHandlerFn | None = None,
        *,
        priority: int | None = None,
    ) -> HookHandlerFn | Callable[[HookHandlerFn], HookHandlerFn]:
        self._ensure_not_serving(f"on_{event}()")
        if handler is None:
            _hook_declaration(event, HookMode.BLOCKING, priority)
            return lambda fn: self._compact_hook(  # type: ignore[return-value]
                event, fn, priority=priority
            )
        return self._register_hook(event, HookMode.BLOCKING, handler, priority)

    def _register_hook(
        self,
        event: str,
        mode: str,
        handler: HookHandlerFn,
        priority: int | None = None,
        tools: list[str] | None = None,
        options: dict[str, Any] | None = None,
    ) -> HookHandlerFn:
        self._ensure_not_serving("hook()")
        declaration = _hook_declaration(event, mode, priority, tools)
        if options is not None:
            declaration["options"] = options
        self._insert_hook(event, handler)
        self._hook_manifest.append(declaration)
        return handler

    def _insert_hook(self, on: str, handler: HookHandlerFn) -> None:
        if on in self._hooks:
            raise S5rError.of(
                WireErrorCode.DUPLICATE_REGISTRATION, f"duplicate hook registration: {on}"
            )
        self._hooks[on] = handler

    # ── serving ─────────────────────────────────────────────────────────────

    def run_stdio(self) -> None:
        """Serve over stdin/stdout until the host closes the connection.

        Returns cleanly on EOF. Raises `S5rError` / `ProtocolError` /
        `FrameError` on protocol or framing failures; an uncaught raise exits
        the process non-zero, which is what hosts expect from a failed worker.
        """
        asyncio.run(self._run_stdio())

    async def _run_stdio(self) -> None:
        transport = await StdioTransport.connect()
        await self.serve(transport)

    async def serve(self, transport: FrameTransport) -> None:
        """Handshake, then run the message driver over `transport`."""
        self._serving = True
        try:
            negotiated, host_operations = await self._accept_initialize(transport)
            await self._accept_activation(transport)
        except BaseException as error:
            self._fail_background_host(error)
            raise
        driver = _Driver(
            transport=transport,
            worker=self,
            negotiated_features=negotiated,
            host_operations=host_operations,
        )
        self._deliver_background_host(driver)
        driver_error: BaseException | None = None
        try:
            await driver.run()
        except BaseException as error:
            driver_error = error
        await self._run_shutdown_hook(driver_error)

    def _deliver_background_host(self, driver: _Driver) -> None:
        future = self._background_host_future
        self._background_host_future = None
        if future is None or future.done():
            return
        # Root binding: parent_invoke_id stays None, so the host treats these
        # calls as a detached context.
        future.set_result(
            BackgroundHost(
                invoke=lambda operation, input: driver.invoke(operation, input),
                host_operations=frozenset(driver.host_operations),
            )
        )

    def _fail_background_host(self, error: BaseException) -> None:
        future = self._background_host_future
        self._background_host_future = None
        if future is not None and not future.done():
            future.set_exception(error)

    async def _run_shutdown_hook(self, driver_error: BaseException | None) -> None:
        """Run the shutdown hook after the driver ends.

        The hook's error surfaces only when the driver itself finished
        cleanly, keeping the driver's root-cause error authoritative.
        """
        if self._shutdown is None:
            if driver_error is not None:
                raise driver_error
            return
        shutdown_error: S5rError | None = None
        try:
            await _resolve(self._shutdown())
        except S5rError as error:
            shutdown_error = error
        except Exception as error:
            shutdown_error = S5rError(
                ErrorPayload(
                    WireErrorCode.INTERNAL_ERROR,
                    f"worker shutdown failed: {error}",
                )
            )
        if driver_error is not None:
            raise driver_error
        if shutdown_error is not None:
            raise shutdown_error

    def _required_features(self) -> list[str]:
        required: list[str] = []
        if self._uses_services():
            required.append(FEATURE_EXTENSION_SERVICES_V1)
        if self._custom_event_manifest or self._custom_event_subscription_manifest:
            required.append(FEATURE_CUSTOM_EVENT_V1)
        if LifecycleEvent.PROVIDER_REQUEST_ERROR in self._hooks:
            required.append(FEATURE_PROVIDER_REWRITE_V1)
        return sorted(required)

    async def _accept_initialize(self, transport: FrameTransport) -> tuple[set[str], list[str]]:
        try:
            payload = await transport.read_frame()
        except EOFError as error:
            raise ProtocolError("host closed the connection before initialize") from error
        message = decode_message(payload)
        if not isinstance(message, InitializeMsg):
            raise ProtocolError("expected initialize request")
        try:
            negotiated = self._validate_initialize(message)
        except S5rError as error:
            await transport.write_frame(
                encode_message(result_failure(message.id, "initialize", error.payload))
            )
            raise
        output = {
            "worker": {"name": self._extension_id, "version": self._version},
            "protocol_version": S5R_VERSION,
            "supported_features": sorted(_SUPPORTED_FEATURES),
            "required_features": self._required_features(),
            "negotiated_features": sorted(negotiated),
            "manifest": self._manifest_json(),
        }
        await transport.write_frame(
            encode_message(result_success(message.id, "initialize", output))
        )
        return negotiated, message.host_operations

    def _validate_initialize(self, message: InitializeMsg) -> set[str]:
        if not message.id:
            raise S5rError.of(
                WireErrorCode.INVALID_REQUEST, "initialize request id must not be empty"
            )
        if message.protocol_version != S5R_VERSION:
            raise S5rError.of(
                WireErrorCode.UNSUPPORTED_PROTOCOL_VERSION,
                f"unsupported S5R version {message.protocol_version}; expected {S5R_VERSION}",
            )
        if not message.host_name:
            raise S5rError.of(WireErrorCode.INVALID_REQUEST, "peer name must not be empty")
        if message.extension_id != self._extension_id:
            raise S5rError.of(
                WireErrorCode.INVALID_REQUEST,
                f"host expected extension {message.extension_id!r}, "
                f"worker identity is {self._extension_id!r}",
            )
        seen: set[str] = set()
        for operation in message.host_operations:
            if not operation:
                raise S5rError.of(
                    WireErrorCode.INVALID_REQUEST, "host operation name must not be empty"
                )
            if operation in seen:
                raise S5rError.of(
                    WireErrorCode.INVALID_REQUEST, f"duplicate host operation {operation}"
                )
            seen.add(operation)
        negotiated = negotiate_features(
            set(_SUPPORTED_FEATURES),
            message.supported_features,
            message.required_features,
        )
        missing = sorted(set(self._required_features()) - negotiated)
        if missing:
            raise S5rError.of(
                WireErrorCode.UNSUPPORTED_FEATURE,
                f"host does not support required features: {', '.join(missing)}",
            )
        return negotiated

    async def _accept_activation(self, transport: FrameTransport) -> None:
        try:
            payload = await transport.read_frame()
        except EOFError as error:
            raise ProtocolError("host closed the connection before activate") from error
        message = decode_message(payload)
        if not isinstance(message, ActivateMsg):
            raise ProtocolError("expected activate request")

        async def fail(error: ErrorPayload) -> None:
            await transport.write_frame(
                encode_message(result_failure(message.id, "activate", error))
            )

        if not message.id:
            error = ErrorPayload(
                WireErrorCode.INVALID_REQUEST, "activate request id must not be empty"
            )
            await fail(error)
            raise S5rError(error)
        if self._activation is not None:
            try:
                await _resolve(self._activation(message.config))
            except S5rError as error:
                await fail(error.payload)
                raise
            except Exception as error:
                payload_out = ErrorPayload(
                    WireErrorCode.INTERNAL_ERROR, f"worker activation failed: {error}"
                )
                await fail(payload_out)
                raise S5rError(payload_out) from error
        await transport.write_frame(
            encode_message(result_success(message.id, "activate", {}))
        )

    def _manifest_json(self) -> dict[str, Any]:
        manifest = {
            "required_transport_features": list(self._transport_features),
            "capabilities": list(self._capabilities),
            "tools": list(self._tool_manifest),
            "hooks": list(self._hook_manifest),
            "commands": list(self._command_manifest),
            "http_routes": list(self._http_route_manifest),
            "custom_events": list(self._custom_event_manifest),
            "custom_event_subscriptions": list(self._custom_event_subscription_manifest),
        }

        if self._services:
            manifest["services"] = list(self._services)
        if self._service_dependencies:
            manifest["service_dependencies"] = list(self._service_dependencies)
        if self._service_permissions:
            manifest["service_permissions"] = list(self._service_permissions)
        return manifest

    # ── inbound dispatch ────────────────────────────────────────────────────

    async def _dispatch(
        self, message: InvokeMsg, token: CancelToken, driver: _Driver
    ) -> tuple[str, Any]:
        operation = message.operation
        if operation == CAP_RUNTIME_PING:
            return "unary", {"ok": True}
        if operation == CONFORMANCE_UNARY:
            return "unary", message.input
        if operation == CONFORMANCE_STREAM:
            return "stream", [
                {"type": "started"},
                {"type": "content_delta", "content": "first"},
                {"type": "content_delta", "content": "second"},
                {"type": "completed", "output": message.input},
            ]
        if operation == CONFORMANCE_NESTED:
            try:
                output = await driver.invoke(
                    CONFORMANCE_HOST_ECHO, message.input, parent_invoke_id=message.id
                )
            except S5rError as error:
                raise S5rError.of(WireErrorCode.NESTED_FAILED, str(error)) from error
            return "unary", output
        if operation == CONFORMANCE_WAIT_FOR_CANCEL:
            await token.wait_cancelled()
            raise S5rError.of(WireErrorCode.CANCELLED, "conformance invocation cancelled")
        if operation == CONFORMANCE_UNKNOWN_ERROR:
            raise S5rError(
                ErrorPayload(
                    "future_conformance_error", "unknown error code preservation probe"
                )
            )
        if operation != CAP_HANDLER_INVOKE:
            raise S5rError.of(
                WireErrorCode.UNKNOWN_CAPABILITY,
                f"worker does not handle capability {operation}",
            )
        binding = _HostBinding(
            invoke=lambda op, inp: driver.invoke(op, inp, parent_invoke_id=message.id),
            invoke_stream=lambda op, inp: driver.invoke_stream(
                op, inp, parent_invoke_id=message.id
            ),
            host_operations=frozenset(driver.host_operations),
        )
        reset = _current_binding.set(binding)
        try:
            result = await self._dispatch_handler_invoke(message.input, token)
        finally:
            _current_binding.reset(reset)
        return "unary", result.to_json()

    async def _dispatch_handler_invoke(self, input: Any, token: CancelToken) -> HandlerResult:
        if token.is_cancelled():
            raise S5rError.of(WireErrorCode.CANCELLED, "handler invocation cancelled")
        payload = _require_object(
            input,
            allowed={"handler_id", "event"},
            context="invalid handler invocation",
        )
        handler_id = payload.get("handler_id")
        event = payload.get("event")
        parts = _split_handler_id(handler_id)
        if parts is None:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, f"invalid handler id: {handler_id!r}"
            )
        owner, kind, name = parts
        if owner != self._extension_id:
            raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown handler: {handler_id}")
        if kind == "service":
            return await self._dispatch_service(name, event, token)
        facts = _CallFacts.from_event(event)
        if kind == "tool":
            return await self._dispatch_tool(name, event, facts, token)
        if kind == "hook":
            return await self._dispatch_hook(name, event, facts, token)
        if kind == "command":
            return await self._dispatch_command(name, event, facts, token)
        if kind == "http":
            return await self._dispatch_http(name, event, token)
        return await self._dispatch_custom_event(name, event, facts, token)

    async def _dispatch_tool(
        self, name: str, event: Any, facts: _CallFacts, token: CancelToken
    ) -> HandlerResult:
        entry = self._tools.get(name)
        if entry is None:
            raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown tool: {name}")
        planner, handler = entry
        event = _require_object(
            event,
            allowed={"phase", "arguments", "scope"},
            required=("phase", "arguments", "scope"),
            context="invalid tool invocation",
        )
        phase = event["phase"]
        if phase not in ("plan", "execute"):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, f"invalid tool invocation phase {phase!r}"
            )
        session_id, working_dir, turn_id, tool_call_id = _parse_tool_scope(event["scope"])
        arguments = event["arguments"]
        if phase == "plan":
            context = WorkerToolPlanContext(
                extension_id=self._extension_id,
                session_id=session_id,
                working_dir=working_dir,
                turn_id=turn_id,
                tool_call_id=tool_call_id,
                cancel_token=token,
            )
            plan = ToolPlan()
            if planner is not None:
                plan = await _resolve(planner(arguments, context))
            if not isinstance(plan, ToolPlan):
                raise S5rError.of(
                    WireErrorCode.SERIALIZATION_FAILED,
                    "tool planner must return a ToolPlan",
                )
            return HandlerResult(effect=HandlerEffect.TOOL_PLAN, data=plan.to_json())
        context = WorkerInvocationContext(
            extension_id=self._extension_id,
            session_id=session_id,
            working_dir=working_dir,
            turn_id=turn_id,
            tool_call_id=tool_call_id,
            cancel_token=token,
        )
        return _ensure_handler_result(
            await _invoke_callable(handler, arguments, context)
        )

    async def _dispatch_hook(
        self, name: str, event: Any, facts: _CallFacts, token: CancelToken
    ) -> HandlerResult:
        handler = self._hooks.get(name)
        if handler is not None:
            context = WorkerInvocationContext(
                extension_id=self._extension_id,
                session_id=facts.require("hook", "session_id"),
                working_dir=facts.require("hook", "working_dir"),
                turn_id=facts.turn_id,
                tool_call_id=facts.tool_call_id,
                cancel_token=token,
            )
            return _ensure_handler_result(await _resolve(handler(event, context)))
        raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown hook: {name}")

    async def _dispatch_command(
        self, name: str, event: Any, facts: _CallFacts, token: CancelToken
    ) -> HandlerResult:
        handler = self._commands.get(name)
        if handler is None:
            raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown command: {name}")
        session_id = facts.require("command", "session_id")
        working_dir = facts.require("command", "working_dir")
        # `WorkerCommandEvent` in Rust derives Deserialize without
        # deny_unknown_fields: extra keys (e.g. session facts) are tolerated.
        event = _require_object(event, allowed=None, context="invalid command invocation")
        on = event.get("on")
        command_input = _require_object(
            event.get("input"), allowed=None, context="invalid command invocation input"
        )
        command_name = command_input.get("command_name")
        argument = command_input.get("argument")
        model = command_input.get("model")
        if (
            not isinstance(command_name, str)
            or not isinstance(argument, str)
            or not isinstance(model, Mapping)
        ):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                "invalid command invocation: command_name/argument/model are required",
            )
        if command_name != name:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                f"command invocation name {command_name} does not match handler {name}",
            )
        if on == "command":
            invocation = WorkerCommandInvocation.execute()
        elif on == "command_complete":
            cursor = command_input.get("cursor")
            if not isinstance(cursor, int) or isinstance(cursor, bool):
                raise S5rError.of(
                    WireErrorCode.INVALID_INPUT,
                    "invalid command completion: cursor must be an integer",
                )
            invocation = WorkerCommandInvocation.complete(cursor)
        else:
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT, f"invalid command invocation on {on!r}"
            )
        context = WorkerCommandContext(
            extension_id=self._extension_id,
            session_id=session_id,
            working_dir=working_dir,
            command_name=command_name,
            argument=argument,
            model=dict(model),
            invocation=invocation,
            cancel_token=token,
        )
        return _ensure_handler_result(await _resolve(handler(context)))

    async def _dispatch_custom_event(
        self, name: str, event: Any, facts: _CallFacts, token: CancelToken
    ) -> HandlerResult:
        handler = self._custom_events.get(name)
        if handler is None:
            raise S5rError.of(
                WireErrorCode.UNKNOWN_HANDLER,
                f"unknown custom event subscription: {name}",
            )
        context = WorkerCustomEventContext(
            extension_id=self._extension_id,
            session_id=facts.require("custom event", "session_id"),
            turn_id=facts.turn_id,
            cancel_token=token,
        )
        return _ensure_handler_result(await _resolve(handler(event, context)))

    async def _dispatch_service(
        self, name: str, event: Any, token: CancelToken
    ) -> HandlerResult:
        handler = self._services.get(name)
        if handler is None:
            raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown service: {name}")
        service_fields = ("caller_extension_id", "working_dir", "session_id", "input")
        event = _require_object(
            event,
            allowed=set(service_fields),
            required=service_fields,
            context="invalid service invocation",
        )
        if not isinstance(event["caller_extension_id"], str) or any(
            event[field] is not None and not isinstance(event[field], str)
            for field in ("working_dir", "session_id")
        ):
            raise S5rError.of(WireErrorCode.INVALID_INPUT, "invalid service context")
        context = WorkerServiceContext(
            extension_id=self._extension_id,
            cancel_token=token,
            caller_extension_id=event["caller_extension_id"],
            working_dir=event["working_dir"],
            session_id=event["session_id"],
        )
        output = await _resolve(handler(event["input"], context))
        return HandlerResult(effect=HandlerEffect.OK, data=output)

    async def _dispatch_http(
        self, name: str, event: Any, token: CancelToken
    ) -> HandlerResult:
        handler = self._http_routes.get(name)
        if handler is None:
            raise S5rError.of(WireErrorCode.UNKNOWN_HANDLER, f"unknown HTTP route: {name}")
        request = _parse_http_request(event)
        context = WorkerCallContext(
            extension_id=self._extension_id, cancel_token=token
        )
        response = await _resolve(handler(request, context))
        return HandlerResult(
            effect=HandlerEffect.HTTP_RESPONSE, data=_http_response_json(response)
        )


def _split_handler_id(handler_id: Any) -> tuple[str, str, str] | None:
    if not isinstance(handler_id, str):
        return None
    parts = handler_id.split(":", 2)
    if len(parts) != 3:
        return None
    owner, kind, name = parts
    if not owner or not name or kind not in _HANDLER_ID_KINDS:
        return None
    return owner, kind, name


_HTTP_REQUEST_FIELDS = frozenset({"method", "path", "path_params", "query", "body"})


def _require_object(
    value: Any,
    *,
    allowed: frozenset[str] | set[str] | None,
    required: tuple[str, ...] = (),
    context: str,
    code: str = WireErrorCode.INVALID_INPUT,
) -> Mapping[str, Any]:
    if not isinstance(value, Mapping):
        raise S5rError.of(code, f"{context}: expected an object")
    if allowed is not None:
        unknown = set(value) - allowed
        if unknown:
            raise S5rError.of(code, f"{context}: unknown fields {sorted(unknown)}")
    for field_name in required:
        if field_name not in value:
            raise S5rError.of(code, f"{context}: missing field {field_name!r}")
    return value


def _parse_http_request(event: Any) -> dict[str, Any]:
    """Strict-decode a wire `ExtensionHttpRequest`, serde defaults applied."""
    event = _require_object(
        event,
        allowed=_HTTP_REQUEST_FIELDS,
        context="invalid HTTP request payload",
    )
    method = event.get("method")
    if method not in ALL_EXTENSION_HTTP_METHODS:
        raise S5rError.of(
            WireErrorCode.INVALID_INPUT,
            f"invalid HTTP request payload: unknown method {method!r}",
        )
    path = event.get("path")
    if not isinstance(path, str):
        raise S5rError.of(
            WireErrorCode.INVALID_INPUT,
            "invalid HTTP request payload: path must be a string",
        )
    path_params = event.get("path_params", {})
    if not isinstance(path_params, Mapping) or any(
        not isinstance(key, str) or not isinstance(value, str)
        for key, value in path_params.items()
    ):
        raise S5rError.of(
            WireErrorCode.INVALID_INPUT,
            "invalid HTTP request payload: path_params must map strings to strings",
        )
    query = event.get("query")
    if query is not None and not isinstance(query, str):
        raise S5rError.of(
            WireErrorCode.INVALID_INPUT,
            "invalid HTTP request payload: query must be a string",
        )
    return {
        "method": method,
        "path": path,
        "path_params": dict(path_params),
        "query": query,
        "body": event.get("body"),
    }


def _http_response_json(response: Any) -> dict[str, Any]:
    """Validate a handler-returned `ExtensionHttpResponse` for the wire."""
    response = _require_object(
        response,
        allowed={"status", "body"},
        required=("status", "body"),
        context="invalid HTTP response",
        code=WireErrorCode.SERIALIZATION_FAILED,
    )
    status = response["status"]
    if not isinstance(status, int) or isinstance(status, bool) or not 100 <= status <= 599:
        raise S5rError.of(
            WireErrorCode.SERIALIZATION_FAILED,
            "extension HTTP status must be between 100 and 599",
        )
    return {"status": status, "body": response["body"]}


def _parse_tool_scope(scope: Any) -> tuple[str, str, str | None, str | None]:
    scope = _require_object(
        scope,
        allowed={"session_id", "working_dir", "turn_id", "tool_call_id"},
        context="invalid tool invocation scope",
    )
    session_id = scope.get("session_id")
    working_dir = scope.get("working_dir")
    turn_id = scope.get("turn_id")
    tool_call_id = scope.get("tool_call_id")
    if not isinstance(session_id, str) or not isinstance(working_dir, str):
        raise S5rError.of(
            WireErrorCode.INVALID_INPUT,
            "invalid tool invocation scope: session_id and working_dir are required strings",
        )
    if not session_id:
        raise S5rError.of(
            WireErrorCode.CONTEXT_UNAVAILABLE, "worker tool call requires session_id"
        )
    if not working_dir:
        raise S5rError.of(
            WireErrorCode.CONTEXT_UNAVAILABLE, "worker tool call requires working_dir"
        )
    for label, value in (("turn_id", turn_id), ("tool_call_id", tool_call_id)):
        if value is not None and not isinstance(value, str):
            raise S5rError.of(
                WireErrorCode.INVALID_INPUT,
                f"invalid tool invocation scope: {label} must be a string",
            )
    return session_id, working_dir, turn_id, tool_call_id


def _ensure_handler_result(result: Any) -> HandlerResult:
    if not isinstance(result, HandlerResult):
        raise S5rError.of(
            WireErrorCode.SERIALIZATION_FAILED,
            "handler must return a HandlerResult",
        )
    return result


def _validate_custom_event_subscription(subscription: CustomEventSubscription) -> str | None:
    if not subscription.id or len(subscription.id) > MAX_CUSTOM_EVENT_SUBSCRIPTION_ID_LEN:
        return f"invalid custom event subscription id `{subscription.id}`"
    if (
        isinstance(subscription.consumer_version, bool)
        or not isinstance(subscription.consumer_version, int)
        or subscription.consumer_version <= 0
    ):
        return "custom event consumer version must be greater than zero"
    if not subscription.event_type:
        return "custom event subscription type cannot be empty"
    source = subscription.source
    if (
        isinstance(source, Mapping)
        and source.get("kind") == "extension"
        and not source.get("extension_id")
    ):
        return "custom event subscription source extension cannot be empty"
    return None


def _hook_declaration(
    event: str, mode: str, priority: int | None, tools: list[str] | None = None
) -> dict[str, Any]:
    if priority is not None and (
        isinstance(priority, bool) or not isinstance(priority, int) or priority < 0
    ):
        raise S5rError.of(
            WireErrorCode.INVALID_HOOK_REGISTRATION,
            "hook priority must be a non-negative integer",
        )
    if tools is not None:
        if event not in TOOL_TARGET_HOOK_EVENTS:
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_REGISTRATION,
                f"{event} does not accept a tool target",
            )
        if not tools:
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_REGISTRATION,
                "hook tools target must not be empty when present",
            )
        if any(not name for name in tools):
            raise S5rError.of(
                WireErrorCode.INVALID_HOOK_REGISTRATION,
                "hook tools target entries must be non-empty tool names",
            )
    declaration: dict[str, Any] = {"on": event, "mode": mode}
    if priority is not None and priority != 0:
        declaration["priority"] = priority
    if tools is not None:
        declaration["tools"] = sorted(set(tools))
    return declaration


def _failed_stream_event(code: str, message: str) -> dict[str, Any]:
    return {"type": "failed", "error": ErrorPayload(code, message).to_json()}


def _validate_outbound_stream_event(
    event: Any, started: bool
) -> tuple[dict[str, Any], bool]:
    # Mirrors Rust `validate_outbound_stream_event`: an ordering violation is
    # replaced by a terminal `failed` event instead of reaching the wire.
    if not isinstance(event, Mapping) or not isinstance(event.get("type"), str):
        return (
            _failed_stream_event(
                WireErrorCode.INVALID_RESPONSE,
                "stream event must be an object with a string 'type'",
            ),
            started,
        )
    event_dict = dict(event)
    event_type = event_dict["type"]
    if event_type == "started":
        if not started:
            return event_dict, True
        return (
            _failed_stream_event(
                WireErrorCode.INVALID_RESPONSE, "stream started more than once"
            ),
            started,
        )
    if event_type == "failed" or started:
        return event_dict, started
    return (
        _failed_stream_event(
            WireErrorCode.INVALID_RESPONSE, "stream event arrived before started"
        ),
        started,
    )


async def _list_event_iterator(events: Any) -> AsyncIterator[dict[str, Any]]:
    for event in events:
        yield event


def _as_event_iterator(payload: Any) -> AsyncIterator[dict[str, Any]]:
    if hasattr(payload, "__aiter__"):
        return aiter(payload)
    return _list_event_iterator(payload)


def _canonicalize_command_name(raw: str) -> str:
    name = raw.strip().lstrip("/").lower()
    if not name:
        raise S5rError.of(
            WireErrorCode.INVALID_HOOK_REGISTRATION, "command name must not be empty"
        )
    first = name[0]
    if not ("a" <= first <= "z") or not all(
        ("a" <= ch <= "z") or ("0" <= ch <= "9") or ch in ("-", "_") for ch in name[1:]
    ):
        raise S5rError.of(
            WireErrorCode.INVALID_HOOK_REGISTRATION,
            f"command name `{name}` must match [a-z][a-z0-9_-]*",
        )
    return name


class _OutboundPermits:
    def __init__(self, capacity: int) -> None:
        self._available = capacity
        self._closed = False
        self._waiters: OrderedDict[asyncio.Future[None], None] = OrderedDict()

    def try_acquire(self) -> Callable[[], None]:
        if self._closed:
            raise S5rError.of(WireErrorCode.PEER_CLOSED, "peer driver is closed")
        if self._available <= 0:
            raise S5rError(
                ErrorPayload(
                    WireErrorCode.PEER_OVERLOADED,
                    "peer has reached its in-flight request limit",
                )
            )
        self._available -= 1
        return self._make_releaser()

    async def acquire(self) -> Callable[[], None]:
        while self._available <= 0:
            if self._closed:
                raise S5rError.of(WireErrorCode.PEER_CLOSED, "peer driver is closed")
            waiter: asyncio.Future[None] = asyncio.get_running_loop().create_future()
            self._waiters[waiter] = None
            try:
                await waiter
            except BaseException:
                self._waiters.pop(waiter, None)
                # If a permit woke this waiter before cancellation arrived, pass
                # the wakeup on so queued waiters cannot deadlock.
                if self._available > 0 and not self._closed:
                    self._wake_next_waiter()
                raise
            finally:
                self._waiters.pop(waiter, None)
        if self._closed:
            raise S5rError.of(WireErrorCode.PEER_CLOSED, "peer driver is closed")
        self._available -= 1
        return self._make_releaser()

    def close(self) -> None:
        self._closed = True
        for waiter in list(self._waiters):
            if not waiter.done():
                waiter.set_exception(
                    S5rError.of(
                        WireErrorCode.PEER_CLOSED,
                        "peer closed before the invoke completed",
                    )
                )
        self._waiters.clear()

    def _wake_next_waiter(self) -> None:
        if self._closed or self._available <= 0:
            return
        while self._waiters:
            waiter, _ = self._waiters.popitem(last=False)
            if not waiter.done():
                waiter.set_result(None)
                return

    def _make_releaser(self) -> Callable[[], None]:
        released = False

        def release() -> None:
            nonlocal released
            if released:
                return
            released = True
            self._available += 1
            self._wake_next_waiter()

        return release


class _UnaryPending:
    def __init__(self, release_permit: Callable[[], None] = lambda: None) -> None:
        self.future: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
        self._release_permit = release_permit

    def release_permit(self) -> None:
        self._release_permit()


class _StreamPending:
    def __init__(self, release_permit: Callable[[], None] = lambda: None) -> None:
        # Mirrors Rust's two-hop forwarding: routed events land in the forward
        # buffer; a per-stream task forwards them into the consumer buffer
        # bounded by the backpressure deadline.
        self.forward: asyncio.Queue[Any] = asyncio.Queue(
            maxsize=_STREAM_FORWARD_BUFFER_CAPACITY
        )
        self.queue: asyncio.Queue[Any] = asyncio.Queue(maxsize=_STREAM_BUFFER_CAPACITY)
        self.started = False
        self.terminal = False
        self.stopped = False
        self.forward_task: asyncio.Task[None] | None = None
        self._release_permit = release_permit

    def release_permit(self) -> None:
        self._release_permit()


class _OutboundStream:
    """Async iterator and context manager for one outbound S5R stream.

    Unlike a bare async generator, `aclose()` / `async with` cleans up the
    pending slot, outbound permit, and forwarding task even if iteration never
    started or the host already queued a terminal event into `forward`.
    """

    def __init__(
        self, driver: _Driver, request_id: str, pending: _StreamPending
    ) -> None:
        self._driver = driver
        self._request_id = request_id
        self._pending = pending
        self._closed = False

    def __aiter__(self) -> _OutboundStream:
        return self

    async def __anext__(self) -> dict[str, Any]:
        if self._closed:
            raise StopAsyncIteration
        try:
            item = await self._pending.queue.get()
        except asyncio.CancelledError:
            await self.aclose()
            raise
        if isinstance(item, S5rError):
            self._closed = True
            await self._finish_close()
            raise item
        if item["type"] in TERMINAL_STREAM_EVENTS:
            self._closed = True
            await self._finish_close()
        return item

    async def __aenter__(self) -> _OutboundStream:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.aclose()

    async def aclose(self) -> None:
        if self._closed:
            return
        self._closed = True
        await self._finish_close()

    async def _finish_close(self) -> None:
        self._driver._close_stream(self._request_id, self._pending)
        task = self._pending.forward_task
        if task is not None and not task.done():
            await asyncio.gather(task, return_exceptions=True)

    def __del__(self) -> None:
        if not self._closed:
            self._closed = True
            try:
                self._driver._close_stream(self._request_id, self._pending)
            except Exception:
                pass


class _Driver:
    """Post-handshake I/O: read loop, FIFO write pump, pending calls, inbound tasks."""

    def __init__(
        self,
        transport: FrameTransport,
        worker: Worker,
        negotiated_features: set[str],
        host_operations: list[str],
    ):
        self._transport = transport
        self._worker = worker
        self._negotiated_features = negotiated_features
        self.host_operations = list(host_operations)
        self._write_queue: asyncio.Queue[dict[str, Any] | None] = asyncio.Queue(
            maxsize=_WRITE_QUEUE_CAPACITY
        )
        self._outbound_permits = _OutboundPermits(_MAX_IN_FLIGHT_REQUESTS)
        self._pending: dict[str, _UnaryPending | _StreamPending] = {}
        self._active_streams: set[_StreamPending] = set()
        self._tombstones: OrderedDict[str, None] = OrderedDict()
        self._inbound: dict[str, tuple[asyncio.Task[None], CancelToken]] = {}
        self._next_request_id = 0
        self._inbound_in_flight = 0
        self._write_error: BaseException | None = None
        self._reader_task: asyncio.Task[None] | None = None
        self._closed = False

    async def run(self) -> None:
        self._reader_task = asyncio.current_task()
        writer = asyncio.create_task(self._write_loop())
        try:
            while True:
                payload = await self._transport.read_frame()
                self._handle_message(decode_message(payload))
        except EOFError:
            if self._write_error is not None:
                raise self._write_error
        except asyncio.CancelledError:
            if self._write_error is not None:
                raise self._write_error
            raise
        finally:
            await self._shutdown(writer)

    # ── outbound calls (used by HostClient bindings and conformance) ────────

    async def invoke(
        self, operation: str, input: Any, *, parent_invoke_id: str | None = None
    ) -> Any:
        self._validate_outbound(operation, parent_invoke_id, stream=False)
        if parent_invoke_id is not None:
            release_permit = self._outbound_permits.try_acquire()
        else:
            release_permit = await self._outbound_permits.acquire()
            try:
                self._validate_outbound(operation, parent_invoke_id, stream=False)
            except BaseException:
                release_permit()
                raise
        request_id = self._allocate_request_id()
        pending = _UnaryPending(release_permit)
        self._pending[request_id] = pending
        try:
            self._enqueue(
                invoke_message(
                    request_id, operation, input, parent_invoke_id=parent_invoke_id
                )
            )
        except BaseException:
            # Mirrors Rust `start_invoke_write`: a rejected write drops the
            # pending entry instead of leaking it.
            self._pop_pending(request_id)
            raise
        try:
            return await pending.future
        except asyncio.CancelledError:
            if self._pop_pending(request_id) is not None:
                self._tombstone(request_id)
                self._enqueue_best_effort(cancel_message(request_id, "caller_dropped"))
            raise

    def invoke_stream(
        self, operation: str, input: Any, *, parent_invoke_id: str | None = None
    ) -> _OutboundStream:
        self._validate_outbound(operation, parent_invoke_id, stream=True)
        release_permit = self._outbound_permits.try_acquire()
        request_id = self._allocate_request_id()
        pending = _StreamPending(release_permit)
        self._pending[request_id] = pending
        try:
            self._enqueue(
                invoke_message(
                    request_id,
                    operation,
                    input,
                    stream=True,
                    parent_invoke_id=parent_invoke_id,
                )
            )
        except BaseException:
            self._pop_pending(request_id)
            raise
        self._active_streams.add(pending)
        pending.forward_task = asyncio.create_task(
            self._forward_stream(request_id, pending)
        )
        return _OutboundStream(self, request_id, pending)

    def _close_stream(self, request_id: str, pending: _StreamPending) -> None:
        self._stop_forward(pending)
        if self._pop_pending(request_id) is not None:
            self._tombstone(request_id)
            self._enqueue_best_effort(cancel_message(request_id, "stream_dropped"))

    def _pop_pending(self, request_id: str) -> _UnaryPending | _StreamPending | None:
        pending = self._pending.pop(request_id, None)
        if pending is not None:
            pending.release_permit()
        return pending

    # ── message routing ─────────────────────────────────────────────────────

    def _handle_message(self, message: Any) -> None:
        if isinstance(message, ResultMsg):
            self._route_result(message)
        elif isinstance(message, StreamMsg):
            self._route_stream(message)
        elif isinstance(message, CancelMsg):
            self._route_cancel(message)
        elif isinstance(message, InvokeMsg):
            self._start_inbound(message)
        else:
            raise ProtocolError("expected runtime invoke, result, stream, or cancel message")

    def _route_result(self, message: ResultMsg) -> None:
        if message.kind != "invoke":
            raise ProtocolError("expected invoke result")
        if message.id in self._tombstones:
            del self._tombstones[message.id]
            return
        pending = self._pop_pending(message.id)
        if pending is None:
            raise ProtocolError(f"result references unknown request {message.id}")
        if isinstance(pending, _StreamPending):
            error = (
                S5rError.of(
                    WireErrorCode.INVALID_RESPONSE,
                    "stream request answered with a unary result",
                )
                if message.is_success
                else S5rError(message.error)  # type: ignore[arg-type]
            )
            self._fail_stream(
                message.id,
                pending,
                error,
                cancel_reason=None,
            )
            return
        if message.is_success:
            pending.future.set_result(message.output)
        else:
            pending.future.set_exception(S5rError(message.error))  # type: ignore[arg-type]

    def _route_stream(self, message: StreamMsg) -> None:
        pending = self._pending.get(message.id)
        if pending is None:
            if message.id in self._tombstones:
                if message.event["type"] in TERMINAL_STREAM_EVENTS:
                    del self._tombstones[message.id]
                return
            raise ProtocolError(f"stream event references unknown request {message.id}")
        if not isinstance(pending, _StreamPending):
            raise ProtocolError(f"stream event references unary request {message.id}")
        if pending.terminal:
            return
        event = message.event
        event_type = event["type"]
        valid = (
            event_type == "failed"
            or (event_type == "started" and not pending.started)
            or (event_type != "started" and pending.started)
        )
        if not valid:
            self._fail_stream(
                message.id,
                pending,
                S5rError.of(
                    WireErrorCode.INVALID_RESPONSE, "stream event ordering is invalid"
                ),
                cancel_reason="invalid_stream_order",
            )
            return
        if event_type == "started":
            pending.started = True
        try:
            pending.forward.put_nowait(event)
        except asyncio.QueueFull:
            self._fail_stream(
                message.id,
                pending,
                S5rError.of(
                    WireErrorCode.PEER_OVERLOADED, "stream forwarding queue is full"
                ),
                cancel_reason="stream_forward_queue_full",
            )
            return
        if event_type in TERMINAL_STREAM_EVENTS:
            pending.terminal = True
            self._pop_pending(message.id)

    async def _forward_stream(
        self, request_id: str, pending: _StreamPending
    ) -> None:
        try:
            while not pending.stopped:
                event = await pending.forward.get()
                if pending.stopped:
                    return
                try:
                    await asyncio.wait_for(
                        pending.queue.put(event), _STREAM_BACKPRESSURE_TIMEOUT
                    )
                except asyncio.TimeoutError:
                    if pending.stopped or self._closed:
                        return
                    cancel_reason = None if pending.terminal else "backpressure_timeout"
                    self._fail_stream(
                        request_id,
                        pending,
                        S5rError.of(
                            WireErrorCode.BACKPRESSURE_TIMEOUT,
                            "stream consumer did not release capacity before the"
                            " backpressure deadline",
                        ),
                        cancel_reason=cancel_reason,
                    )
                    return
                if pending.stopped or event["type"] in TERMINAL_STREAM_EVENTS:
                    return
        except asyncio.CancelledError:
            return
        finally:
            self._active_streams.discard(pending)

    def _fail_stream(
        self,
        request_id: str,
        pending: _StreamPending,
        error: S5rError,
        cancel_reason: str | None,
    ) -> None:
        pending.terminal = True
        self._pop_pending(request_id)
        self._stop_forward(pending)
        self._enqueue_stream_terminal(pending, error)
        if cancel_reason is not None:
            self._tombstone(request_id)
            self._enqueue_best_effort(cancel_message(request_id, cancel_reason))

    @staticmethod
    def _stop_forward(pending: _StreamPending) -> None:
        pending.stopped = True
        task = pending.forward_task
        if task is not None and task is not asyncio.current_task():
            task.cancel()

    @staticmethod
    def _enqueue_stream_terminal(pending: _StreamPending, terminal: S5rError) -> None:
        if pending.queue.full():
            pending.queue.get_nowait()
        pending.queue.put_nowait(terminal)

    def _route_cancel(self, message: CancelMsg) -> None:
        entry = self._inbound.get(message.id)
        if entry is None:
            return
        task, token = entry
        token.cancel(message.reason)
        task.cancel()

    def _start_inbound(self, message: InvokeMsg) -> None:
        if message.id in self._inbound:
            self._enqueue_protocol(
                result_failure(
                    message.id,
                    "invoke",
                    ErrorPayload(
                        WireErrorCode.DUPLICATE_REQUEST_ID, "duplicate inbound request id"
                    ),
                )
            )
            return
        error = self._validate_inbound(message)
        if error is not None:
            self._enqueue_protocol(result_failure(message.id, "invoke", error))
            return
        if self._inbound_in_flight >= _MAX_IN_FLIGHT_REQUESTS:
            self._enqueue_protocol(
                result_failure(
                    message.id,
                    "invoke",
                    ErrorPayload(
                        WireErrorCode.PEER_OVERLOADED,
                        "peer has reached its in-flight request limit",
                    ),
                )
            )
            return
        self._inbound_in_flight += 1
        token = CancelToken()
        task = asyncio.create_task(self._run_inbound(message, token))
        self._inbound[message.id] = (task, token)

    def _validate_inbound(self, message: InvokeMsg) -> ErrorPayload | None:
        return self._negotiation_error(
            message.operation,
            message.parent_invoke_id,
            stream=message.stream,
            parent_table=self._pending,
        )

    async def _run_inbound(self, message: InvokeMsg, token: CancelToken) -> None:
        try:
            await self._serve_inbound(message, token)
        except ProtocolError as error:
            # A rejected write is fatal to the driver, as in Rust's write pump.
            if self._write_error is None:
                self._write_error = error
            if self._reader_task is not None:
                self._reader_task.cancel()
        finally:
            self._inbound_in_flight -= 1

    async def _serve_inbound(self, message: InvokeMsg, token: CancelToken) -> None:
        try:
            if token.is_cancelled():
                return
            try:
                kind, payload = await self._worker._dispatch(message, token, self)
            except S5rError as error:
                if not token.is_cancelled():
                    await self._write(result_failure(message.id, "invoke", error.payload))
                return
            except Exception as error:
                if not token.is_cancelled():
                    await self._write(
                        result_failure(
                            message.id,
                            "invoke",
                            ErrorPayload(
                                WireErrorCode.INTERNAL_ERROR,
                                f"worker handler failed: {error}",
                            ),
                        )
                    )
                return
            if token.is_cancelled():
                return
            if (kind == "stream") != message.stream:
                await self._write(
                    result_failure(
                        message.id,
                        "invoke",
                        ErrorPayload(
                            WireErrorCode.INVALID_RESPONSE,
                            "handler response mode does not match invoke mode",
                        ),
                    )
                )
            elif kind == "stream":
                await self._write_stream_events(message.id, token, payload)
            else:
                await self._write(result_success(message.id, "invoke", payload))
        except asyncio.CancelledError:
            return
        finally:
            self._inbound.pop(message.id, None)

    async def _write_stream_events(
        self, request_id: str, token: CancelToken, payload: Any
    ) -> None:
        # Mirrors Rust `run_inbound`: an idle deadline on the producer, a
        # synthesized terminal failure when the producer ends early, and
        # started-first ordering validation before events reach the wire.
        events = _as_event_iterator(payload)
        started = False
        try:
            while True:
                if token.is_cancelled():
                    return
                try:
                    event = await asyncio.wait_for(anext(events), _STREAM_IDLE_TIMEOUT)
                except StopAsyncIteration:
                    event = _failed_stream_event(
                        WireErrorCode.STREAM_CLOSED,
                        "stream producer closed before a terminal event",
                    )
                except asyncio.TimeoutError:
                    event = _failed_stream_event(
                        WireErrorCode.STREAM_IDLE_TIMEOUT,
                        "stream producer exceeded the idle deadline",
                    )
                except S5rError as error:
                    event = {"type": "failed", "error": error.payload.to_json()}
                except Exception as error:
                    event = _failed_stream_event(
                        WireErrorCode.INTERNAL_ERROR,
                        f"stream producer failed: {error}",
                    )
                if token.is_cancelled():
                    return
                event, started = _validate_outbound_stream_event(event, started)
                await self._write(stream_message(request_id, event))
                if event["type"] in TERMINAL_STREAM_EVENTS:
                    return
        finally:
            aclose = getattr(events, "aclose", None)
            if aclose is not None:
                try:
                    await aclose()
                except Exception:
                    pass

    # ── plumbing ────────────────────────────────────────────────────────────

    def _validate_outbound(
        self, operation: str, parent_invoke_id: str | None, *, stream: bool
    ) -> None:
        if self._closed:
            raise S5rError.of(WireErrorCode.PEER_CLOSED, "peer driver is closed")
        error = self._negotiation_error(
            operation,
            parent_invoke_id,
            stream=stream,
            parent_table=self._inbound,
        )
        if error is not None:
            raise S5rError.of(error.code, error.message)

    def _negotiation_error(
        self,
        operation: str,
        parent_invoke_id: str | None,
        *,
        stream: bool,
        parent_table: Mapping[str, Any],
    ) -> ErrorPayload | None:
        if not operation:
            return ErrorPayload(WireErrorCode.INVALID_REQUEST, "operation must not be empty")
        if parent_invoke_id is not None:
            if FEATURE_NESTED_INVOKE_V1 not in self._negotiated_features:
                return ErrorPayload(
                    WireErrorCode.UNSUPPORTED_FEATURE, "nested invoke was not negotiated"
                )
            if parent_invoke_id not in parent_table:
                return ErrorPayload(
                    WireErrorCode.UNKNOWN_PARENT_INVOKE,
                    f"parent invoke {parent_invoke_id} is not active",
                )
        if stream and FEATURE_MODEL_STREAM_V1 not in self._negotiated_features:
            return ErrorPayload(
                WireErrorCode.UNSUPPORTED_FEATURE, "model stream was not negotiated"
            )
        return None

    def _allocate_request_id(self) -> str:
        self._next_request_id += 1
        return f"invoke-{self._next_request_id}"

    def _tombstone(self, request_id: str) -> None:
        self._tombstones[request_id] = None
        self._tombstones.move_to_end(request_id)
        while len(self._tombstones) > _CANCELLED_REQUEST_CAPACITY:
            self._tombstones.popitem(last=False)

    async def _write(self, message: dict[str, Any]) -> None:
        # Inbound replies/streams mirror Rust `WritePump::try_write`:
        # dropping an inbound reply is a fatal local protocol violation.
        self._enqueue_protocol(message)

    def _enqueue(self, message: dict[str, Any]) -> None:
        try:
            self._write_queue.put_nowait(message)
        except asyncio.QueueFull as error:
            raise S5rError(
                ErrorPayload(WireErrorCode.PEER_OVERLOADED, "peer write queue is full")
            ) from error

    def _enqueue_protocol(self, message: dict[str, Any]) -> None:
        try:
            self._write_queue.put_nowait(message)
        except asyncio.QueueFull as error:
            raise ProtocolError("peer write queue is full") from error

    def _enqueue_best_effort(self, message: dict[str, Any]) -> None:
        try:
            self._write_queue.put_nowait(message)
        except asyncio.QueueFull:
            pass

    async def _write_loop(self) -> None:
        try:
            while True:
                message = await self._write_queue.get()
                if message is None:
                    return
                await self._transport.write_frame(encode_message(message))
        except BaseException as error:
            self._write_error = error
            if self._reader_task is not None:
                self._reader_task.cancel()

    async def _shutdown(self, writer: asyncio.Task[None]) -> None:
        # Reject new outbound calls first: once the driver stops, a queued
        # invoke would never be answered (Rust's PeerHandle fails closed).
        self._closed = True
        self._outbound_permits.close()
        inbound_entries = list(self._inbound.values())
        for task, token in inbound_entries:
            token.cancel("peer_driver_stopped")
            task.cancel()
        if inbound_entries:
            await asyncio.gather(
                *(task for task, _ in inbound_entries), return_exceptions=True
            )
        self._inbound.clear()
        forward_tasks: list[asyncio.Task[None]] = []
        stopped_streams: set[_StreamPending] = set()
        for pending in list(self._pending.values()):
            pending.release_permit()
            if isinstance(pending, _UnaryPending):
                if not pending.future.done():
                    pending.future.set_exception(
                        S5rError.of(
                            WireErrorCode.PEER_CLOSED,
                            "peer closed before the invoke completed",
                        )
                    )
            else:
                stopped_streams.add(pending)
                self._stop_forward(pending)
                if pending.forward_task is not None:
                    forward_tasks.append(pending.forward_task)
                self._enqueue_stream_terminal(
                    pending,
                    S5rError.of(
                        WireErrorCode.PEER_CLOSED,
                        "peer closed before the stream completed",
                    ),
                )
        self._pending.clear()
        for pending in list(self._active_streams):
            if pending in stopped_streams:
                continue
            self._stop_forward(pending)
            if pending.forward_task is not None:
                forward_tasks.append(pending.forward_task)
            self._enqueue_stream_terminal(
                pending,
                S5rError.of(
                    WireErrorCode.PEER_CLOSED,
                    "peer closed before the stream completed",
                ),
            )
        self._active_streams.clear()
        if forward_tasks:
            await asyncio.gather(*forward_tasks, return_exceptions=True)
        if not writer.done():
            if self._write_queue.full():
                self._write_queue.get_nowait()
            self._write_queue.put_nowait(None)
        await asyncio.gather(writer, return_exceptions=True)
        await self._transport.aclose()

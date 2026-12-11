"""astrcode S5R 3.0 extension SDK (Python, stdlib only).

Quick start::

    from s5r import HandlerResult, ToolDefinition, Worker, tool_text

    worker = Worker("my-extension", "0.1.0")

    @worker.tool(ToolDefinition(name="echo", description="Echo input", parameters={
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"],
    }))
    async def echo(arguments, ctx):
        return tool_text(str(arguments["text"]))

    worker.run_stdio()
"""

from importlib import metadata as _metadata
from pathlib import Path as _Path
import re as _re

from .service import ServiceKey, DependencyKind
from .context import (
    WorkerServiceContext,
    CancelToken,
    WorkerCallContext,
    WorkerCommandContext,
    WorkerCommandInvocation,
    WorkerCustomEventContext,
    WorkerInvocationContext,
    WorkerToolPlanContext,
)
from .errors import ErrorPayload, FrameError, ProtocolError, S5rError, WireErrorCode
from .frames import (
    MAX_FRAME_BYTES,
    MAX_FRAME_HEADER_BYTES,
    FrameTransport,
    StdioTransport,
    encode_frame,
    parse_frame_header,
)
from .host import (
    BackgroundHost,
    BackgroundRootSessionClient,
    HostClient,
    HostOperation,
    StorageClient,
    WorkerHost,
)
from .manifest import (
    CommandAvailability,
    CompactEvent,
    CustomEventDeclaration,
    CustomEventDelivery,
    CustomEventSubscription,
    ExtensionCapability,
    ExtensionHttpAccess,
    ExtensionHttpMethod,
    ExtensionHttpRoute,
    HookMode,
    LifecycleEvent,
    SlashCommand,
    ToolDefinition,
    ToolMode,
    TransportFeature,
)
from .parsing import parse_hook_input, parse_tool_arguments
from .protocol import (
    CAP_HANDLER_INVOKE,
    CAP_RUNTIME_PING,
    FEATURE_CUSTOM_EVENT_V1,
    FEATURE_EXTENSION_SERVICES_V1,
    FEATURE_MODEL_STREAM_V1,
    FEATURE_NESTED_INVOKE_V1,
    FEATURE_PROVIDER_REWRITE_V1,
    S5R_VERSION,
)
from .results import (
    FileOperation,
    HandlerEffect,
    HandlerResult,
    HostResource,
    ResourceAccess,
    ToolPlan,
    tool_text,
)
from .schema import parse_docstring, schema_from_callable
from .worker import Worker

def _load_version() -> str:
    """Resolve package version from installed metadata or source pyproject.toml."""
    try:
        return _metadata.version("astrcode-s5r")
    except _metadata.PackageNotFoundError:
        pyproject = _Path(__file__).resolve().parents[2] / "pyproject.toml"
        if pyproject.is_file():
            text = pyproject.read_text(encoding="utf-8")
            match = _re.search(
                r'(?ms)^\[project\].*?^version\s*=\s*"([^"]+)"',
                text,
            )
            if match:
                return match.group(1)
        return "0.0.0+unknown"


__version__ = _load_version()

__all__ = [
    "CAP_HANDLER_INVOKE",
    "CAP_RUNTIME_PING",
    "BackgroundHost",
    "BackgroundRootSessionClient",
    "CancelToken",
    "CommandAvailability",
    "CompactEvent",
    "CustomEventDeclaration",
    "CustomEventDelivery",
    "CustomEventSubscription",
    "DependencyKind",
    "ErrorPayload",
    "ExtensionCapability",
    "ExtensionHttpAccess",
    "ExtensionHttpMethod",
    "ExtensionHttpRoute",
    "FEATURE_CUSTOM_EVENT_V1",
    "FEATURE_EXTENSION_SERVICES_V1",
    "FEATURE_MODEL_STREAM_V1",
    "FEATURE_NESTED_INVOKE_V1",
    "FEATURE_PROVIDER_REWRITE_V1",
    "FileOperation",
    "FrameError",
    "FrameTransport",
    "HandlerEffect",
    "HandlerResult",
    "HostClient",
    "HostOperation",
    "HostResource",
    "HookMode",
    "LifecycleEvent",
    "MAX_FRAME_BYTES",
    "MAX_FRAME_HEADER_BYTES",
    "ProtocolError",
    "ResourceAccess",
    "S5R_VERSION",
    "S5rError",
    "ServiceKey",
    "SlashCommand",
    "StdioTransport",
    "StorageClient",
    "ToolDefinition",
    "ToolMode",
    "ToolPlan",
    "TransportFeature",
    "WireErrorCode",
    "Worker",
    "WorkerCallContext",
    "WorkerCommandContext",
    "WorkerCommandInvocation",
    "WorkerCustomEventContext",
    "WorkerHost",
    "WorkerInvocationContext",
    "WorkerServiceContext",
    "WorkerToolPlanContext",
    "encode_frame",
    "parse_docstring",
    "parse_frame_header",
    "parse_hook_input",
    "parse_tool_arguments",
    "schema_from_callable",
    "tool_text",
]

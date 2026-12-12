# AstrCode Extension Hook Matrix

This file is the contract for AstrCode extension hook semantics. Keep it in sync with
`astrcode-extension-sdk::extension`, `astrcode-extensions::runner`, and the session call sites.

## Context Construction Boundary

The host constructs every bundled handler context after selecting an immutable extension
generation. Context fields are private: extension authors read runtime attribution through
accessors and use `astrcode_extension_sdk::testing` builders in tests.

| Shared fact | Accessor location |
| --- | --- |
| Manifest identity | `ctx.call().extension_id()` / `ctx.extension_id()` |
| Extension-namespaced storage | `ctx.call().paths()` / `ctx.paths()` |
| Scoped typed host clients | `ctx.call().host()` / `ctx.host()` |
| Declared custom events | `ctx.call().events()` / `ctx.events()` |
| Call/lifecycle cancellation | `ctx.call().cancellation()` / `ctx.cancellation()` |
| Session and turn attribution | Inherent methods on session-scoped contexts (`HookContext::session_id()`, `turn_id()`, `ToolContext`, `CommandContext`, `SessionCallContext`) |
| Normalized workspace | Inherent methods on workspace-scoped contexts (`HookContext::working_dir()`, `ToolContext`, `CommandContext`, `WorkspaceCallContext`) |
| Generation-owned background tasks | `ExtensionStartContext::tasks()` only (intentionally excluded from hook/tool call contexts) |

Specialized contexts add only the input for their family: tool call facts, provider messages,
compact statistics, lifecycle summaries, or discovery generation. Production extensions must not
construct these contexts or depend on runtime-only `Runtime*Context` types.

## Capability Boundary

Capabilities authorize sensitive host APIs and registrations; they are not ordinary hook context.

Default session context/API, no manifest capability required:

| Context or API | Semantics |
| --- | --- |
| `ctx.paths().session_data_dir()` in bundled hook/tool/command contexts | Returns a directory already namespaced by current session and extension id; reports context unavailable outside a session. |
| `astrcode.session.state.{read,write}` (`host.session_state()?`) | Reads/writes state namespaced by current session and extension id. |
| `astrcode.storage.{get,set,delete,list}` (`host.storage()?`) | Persistent extension-scoped KV storage under the extension's global data directory. |
| `astrcode.llm.list_models` (`host.models()?.list_models()`) | Lists host-configured models without requiring `model` capability. |
| `astrcode.service.invoke` (`host.services()?.invoke(...)`) | Authorized via manifest `service_dependencies` / `allow_service`, not `ExtensionCapability`. |

Sensitive capabilities (`ExtensionCapability`, 19 variants) include `input_delivery`, `session_control`,
`session_history`, `session_inspect`, `model`, `emit_custom_events`,
`workspace_read`, `workspace_write`, `workspace_sensitive_paths` (bundled-only), `tool_result_read`,
`process_spawn`, `network_client`, `public_http`, `authenticated_http`, `public_http_dispatch`,
`provider_request`, `tool_intercept`, `turn_continuation_control`, and `live_conversation`.

The runner rejects privileged registrations that omit their capability:

| Registration | Required capability |
| --- | --- |
| Custom event declaration (live-only UI push) | `emit_custom_events` |
| Compact hook | `session_history` |
| Before/after/error provider hook, provider contribution, or user-message envelope | `provider_request` |
| Tool input transform, pre-tool admission, or blocking post-tool hook | `tool_intercept` |
| Continue after stop | `turn_continuation_control` |

## Hook Families

| Hook | Registration API | Author context | Runtime entry | Result semantics |
| --- | --- | --- | --- | --- |
| Lifecycle | `on_lifecycle(event, mode, priority, handler)` | `LifecycleContext` | `emit_lifecycle` | Only `TurnStart` and `UserPromptSubmit` may be Blocking. Other lifecycle events (including `SessionDeleted`, fired best-effort after permanent deletion for plugin-owned cleanup) are observe-only and reject Blocking registration. `AfterProviderResponse` is rejected here (use `on_after_provider_response`). `LifecyclePayload` carries `last_exchange` (including `user_message_id` and `assistant_message_id` on `TurnEnd`), `step_index`, `attempt`, `step_end_reason`, `turn_end_reason`, and `turn_step_count` on step/turn boundaries, plus enriched metadata on subagent events. |
| Prompt build | `on_prompt_build(priority, handler)` | `PromptBuildContext` | `collect_prompt_contributions` | Contributions merge in stable priority order. Initial construction may precede durable `SessionStarted`. |
| Tool input transform | `on_tool_input_transform*` | `PreToolUseContext` | `transform_tool_input` | Blocking-only transforms fold in stable priority order. Each handler sees the preceding transform's output. |
| Pre tool use | `on_pre_tool_use*` | `PreToolUseContext` | `emit_pre_tool_use` | Blocking-only admission. Every handler sees the same normalized final input; Ask requirements accumulate and any Block wins. |
| Post tool use | `on_post_tool_use*` | `PostToolUseContext` | `emit_post_tool_use` | Runs after a completed tool result, including semantic errors. Blocking handlers may replace visible content or block; observer results are ignored. |
| Before provider request | `on_before_provider_request(mode, priority, handler)` | `ProviderContext` | `prepare_provider_request` | Context exposes `tools`, `candidate_models`, and `max_output_tokens`. Blocking handlers fold `ProviderRequestEffect` into `ProviderRequestChain`: replace/append messages, override model, monotonically narrow visible tools (`ReplaceTools`), clamp/override `max_output_tokens`, combine via `Composite`, or block only the current provider call. |
| Provider contribution | `on_provider_contribution(priority, handler)` | `ProviderContext` (`prepare`) + `ProviderSettlementContext` (`acknowledge`) | `prepare_provider_request` + `acknowledge_provider_request` | Blocking two-phase transient message contribution: `prepare` returns `PreparedProviderContribution` (`PreparedProviderEffect` + opaque token) folded alongside `before_provider_request`, and `acknowledge` settles once the assistant response commits (carrying `assistant_message_id` when committed) or fails/cancels so extensions only advance cursor/state on real delivery. |
| After provider response | `on_after_provider_response(priority, handler)` | `ProviderContext` | `notify_after_provider_response` | Registrar fixes the mode to Advisory (the sole registration entry for `AfterProviderResponse`). `AfterProviderResponseHandler` returns `Result<(), ExtensionError>` and observes the completed response with single-step `response_usage` and `response_finish_reason`; it cannot block or rewrite turn output. |
| Provider request error | `on_provider_request_error(priority, options, handler)` | `ProviderRequestErrorContext` | `emit_provider_request_error` | Fixed Blocking decision hook for pre-output provider failures after HTTP retries exhaust and before durable error persistence (`ContextWindowExceeded`, `Interrupted`, and mid-stream failures after output/tool previews are excluded). Handlers return `Fail`, `Retry`, or `RetryWithEffect` within per-extension `options.max_retries`. |
| Pre compact | `on_pre_compact(priority, handler)` | `PreCompactContext` | `collect_pre_compact` | Blocking hook before compaction snapshot; returns `PreCompactResult` (`Allow`, `Contributions` for instructions/retained context, or `Block` — in-process only; S5R returns `Unsupported`). |
| Post compact | `on_post_compact(priority, handler)` | `PostCompactContext` | `notify_post_compact` | Notification hook after durable `TranscriptRewritten` commit; returns `Result<(), ExtensionError>` (does not collect contributions). |
| Continue after stop | `on_continue_after_stop(priority, options, handler)` | `ContinueAfterStopContext` | `emit_continue_after_stop` | Blocking-only decision hook. First `ContinueOneStep` wins; `options.max_per_turn` may limit a handler and defaults to unlimited. |
| User-message envelope | `on_user_message_envelope(priority, handler)` | `UserMessageEnvelopeContext` | `emit_user_message_envelope` | Blocking-only typed hook before durable transcript write. Handlers may replace, append, or block text (exposed to both in-process and S5R workers). |
| Tool discovery | `tool_discovery(handler)` | `ToolDiscoveryContext` | `tool_catalog_snapshot_typed` | Contributes complete `DiscoveredTool` aggregates for one workspace/generation pass. |
| Command discovery | `command_discovery(handler)` | `CommandDiscoveryContext` | `resolve_commands_for_typed` | Contributes complete command/handler aggregates for one workspace/generation pass. |

Lifecycle registration has one name: `on_lifecycle`. Custom-event declaration and emission are a
separate live-only family (`declare_custom_event` and `ctx.events()`), strictly for pushing
transient UI/SSE signals without writing to the durable session EventLog.

`Advisory` remains inside the current lifecycle boundary: the host awaits it in priority order but
records rather than propagates its failure. `NonBlocking` runs in a host-managed extension task.
Inter-extension data exchange and per-message extension metadata do not use custom-event
subscriptions; extensions own their domain stores keyed by `(session_id, message_id)`, expose
versioned Plugin Services (`Registrar::service` / `host.services()`), and clean up session-scoped
records on `LifecycleEvent::SessionDeleted`.

Session lifecycle events emitted outside an active turn, including `SessionShutdown` compensation,
first wait for one stable extension generation. The wait uses the same bounded 30-second stability
budget as turn setup and can return `RuntimeUnstable`; callers performing compensation record that
failure and continue the remaining cleanup.

## Decision Hooks

Decision hooks do not accept `HookMode`; their registration API encodes that the host must await
them before it can progress. AstrCode has three typed decision hooks:
`continue_after_stop`, `user_message_envelope`, and `provider_request_error`.

`ContinueAfterStopOptions::limited(n)` asks the host to skip that handler after `n` automatic
continuations in the same turn. `ContinueAfterStopOptions::unlimited()` and the default apply no
host limit. `ProviderRequestErrorOptions::max_retries` caps per-extension retries triggered by
`ProviderRequestErrorHandler` on pre-output provider failures; prepared `ProviderContribution`
acknowledgements remain pending until durable assistant commit rather than being fail-settled on
retry.

## Provider Scope

Before-request rewrites fold in descending priority through `ProviderRequestChain` and apply only
to the current provider step (and any explicit `RetryWithEffect` retry of that failed step), never
rewriting durable transcript state. Visible tools can only narrow monotonically across handlers,
unknown models fall back cleanly or preserve existing routing rules, and `max_output_tokens`
stays within configured caps. Use `user_message_envelope` for intentional durable per-input text
injection or input blocking.

After-response handlers are observers even though they share `ProviderPayload` and
`ProviderContext` with before-request handlers. `on_after_provider_response` is the only valid
registration entry for `AfterProviderResponse`, always registers Advisory mode, and carries
single-step `response_usage` and `response_finish_reason`.

## S5R Boundary

Both bundled extensions and Rust S5R workers implement `astrcode_extension_sdk::extension::Extension`
and register all hooks through `Registrar`, receiving the same host-attributed SDK contexts (`astrcode-extension-worker::run_stdio` compiles `Registrar` into the S5R `InitializeManifest` and decodes inbound wire inputs back into SDK contexts). Python S5R workers use `s5r.Worker` (`Worker.hook(on, mode, handler)` for multi-mode hooks and `on_*` methods for fixed-mode hooks).

Fixed-mode hook families emit exactly one valid wire mode in S5R manifests:

| S5R hook | Registration API (`Registrar` / Python `Worker`) | Required wire mode |
| --- | --- | --- |
| Tool input transform | `on_tool_input_transform*` | Blocking |
| Pre tool use | `on_pre_tool_use*` | Blocking |
| Prompt build | `on_prompt_build` | Blocking |
| Provider contribution | `on_provider_contribution` | Blocking |
| Pre compact | `on_pre_compact` | Blocking |
| Post compact | `on_post_compact` | Blocking |
| After provider response | `on_after_provider_response` | Advisory |
| Provider request error | `on_provider_request_error` | Blocking (requires `provider_rewrite_v1`) |
| Continue after stop | `on_continue_after_stop` | Blocking |
| User-message envelope | `on_user_message_envelope` | Blocking |

The manifest normalization boundary rejects every other event/mode combination, including Blocking
on observe-only lifecycle events and `AfterProviderResponse` on `on_lifecycle`. S5R wire inputs
preserve parity with in-process payloads: `ToolUseHookInput` forwards `approval_mode` and
`planned_resources`, `LifecycleHookInput` forwards `last_exchange`, `metadata`, `step_index`,
`attempt`, `step_end_reason`, `turn_end_reason`, and `turn_step_count`, `UserMessageEnvelope`
receives `UserMessageEnvelopeHookInput` (with `MessageAttachmentDto`) and returns `replace_text` /
`append_text` / `block`, and negotiating `provider_rewrite_v1` unlocks `tools` /
`candidate_models` / `max_output_tokens`, `ProviderRequestEffect` overrides, `AfterProviderResponse`
`response_usage` / `response_finish_reason`, and `provider_request_error` retries.

Every S5R manifest hook may declare an optional `priority` (non-negative integer, default `0`;
negative values are rejected at the manifest normalization boundary). The host dispatches hooks in
descending priority and preserves registration order on ties — the same stable priority order the
bundled Rust registration API uses. A hook that omits `priority` behaves exactly as before.

The three tool hooks (`tool_input_transform`, `pre_tool_use`, `post_tool_use`) may additionally
declare `tools`: an exact tool-name list that scopes the hook to those tools (default: all tools,
same as bundled `ToolHookTarget`). The wire type encodes this per hook family — `tools` does not
exist on other events' payloads and is rejected during manifest deserialization. Rust extensions
(both bundled and S5R worker) declare it via `Registrar` (`registrar.on_pre_tool_use_for(ToolHookTarget::names(["shell"]), 5, handler)`);
Python SDK workers pass the `tools=[...]` keyword argument.

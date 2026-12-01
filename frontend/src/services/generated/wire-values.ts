// This file is generated. Do not edit.

export const PHASES = ["idle","thinking","streaming","calling_tool","compacting","error"] as const
export const TOOL_OUTPUT_STREAMS = ["stdout","stderr"] as const
export const APPROVAL_DECISIONS = ["allow_once","deny_once","allow_always","deny_always"] as const
export const APPROVAL_MODES = ["manual","yolo"] as const
export const WEB_SEARCH_PROVIDERS = ["duckduckgo","deepseek","brave","serper"] as const
export const QQ_TRANSPORT_MODES = ["reverseWs","forwardWs"] as const
export const QQ_OFFICIAL_TRANSPORT_MODES = ["webhook","websocket"] as const
export const COMMAND_AVAILABILITIES = ["all_transports","interactive_only"] as const
export const SESSION_COMMAND_KINDS = ["compact_session","select_model"] as const
export const EXTENSION_SOURCES = ["builtin","disk","unknown"] as const
export const EXTENSION_STAGE_STATUSES = ["unknown","running","succeeded","failed","skipped"] as const
export const MESSAGE_ROLES = ["system","user","assistant","tool"] as const
export const EXTENSION_HTTP_METHODS = ["GET","POST","PUT","PATCH","DELETE"] as const
export const PROVIDER_WIRE_FORMATS = ["openai_chat_completions","openai_responses","anthropic_messages"] as const
export const PROVIDER_AUTH_SCHEMES = ["none","bearer","x_api_key"] as const
export const THINKING_LEVELS = ["low","medium","high"] as const
export const AGENT_SESSION_STATUSES = ["running","completed","failed"] as const
export const EXTENSION_CAPABILITIES = ["session_control","session_command","session_inspect","public_http","authenticated_http","public_http_dispatch","main_model","small_model","session_history","emit_custom_events","consume_custom_events","workspace_read","workspace_write","workspace_sensitive_paths","tool_result_read","process_spawn","network_client","provider_request","input_delivery","tool_intercept","turn_continuation_control","live_conversation"] as const
export const TOOL_ORIGINS = ["bundled","extension"] as const
export const EXECUTION_MODES = ["sequential","parallel"] as const
export const BLOCK_STATUSES = ["streaming","complete","error","cancelled"] as const
export const TOOL_CALL_STATUSES = ["preparing","pending","running","complete","failed","cancelled","interrupted"] as const

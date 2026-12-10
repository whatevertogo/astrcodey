import { getHostBridge } from '../lib/hostBridge'
import { isTauriEnvironment } from '../lib/tauri'
import type { RenderSpec } from '../types/render-spec'
import {
  decodeConversationItemsPage,
  decodeConversationState,
  decodePendingAskUserQuestionsResponse,
} from './protocol'
import type {
  ConfigReloadResponseDto,
  DeleteProjectResponseDto,
  ExtensionListResponseDto,
  FetchProfileModelsResponseDto,
  ForkSessionRequest,
  ModelListResponseDto,
  ModelTestRequest,
  SetExtensionEnabledResponseDto,
  ToolApprovalRequest,
  UpdateActiveSelectionRequest,
  UpdateActiveSelectionResponseDto,
  UpdateModelOptionsRequest,
  UpdateModelOptionsResponseDto,
  UpsertProfileRequest,
  UpsertProfileResponseDto,
  WorkspaceChangesResponseDto,
  WorkspaceFileDiffResponseDto,
  WorkspaceFileResponseDto,
  WorkspaceSearchResponseDto,
  WorkspaceTreeResponseDto,
  WriteWorkspaceFileRequest,
  WriteWorkspaceFileResponseDto,
} from './generated'
import type {
  ApprovalMode,
  CommandCompletionResponse,
  CommandInvokeResponse,
  ConfigView,
  ConfigureSessionModelRequest,
  ConversationItemsPage,
  ConversationState,
  CreateDirectoryResponse,
  CreateSessionResponse,
  CurrentModelInfo,
  ListDirectoriesResponse,
  ModelTestResult,
  PromptAttachmentWire,
  PromptSubmitResponse,
  ProviderCatalogView,
  RemoveProfileResponse,
  SessionListQuery,
  SessionListResponse,
  SessionModelInfo,
  SlashCommandListResponse,
} from './types'

let baseUrl = ''

let _tauriFetch: typeof window.fetch | null = null

async function resolveFetch(): Promise<typeof window.fetch> {
  if (isTauriEnvironment() && !_tauriFetch) {
    const { fetch } = await import('@tauri-apps/plugin-http')
    _tauriFetch = fetch as unknown as typeof window.fetch
  }
  return _tauriFetch ?? window.fetch
}

export function setServerPort(port: number): void {
  baseUrl = `http://127.0.0.1:${port}`
}

export function getBaseUrl(): string {
  return baseUrl
}

export function initBaseUrl(): void {
  const origin = getHostBridge().getServerOrigin()
  if (origin) {
    baseUrl = origin
  }
}

async function formatRequestError(
  response: Response,
  body: string
): Promise<string> {
  try {
    const parsed = JSON.parse(body) as { code?: string; message?: string }
    if (parsed.code === 'no_active_turn') {
      return '当前 turn 已结束，无法 inject（消息会保留在 queue 中）'
    }
    if (parsed.code === 'unsupported_session_log_format') {
      return '此会话的日志格式与当前版本不兼容，请使用兼容版本打开。'
    }
    if (parsed.code === 'session_log_corrupt') {
      return '此会话的日志已损坏，无法打开。'
    }
    if (parsed.message) {
      return parsed.message
    }
  } catch {
    // ignore JSON parse errors
  }
  if (response.status === 404 && !body.trim()) {
    return '接口不存在，请重新编译并重启 astrcode 服务'
  }
  return `${response.status} ${response.statusText}: ${body}`
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const fetchFn = await resolveFetch()
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
  }
  const response = await fetchFn(`${baseUrl}${path}`, {
    ...init,
    headers: {
      ...headers,
      ...init?.headers,
    },
  })
  if (!response.ok) {
    const body = await response.text().catch(() => '')
    throw new Error(await formatRequestError(response, body))
  }
  if (response.status === 204) {
    return undefined as T
  }
  const text = await response.text()
  if (!text.trim()) {
    return undefined as T
  }
  return JSON.parse(text) as T
}

export async function createSession(
  workingDir: string
): Promise<CreateSessionResponse> {
  return request<CreateSessionResponse>('/api/sessions', {
    method: 'POST',
    body: JSON.stringify({ workingDir }),
  })
}

export async function listSessions(
  params?: SessionListQuery
): Promise<SessionListResponse> {
  const query = new URLSearchParams()
  if (params?.q) query.set('q', params.q)
  if (params?.workingDir) query.set('workingDir', params.workingDir)
  if (params?.parentSessionId)
    query.set('parentSessionId', params.parentSessionId)
  if (params?.modelId) query.set('modelId', params.modelId)
  if (params?.phase) query.set('phase', params.phase)
  if (params?.includeSubagents != null) {
    query.set('includeSubagents', String(params.includeSubagents))
  }
  if (params?.limit != null) query.set('limit', String(params.limit))
  if (params?.offset != null) query.set('offset', String(params.offset))
  const suffix = query.size > 0 ? `?${query.toString()}` : ''
  return request<SessionListResponse>(`/api/sessions${suffix}`)
}

export async function getConversationState(
  sessionId: string
): Promise<ConversationState> {
  return decodeConversationState(
    await request<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/conversation/state`
    )
  )
}

export async function getConversationItems(
  sessionId: string,
  before?: string,
  limit?: number
): Promise<ConversationItemsPage> {
  const params = new URLSearchParams()
  if (before) params.set('before', before)
  if (limit != null) params.set('limit', String(limit))
  const query = params.size > 0 ? `?${params.toString()}` : ''
  return decodeConversationItemsPage(
    await request<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/conversation/items${query}`
    )
  )
}

export async function listPendingAskUserQuestions(signal?: AbortSignal) {
  return decodePendingAskUserQuestionsResponse(
    await requestExtensionHttp<unknown>(
      'astrcode-ask-user',
      'GET',
      '/questions',
      undefined,
      { signal }
    )
  )
}

export async function respondAskUserQuestion(
  sessionId: string,
  callId: string,
  answers: Record<string, string>
): Promise<void> {
  await requestExtensionHttp<unknown>(
    'astrcode-ask-user',
    'POST',
    `/sessions/${encodeURIComponent(sessionId)}/questions/${encodeURIComponent(callId)}/respond`,
    { answers }
  )
}

export async function rejectAskUserQuestion(
  sessionId: string,
  callId: string
): Promise<void> {
  await requestExtensionHttp<unknown>(
    'astrcode-ask-user',
    'POST',
    `/sessions/${encodeURIComponent(sessionId)}/questions/${encodeURIComponent(callId)}/reject`,
    {}
  )
}

/**
 * 打开 conversation SSE。
 *
 * Tauri plugin-http 会缓冲响应体直到连接结束，因此流式连接必须使用 WebView fetch。
 * URL、鉴权和平台差异仍由 service 边界统一管理，store 不接触这些细节。
 */
export function openConversationStream(
  sessionId: string,
  cursor: string | null,
  signal: AbortSignal
): Promise<Response> {
  const params = cursor ? `?cursor=${encodeURIComponent(cursor)}` : ''
  const url = `${baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/stream${params}`
  return window.fetch(url, {
    headers: {
      Accept: 'text/event-stream',
      'Cache-Control': 'no-cache',
    },
    signal,
  })
}

/** Mid-turn steer: requires an active turn (unlike `submitPrompt`, which queues while busy). */
export async function injectMessage(
  sessionId: string,
  text: string,
  attachments: PromptAttachmentWire[] = []
): Promise<PromptSubmitResponse> {
  return request<PromptSubmitResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/inject`,
    {
      method: 'POST',
      body: JSON.stringify({ text, attachments }),
    }
  )
}

export async function submitPrompt(
  sessionId: string,
  text: string,
  attachments: PromptAttachmentWire[] = []
): Promise<PromptSubmitResponse> {
  return request<PromptSubmitResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/prompt`,
    {
      method: 'POST',
      body: JSON.stringify({ text, attachments }),
    }
  )
}

export async function listCommands(
  sessionId: string
): Promise<SlashCommandListResponse> {
  return request<SlashCommandListResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/commands`
  )
}

/** 执行扩展斜杠命令（与 CLI `ExecuteExtensionCommand` 对齐，不受 turn 忙碌影响）。 */
export async function executeExtensionCommand(
  sessionId: string,
  command: string,
  argumentsText = ''
): Promise<CommandInvokeResponse> {
  return request<CommandInvokeResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/commands/${encodeURIComponent(command)}`,
    {
      method: 'POST',
      body: JSON.stringify({ arguments: argumentsText }),
    }
  )
}

export async function completeExtensionCommand(
  sessionId: string,
  command: string,
  argument = '',
  cursor?: number
): Promise<CommandCompletionResponse> {
  return request<CommandCompletionResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/commands/${encodeURIComponent(command)}/complete`,
    {
      method: 'POST',
      body: JSON.stringify({ argument, cursor }),
    }
  )
}

export async function abortSession(sessionId: string): Promise<void> {
  await request(`/api/sessions/${encodeURIComponent(sessionId)}/abort`, {
    method: 'POST',
  })
}

export async function deleteSession(sessionId: string): Promise<void> {
  await request(`/api/sessions/${encodeURIComponent(sessionId)}`, {
    method: 'DELETE',
  })
}

/** 从指定持久化点 fork；不传 storageSeq 时从源会话末尾分叉。 */
export async function forkSession(
  sessionId: string,
  storageSeq?: number
): Promise<CreateSessionResponse> {
  const body: ForkSessionRequest = storageSeq == null ? {} : { storageSeq }
  return request<CreateSessionResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/fork`,
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}

export async function deleteProject(
  workingDir: string
): Promise<DeleteProjectResponseDto> {
  return request<DeleteProjectResponseDto>(
    `/api/projects?workingDir=${encodeURIComponent(workingDir)}`,
    { method: 'DELETE' }
  )
}

export async function listDirectories(
  path?: string,
  showHidden = false
): Promise<ListDirectoriesResponse> {
  const params = new URLSearchParams()
  if (path && path.trim()) {
    params.set('path', path.trim())
  }
  if (showHidden) {
    params.set('showHidden', 'true')
  }
  const query = params.size > 0 ? `?${params.toString()}` : ''
  return request<ListDirectoriesResponse>(`/api/fs/directories${query}`)
}

export async function createDirectory(
  parentPath: string,
  name: string
): Promise<CreateDirectoryResponse> {
  return request<CreateDirectoryResponse>('/api/fs/directories', {
    method: 'POST',
    body: JSON.stringify({ parentPath, name }),
  })
}

// ── Config / Models ──

export async function getConfig(): Promise<ConfigView> {
  return request<ConfigView>('/api/config')
}

export async function getProviderCatalog(): Promise<ProviderCatalogView> {
  return request<ProviderCatalogView>('/api/config/provider-catalog')
}

export async function removeProfile(
  profileName: string
): Promise<RemoveProfileResponse> {
  return request<RemoveProfileResponse>('/api/config/profiles/remove', {
    method: 'POST',
    body: JSON.stringify({ profileName }),
  })
}

export async function upsertProfile(
  requestBody: UpsertProfileRequest
): Promise<UpsertProfileResponseDto> {
  return request<UpsertProfileResponseDto>('/api/config/profiles/upsert', {
    method: 'POST',
    body: JSON.stringify(requestBody),
  })
}

export async function fetchProfileModels(
  profileName: string
): Promise<FetchProfileModelsResponseDto> {
  return request<FetchProfileModelsResponseDto>(
    '/api/config/profiles/fetch-models',
    {
      method: 'POST',
      body: JSON.stringify({ profileName }),
    }
  )
}

export async function reloadConfig(): Promise<ConfigReloadResponseDto> {
  return request('/api/config/reload', { method: 'POST' })
}

export async function updateActiveSelection(
  activeProfile: string,
  activeModel: string,
  approvalMode: ApprovalMode = 'manual'
): Promise<UpdateActiveSelectionResponseDto> {
  const body: UpdateActiveSelectionRequest = {
    activeProfile,
    activeModel,
    approvalMode,
  }
  return request('/api/config/active-selection', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export async function updateModelOptions(
  requestBody: UpdateModelOptionsRequest
): Promise<UpdateModelOptionsResponseDto> {
  return request('/api/config/model-options', {
    method: 'POST',
    body: JSON.stringify(requestBody),
  })
}

export async function getCurrentModel(): Promise<CurrentModelInfo> {
  return request<CurrentModelInfo>('/api/models/current')
}

export async function getSessionModel(
  sessionId: string
): Promise<SessionModelInfo> {
  return request<SessionModelInfo>(
    `/api/sessions/${encodeURIComponent(sessionId)}/model`
  )
}

export async function configureSessionModel(
  sessionId: string,
  requestBody: ConfigureSessionModelRequest
): Promise<SessionModelInfo> {
  return request<SessionModelInfo>(
    `/api/sessions/${encodeURIComponent(sessionId)}/model`,
    {
      method: 'PUT',
      body: JSON.stringify(requestBody),
    }
  )
}

export async function listModels(): Promise<ModelListResponseDto['models']> {
  const response = await request<ModelListResponseDto>('/api/models')
  return response.models
}

export async function testModel(
  target?: ModelTestRequest
): Promise<ModelTestResult> {
  return request<ModelTestResult>(
    '/api/models/test',
    target
      ? {
          method: 'POST',
          body: JSON.stringify(target),
        }
      : { method: 'POST' }
  )
}

export async function listExtensions(): Promise<
  ExtensionListResponseDto['extensions']
> {
  const response = await request<ExtensionListResponseDto>('/api/extensions')
  return response.extensions
}

export async function setExtensionEnabled(
  extensionId: string,
  enabled: boolean
): Promise<SetExtensionEnabledResponseDto> {
  return request('/api/extensions/set-enabled', {
    method: 'POST',
    body: JSON.stringify({ extensionId, enabled }),
  })
}

export function resolveApiUrl(path: string): string {
  if (!path) return baseUrl || '/'
  if (path.startsWith('http://') || path.startsWith('https://')) {
    return path
  }
  const normalized = path.startsWith('/') ? path : `/${path}`
  return `${baseUrl}${normalized}`
}

export async function requestExtensionHttp<T = unknown>(
  extensionId: string,
  method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE',
  path: string,
  body?: unknown,
  options?: { signal?: AbortSignal }
): Promise<T> {
  const cleanPath = path.trim()
  if (
    !cleanPath.startsWith('/') ||
    cleanPath.includes('..') ||
    cleanPath.includes('\\')
  ) {
    throw new Error(`Invalid extension HTTP path: ${path}`)
  }
  const init: RequestInit = { method, signal: options?.signal }
  if (body !== undefined && method !== 'GET') {
    init.body = JSON.stringify(body)
  }
  return request<T>(
    `/api/extensions/${encodeURIComponent(extensionId)}${cleanPath}`,
    init
  )
}

export async function getExtensionConfig<T = Record<string, unknown>>(
  extensionId: string
): Promise<T> {
  return request<T>(`/api/extensions/${encodeURIComponent(extensionId)}/config`)
}

export async function updateExtensionConfig<T = unknown>(
  extensionId: string,
  body: object
): Promise<T> {
  return request<T>(
    `/api/extensions/${encodeURIComponent(extensionId)}/config`,
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}

export async function getExtensionWorkbenchRenderSpec(
  extensionId: string,
  path: string,
  sessionId?: string | null
): Promise<RenderSpec> {
  const normalized = path.startsWith('/') ? path : `/${path}`
  const hasQuery = normalized.includes('?')
  const suffix =
    sessionId && !normalized.includes('sessionId=')
      ? `${hasQuery ? '&' : '?'}sessionId=${encodeURIComponent(sessionId)}`
      : ''
  return request<RenderSpec>(
    `/api/extensions/${encodeURIComponent(extensionId)}${normalized}${suffix}`
  )
}

export type ToolGateApprovalDecision = ToolApprovalRequest['decision']

export async function submitToolGateApproval(
  sessionId: string,
  callId: string,
  decision: ToolGateApprovalDecision
): Promise<void> {
  const body: ToolApprovalRequest = { callId, decision }
  await request<void>(
    `/api/sessions/${encodeURIComponent(sessionId)}/approve`,
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}

// ── Session Workspace API ──

export class WorkspaceConflictError extends Error {
  readonly currentEtag?: string

  constructor(message: string, currentEtag?: string) {
    super(message)
    this.name = 'WorkspaceConflictError'
    this.currentEtag = currentEtag
  }
}

export async function getWorkspaceTree(
  sessionId: string,
  params?: { path?: string; depth?: number; includeIgnored?: boolean }
): Promise<WorkspaceTreeResponseDto> {
  const query = new URLSearchParams()
  if (params?.path) query.set('path', params.path)
  if (params?.depth != null) query.set('depth', String(params.depth))
  if (params?.includeIgnored != null) {
    query.set('includeIgnored', String(params.includeIgnored))
  }
  const suffix = query.size > 0 ? `?${query.toString()}` : ''
  return request<WorkspaceTreeResponseDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/workspace/tree${suffix}`
  )
}

export async function readWorkspaceFile(
  sessionId: string,
  path: string
): Promise<WorkspaceFileResponseDto> {
  const query = new URLSearchParams({ path })
  return request<WorkspaceFileResponseDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/workspace/file?${query.toString()}`
  )
}

export async function writeWorkspaceFile(
  sessionId: string,
  payload: WriteWorkspaceFileRequest
): Promise<WriteWorkspaceFileResponseDto> {
  const fetchFn = await resolveFetch()
  const response = await fetchFn(
    `${baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/workspace/file`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }
  )
  if (response.status === 409) {
    const body = await response.text().catch(() => '')
    try {
      const parsed = JSON.parse(body) as {
        code?: string
        message?: string
        currentEtag?: string
      }
      if (parsed.code === 'workspace_etag_conflict') {
        throw new WorkspaceConflictError(
          parsed.message || '文件已被外部修改，请先重载或对比',
          parsed.currentEtag
        )
      }
    } catch (error) {
      if (error instanceof WorkspaceConflictError) throw error
    }
    throw new Error(await formatRequestError(response, body))
  }
  if (!response.ok) {
    const body = await response.text().catch(() => '')
    throw new Error(await formatRequestError(response, body))
  }
  return (await response.json()) as WriteWorkspaceFileResponseDto
}

export async function searchWorkspaceFiles(
  sessionId: string,
  q: string,
  limit = 40
): Promise<WorkspaceSearchResponseDto> {
  const query = new URLSearchParams({ q, limit: String(limit) })
  return request<WorkspaceSearchResponseDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/workspace/search?${query.toString()}`
  )
}

export async function getWorkspaceChanges(
  sessionId: string,
  signal?: AbortSignal
): Promise<WorkspaceChangesResponseDto> {
  return request<WorkspaceChangesResponseDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/workspace/changes`,
    signal ? { signal } : undefined
  )
}

export async function getWorkspaceFileDiff(
  sessionId: string,
  path: string,
  signal?: AbortSignal
): Promise<WorkspaceFileDiffResponseDto> {
  const query = new URLSearchParams({ path })
  return request<WorkspaceFileDiffResponseDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/workspace/diff?${query.toString()}`,
    signal ? { signal } : undefined
  )
}

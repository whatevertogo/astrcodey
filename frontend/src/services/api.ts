import { getHostBridge } from '../lib/hostBridge'
import type { RenderSpec } from '../types/render-spec'
import {
  decodeConversationItemsPage,
  decodeConversationState,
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
  UpdateWorkspaceConfigRequest,
  UpdateWorkspaceConfigResponseDto,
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

export class ApiHttpError extends Error {
  readonly status: number
  readonly code?: string

  constructor(message: string, status: number, code?: string) {
    super(message)
    this.name = 'ApiHttpError'
    this.status = status
    this.code = code
  }
}

export function isSessionNotFoundError(err: unknown): boolean {
  return (
    err instanceof ApiHttpError &&
    err.status === 404 &&
    err.code === 'session_not_found'
  )
}

export class WorkspaceConflictError extends ApiHttpError {
  readonly currentEtag?: string

  constructor(message: string, currentEtag?: string) {
    super(message, 409, 'workspace_etag_conflict')
    this.name = 'WorkspaceConflictError'
    this.currentEtag = currentEtag
  }
}

function parseRequestError(response: Response, body: string): Error {
  try {
    const parsed = JSON.parse(body) as {
      code?: string
      message?: string
      currentEtag?: string
    }
    if (response.status === 409 && parsed.code === 'workspace_etag_conflict') {
      return new WorkspaceConflictError(
        parsed.message || '文件已被外部修改，请先重载或对比',
        parsed.currentEtag
      )
    }
    if (parsed.code === 'no_active_turn') {
      return new ApiHttpError(
        '当前 turn 已结束，无法 inject（消息会保留在 queue 中）',
        response.status,
        parsed.code
      )
    }
    if (parsed.code === 'unsupported_session_log_format') {
      return new ApiHttpError(
        '此会话的日志格式与当前版本不兼容，请使用兼容版本打开。',
        response.status,
        parsed.code
      )
    }
    if (parsed.code === 'session_log_corrupt') {
      return new ApiHttpError(
        '此会话的日志已损坏，无法打开。',
        response.status,
        parsed.code
      )
    }
    if (parsed.message) {
      return new ApiHttpError(parsed.message, response.status, parsed.code)
    }
  } catch {
    // ignore JSON parse errors
  }
  if (response.status === 404 && !body.trim()) {
    return new ApiHttpError(
      '接口不存在，请重新编译并重启 astrcode 服务',
      response.status
    )
  }
  return new ApiHttpError(
    `${response.status} ${response.statusText}: ${body}`,
    response.status
  )
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const method = (init?.method ?? 'GET').toUpperCase()
  const hasBody = init?.body !== undefined && init?.body !== null
  const shouldSetJsonContentType =
    hasBody || (method !== 'GET' && method !== 'DELETE' && method !== 'HEAD')
  const headers: Record<string, string> = {}
  if (shouldSetJsonContentType) {
    headers['Content-Type'] = 'application/json'
  }
  const mergedHeaders = init?.headers
    ? { ...headers, ...(init.headers as Record<string, string>) }
    : Object.keys(headers).length > 0
      ? headers
      : undefined
  const response = await window.fetch(`${baseUrl}${path}`, {
    ...init,
    ...(mergedHeaders ? { headers: mergedHeaders } : {}),
  })
  if (!response.ok) {
    const body = await response.text().catch(() => '')
    throw parseRequestError(response, body)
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

function querySuffix(
  params: Record<string, string | number | boolean | null | undefined>
): string {
  const query = new URLSearchParams()
  for (const [key, value] of Object.entries(params)) {
    if (value != null) {
      query.set(key, String(value))
    }
  }
  return query.size > 0 ? `?${query.toString()}` : ''
}

function sessionPath(sessionId: string, suffix = ''): string {
  return `/api/sessions/${encodeURIComponent(sessionId)}${suffix}`
}

function postJson<T>(path: string, body?: unknown): Promise<T> {
  return request<T>(
    path,
    body === undefined
      ? { method: 'POST' }
      : { method: 'POST', body: JSON.stringify(body) }
  )
}

export async function createSession(
  workingDir?: string | null
): Promise<CreateSessionResponse> {
  const trimmed = workingDir?.trim()
  return postJson<CreateSessionResponse>(
    '/api/sessions',
    trimmed ? { workingDir: trimmed } : {}
  )
}

export async function listSessions(
  params?: SessionListQuery
): Promise<SessionListResponse> {
  const suffix = querySuffix({
    q: params?.q || undefined,
    workingDir: params?.workingDir || undefined,
    parentSessionId: params?.parentSessionId || undefined,
    modelId: params?.modelId || undefined,
    phase: params?.phase || undefined,
    includeSubagents: params?.includeSubagents,
    limit: params?.limit,
    offset: params?.offset,
  })
  return request<SessionListResponse>(`/api/sessions${suffix}`)
}

export async function getConversationState(
  sessionId: string
): Promise<ConversationState> {
  return decodeConversationState(
    await request<unknown>(sessionPath(sessionId, '/conversation/state'))
  )
}

export async function getConversationItems(
  sessionId: string,
  before?: string,
  limit?: number
): Promise<ConversationItemsPage> {
  const suffix = querySuffix({ before: before || undefined, limit })
  return decodeConversationItemsPage(
    await request<unknown>(
      `${sessionPath(sessionId, '/conversation/items')}${suffix}`
    )
  )
}

/**
 * 打开 conversation SSE。
 *
 * URL、鉴权和平台差异由 service 边界统一管理，store 不接触这些细节。
 */
export function openConversationStream(
  sessionId: string,
  cursor: string | null,
  signal: AbortSignal
): Promise<Response> {
  const params = cursor ? `?cursor=${encodeURIComponent(cursor)}` : ''
  const url = `${baseUrl}${sessionPath(sessionId, '/stream')}${params}`
  return window.fetch(url, {
    headers: {
      Accept: 'text/event-stream',
      'Cache-Control': 'no-cache',
    },
    signal,
  })
}

export function openGlobalEventsStream(signal: AbortSignal): Promise<Response> {
  return window.fetch(`${baseUrl}/api/events`, {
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
  return postJson<PromptSubmitResponse>(sessionPath(sessionId, '/inject'), {
    text,
    attachments,
  })
}

export async function submitPrompt(
  sessionId: string,
  text: string,
  attachments: PromptAttachmentWire[] = []
): Promise<PromptSubmitResponse> {
  return postJson<PromptSubmitResponse>(sessionPath(sessionId, '/prompt'), {
    text,
    attachments,
  })
}

export async function listCommands(
  sessionId: string
): Promise<SlashCommandListResponse> {
  return request<SlashCommandListResponse>(sessionPath(sessionId, '/commands'))
}

export async function listCommandsForWorkingDir(
  workingDir?: string | null
): Promise<SlashCommandListResponse> {
  const suffix = querySuffix({
    workingDir: workingDir?.trim() || undefined,
  })
  return request<SlashCommandListResponse>(`/api/commands${suffix}`)
}

/** 执行扩展斜杠命令（与 CLI `ExecuteExtensionCommand` 对齐，不受 turn 忙碌影响）。 */
export async function executeExtensionCommand(
  sessionId: string,
  command: string,
  argumentsText = ''
): Promise<CommandInvokeResponse> {
  return postJson<CommandInvokeResponse>(
    sessionPath(sessionId, `/commands/${encodeURIComponent(command)}`),
    { arguments: argumentsText }
  )
}

export async function completeExtensionCommand(
  sessionId: string,
  command: string,
  argument = '',
  cursor?: number
): Promise<CommandCompletionResponse> {
  return postJson<CommandCompletionResponse>(
    sessionPath(sessionId, `/commands/${encodeURIComponent(command)}/complete`),
    { argument, cursor }
  )
}

export async function abortSession(sessionId: string): Promise<void> {
  await postJson<void>(sessionPath(sessionId, '/abort'))
}

export async function deleteSession(sessionId: string): Promise<void> {
  await request<void>(sessionPath(sessionId), {
    method: 'DELETE',
  })
}

/** 从指定持久化点 fork；不传 storageSeq 时从源会话末尾分叉。 */
export async function forkSession(
  sessionId: string,
  storageSeq?: number
): Promise<CreateSessionResponse> {
  const body: ForkSessionRequest = storageSeq == null ? {} : { storageSeq }
  return postJson<CreateSessionResponse>(sessionPath(sessionId, '/fork'), body)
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
  const suffix = querySuffix({
    path: path?.trim() || undefined,
    showHidden: showHidden ? true : undefined,
  })
  return request<ListDirectoriesResponse>(`/api/fs/directories${suffix}`)
}

export async function createDirectory(
  parentPath: string,
  name: string
): Promise<CreateDirectoryResponse> {
  return postJson<CreateDirectoryResponse>('/api/fs/directories', {
    parentPath,
    name,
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
  return postJson<RemoveProfileResponse>('/api/config/profiles/remove', {
    profileName,
  })
}

export async function upsertProfile(
  requestBody: UpsertProfileRequest
): Promise<UpsertProfileResponseDto> {
  return postJson<UpsertProfileResponseDto>(
    '/api/config/profiles/upsert',
    requestBody
  )
}

export async function fetchProfileModels(
  profileName: string
): Promise<FetchProfileModelsResponseDto> {
  return postJson<FetchProfileModelsResponseDto>(
    '/api/config/profiles/fetch-models',
    { profileName }
  )
}

export async function reloadConfig(): Promise<ConfigReloadResponseDto> {
  return postJson('/api/config/reload')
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
  return postJson('/api/config/active-selection', body)
}

export async function updateWorkspaceConfig(
  requestBody: UpdateWorkspaceConfigRequest
): Promise<UpdateWorkspaceConfigResponseDto> {
  return postJson('/api/config/workspace', requestBody)
}

export async function updateModelOptions(
  requestBody: UpdateModelOptionsRequest
): Promise<UpdateModelOptionsResponseDto> {
  return postJson('/api/config/model-options', requestBody)
}

export async function getCurrentModel(): Promise<CurrentModelInfo> {
  return request<CurrentModelInfo>('/api/models/current')
}

export async function getSessionModel(
  sessionId: string
): Promise<SessionModelInfo> {
  return request<SessionModelInfo>(sessionPath(sessionId, '/model'))
}

export async function configureSessionModel(
  sessionId: string,
  requestBody: ConfigureSessionModelRequest
): Promise<SessionModelInfo> {
  return request<SessionModelInfo>(sessionPath(sessionId, '/model'), {
    method: 'PUT',
    body: JSON.stringify(requestBody),
  })
}

export async function listModels(): Promise<ModelListResponseDto['models']> {
  const response = await request<ModelListResponseDto>('/api/models')
  return response.models
}

export async function testModel(
  target?: ModelTestRequest
): Promise<ModelTestResult> {
  return postJson<ModelTestResult>('/api/models/test', target)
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
  return postJson('/api/extensions/set-enabled', { extensionId, enabled })
}

export function resolveApiUrl(path: string): string {
  if (!path) return baseUrl || '/'
  if (path.startsWith('http://') || path.startsWith('https://')) {
    return path
  }
  const normalized = path.startsWith('/') ? path : `/${path}`
  return `${baseUrl}${normalized}`
}

const SAFE_PATH_ORIGIN = 'http://astrcode.local'

function hasPathTraversal(rawPathSegment: string): boolean {
  let current = rawPathSegment
  for (let i = 0; i < 2; i += 1) {
    if (
      current.includes('..') ||
      current.includes('\\') ||
      current.includes('\0') ||
      /%(?:2e|2f|5c|00)/i.test(current)
    ) {
      return true
    }
    try {
      const decoded = decodeURIComponent(current)
      if (decoded === current) break
      current = decoded
    } catch {
      return true
    }
  }
  return (
    current.includes('..') || current.includes('\\') || current.includes('\0')
  )
}

function isValidExtensionPath(cleanPath: string): boolean {
  if (!cleanPath.startsWith('/') || cleanPath.startsWith('//')) {
    return false
  }
  const pathOnly = cleanPath.split(/[?#]/, 1)[0]
  if (!pathOnly || hasPathTraversal(pathOnly)) {
    return false
  }
  try {
    const parsed = new URL(cleanPath, SAFE_PATH_ORIGIN)
    return (
      parsed.origin === SAFE_PATH_ORIGIN && !hasPathTraversal(parsed.pathname)
    )
  } catch {
    return false
  }
}

export function appendExtensionSessionId(
  rawPath: string,
  sessionId?: string | null
): string {
  const cleanPath = rawPath.trim()
  if (!sessionId || !isValidExtensionPath(cleanPath)) {
    return cleanPath
  }
  const parsed = new URL(cleanPath, SAFE_PATH_ORIGIN)
  if (!parsed.searchParams.has('sessionId')) {
    parsed.searchParams.set('sessionId', sessionId)
  }
  return `${parsed.pathname}${parsed.search}${parsed.hash}`
}

export async function requestExtensionHttp<T = unknown>(
  extensionId: string,
  method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE',
  path: string,
  body?: unknown,
  options?: { signal?: AbortSignal }
): Promise<T> {
  const cleanPath = path.trim()
  if (!isValidExtensionPath(cleanPath)) {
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
  return postJson<T>(
    `/api/extensions/${encodeURIComponent(extensionId)}/config`,
    body
  )
}

export async function getExtensionWorkbenchRenderSpec(
  extensionId: string,
  path: string,
  sessionId?: string | null
): Promise<RenderSpec> {
  const cleanPath = path.trim()
  const normalized = cleanPath.startsWith('/') ? cleanPath : `/${cleanPath}`
  if (!isValidExtensionPath(normalized)) {
    throw new Error(`Invalid extension workbench path: ${path}`)
  }
  const resolvedPath = appendExtensionSessionId(normalized, sessionId)
  return request<RenderSpec>(
    `/api/extensions/${encodeURIComponent(extensionId)}${resolvedPath}`
  )
}

export type ToolGateApprovalDecision = ToolApprovalRequest['decision']

export async function submitToolGateApproval(
  sessionId: string,
  callId: string,
  decision: ToolGateApprovalDecision
): Promise<void> {
  const body: ToolApprovalRequest = { callId, decision }
  await postJson<void>(sessionPath(sessionId, '/approve'), body)
}

// ── Session Workspace API ──

export async function getWorkspaceTree(
  sessionId: string,
  params?: { path?: string; depth?: number; includeIgnored?: boolean }
): Promise<WorkspaceTreeResponseDto> {
  const suffix = querySuffix({
    path: params?.path || undefined,
    depth: params?.depth,
    includeIgnored: params?.includeIgnored,
  })
  return request<WorkspaceTreeResponseDto>(
    `${sessionPath(sessionId, '/workspace/tree')}${suffix}`
  )
}

export async function readWorkspaceFile(
  sessionId: string,
  path: string,
  signal?: AbortSignal
): Promise<WorkspaceFileResponseDto> {
  return request<WorkspaceFileResponseDto>(
    `${sessionPath(sessionId, '/workspace/file')}${querySuffix({ path })}`,
    signal ? { signal } : undefined
  )
}

export async function writeWorkspaceFile(
  sessionId: string,
  payload: WriteWorkspaceFileRequest
): Promise<WriteWorkspaceFileResponseDto> {
  return request<WriteWorkspaceFileResponseDto>(
    sessionPath(sessionId, '/workspace/file'),
    {
      method: 'PUT',
      body: JSON.stringify(payload),
    }
  )
}

export async function searchWorkspaceFiles(
  sessionId: string,
  q: string,
  limit = 40
): Promise<WorkspaceSearchResponseDto> {
  return request<WorkspaceSearchResponseDto>(
    `${sessionPath(sessionId, '/workspace/search')}${querySuffix({ q, limit })}`
  )
}

export async function searchWorkspaceFilesByWorkingDir(
  workingDir: string | null | undefined,
  q: string,
  limit = 40
): Promise<WorkspaceSearchResponseDto> {
  return request<WorkspaceSearchResponseDto>(
    `/api/workspace/search${querySuffix({
      workingDir: workingDir?.trim() || undefined,
      q,
      limit,
    })}`
  )
}

export async function getWorkspaceChanges(
  sessionId: string,
  signal?: AbortSignal
): Promise<WorkspaceChangesResponseDto> {
  return request<WorkspaceChangesResponseDto>(
    sessionPath(sessionId, '/workspace/changes'),
    signal ? { signal } : undefined
  )
}

export async function getWorkspaceFileDiff(
  sessionId: string,
  path: string,
  signal?: AbortSignal
): Promise<WorkspaceFileDiffResponseDto> {
  return request<WorkspaceFileDiffResponseDto>(
    `${sessionPath(sessionId, '/workspace/diff')}${querySuffix({ path })}`,
    signal ? { signal } : undefined
  )
}

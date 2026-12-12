import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { useAppStore } from '../../store/conversation'
import { useWorkspaceStore } from '../../store/workspace'
import { errorMessage } from '../../lib/utils'
import { normalizeWorkspaceRelativePath } from '../../lib/workspacePaths'
import * as api from '../../services/api'
import type { WorkbenchViewInfo } from '../../services/types'
import type { RenderSpec } from '../../types/render-spec'
import { getResolvedTheme, subscribeTheme } from '../../lib/theme'
import { RenderSpecViewer } from '../Chat/RenderSpecViewer'
import { PageHeader } from '../layout/PageHeader'
import { Badge, Button, Icon, IconButton } from '../ui'
import { resolveWorkbenchIcon } from './resolveWorkbenchIcon'

interface ExtensionWorkbenchHostProps {
  extensionId: string
  viewId: string
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
  onOpenSession?: (sessionId: string) => void
  embedded?: boolean
  refreshSignal?: number
}

const BRIDGE_THEME_VARS = [
  '--app-bg',
  '--panel-bg',
  '--sidebar-bg',
  '--editor-bg',
  '--surface',
  '--surface-muted',
  '--surface-soft',
  '--border',
  '--border-strong',
  '--text-primary',
  '--text-secondary',
  '--text-muted',
  '--accent',
  '--accent-strong',
  '--accent-soft',
  '--success-soft',
  '--success',
  '--danger-soft',
  '--danger',
  '--warning-soft',
  '--warning',
  '--link',
  '--overlay-backdrop',
  '--btn-primary-bg',
  '--btn-primary-fg',
  '--shadow-soft',
  '--shadow-surface-lg',
] as const

const ALLOWED_BRIDGE_METHODS = new Set([
  'GET',
  'POST',
  'PUT',
  'PATCH',
  'DELETE',
] as const)

type BridgeHttpMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'

function collectThemeTokens(): Record<string, string> {
  const computed = window.getComputedStyle(document.documentElement)
  const tokens: Record<string, string> = {}
  for (const name of BRIDGE_THEME_VARS) {
    const val = computed.getPropertyValue(name).trim()
    if (val) {
      tokens[name] = val
    }
  }
  return tokens
}

function buildWorkbenchEntryUrl(extensionId: string, entry: string): string {
  const cleanEntry = entry.trim().replace(/^\/+/, '')
  if (!cleanEntry || cleanEntry.includes('?') || cleanEntry.includes('#')) {
    return ''
  }
  let current = cleanEntry
  for (let i = 0; i < 2; i += 1) {
    if (
      current.includes('..') ||
      current.includes('\\') ||
      current.includes('\0') ||
      /%(?:2e|2f|5c|00)/i.test(current)
    ) {
      return ''
    }
    try {
      const decoded = decodeURIComponent(current)
      if (decoded === current) break
      current = decoded
    } catch {
      return ''
    }
  }
  if (
    current.includes('..') ||
    current.includes('\\') ||
    current.includes('\0')
  ) {
    return ''
  }
  return api.resolveApiUrl(
    `/api/extensions/${encodeURIComponent(extensionId)}/ui/${cleanEntry}`
  )
}

function WorkbenchPageHeader({
  title,
  icon,
  iconClassName = 'text-accent',
  extensionId,
  isSidebarOpen,
  onToggleSidebar,
  actions,
}: {
  title: string
  icon?: string | null
  iconClassName?: string
  extensionId?: string
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  actions?: ReactNode
}) {
  return (
    <PageHeader>
      <div className="flex min-w-0 items-center gap-2.5">
        {!isSidebarOpen && (
          <IconButton
            icon="sidebar"
            label="展开侧边栏"
            onClick={onToggleSidebar}
            className="-ml-1"
          />
        )}
        <Icon
          name={resolveWorkbenchIcon(icon)}
          size={18}
          className={iconClassName}
        />
        <span className="truncate text-[14px] font-semibold text-text-primary">
          {title}
        </span>
        {extensionId && <Badge variant="neutral">{extensionId}</Badge>}
      </div>
      {actions && (
        <div className="ml-auto flex items-center gap-2">{actions}</div>
      )}
    </PageHeader>
  )
}

function WorkbenchFallbackShell({
  title,
  icon,
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
  heading,
  description,
}: {
  title: string
  icon?: string | null
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
  heading: string
  description: string
}) {
  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      <WorkbenchPageHeader
        title={title}
        icon={icon}
        iconClassName="text-text-muted"
        isSidebarOpen={isSidebarOpen}
        onToggleSidebar={onToggleSidebar}
      />
      <main className="flex min-h-0 flex-1 items-center justify-center p-6">
        <div className="w-full max-w-[460px] rounded-xl border border-border bg-surface p-6 text-center shadow-soft">
          <h1 className="text-[18px] font-semibold text-text-primary">
            {heading}
          </h1>
          <p className="mt-2 text-[14px] leading-relaxed text-text-secondary">
            {description}
          </p>
          <div className="mt-5 flex justify-center">
            <Button variant="primary" onClick={onOpenPlugins}>
              前往插件管理
            </Button>
          </div>
        </div>
      </main>
    </div>
  )
}

function WebviewWorkbenchView({
  extensionId,
  view,
  entry,
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
  onOpenSession,
  embedded = false,
}: {
  extensionId: string
  view: WorkbenchViewInfo
  entry: string
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
  onOpenSession?: (sessionId: string) => void
  embedded?: boolean
}) {
  const refreshExtensionData = useAppStore((s) => s.refreshExtensionData)
  const serverPort = useAppStore((s) => s.serverPort)
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const [reloadNonce, setReloadNonce] = useState(0)
  const [loading, setLoading] = useState(true)

  const iframeSrc = useMemo(() => {
    void serverPort
    return buildWorkbenchEntryUrl(extensionId, entry)
  }, [extensionId, entry, serverPort])
  const expectedOrigin = useMemo(() => {
    if (!iframeSrc || typeof window === 'undefined') return null
    try {
      return new URL(iframeSrc, window.location.origin).origin
    } catch {
      return null
    }
  }, [iframeSrc])

  const postThemeToFrame = useCallback(() => {
    const win = iframeRef.current?.contentWindow
    if (!win) return
    win.postMessage(
      {
        __astrcodeBridge: 1,
        type: 'theme',
        resolvedTheme: getResolvedTheme(),
        tokens: collectThemeTokens(),
      },
      '*'
    )
  }, [])

  useEffect(() => {
    const unsub = subscribeTheme(() => {
      postThemeToFrame()
    })
    return unsub
  }, [postThemeToFrame])

  useEffect(() => {
    const handleMessage = (event: MessageEvent) => {
      const iframeWindow = iframeRef.current?.contentWindow
      if (!iframeWindow || event.source !== iframeWindow) return
      if (
        event.origin !== 'null' &&
        (!expectedOrigin || event.origin !== expectedOrigin)
      ) {
        return
      }

      const data = event.data as
        | {
            __astrcodeBridge?: number
            type?: string
            id?: string
            action?: string
            payload?: Record<string, unknown>
          }
        | undefined
      if (!data || data.__astrcodeBridge !== 1) return

      if (data.type === 'ready') {
        setLoading(false)
        postThemeToFrame()
        return
      }

      if (data.type === 'request' && typeof data.id === 'string') {
        const requestId = data.id
        const action = data.action ?? ''
        const payload = data.payload ?? {}
        const sourceWindow = iframeWindow
        const targetOrigin = event.origin === 'null' ? '*' : event.origin

        const reply = (ok: boolean, resultOrError: unknown) => {
          if (iframeRef.current?.contentWindow !== sourceWindow) return
          sourceWindow.postMessage(
            ok
              ? {
                  __astrcodeBridge: 1,
                  type: 'response',
                  id: requestId,
                  ok: true,
                  data: resultOrError,
                }
              : {
                  __astrcodeBridge: 1,
                  type: 'response',
                  id: requestId,
                  ok: false,
                  error: errorMessage(resultOrError),
                },
            targetOrigin
          )
        }

        const execute = async (): Promise<unknown> => {
          switch (action) {
            case 'api': {
              const rawMethod =
                typeof payload.method === 'string'
                  ? payload.method.toUpperCase()
                  : 'GET'
              if (!ALLOWED_BRIDGE_METHODS.has(rawMethod as BridgeHttpMethod)) {
                throw new Error(`Unsupported HTTP method: ${rawMethod}`)
              }
              const rawPath =
                typeof payload.path === 'string' ? payload.path : ''
              const activeSessionId = useAppStore.getState().activeSessionId
              const pathWithSession = api.appendExtensionSessionId(
                rawPath,
                activeSessionId
              )
              return api.requestExtensionHttp(
                extensionId,
                rawMethod as BridgeHttpMethod,
                pathWithSession,
                payload.body
              )
            }
            case 'config.get':
              return api.getExtensionConfig(extensionId)
            case 'config.update': {
              const body = payload.body
              if (!body || typeof body !== 'object' || Array.isArray(body)) {
                throw new Error('config.update requires an object payload')
              }
              const res = await api.updateExtensionConfig(
                extensionId,
                body as Record<string, unknown>
              )
              await refreshExtensionData().catch(() => {})
              return res
            }
            case 'config.reload':
              throw new Error(
                'config.reload is not permitted from sandboxed extension workbenches'
              )
            case 'host.getContext': {
              const store = useAppStore.getState()
              const recentWorkingDirs: string[] = []
              const seen = new Set<string>()
              const pushDir = (dir: string | null | undefined) => {
                const trimmed = dir?.trim()
                if (trimmed && !seen.has(trimmed)) {
                  seen.add(trimmed)
                  recentWorkingDirs.push(trimmed)
                }
              }
              pushDir(store.workingDir)
              for (const session of store.sessions) {
                pushDir(session.workingDir)
              }
              return {
                activeSessionId: store.activeSessionId,
                workingDir: store.workingDir,
                recentWorkingDirs,
              }
            }
            case 'host.openSession': {
              const sessionId =
                typeof payload.sessionId === 'string'
                  ? payload.sessionId.trim()
                  : ''
              if (!sessionId) {
                throw new Error('host.openSession requires sessionId')
              }
              onOpenSession?.(sessionId)
              return { opened: true }
            }
            case 'host.openFile': {
              const rawPath =
                typeof payload.path === 'string' ? payload.path.trim() : ''
              const sessionId = useAppStore.getState().activeSessionId
              const workingDir = useAppStore.getState().workingDir
              const rel = normalizeWorkspaceRelativePath(rawPath, workingDir)
              if (!sessionId || !rel) {
                throw new Error(
                  'host.openFile requires an active session and valid workspace path'
                )
              }
              const lineStart =
                typeof payload.lineStart === 'number' && payload.lineStart > 0
                  ? payload.lineStart
                  : undefined
              const lineEnd =
                typeof payload.lineEnd === 'number' && payload.lineEnd > 0
                  ? payload.lineEnd
                  : undefined
              void useWorkspaceStore
                .getState()
                .openFile(sessionId, rel, { lineStart, lineEnd })
              return { opened: true }
            }
            case 'host.openPlugins':
              onOpenPlugins()
              return { opened: true }
            case 'host.copyText': {
              const text = typeof payload.text === 'string' ? payload.text : ''
              if (navigator.clipboard?.writeText) {
                await navigator.clipboard.writeText(text)
                return { copied: true }
              }
              return { copied: false }
            }
            default:
              throw new Error(`Unsupported host bridge action: ${action}`)
          }
        }

        void execute().then(
          (res) => reply(true, res),
          (err) => reply(false, err)
        )
      }
    }

    window.addEventListener('message', handleMessage)
    return () => {
      window.removeEventListener('message', handleMessage)
    }
  }, [
    expectedOrigin,
    extensionId,
    onOpenPlugins,
    onOpenSession,
    postThemeToFrame,
    refreshExtensionData,
  ])

  const handleReload = useCallback(() => {
    setLoading(true)
    setReloadNonce((n) => n + 1)
  }, [])

  if (!iframeSrc) {
    return (
      <WorkbenchFallbackShell
        title={view.title}
        icon={view.icon}
        isSidebarOpen={isSidebarOpen}
        onToggleSidebar={onToggleSidebar}
        onOpenPlugins={onOpenPlugins}
        heading="无效的插件工作台入口"
        description={`插件 ${extensionId} 声明了无效的 Webview 入口路径 "${entry}"。`}
      />
    )
  }

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      {!embedded && (
        <WorkbenchPageHeader
          title={view.title}
          icon={view.icon}
          extensionId={extensionId}
          isSidebarOpen={isSidebarOpen}
          onToggleSidebar={onToggleSidebar}
          actions={
            <>
              <Button
                variant="secondary"
                className="inline-flex h-9 items-center gap-1.5 px-3 text-[13px]"
                onClick={handleReload}
              >
                <Icon
                  name="refresh"
                  size={14}
                  className={loading ? 'animate-spin' : undefined}
                />
                <span>重新加载</span>
              </Button>
              <Button
                variant="ghost"
                className="h-9 px-3 text-[13px]"
                onClick={onOpenPlugins}
              >
                插件管理
              </Button>
            </>
          }
        />
      )}

      <div className="relative min-h-0 flex-1 bg-panel-bg">
        {loading && (
          <div className="pointer-events-none absolute inset-0 z-10 flex items-center justify-center bg-panel-bg/85 text-[14px] text-text-secondary">
            <span className="inline-flex items-center gap-2.5 rounded-xl border border-border bg-surface px-4 py-2.5 shadow-soft">
              <span className="h-4 w-4 animate-spin rounded-full border-2 border-border border-t-accent" />
              <span>正在加载「{view.title}」…</span>
            </span>
          </div>
        )}
        <iframe
          key={`${extensionId}:${view.id}:${reloadNonce}`}
          ref={iframeRef}
          src={iframeSrc}
          title={view.title}
          sandbox="allow-scripts allow-forms"
          className="block h-full w-full border-0 bg-transparent"
          onLoad={() => {
            setLoading(false)
            postThemeToFrame()
          }}
        />
      </div>
    </div>
  )
}

function RenderSpecWorkbenchView({
  extensionId,
  view,
  path,
  sessionId,
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
  embedded = false,
  refreshSignal = 0,
}: {
  extensionId: string
  view: WorkbenchViewInfo
  path: string
  sessionId: string | null
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenPlugins: () => void
  embedded?: boolean
  refreshSignal?: number
}) {
  const [spec, setSpec] = useState<RenderSpec | null>(null)
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const loadSpec = useCallback(async (): Promise<
    { ok: true; spec: RenderSpec } | { ok: false; error: string }
  > => {
    try {
      return {
        ok: true,
        spec: await api.getExtensionWorkbenchRenderSpec(
          extensionId,
          path,
          sessionId
        ),
      }
    } catch (err) {
      return { ok: false, error: errorMessage(err) }
    }
  }, [extensionId, path, sessionId])

  const applySpecResult = useCallback(
    (result: { ok: true; spec: RenderSpec } | { ok: false; error: string }) => {
      if (result.ok) {
        setSpec(result.spec)
        setError(null)
      } else {
        setError(result.error)
      }
    },
    []
  )

  useEffect(() => {
    let active = true
    void loadSpec().then((result) => {
      if (!active) return
      applySpecResult(result)
      setLoading(false)
    })
    return () => {
      active = false
    }
  }, [applySpecResult, loadSpec, refreshSignal])

  const handleRefresh = useCallback(async () => {
    setRefreshing(true)
    const result = await loadSpec()
    applySpecResult(result)
    setRefreshing(false)
  }, [applySpecResult, loadSpec])

  if (embedded) {
    return (
      <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-editor-bg">
        <div className="flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border px-3 text-[12px]">
          <div className="flex min-w-0 items-center gap-2">
            <Icon
              name={resolveWorkbenchIcon(view.icon)}
              size={13}
              className="shrink-0 text-accent"
            />
            <span className="truncate font-medium text-text-primary">
              {view.title}
            </span>
            <span className="rounded bg-surface-muted px-1.5 py-px font-mono text-[10.5px] text-text-muted">
              {extensionId}
            </span>
          </div>
          <IconButton
            icon="refresh"
            label="刷新面板"
            title="刷新面板"
            disabled={refreshing || loading}
            onClick={() => void handleRefresh()}
            className={refreshing ? 'h-6 w-6 animate-spin' : 'h-6 w-6'}
          />
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-3">
          {error && (
            <div className="mb-3 rounded-lg border border-danger/25 bg-danger-soft px-3 py-2 text-[12px] text-danger">
              加载面板失败：{error}
            </div>
          )}
          {loading ? (
            <div className="flex items-center justify-center gap-2 py-12 text-[12.5px] text-text-muted">
              <span className="h-3.5 w-3.5 animate-spin rounded-full border-2 border-border border-t-accent" />
              <span>正在加载 {view.title}…</span>
            </div>
          ) : (
            spec && <RenderSpecViewer spec={spec} />
          )}
        </div>
      </div>
    )
  }

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      <WorkbenchPageHeader
        title={view.title}
        icon={view.icon}
        extensionId={extensionId}
        isSidebarOpen={isSidebarOpen}
        onToggleSidebar={onToggleSidebar}
        actions={
          <>
            <Button
              variant="secondary"
              className="inline-flex h-9 items-center gap-1.5 px-3 text-[13px]"
              disabled={refreshing || loading}
              onClick={() => void handleRefresh()}
            >
              <Icon
                name="refresh"
                size={14}
                className={refreshing ? 'animate-spin' : undefined}
              />
              <span>{refreshing ? '刷新中...' : '刷新'}</span>
            </Button>
            <Button
              variant="ghost"
              className="h-9 px-3 text-[13px]"
              onClick={onOpenPlugins}
            >
              插件管理
            </Button>
          </>
        }
      />

      <main className="min-h-0 flex-1 overflow-y-auto px-[var(--layout-page-padding-x)] py-7">
        <div className="mx-auto w-full max-w-[1040px] space-y-4">
          {error && (
            <div className="rounded-xl border border-danger/25 bg-danger-soft px-4 py-3 text-[13px] text-danger">
              加载插件工作台视图失败：{error}
            </div>
          )}

          {loading ? (
            <div className="flex items-center justify-center gap-2.5 rounded-xl border border-border bg-surface py-14 text-[14px] text-text-secondary shadow-soft">
              <span className="h-4 w-4 animate-spin rounded-full border-2 border-border border-t-accent" />
              <span>正在加载插件工作台视图...</span>
            </div>
          ) : (
            spec && (
              <div className="rounded-xl border border-border bg-surface p-5 shadow-soft">
                <RenderSpecViewer spec={spec} />
              </div>
            )
          )}
        </div>
      </main>
    </div>
  )
}

export default function ExtensionWorkbenchHost({
  extensionId,
  viewId,
  isSidebarOpen,
  onToggleSidebar,
  onOpenPlugins,
  onOpenSession,
  embedded = false,
  refreshSignal = 0,
}: ExtensionWorkbenchHostProps) {
  const extensions = useAppStore((s) => s.extensions)
  const activeSessionId = useAppStore((s) => s.activeSessionId)

  const extension = useMemo(
    () => extensions.find((item) => item.extensionId === extensionId) ?? null,
    [extensionId, extensions]
  )
  const view = useMemo(
    () =>
      extension?.declaration?.workbenchViews?.find(
        (item) => item.id === viewId
      ) ?? null,
    [extension, viewId]
  )

  if (!extension || !extension.enabled || !extension.loaded || !view) {
    return (
      <WorkbenchFallbackShell
        title={view?.title ?? viewId}
        icon={view?.icon}
        isSidebarOpen={isSidebarOpen}
        onToggleSidebar={onToggleSidebar}
        onOpenPlugins={onOpenPlugins}
        heading="工作台视图当前不可用"
        description={`插件 ${extensionId} 尚未启用、未加载，或未声明工作台视图 "${viewId}"。`}
      />
    )
  }

  if (view.surface.kind === 'webview') {
    return (
      <WebviewWorkbenchView
        key={`${extensionId}:${view.id}:${view.surface.entry}`}
        extensionId={extensionId}
        view={view}
        entry={view.surface.entry}
        isSidebarOpen={isSidebarOpen}
        onToggleSidebar={onToggleSidebar}
        onOpenPlugins={onOpenPlugins}
        onOpenSession={onOpenSession}
        embedded={embedded}
      />
    )
  }

  return (
    <RenderSpecWorkbenchView
      key={`${extensionId}:${view.id}:${view.surface.path}`}
      extensionId={extensionId}
      view={view}
      path={view.surface.path}
      sessionId={activeSessionId}
      isSidebarOpen={isSidebarOpen}
      onToggleSidebar={onToggleSidebar}
      onOpenPlugins={onOpenPlugins}
      embedded={embedded}
      refreshSignal={refreshSignal}
    />
  )
}

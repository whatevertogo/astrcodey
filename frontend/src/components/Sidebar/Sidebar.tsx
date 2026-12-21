import { useEffect, useRef, useState, useCallback, useMemo } from 'react'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore, type MainView } from '../../store/navigation'
import {
  cn,
  formatRelativeTime,
  projectNameFromDir,
  toggleSetItem,
} from '../../lib/utils'
import { PHASE_BG_CLASS } from '../../lib/styles'
import { getHostBridge } from '../../lib/hostBridge'
import {
  getResolvedTheme,
  setTheme,
  subscribeTheme,
  type ResolvedTheme,
} from '../../lib/theme'
import NewProjectModal from './NewProjectModal'
import { Icon, IconButton } from '../ui'
import {
  partitionSessionsByWorkspace,
  resolveNewConversationTarget,
} from './projectFolderOrder'
import { effectiveConversationPhase } from '../../store/phaseHelpers'
import { useDismissOnOutsideClick } from '../../hooks/useDismissOnOutsideClick'
import {
  collectActiveWorkbenchViews,
  resolveWorkbenchIcon,
} from '../Workbench/resolveWorkbenchIcon'

const COLLAPSED_PROJECTS_STORAGE_KEY = 'astrcode:collapsedProjectDirs'
const CONVERSATIONS_COLLAPSED_STORAGE_KEY = 'astrcode:conversationsCollapsed'
const PROJECTS_COLLAPSED_STORAGE_KEY = 'astrcode:projectsCollapsed'
const DEFAULT_VISIBLE_SESSIONS_PER_PROJECT = 5

const PHASE_LABEL: Record<string, string> = {
  idle: '在线',
  thinking: '思考中',
  calling_tool: '调用工具',
  streaming: '输出中',
  compacting: '整理上下文',
  error: '异常',
}

type SidebarContextMenu =
  | {
      kind: 'session'
      id: string
      x: number
      y: number
    }
  | {
      kind: 'project'
      id: string
      x: number
      y: number
    }

function readCollapsedProjectDirs(): Set<string> {
  try {
    const raw = window.localStorage.getItem(COLLAPSED_PROJECTS_STORAGE_KEY)
    if (!raw) return new Set()
    const parsed = JSON.parse(raw)
    if (!Array.isArray(parsed)) return new Set()
    return new Set(
      parsed.filter((item): item is string => typeof item === 'string')
    )
  } catch {
    return new Set()
  }
}

function readBooleanFlag(storageKey: string): boolean {
  try {
    return window.localStorage.getItem(storageKey) === '1'
  } catch {
    return false
  }
}

interface SidebarProps {
  activeView: MainView
  onToggleSidebar: () => void
  onGoBack: () => void
  onGoForward: () => void
  onOpenChat: () => void
  onSelectSession: (sessionId: string) => void
  onOpenExtensionView: (extensionId: string, viewId: string) => void
  onOpenPlugins: () => void
  onOpenSettings: () => void
}

export default function Sidebar({
  activeView,
  onToggleSidebar,
  onGoBack,
  onGoForward,
  onOpenChat,
  onSelectSession,
  onOpenExtensionView,
  onOpenPlugins,
  onOpenSettings,
}: SidebarProps) {
  const sessions = useAppStore((s) => s.sessions)
  const extensions = useAppStore((s) => s.extensions)
  const refreshExtensionData = useAppStore((s) => s.refreshExtensionData)
  const projectFolderOrder = useAppStore((s) => s.projectFolderOrder)
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const phase = useAppStore((state) =>
    effectiveConversationPhase(state.control, state.compactSubmitting)
  )
  const workingDir = useAppStore((s) => s.workingDir)
  const workspaceConfig = useAppStore((s) => s.workspaceConfig)
  const startNewSession = useAppStore((s) => s.startNewSession)
  const deleteSession = useAppStore((s) => s.deleteSession)
  const deleteProject = useAppStore((s) => s.deleteProject)
  const forkSession = useAppStore((s) => s.forkSession)

  const canGoBack = useNavigationStore((s) => s.historyIndex > 0)
  const canGoForward = useNavigationStore(
    (s) => s.historyIndex < s.history.length - 1
  )
  const openCommandPalette = useNavigationStore((s) => s.openCommandPalette)

  const [showNewProject, setShowNewProject] = useState(false)
  const [contextMenu, setContextMenu] = useState<SidebarContextMenu | null>(
    null
  )
  const [confirmDelete, setConfirmDelete] = useState(false)
  const [collapsedProjectDirs, setCollapsedProjectDirs] = useState(
    readCollapsedProjectDirs
  )
  const [conversationsCollapsed, setConversationsCollapsed] = useState(() =>
    readBooleanFlag(CONVERSATIONS_COLLAPSED_STORAGE_KEY)
  )
  const [projectsCollapsed, setProjectsCollapsed] = useState(() =>
    readBooleanFlag(PROJECTS_COLLAPSED_STORAGE_KEY)
  )
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [conversationsExpandedLimit, setConversationsExpandedLimit] =
    useState(false)
  const [expandedProjectLimits, setExpandedProjectLimits] = useState<
    Set<string>
  >(() => new Set())
  const [resolvedTheme, setResolvedTheme] =
    useState<ResolvedTheme>(getResolvedTheme)
  const menuRef = useRef<HTMLDivElement>(null)
  const hasFetchedExtensionsRef = useRef(false)

  useEffect(() => {
    if (hasFetchedExtensionsRef.current || extensions.length > 0) return
    hasFetchedExtensionsRef.current = true
    void refreshExtensionData()
  }, [extensions.length, refreshExtensionData])

  useEffect(() => {
    return subscribeTheme((_, resolved) => {
      setResolvedTheme(resolved)
    })
  }, [])

  useEffect(() => {
    const timer = window.setInterval(() => {
      setNowMs(Date.now())
    }, 60_000)
    return () => window.clearInterval(timer)
  }, [])

  const bridge = useMemo(() => getHostBridge(), [])
  const defaultWorkspaceDir =
    workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
  const { projectlessSessions, projectGroups } = useMemo(
    () => partitionSessionsByWorkspace(sessions, defaultWorkspaceDir),
    [sessions, defaultWorkspaceDir]
  )
  const visibleProjectlessSessions = useMemo(() => {
    if (conversationsExpandedLimit) return projectlessSessions
    const slice = projectlessSessions.slice(
      0,
      DEFAULT_VISIBLE_SESSIONS_PER_PROJECT
    )
    if (
      activeSessionId &&
      !slice.some((session) => session.sessionId === activeSessionId)
    ) {
      const activeInGroup = projectlessSessions.find(
        (session) => session.sessionId === activeSessionId
      )
      if (activeInGroup) return [...slice, activeInGroup]
    }
    return slice
  }, [activeSessionId, conversationsExpandedLimit, projectlessSessions])
  const hasProjectlessOverflow =
    projectlessSessions.length > DEFAULT_VISIBLE_SESSIONS_PER_PROJECT
  const hiddenProjectlessCount =
    projectlessSessions.length - visibleProjectlessSessions.length
  const orderedWorkingDirs = useMemo(() => {
    const active = new Set(projectGroups.keys())
    const ordered = projectFolderOrder.filter((dir) => active.has(dir))
    for (const dir of active) {
      if (!ordered.includes(dir)) {
        ordered.push(dir)
      }
    }
    return ordered
  }, [projectFolderOrder, projectGroups])
  const visibleCollapsedProjectDirs = useMemo(() => {
    const active = new Set(orderedWorkingDirs)
    return new Set([...collapsedProjectDirs].filter((dir) => active.has(dir)))
  }, [collapsedProjectDirs, orderedWorkingDirs])

  const toggleProjectCollapsed = useCallback((dir: string) => {
    setCollapsedProjectDirs((current) => toggleSetItem(current, dir))
  }, [])

  const expandProjectDir = useCallback((dir: string) => {
    setCollapsedProjectDirs((current) => {
      if (!current.has(dir)) return current
      const next = new Set(current)
      next.delete(dir)
      return next
    })
  }, [])

  const toggleProjectExpandedLimit = useCallback((dir: string) => {
    setExpandedProjectLimits((current) => toggleSetItem(current, dir))
  }, [])

  const handleSessionContextMenu = useCallback(
    (event: React.MouseEvent, sessionId: string) => {
      event.preventDefault()
      event.stopPropagation()
      setConfirmDelete(false)
      setContextMenu({
        kind: 'session',
        id: sessionId,
        x: Math.min(event.clientX, window.innerWidth - 190),
        y: Math.min(event.clientY, window.innerHeight - 96),
      })
    },
    []
  )

  const handleProjectContextMenu = useCallback(
    (event: React.MouseEvent, dir: string) => {
      event.preventDefault()
      event.stopPropagation()
      setConfirmDelete(false)
      setContextMenu({
        kind: 'project',
        id: dir,
        x: Math.min(event.clientX, window.innerWidth - 190),
        y: Math.min(event.clientY, window.innerHeight - 96),
      })
    },
    []
  )

  useDismissOnOutsideClick(menuRef, Boolean(contextMenu), () => {
    setContextMenu(null)
    setConfirmDelete(false)
  })

  useEffect(() => {
    try {
      window.localStorage.setItem(
        COLLAPSED_PROJECTS_STORAGE_KEY,
        JSON.stringify([...visibleCollapsedProjectDirs])
      )
    } catch {
      // Ignore storage errors (e.g. private mode or quota exceeded).
    }
  }, [visibleCollapsedProjectDirs])

  useEffect(() => {
    try {
      window.localStorage.setItem(
        CONVERSATIONS_COLLAPSED_STORAGE_KEY,
        conversationsCollapsed ? '1' : '0'
      )
    } catch {
      // Ignore storage errors (e.g. private mode or quota exceeded).
    }
  }, [conversationsCollapsed])

  useEffect(() => {
    try {
      window.localStorage.setItem(
        PROJECTS_COLLAPSED_STORAGE_KEY,
        projectsCollapsed ? '1' : '0'
      )
    } catch {
      // Ignore storage errors (e.g. private mode or quota exceeded).
    }
  }, [projectsCollapsed])

  const handleNewProject = useCallback(
    async (dir: string) => {
      const ok = await startNewSession(dir, { validateDirectory: true })
      if (!ok) return
      setProjectsCollapsed(false)
      expandProjectDir(useAppStore.getState().workingDir ?? dir)
      onOpenChat()
      setShowNewProject(false)
    },
    [expandProjectDir, onOpenChat, startNewSession]
  )

  const handleStartWithoutProject = useCallback(async () => {
    const ok = await startNewSession()
    if (!ok) return
    setConversationsCollapsed(false)
    onOpenChat()
    setShowNewProject(false)
  }, [onOpenChat, startNewSession])

  const handleCreateConversation = useCallback(() => {
    const target = resolveNewConversationTarget({
      defaultWithoutProject: workspaceConfig?.defaultWithoutProject ?? false,
      defaultWorkspaceDir,
      sessions,
      workingDir,
      activeSessionId,
    })
    if (target.kind === 'projectless') {
      setConversationsCollapsed(false)
      void startNewSession().then((ok) => {
        if (ok) onOpenChat()
      })
    } else if (target.kind === 'project') {
      setProjectsCollapsed(false)
      expandProjectDir(target.workingDir)
      void startNewSession(target.workingDir).then((ok) => {
        if (ok) onOpenChat()
      })
    } else {
      setShowNewProject(true)
    }
  }, [
    activeSessionId,
    defaultWorkspaceDir,
    expandProjectDir,
    onOpenChat,
    sessions,
    startNewSession,
    workingDir,
    workspaceConfig?.defaultWithoutProject,
  ])

  const primaryWorkbenchViews = useMemo(
    () => collectActiveWorkbenchViews(extensions, 'primary_nav'),
    [extensions]
  )

  const enabledExtensionCount = useMemo(
    () => extensions.filter((extension) => extension.enabled).length,
    [extensions]
  )

  return (
    <div className="flex h-full min-h-0 w-full min-w-0 flex-col overflow-hidden bg-sidebar-bg text-text-secondary">
      {/* 紧凑顶栏：品牌 + 侧栏切换 + 前进后退 + 全局搜索 */}
      <div className="flex h-11 shrink-0 items-center justify-between gap-1 px-2.5">
        <div className="flex min-w-0 items-center gap-1">
          <button
            type="button"
            onClick={onOpenChat}
            className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-text-primary transition-colors hover:bg-surface-muted"
            title={`AstrCode · ${PHASE_LABEL[phase] ?? phase}`}
            aria-label="AstrCode"
          >
            <Icon name="spark" size={16} />
          </button>
          <IconButton
            icon="sidebar"
            label="切换边栏"
            title="切换边栏 (Ctrl+B)"
            onClick={onToggleSidebar}
            className="h-7 w-7"
          />
          <IconButton
            icon="arrow-left"
            label="后退"
            title="后退"
            disabled={!canGoBack}
            onClick={onGoBack}
            className="h-7 w-7 disabled:opacity-35"
          />
          <IconButton
            icon="arrow-right"
            label="前进"
            title="前进"
            disabled={!canGoForward}
            onClick={onGoForward}
            className="h-7 w-7 disabled:opacity-35"
          />
          <IconButton
            icon="search"
            label="搜索"
            title="搜索会话与命令 (Ctrl+K)"
            onClick={openCommandPalette}
            className="h-7 w-7"
          />
        </div>
      </div>

      {/* 主操作与导航 */}
      <nav aria-label="主导航" className="shrink-0 space-y-0.5 px-2 pb-2">
        <button
          type="button"
          className="flex h-8 w-full items-center gap-2 rounded-lg border border-border bg-surface-soft/80 px-2.5 text-left text-[13px] font-medium text-text-primary transition-colors hover:border-border-strong hover:bg-surface-muted"
          onClick={handleCreateConversation}
        >
          <Icon
            name="plus"
            size={14}
            className="shrink-0 text-text-secondary"
          />
          <span className="truncate">New Conversation</span>
        </button>

        <div className="space-y-0.5 pt-1.5">
          {primaryWorkbenchViews.map(({ extension, view }) => {
            const isSelected =
              activeView.kind === 'extension' &&
              activeView.extensionId === extension.extensionId &&
              activeView.viewId === view.id
            return (
              <button
                key={`${extension.extensionId}:${view.id}`}
                type="button"
                className={cn(
                  'flex h-8 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] outline-none transition-colors duration-150',
                  isSelected
                    ? 'bg-surface-muted font-medium text-text-primary'
                    : 'text-text-secondary hover:bg-surface-muted/70 hover:text-text-primary'
                )}
                onClick={() =>
                  onOpenExtensionView(extension.extensionId, view.id)
                }
                title={`${view.title} · ${extension.extensionId}`}
              >
                <span className="flex min-w-0 items-center gap-2">
                  <Icon
                    name={resolveWorkbenchIcon(view.icon)}
                    size={14}
                    className="shrink-0 opacity-85"
                  />
                  <span className="truncate">{view.title}</span>
                </span>
              </button>
            )
          })}

          <button
            type="button"
            className={cn(
              'flex h-8 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] outline-none transition-colors duration-150',
              activeView.kind === 'plugins'
                ? 'bg-surface-muted font-medium text-text-primary'
                : 'text-text-secondary hover:bg-surface-muted/70 hover:text-text-primary'
            )}
            onClick={onOpenPlugins}
          >
            <span className="flex min-w-0 items-center gap-2">
              <Icon name="plug" size={14} className="shrink-0 opacity-85" />
              <span className="truncate">Plugins</span>
            </span>
            {extensions.length > 0 && (
              <span className="font-mono text-[11px] text-text-muted tabular-nums">
                {enabledExtensionCount}
              </span>
            )}
          </button>
        </div>
      </nav>

      {/* 通用对话与项目会话列表 */}
      <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-4 pt-1">
        <div className="mb-3">
          <div className="mb-1 flex items-center justify-between px-1.5">
            <button
              type="button"
              className="inline-flex items-center gap-1 text-[11px] font-medium tracking-wide text-text-muted transition-colors hover:text-text-primary"
              onClick={() => setConversationsCollapsed((prev) => !prev)}
              aria-expanded={!conversationsCollapsed}
            >
              <span>Conversations</span>
              <Icon
                name="chevron-down"
                size={12}
                className={cn(
                  'transition-transform duration-150',
                  conversationsCollapsed && '-rotate-90'
                )}
              />
            </button>
            <button
              type="button"
              className="inline-flex h-6 w-6 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
              onClick={() => {
                setConversationsCollapsed(false)
                void startNewSession().then((ok) => {
                  if (ok) onOpenChat()
                })
              }}
              aria-label="新建无项目对话"
              title="新建无项目对话"
            >
              <Icon name="plus" size={13} />
            </button>
          </div>

          {!conversationsCollapsed && (
            <div className="space-y-px">
              {visibleProjectlessSessions.map((session) => {
                const isSessionActive = session.sessionId === activeSessionId
                const relativeTime = formatRelativeTime(
                  session.updatedAt,
                  nowMs
                )
                const label =
                  session.firstUserMessage || session.title || '新对话'
                return (
                  <button
                    key={session.sessionId}
                    type="button"
                    className={cn(
                      'grid h-7 w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-2 rounded-md px-2 text-left text-[12.5px] outline-none transition-colors duration-100',
                      isSessionActive && activeView.kind === 'chat'
                        ? 'bg-surface-muted font-medium text-text-primary'
                        : 'text-text-secondary hover:bg-surface-muted/65 hover:text-text-primary'
                    )}
                    onClick={() => onSelectSession(session.sessionId)}
                    onContextMenu={(event) =>
                      handleSessionContextMenu(event, session.sessionId)
                    }
                    title={label}
                  >
                    <span className="truncate">{label}</span>
                    {relativeTime ? (
                      <span className="shrink-0 font-mono text-[11px] text-text-muted tabular-nums">
                        {relativeTime}
                      </span>
                    ) : null}
                  </button>
                )
              })}

              {hasProjectlessOverflow && (
                <button
                  type="button"
                  className="flex h-6 w-full items-center rounded-md px-2 text-left text-[11.5px] text-text-muted transition-colors hover:bg-surface-muted/50 hover:text-text-secondary"
                  onClick={() => setConversationsExpandedLimit((prev) => !prev)}
                >
                  {hiddenProjectlessCount > 0
                    ? `Show ${hiddenProjectlessCount} More`
                    : 'Show Less'}
                </button>
              )}

              {projectlessSessions.length === 0 && (
                <div className="px-2 py-1.5 text-[12px] text-text-muted">
                  暂无无项目对话
                </div>
              )}
            </div>
          )}
        </div>

        <div className="mb-1 flex items-center justify-between px-1.5">
          <button
            type="button"
            className="inline-flex items-center gap-1 text-[11px] font-medium tracking-wide text-text-muted transition-colors hover:text-text-primary"
            onClick={() => setProjectsCollapsed((prev) => !prev)}
            aria-expanded={!projectsCollapsed}
          >
            <span>Projects</span>
            <Icon
              name="chevron-down"
              size={12}
              className={cn(
                'transition-transform duration-150',
                projectsCollapsed && '-rotate-90'
              )}
            />
          </button>
          <button
            type="button"
            className="inline-flex h-6 w-6 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
            onClick={() => setShowNewProject(true)}
            aria-label="新项目"
            title="打开本地项目目录"
          >
            <Icon name="folder-plus" size={13} />
          </button>
        </div>

        {!projectsCollapsed && (
          <div className="space-y-1.5">
            {orderedWorkingDirs.map((dir) => {
              const orderedSessions = projectGroups.get(dir) ?? []
              const isCollapsed = visibleCollapsedProjectDirs.has(dir)
              const isExpandedLimit = expandedProjectLimits.has(dir)
              const hasOverflow =
                orderedSessions.length > DEFAULT_VISIBLE_SESSIONS_PER_PROJECT
              const visibleSessions = isExpandedLimit
                ? orderedSessions
                : (() => {
                    const slice = orderedSessions.slice(
                      0,
                      DEFAULT_VISIBLE_SESSIONS_PER_PROJECT
                    )
                    if (
                      activeSessionId &&
                      !slice.some((s) => s.sessionId === activeSessionId)
                    ) {
                      const activeInGroup = orderedSessions.find(
                        (s) => s.sessionId === activeSessionId
                      )
                      if (activeInGroup) return [...slice, activeInGroup]
                    }
                    return slice
                  })()
              const hiddenCount =
                orderedSessions.length - visibleSessions.length

              return (
                <div key={dir}>
                  <div
                    className="group flex h-7 w-full items-center rounded-md text-[12.5px] font-medium text-text-muted transition-colors hover:bg-surface-muted/60 hover:text-text-primary"
                    onContextMenu={(event) =>
                      handleProjectContextMenu(event, dir)
                    }
                  >
                    <button
                      type="button"
                      className="flex min-w-0 flex-1 items-center gap-1.5 px-1.5 py-1 text-left outline-none"
                      onClick={() => toggleProjectCollapsed(dir)}
                      aria-expanded={!isCollapsed}
                      title={dir}
                    >
                      <Icon
                        name="folder"
                        size={13}
                        className="shrink-0 opacity-80"
                      />
                      <span className="truncate">
                        {projectNameFromDir(dir)}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="mr-0.5 inline-flex h-5 w-5 shrink-0 items-center justify-center rounded text-text-muted opacity-0 transition-opacity hover:bg-surface-muted hover:text-text-primary group-hover:opacity-100"
                      onClick={(event) => {
                        event.stopPropagation()
                        expandProjectDir(dir)
                        void startNewSession(dir).then((ok) => {
                          if (ok) onOpenChat()
                        })
                      }}
                      aria-label={`在 ${projectNameFromDir(dir)} 中新建对话`}
                      title="在此项目新建对话"
                    >
                      <Icon name="plus" size={12} />
                    </button>
                    <button
                      type="button"
                      className="mr-0.5 inline-flex h-5 w-5 shrink-0 items-center justify-center rounded text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
                      onClick={(event) => {
                        event.stopPropagation()
                        toggleProjectCollapsed(dir)
                      }}
                      aria-label={
                        isCollapsed
                          ? `展开 ${projectNameFromDir(dir)}`
                          : `折叠 ${projectNameFromDir(dir)}`
                      }
                      aria-expanded={!isCollapsed}
                    >
                      <Icon
                        name="chevron-right"
                        size={12}
                        className={cn(
                          'transition-transform duration-150',
                          !isCollapsed && 'rotate-90'
                        )}
                      />
                    </button>
                  </div>

                  {!isCollapsed && (
                    <div className="mt-0.5 space-y-px pl-3">
                      {visibleSessions.map((session) => {
                        const isSessionActive =
                          session.sessionId === activeSessionId
                        const relativeTime = formatRelativeTime(
                          session.updatedAt,
                          nowMs
                        )
                        return (
                          <button
                            key={session.sessionId}
                            type="button"
                            className={cn(
                              'grid h-7 w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-2 rounded-md px-2 text-left text-[12.5px] outline-none transition-colors duration-100',
                              isSessionActive && activeView.kind === 'chat'
                                ? 'bg-surface-muted font-medium text-text-primary'
                                : 'text-text-secondary hover:bg-surface-muted/65 hover:text-text-primary'
                            )}
                            onClick={() => onSelectSession(session.sessionId)}
                            onContextMenu={(event) =>
                              handleSessionContextMenu(event, session.sessionId)
                            }
                            title={
                              session.title ||
                              session.firstUserMessage ||
                              '新对话'
                            }
                          >
                            <span className="truncate">
                              {session.firstUserMessage ||
                                session.title ||
                                '新对话'}
                            </span>
                            {relativeTime ? (
                              <span className="shrink-0 font-mono text-[11px] text-text-muted tabular-nums">
                                {relativeTime}
                              </span>
                            ) : null}
                          </button>
                        )
                      })}

                      {hasOverflow && (
                        <button
                          type="button"
                          className="flex h-6 w-full items-center rounded-md px-2 text-left text-[11.5px] text-text-muted transition-colors hover:bg-surface-muted/50 hover:text-text-secondary"
                          onClick={() => toggleProjectExpandedLimit(dir)}
                        >
                          {hiddenCount > 0
                            ? `Show ${hiddenCount} More`
                            : 'Show Less'}
                        </button>
                      )}
                    </div>
                  )}
                </div>
              )
            })}
            {orderedWorkingDirs.length === 0 && (
              <div className="px-2 py-2 text-[12.5px] text-text-muted">
                暂无项目
              </div>
            )}
          </div>
        )}
      </div>

      {/* 底部固定 Settings + 状态 + 主题切换 */}
      <div className="flex h-10 shrink-0 items-center justify-between gap-1 border-t border-border px-2">
        <button
          type="button"
          className={cn(
            'flex h-7 min-w-0 flex-1 items-center gap-2 rounded-md px-2 text-left text-[12.5px] transition-colors',
            activeView.kind === 'settings'
              ? 'bg-surface-muted font-medium text-text-primary'
              : 'text-text-secondary hover:bg-surface-muted/70 hover:text-text-primary'
          )}
          onClick={onOpenSettings}
        >
          <Icon name="settings" size={14} className="shrink-0 opacity-85" />
          <span className="truncate">Settings</span>
        </button>

        <div className="flex shrink-0 items-center gap-1">
          <span
            aria-label={PHASE_LABEL[phase] ?? phase}
            title={PHASE_LABEL[phase] ?? phase}
            className={cn(
              'mx-1 h-1.5 w-1.5 shrink-0 rounded-full',
              phase === 'idle'
                ? 'bg-success'
                : (PHASE_BG_CLASS[phase] ?? 'bg-phase-idle')
            )}
          />
          <IconButton
            icon={resolvedTheme === 'dark' ? 'sun' : 'moon'}
            label={
              resolvedTheme === 'dark' ? '切换到浅色模式' : '切换到深色模式'
            }
            title={
              resolvedTheme === 'dark' ? '切换到浅色模式' : '切换到深色模式'
            }
            onClick={() =>
              setTheme(resolvedTheme === 'dark' ? 'light' : 'dark')
            }
            className="h-7 w-7"
          />
        </div>
      </div>

      {showNewProject && (
        <NewProjectModal
          onConfirm={handleNewProject}
          onStartWithoutProject={handleStartWithoutProject}
          onCancel={() => setShowNewProject(false)}
          canBrowse={bridge.canSelectDirectory}
          onSelectDirectory={bridge.selectDirectory}
        />
      )}
      {contextMenu && (
        <div
          ref={menuRef}
          className="fixed z-[100] min-w-[176px] rounded-lg border border-border bg-surface py-1 shadow-surface-lg"
          style={{ left: contextMenu.x, top: contextMenu.y }}
        >
          {confirmDelete ? (
            <div className="px-3 py-2">
              <div className="mb-2 text-[12.5px] text-text-secondary">
                {contextMenu.kind === 'project'
                  ? '确认删除此项目及其所有会话？'
                  : '确认删除此会话？'}
              </div>
              <div className="flex gap-2">
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface-soft px-2.5 py-1 text-[12px] font-semibold text-text-secondary hover:bg-surface-muted"
                  onClick={() => {
                    setContextMenu(null)
                    setConfirmDelete(false)
                  }}
                >
                  取消
                </button>
                <button
                  type="button"
                  className="rounded-lg border border-danger/20 bg-danger-soft px-2.5 py-1 text-[12px] font-semibold text-danger hover:brightness-98"
                  onClick={() => {
                    const target = contextMenu
                    setContextMenu(null)
                    setConfirmDelete(false)
                    if (target.kind === 'project') {
                      void deleteProject(target.id)
                    } else {
                      void deleteSession(target.id)
                    }
                  }}
                >
                  删除
                </button>
              </div>
            </div>
          ) : (
            <>
              {contextMenu.kind === 'session' && (
                <button
                  type="button"
                  className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12.5px] text-text-secondary transition-colors duration-100 hover:bg-surface-muted hover:text-text-primary"
                  onClick={() => {
                    const target = contextMenu
                    setContextMenu(null)
                    void forkSession(target.id)
                  }}
                >
                  <Icon name="branch" size={13} />
                  Fork 会话
                </button>
              )}
              <button
                type="button"
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12.5px] text-text-secondary transition-colors duration-100 hover:bg-danger-soft hover:text-danger"
                onClick={() => setConfirmDelete(true)}
              >
                <Icon name="trash" size={13} />
                {contextMenu.kind === 'project' ? '删除项目' : '删除会话'}
              </button>
            </>
          )}
        </div>
      )}
    </div>
  )
}

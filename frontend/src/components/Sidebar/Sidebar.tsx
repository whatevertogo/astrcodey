import { useEffect, useRef, useState, useCallback, useMemo } from 'react'
import { useAppStore } from '../../store/conversation'
import { cn, projectNameFromDir } from '../../lib/utils'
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
  compareSessionsByLastUsed,
  groupSessionsByWorkingDir,
} from './projectFolderOrder'
import type { MainView } from '../../App'
import { effectiveConversationPhase } from '../../store/phaseHelpers'
import type {
  ExtensionStateView,
  WorkbenchViewInfo,
} from '../../services/types'
import { resolveWorkbenchIcon } from '../Workbench/resolveWorkbenchIcon'

const COLLAPSED_PROJECTS_STORAGE_KEY = 'astrcode:collapsedProjectDirs'
const COLLAPSED_SECTIONS_STORAGE_KEY = 'astrcode:sidebarSectionsCollapsed'

interface CollapsedSectionsState {
  workbench: boolean
  projects: boolean
}

function readCollapsedSections(): CollapsedSectionsState {
  try {
    const raw = window.localStorage.getItem(COLLAPSED_SECTIONS_STORAGE_KEY)
    if (!raw) return { workbench: false, projects: false }
    const parsed = JSON.parse(raw) as Partial<CollapsedSectionsState>
    return {
      workbench: Boolean(parsed.workbench),
      projects: Boolean(parsed.projects),
    }
  } catch {
    return { workbench: false, projects: false }
  }
}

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

interface SidebarProps {
  activeView: MainView
  onToggleSidebar: () => void
  onOpenChat: () => void
  onOpenExtensionView: (extensionId: string, viewId: string) => void
  onOpenPlugins: () => void
  onOpenSettings: () => void
}

export default function Sidebar({
  activeView,
  onToggleSidebar,
  onOpenChat,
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
  const createSession = useAppStore((s) => s.createSession)
  const switchSession = useAppStore((s) => s.switchSession)
  const deleteSession = useAppStore((s) => s.deleteSession)
  const deleteProject = useAppStore((s) => s.deleteProject)
  const forkSession = useAppStore((s) => s.forkSession)

  const [showNewProject, setShowNewProject] = useState(false)
  const [contextMenu, setContextMenu] = useState<SidebarContextMenu | null>(
    null
  )
  const [confirmDelete, setConfirmDelete] = useState(false)
  const [collapsedProjectDirs, setCollapsedProjectDirs] = useState(
    readCollapsedProjectDirs
  )
  const [sectionsCollapsed, setSectionsCollapsed] =
    useState<CollapsedSectionsState>(readCollapsedSections)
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

  const bridge = useMemo(() => getHostBridge(), [])
  const projectGroups = useMemo(
    () => groupSessionsByWorkingDir(sessions),
    [sessions]
  )
  const activeWorkingDir =
    workingDir ??
    sessions.find((session) => session.sessionId === activeSessionId)
      ?.workingDir ??
    null
  const orderedWorkingDirs = useMemo(() => {
    const active = new Set(projectGroups.keys())
    const ordered = projectFolderOrder.filter((workingDir) =>
      active.has(workingDir)
    )
    for (const workingDir of active) {
      if (!ordered.includes(workingDir)) {
        ordered.push(workingDir)
      }
    }
    return ordered
  }, [projectFolderOrder, projectGroups])
  const visibleCollapsedProjectDirs = useMemo(() => {
    const active = new Set(orderedWorkingDirs)
    return new Set(
      [...collapsedProjectDirs].filter((workingDir) => active.has(workingDir))
    )
  }, [collapsedProjectDirs, orderedWorkingDirs])

  const handleSelectSession = useCallback(
    (sessionId: string) => {
      onOpenChat()
      void switchSession(sessionId)
    },
    [onOpenChat, switchSession]
  )

  const toggleProjectCollapsed = useCallback((workingDir: string) => {
    setCollapsedProjectDirs((current) => {
      const next = new Set(current)
      if (next.has(workingDir)) {
        next.delete(workingDir)
      } else {
        next.add(workingDir)
      }
      return next
    })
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
    (event: React.MouseEvent, workingDir: string) => {
      event.preventDefault()
      event.stopPropagation()
      setConfirmDelete(false)
      setContextMenu({
        kind: 'project',
        id: workingDir,
        x: Math.min(event.clientX, window.innerWidth - 190),
        y: Math.min(event.clientY, window.innerHeight - 96),
      })
    },
    []
  )

  useEffect(() => {
    if (!contextMenu) return

    const handleMouseDown = (event: MouseEvent) => {
      if (menuRef.current?.contains(event.target as Node)) return
      setContextMenu(null)
      setConfirmDelete(false)
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      setContextMenu(null)
      setConfirmDelete(false)
    }

    document.addEventListener('mousedown', handleMouseDown)
    document.addEventListener('keydown', handleKeyDown)
    return () => {
      document.removeEventListener('mousedown', handleMouseDown)
      document.removeEventListener('keydown', handleKeyDown)
    }
  }, [contextMenu])

  useEffect(() => {
    window.localStorage.setItem(
      COLLAPSED_PROJECTS_STORAGE_KEY,
      JSON.stringify([...visibleCollapsedProjectDirs])
    )
  }, [visibleCollapsedProjectDirs])

  useEffect(() => {
    window.localStorage.setItem(
      COLLAPSED_SECTIONS_STORAGE_KEY,
      JSON.stringify(sectionsCollapsed)
    )
  }, [sectionsCollapsed])

  const handleNewProject = useCallback(
    async (workingDir: string) => {
      await createSession(workingDir)
      onOpenChat()
      setShowNewProject(false)
    },
    [createSession, onOpenChat]
  )

  const handleCreateConversation = useCallback(() => {
    const recentSession =
      sessions.length > 0
        ? sessions.reduce((latest, session) =>
            compareSessionsByLastUsed(session, latest) < 0 ? session : latest
          )
        : undefined
    const currentWorkingDir =
      activeWorkingDir ?? recentSession?.workingDir ?? null
    if (currentWorkingDir) {
      onOpenChat()
      void createSession(currentWorkingDir)
    } else {
      setShowNewProject(true)
    }
  }, [activeWorkingDir, createSession, onOpenChat, sessions])

  const workbenchViews = useMemo(() => {
    const entries: Array<{
      extension: ExtensionStateView
      view: WorkbenchViewInfo
    }> = []
    for (const extension of extensions) {
      if (!extension.enabled || !extension.loaded) continue
      for (const view of extension.declaration?.workbenchViews ?? []) {
        entries.push({ extension, view })
      }
    }
    entries.sort(
      (a, b) =>
        a.view.order - b.view.order ||
        a.extension.extensionId.localeCompare(b.extension.extensionId) ||
        a.view.id.localeCompare(b.view.id)
    )
    return entries
  }, [extensions])

  const enabledExtensionCount = useMemo(
    () => extensions.filter((extension) => extension.enabled).length,
    [extensions]
  )

  return (
    <div className="flex h-full min-h-0 w-full min-w-0 flex-col overflow-hidden bg-sidebar-bg text-text-secondary">
      {/* 顶部品牌栏 */}
      <div className="flex h-14 shrink-0 items-center gap-2.5 border-b border-border px-3.5">
        <div
          className="flex min-w-0 flex-1 items-center gap-2.5"
          title={`AstrCode · ${PHASE_LABEL[phase] ?? phase}`}
        >
          <span className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg bg-accent-soft text-accent">
            <Icon name="spark" size={16} />
          </span>
          <span className="truncate text-[16px] font-semibold tracking-[-0.015em] text-text-primary">
            AstrCode
          </span>
        </div>
        <IconButton icon="sidebar" label="切换边栏" onClick={onToggleSidebar} />
      </div>

      {/* 可折叠工作台一级导航组（包含插件注册的工作台页面） */}
      <nav
        aria-label="主导航"
        className="shrink-0 border-b border-border px-2.5 py-2.5"
      >
        <button
          type="button"
          className={cn(
            'flex w-full items-center gap-1.5 rounded-lg px-2 py-1 text-left text-[12px] font-semibold tracking-wide text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary',
            !sectionsCollapsed.workbench && 'mb-1.5'
          )}
          aria-expanded={!sectionsCollapsed.workbench}
          onClick={() =>
            setSectionsCollapsed((prev) => ({
              ...prev,
              workbench: !prev.workbench,
            }))
          }
        >
          <Icon
            name="chevron-right"
            size={13}
            className={cn(
              'shrink-0 transition-transform duration-150',
              !sectionsCollapsed.workbench && 'rotate-90'
            )}
          />
          <span>工作台</span>
        </button>

        {!sectionsCollapsed.workbench && (
          <div className="space-y-1">
            <div
              className={cn(
                'group flex min-h-[38px] items-center gap-1 rounded-xl pr-1 transition-colors duration-150',
                activeView.kind === 'chat'
                  ? 'bg-accent-soft text-accent'
                  : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
              )}
            >
              <button
                type="button"
                className={cn(
                  'flex min-w-0 flex-1 items-center gap-2.5 rounded-xl px-2.5 py-2 text-left text-[14px] outline-none',
                  activeView.kind === 'chat' ? 'font-semibold' : 'font-medium'
                )}
                onClick={onOpenChat}
              >
                <Icon name="chat" size={16} className="shrink-0" />
                <span className="truncate">对话</span>
              </button>
              <button
                type="button"
                className={cn(
                  'inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg transition-colors',
                  activeView.kind === 'chat'
                    ? 'text-accent hover:bg-surface/60'
                    : 'text-text-muted hover:bg-surface-soft hover:text-text-primary'
                )}
                onClick={handleCreateConversation}
                aria-label="新对话"
                title="新对话"
              >
                <Icon name="plus" size={14} />
              </button>
            </div>

            <button
              type="button"
              className={cn(
                'flex min-h-[38px] w-full items-center justify-between gap-2 rounded-xl px-2.5 py-2 text-left text-[14px] outline-none transition-colors duration-150',
                activeView.kind === 'plugins'
                  ? 'bg-accent-soft font-semibold text-accent'
                  : 'font-medium text-text-secondary hover:bg-surface-muted hover:text-text-primary'
              )}
              onClick={onOpenPlugins}
            >
              <span className="flex min-w-0 items-center gap-2.5">
                <Icon name="plug" size={16} className="shrink-0" />
                <span className="truncate">插件管理</span>
              </span>
              {extensions.length > 0 && (
                <span
                  className={cn(
                    'rounded-full px-2 py-0.5 font-mono text-[12px] leading-none tabular-nums',
                    activeView.kind === 'plugins'
                      ? 'bg-surface/75 text-accent'
                      : 'bg-surface-muted text-text-muted'
                  )}
                >
                  {enabledExtensionCount}
                </span>
              )}
            </button>

            <button
              type="button"
              className={cn(
                'flex min-h-[38px] w-full items-center gap-2.5 rounded-xl px-2.5 py-2 text-left text-[14px] outline-none transition-colors duration-150',
                activeView.kind === 'settings'
                  ? 'bg-accent-soft font-semibold text-accent'
                  : 'font-medium text-text-secondary hover:bg-surface-muted hover:text-text-primary'
              )}
              onClick={onOpenSettings}
            >
              <Icon name="settings" size={16} className="shrink-0" />
              <span className="truncate">系统设置</span>
            </button>

            {workbenchViews.length > 0 && (
              <div className="mt-2 space-y-1 border-t border-border/60 pt-2">
                {workbenchViews.map(({ extension, view }) => {
                  const isSelected =
                    activeView.kind === 'extension' &&
                    activeView.extensionId === extension.extensionId &&
                    activeView.viewId === view.id
                  return (
                    <button
                      key={`${extension.extensionId}:${view.id}`}
                      type="button"
                      className={cn(
                        'flex min-h-[38px] w-full items-center justify-between gap-2 rounded-xl px-2.5 py-2 text-left text-[14px] outline-none transition-colors duration-150',
                        isSelected
                          ? 'bg-accent-soft font-semibold text-accent'
                          : 'font-medium text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                      )}
                      onClick={() =>
                        onOpenExtensionView(extension.extensionId, view.id)
                      }
                      title={`${view.title} · ${extension.extensionId}`}
                    >
                      <span className="flex min-w-0 items-center gap-2.5">
                        <Icon
                          name={resolveWorkbenchIcon(view.icon)}
                          size={16}
                          className="shrink-0"
                        />
                        <span className="truncate">{view.title}</span>
                      </span>
                      <span
                        aria-hidden="true"
                        className="mr-1 h-2 w-2 shrink-0 rounded-full bg-success"
                      />
                    </button>
                  )
                })}
              </div>
            )}
          </div>
        )}
      </nav>

      {/* 项目与历史会话树（整组可折叠，项目目录亦可独立折叠） */}
      <div className="min-h-0 flex-1 overflow-y-auto px-2.5 pb-5 pt-3">
        <div
          className={cn(
            'flex items-center justify-between gap-1 px-1',
            !sectionsCollapsed.projects && 'mb-2'
          )}
        >
          <button
            type="button"
            className="inline-flex items-center gap-1.5 rounded-lg px-1 py-1 text-[12px] font-semibold tracking-wide text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
            aria-expanded={!sectionsCollapsed.projects}
            onClick={() =>
              setSectionsCollapsed((prev) => ({
                ...prev,
                projects: !prev.projects,
              }))
            }
          >
            <Icon
              name="chevron-right"
              size={13}
              className={cn(
                'shrink-0 transition-transform duration-150',
                !sectionsCollapsed.projects && 'rotate-90'
              )}
            />
            <span>项目与会话</span>
          </button>
          <button
            type="button"
            className="inline-flex items-center gap-1 rounded-md px-1.5 py-0.5 text-[12px] font-medium text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
            onClick={() => setShowNewProject(true)}
            aria-label="新项目"
            title="新项目"
          >
            <Icon name="folder-plus" size={14} />
            <span>新项目</span>
          </button>
        </div>

        {!sectionsCollapsed.projects && (
          <div className="space-y-1">
            {orderedWorkingDirs.map((dir) => {
              const orderedSessions = projectGroups.get(dir) ?? []
              const latestSession = orderedSessions[0]
              const isActive = dir === activeWorkingDir
              const isCollapsed = visibleCollapsedProjectDirs.has(dir)
              return (
                <div key={dir} className="mb-2">
                  <div
                    className={cn(
                      'group flex min-h-[34px] w-full items-center rounded-[10px] text-[13px] font-medium outline-none transition-colors duration-150',
                      isActive && activeView.kind === 'chat'
                        ? 'bg-surface-muted text-text-primary'
                        : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                    )}
                    onContextMenu={(event) =>
                      handleProjectContextMenu(event, dir)
                    }
                  >
                    <button
                      type="button"
                      className="flex min-w-0 flex-1 items-center gap-2.5 px-2.5 py-1.5 text-left outline-none"
                      onClick={() => {
                        if (latestSession)
                          handleSelectSession(latestSession.sessionId)
                      }}
                      title={dir}
                    >
                      <Icon name="folder" size={15} className="shrink-0" />
                      <span className="truncate">
                        {projectNameFromDir(dir)}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="mr-1 inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-text-muted outline-none transition-colors hover:bg-surface-soft hover:text-text-primary"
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
                      title={isCollapsed ? '展开项目' : '折叠项目'}
                    >
                      <Icon
                        name="chevron-right"
                        size={15}
                        className={cn(
                          'transition-transform duration-150',
                          !isCollapsed && 'rotate-90'
                        )}
                      />
                    </button>
                  </div>

                  {!isCollapsed && (
                    <div className="mt-0.5 space-y-0.5 pl-7">
                      {orderedSessions.map((session) => {
                        const isSessionActive =
                          session.sessionId === activeSessionId
                        return (
                          <button
                            key={session.sessionId}
                            type="button"
                            className={cn(
                              'grid min-h-8 w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-2 rounded-lg px-2.5 text-left text-[13px] outline-none transition-colors duration-150',
                              isSessionActive && activeView.kind === 'chat'
                                ? 'bg-surface-muted font-medium text-text-primary'
                                : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                            )}
                            onClick={() =>
                              handleSelectSession(session.sessionId)
                            }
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
                          </button>
                        )
                      })}
                    </div>
                  )}
                </div>
              )
            })}
            {orderedWorkingDirs.length === 0 && (
              <div className="px-3 py-2 text-[13px] text-text-muted">
                暂无项目
              </div>
            )}
          </div>
        )}
      </div>

      {/* 底部运行状态与一键亮/暗切换 */}
      <div className="shrink-0 border-t border-border px-3 py-2.5">
        <div className="flex min-w-0 items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-2">
            <span
              aria-hidden="true"
              className={cn(
                'h-2 w-2 shrink-0 rounded-full',
                phase === 'idle'
                  ? 'bg-success'
                  : (PHASE_BG_CLASS[phase] ?? 'bg-phase-idle')
              )}
            />
            <span className="truncate text-[13px] font-medium text-text-secondary">
              {PHASE_LABEL[phase] ?? phase}
            </span>
          </div>
          <div className="flex items-center gap-1">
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
            />
            <IconButton
              icon="settings"
              label="系统设置"
              title="系统设置"
              onClick={onOpenSettings}
              className={
                activeView.kind === 'settings'
                  ? 'bg-accent-soft text-accent hover:bg-accent-soft hover:text-accent'
                  : undefined
              }
            />
          </div>
        </div>
      </div>

      {showNewProject && (
        <NewProjectModal
          onConfirm={handleNewProject}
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
              <div className="mb-2 text-[13px] text-text-secondary">
                {contextMenu.kind === 'project'
                  ? '确认删除此项目及其所有会话？'
                  : '确认删除此会话？'}
              </div>
              <div className="flex gap-2">
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface-soft px-2.5 py-1 text-[13px] font-semibold text-text-secondary hover:bg-surface-muted"
                  onClick={() => {
                    setContextMenu(null)
                    setConfirmDelete(false)
                  }}
                >
                  取消
                </button>
                <button
                  type="button"
                  className="rounded-lg border border-danger/20 bg-danger-soft px-2.5 py-1 text-[13px] font-semibold text-danger hover:brightness-98"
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
                  className="flex w-full items-center gap-2 px-3 py-2 text-left text-[13px] text-text-secondary transition-colors duration-100 hover:bg-surface-muted hover:text-text-primary"
                  onClick={() => {
                    const target = contextMenu
                    setContextMenu(null)
                    void forkSession(target.id)
                  }}
                >
                  <Icon name="branch" size={14} />
                  Fork 会话
                </button>
              )}
              <button
                type="button"
                className="flex w-full items-center gap-2 px-3 py-2 text-left text-[13px] text-text-secondary transition-colors duration-100 hover:bg-danger-soft hover:text-danger"
                onClick={() => setConfirmDelete(true)}
              >
                <Icon name="trash" size={14} />
                {contextMenu.kind === 'project' ? '删除项目' : '删除会话'}
              </button>
            </>
          )}
        </div>
      )}
    </div>
  )
}

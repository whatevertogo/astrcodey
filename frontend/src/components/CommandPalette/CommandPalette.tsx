import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import * as api from '../../services/api'
import type { SessionListItem } from '../../services/types'
import type { WorkspaceSearchItemDto } from '../../services/generated'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'
import { useWorkspaceStore } from '../../store/workspace'
import { cn, formatRelativeTime, projectNameFromDir } from '../../lib/utils'
import { isSameWorkspaceDir } from '../../lib/workspacePaths'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon, type IconName } from '../ui/Icon'
import {
  collectActiveWorkbenchViews,
  resolveWorkbenchIcon,
} from '../Workbench/resolveWorkbenchIcon'

type PaletteAction =
  | { kind: 'new-conversation' }
  | { kind: 'toggle-dock' }
  | { kind: 'plugins' }
  | { kind: 'extension'; extensionId: string; viewId: string }
  | { kind: 'settings' }
  | { kind: 'session'; sessionId: string }
  | { kind: 'file'; sessionId: string; path: string }
  | { kind: 'command'; commandName: string }

interface PaletteItem {
  id: string
  group: 'action' | 'session' | 'file' | 'command'
  title: string
  subtitle?: string
  meta?: string
  filePath?: string
  icon: IconName
  action: PaletteAction
}

interface CommandPaletteProps {
  onNewConversation: () => void
  onSelectSession: (sessionId: string) => void
  onOpenExtensionView: (extensionId: string, viewId: string) => void
  onOpenPlugins: () => void
  onOpenSettings: () => void
  onToggleDock: () => void
  onRunCommand: (commandName: string) => void
}

export default function CommandPalette({
  onNewConversation,
  onSelectSession,
  onOpenExtensionView,
  onOpenPlugins,
  onOpenSettings,
  onToggleDock,
  onRunCommand,
}: CommandPaletteProps) {
  const isOpen = useNavigationStore((s) => s.commandPaletteOpen)
  const close = useNavigationStore((s) => s.closeCommandPalette)
  const sessions = useAppStore((s) => s.sessions)
  const workspaceConfig = useAppStore((s) => s.workspaceConfig)
  const extensions = useAppStore((s) => s.extensions)
  const slashCommands = useAppStore((s) => s.slashCommands)
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const openFile = useWorkspaceStore((s) => s.openFile)

  const [query, setQuery] = useState('')
  const [selectedIndex, setSelectedIndex] = useState(0)
  const [remoteSessions, setRemoteSessions] = useState<
    SessionListItem[] | null
  >(null)
  const [workspaceFiles, setWorkspaceFiles] = useState<
    WorkspaceSearchItemDto[]
  >([])
  const [searching, setSearching] = useState(false)
  const inputRef = useRef<HTMLInputElement>(null)
  const listRef = useRef<HTMLDivElement>(null)
  const searchSeqRef = useRef(0)

  const [prevOpen, setPrevOpen] = useState(isOpen)
  if (prevOpen !== isOpen) {
    setPrevOpen(isOpen)
    if (isOpen) {
      setQuery('')
      setSelectedIndex(0)
      setRemoteSessions(null)
      setWorkspaceFiles([])
      setSearching(false)
    }
  }

  useEffect(() => {
    if (!isOpen) return
    const rafId = requestAnimationFrame(() => inputRef.current?.focus())
    return () => cancelAnimationFrame(rafId)
  }, [isOpen])

  useEffect(() => {
    if (!isOpen) return
    const trimmed = query.trim()
    if (!trimmed) return
    const seq = ++searchSeqRef.current
    const timer = window.setTimeout(() => {
      setSearching(true)
      const sessionSearch = api
        .listSessions({ q: trimmed, limit: 15 })
        .then((res) => res.sessions)
        .catch(() => null)
      const fileSearch = activeSessionId
        ? api
            .searchWorkspaceFiles(activeSessionId, trimmed, 12)
            .then((res) => res.items)
            .catch(() => [])
        : Promise.resolve([])

      void Promise.all([sessionSearch, fileSearch])
        .then(([matchedSessions, matchedFiles]) => {
          if (searchSeqRef.current !== seq) return
          setRemoteSessions(matchedSessions)
          setWorkspaceFiles(matchedFiles)
        })
        .finally(() => {
          if (searchSeqRef.current === seq) setSearching(false)
        })
    }, 160)
    return () => {
      window.clearTimeout(timer)
      searchSeqRef.current += 1
    }
  }, [activeSessionId, isOpen, query])

  const items = useMemo<PaletteItem[]>(() => {
    const trimmed = query.trim().toLowerCase()
    const list: PaletteItem[] = []

    const actions: PaletteItem[] = [
      {
        id: 'action:new-conversation',
        group: 'action',
        title: '新建对话',
        subtitle: workspaceConfig?.defaultWithoutProject
          ? '创建无项目对话'
          : '在当前项目创建新会话',
        icon: 'plus',
        action: { kind: 'new-conversation' },
      },
      {
        id: 'action:toggle-dock',
        group: 'action',
        title: '切换右侧工作区面板',
        subtitle: 'Ctrl+\\',
        icon: 'panel-right',
        action: { kind: 'toggle-dock' },
      },
      {
        id: 'action:plugins',
        group: 'action',
        title: '插件管理',
        subtitle: '管理内置与扩展插件',
        icon: 'plug',
        action: { kind: 'plugins' },
      },
      ...collectActiveWorkbenchViews(extensions, 'primary_nav').map(
        ({ extension: ext, view }): PaletteItem => ({
          id: `action:ext:${ext.extensionId}:${view.id}`,
          group: 'action',
          title: view.title,
          subtitle: ext.extensionId,
          icon: resolveWorkbenchIcon(view.icon),
          action: {
            kind: 'extension',
            extensionId: ext.extensionId,
            viewId: view.id,
          },
        })
      ),
      {
        id: 'action:settings',
        group: 'action',
        title: '系统设置',
        subtitle: '模型、Provider 与运行配置',
        icon: 'settings',
        action: { kind: 'settings' },
      },
    ]

    for (const action of actions) {
      if (
        !trimmed ||
        action.title.toLowerCase().includes(trimmed) ||
        action.subtitle?.toLowerCase().includes(trimmed)
      ) {
        list.push(action)
      }
    }

    const sessionPool =
      remoteSessions ??
      (trimmed
        ? sessions.filter((session) => {
            const haystack = [
              session.title,
              session.firstUserMessage,
              session.workingDir,
            ]
              .filter(Boolean)
              .join(' ')
              .toLowerCase()
            return haystack.includes(trimmed)
          })
        : sessions.slice(0, 12))

    const defaultWorkspaceDir =
      workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
    for (const session of sessionPool.slice(0, 15)) {
      const isProjectless = isSameWorkspaceDir(
        session.workingDir,
        defaultWorkspaceDir
      )
      list.push({
        id: `session:${session.sessionId}`,
        group: 'session',
        title: session.firstUserMessage || session.title || '新对话',
        subtitle: isProjectless
          ? 'Conversations'
          : projectNameFromDir(session.workingDir),
        meta: formatRelativeTime(session.updatedAt),
        icon: 'chat',
        action: { kind: 'session', sessionId: session.sessionId },
      })
    }

    if (activeSessionId && workspaceFiles.length > 0) {
      for (const file of workspaceFiles) {
        list.push({
          id: `file:${file.path}`,
          group: 'file',
          title: file.name,
          subtitle: file.path,
          filePath: file.path,
          icon: 'file-text',
          action: { kind: 'file', sessionId: activeSessionId, path: file.path },
        })
      }
    }

    if (activeSessionId) {
      const matchedCommands = slashCommands.filter((cmd) => {
        if (!trimmed) return false
        const cleanQuery = trimmed.startsWith('/') ? trimmed.slice(1) : trimmed
        return (
          cmd.name.toLowerCase().includes(cleanQuery) ||
          cmd.description.toLowerCase().includes(cleanQuery)
        )
      })
      for (const cmd of matchedCommands.slice(0, 8)) {
        list.push({
          id: `command:${cmd.name}`,
          group: 'command',
          title: `/${cmd.name}`,
          subtitle: cmd.description,
          icon: 'code',
          action: { kind: 'command', commandName: cmd.name },
        })
      }
    }

    return list
  }, [
    activeSessionId,
    extensions,
    query,
    remoteSessions,
    sessions,
    slashCommands,
    workspaceConfig,
    workspaceFiles,
  ])

  const selectItem = useCallback(
    (item: PaletteItem) => {
      close()
      switch (item.action.kind) {
        case 'new-conversation':
          onNewConversation()
          break
        case 'toggle-dock':
          onToggleDock()
          break
        case 'plugins':
          onOpenPlugins()
          break
        case 'extension':
          onOpenExtensionView(item.action.extensionId, item.action.viewId)
          break
        case 'settings':
          onOpenSettings()
          break
        case 'session':
          onSelectSession(item.action.sessionId)
          break
        case 'file':
          void openFile(item.action.sessionId, item.action.path)
          break
        case 'command':
          onRunCommand(item.action.commandName)
          break
      }
    },
    [
      close,
      onNewConversation,
      onOpenExtensionView,
      onOpenPlugins,
      onOpenSettings,
      onRunCommand,
      onSelectSession,
      onToggleDock,
      openFile,
    ]
  )

  const clampedIndex =
    items.length === 0 ? 0 : Math.min(selectedIndex, items.length - 1)

  useEffect(() => {
    if (!isOpen) return
    const activeEl = listRef.current?.querySelector<HTMLElement>(
      '[data-palette-active="true"]'
    )
    activeEl?.scrollIntoView({ block: 'nearest' })
  }, [clampedIndex, isOpen])

  const handleKeyDown = useCallback(
    (event: React.KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault()
        close()
        return
      }
      if (event.key === 'ArrowDown') {
        event.preventDefault()
        setSelectedIndex((idx) =>
          items.length === 0 ? 0 : (idx + 1) % items.length
        )
        return
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault()
        setSelectedIndex((idx) =>
          items.length === 0 ? 0 : (idx - 1 + items.length) % items.length
        )
        return
      }
      if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
        event.preventDefault()
        const target = items[clampedIndex]
        if (target) selectItem(target)
      }
    },
    [clampedIndex, close, items, selectItem]
  )

  if (!isOpen) return null

  return (
    <div
      className="fixed inset-0 z-[10000] flex items-start justify-center bg-overlay-backdrop px-4 pt-[12vh] backdrop-blur-[4px]"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) close()
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="全局搜索与命令面板"
        className="w-full max-w-[580px] overflow-hidden rounded-xl border border-border-strong bg-surface shadow-surface-lg"
        onKeyDown={handleKeyDown}
      >
        <div className="flex items-center gap-2.5 border-b border-border px-3.5 py-2.5">
          <Icon name="search" size={15} className="shrink-0 text-text-muted" />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(event) => {
              const next = event.target.value
              setQuery(next)
              setSelectedIndex(0)
              if (!next.trim()) {
                searchSeqRef.current += 1
                setRemoteSessions(null)
                setWorkspaceFiles([])
                setSearching(false)
              }
            }}
            placeholder="搜索会话、工作区文件或 / 命令…"
            className="min-w-0 flex-1 bg-transparent text-[13.5px] text-text-primary outline-none placeholder:text-text-muted"
          />
          {searching ? (
            <span className="text-[11px] text-text-muted">搜索中…</span>
          ) : (
            <kbd className="rounded border border-border bg-surface-soft px-1.5 py-0.5 font-mono text-[10px] text-text-muted">
              ESC
            </kbd>
          )}
        </div>

        <div
          ref={listRef}
          className="max-h-[min(56vh,420px)] overflow-y-auto p-1.5"
        >
          {items.length === 0 ? (
            <div className="px-3 py-8 text-center text-[13px] text-text-muted">
              未找到匹配结果
            </div>
          ) : (
            items.map((item, index) => {
              const active = index === clampedIndex
              return (
                <button
                  key={item.id}
                  type="button"
                  data-palette-active={active ? 'true' : undefined}
                  className={cn(
                    'flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-[13px] transition-colors',
                    active
                      ? 'bg-surface-muted text-text-primary'
                      : 'text-text-secondary hover:bg-surface-muted/60 hover:text-text-primary'
                  )}
                  onMouseEnter={() => setSelectedIndex(index)}
                  onClick={() => selectItem(item)}
                >
                  {item.filePath ? (
                    <FileTypeBadge path={item.filePath} />
                  ) : (
                    <Icon
                      name={item.icon}
                      size={14}
                      className="shrink-0 text-text-muted"
                    />
                  )}
                  <span className="min-w-0 flex-1 truncate font-medium">
                    {item.title}
                  </span>
                  {item.subtitle ? (
                    <span className="max-w-[200px] shrink-0 truncate text-[11.5px] text-text-muted">
                      {item.subtitle}
                    </span>
                  ) : null}
                  {item.meta ? (
                    <span className="shrink-0 font-mono text-[11px] text-text-muted tabular-nums">
                      {item.meta}
                    </span>
                  ) : null}
                </button>
              )
            })
          )}
        </div>
      </div>
    </div>
  )
}

import { useEffect, useRef, useState } from 'react'
import { getHostBridge } from '../../lib/hostBridge'
import { cn } from '../../lib/utils'

interface WindowTitleBarProps {
  onNewConversation: () => void
  onOpenSearch: () => void
  onToggleSidebar: () => void
  onToggleDock: () => void
  onOpenPlugins: () => void
  onOpenSettings: () => void
}

interface MenuGroup {
  id: string
  label: string
  items: Array<{
    label: string
    shortcut?: string
    onSelect: () => void
  }>
}

export function WindowTitleBar({
  onNewConversation,
  onOpenSearch,
  onToggleSidebar,
  onToggleDock,
  onOpenPlugins,
  onOpenSettings,
}: WindowTitleBarProps) {
  const bridge = getHostBridge()
  const [openMenuId, setOpenMenuId] = useState<string | null>(null)
  const menuBarRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!openMenuId) return
    const handleMouseDown = (event: MouseEvent) => {
      if (menuBarRef.current?.contains(event.target as Node)) return
      setOpenMenuId(null)
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpenMenuId(null)
    }
    document.addEventListener('mousedown', handleMouseDown)
    document.addEventListener('keydown', handleKeyDown)
    return () => {
      document.removeEventListener('mousedown', handleMouseDown)
      document.removeEventListener('keydown', handleKeyDown)
    }
  }, [openMenuId])

  if (!bridge.isDesktopHost || !bridge.canControlWindow) {
    return null
  }

  const menus: MenuGroup[] = [
    {
      id: 'astrcode',
      label: 'AstrCode',
      items: [
        { label: 'New Conversation', onSelect: onNewConversation },
        { label: 'Plugins', onSelect: onOpenPlugins },
        { label: 'Settings', onSelect: onOpenSettings },
      ],
    },
    {
      id: 'workspace',
      label: 'Workspace',
      items: [
        {
          label: 'Search Sessions & Files',
          shortcut: 'Ctrl+K',
          onSelect: onOpenSearch,
        },
        {
          label: 'Toggle Workspace Panel',
          shortcut: 'Ctrl+\\',
          onSelect: onToggleDock,
        },
      ],
    },
    {
      id: 'view',
      label: 'View',
      items: [
        {
          label: 'Toggle Sidebar',
          shortcut: 'Ctrl+B',
          onSelect: onToggleSidebar,
        },
        {
          label: 'Toggle Workspace Panel',
          shortcut: 'Ctrl+\\',
          onSelect: onToggleDock,
        },
      ],
    },
    {
      id: 'window',
      label: 'Window',
      items: [
        { label: 'Minimize', onSelect: () => void bridge.minimizeWindow() },
        {
          label: 'Maximize / Restore',
          onSelect: () => void bridge.toggleMaximizeWindow(),
        },
        { label: 'Close', onSelect: () => void bridge.closeWindow() },
      ],
    },
  ]

  return (
    <div
      className="flex h-8 shrink-0 items-center justify-between border-b border-border bg-app-bg text-[12px] text-text-secondary select-none"
      onDoubleClick={(event) => {
        if ((event.target as HTMLElement).closest('button')) return
        void bridge.toggleMaximizeWindow()
      }}
    >
      <div ref={menuBarRef} className="relative flex h-full items-center pl-2">
        {menus.map((menu) => {
          const active = openMenuId === menu.id
          return (
            <div key={menu.id} className="relative">
              <button
                type="button"
                className={cn(
                  'h-6 rounded px-2 text-[12px] transition-colors',
                  active
                    ? 'bg-surface-muted text-text-primary'
                    : 'text-text-secondary hover:bg-surface-muted/70 hover:text-text-primary'
                )}
                onClick={() => setOpenMenuId(active ? null : menu.id)}
                onMouseEnter={() => {
                  if (openMenuId) setOpenMenuId(menu.id)
                }}
              >
                {menu.label}
              </button>
              {active ? (
                <div className="absolute left-0 top-7 z-[1000] min-w-[200px] rounded-lg border border-border-strong bg-surface p-1 shadow-surface-lg">
                  {menu.items.map((item) => (
                    <button
                      key={item.label}
                      type="button"
                      className="flex w-full items-center justify-between gap-4 rounded-md px-2.5 py-1.5 text-left text-[12px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
                      onClick={() => {
                        setOpenMenuId(null)
                        item.onSelect()
                      }}
                    >
                      <span>{item.label}</span>
                      {item.shortcut ? (
                        <span className="font-mono text-[10.5px] text-text-muted">
                          {item.shortcut}
                        </span>
                      ) : null}
                    </button>
                  ))}
                </div>
              ) : null}
            </div>
          )
        })}
      </div>

      <div className="h-full flex-1" data-tauri-drag-region />

      <div className="flex h-full shrink-0 items-center">
        <button
          type="button"
          aria-label="最小化"
          title="最小化"
          onClick={() => void bridge.minimizeWindow()}
          className="inline-flex h-full w-10 items-center justify-center text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
        >
          <svg
            width="10"
            height="10"
            viewBox="0 0 10 10"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.2"
          >
            <line x1="1" y1="5" x2="9" y2="5" />
          </svg>
        </button>
        <button
          type="button"
          aria-label="最大化或还原"
          title="最大化 / 还原"
          onClick={() => void bridge.toggleMaximizeWindow()}
          className="inline-flex h-full w-10 items-center justify-center text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
        >
          <svg
            width="10"
            height="10"
            viewBox="0 0 10 10"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.2"
          >
            <rect x="1.5" y="1.5" width="7" height="7" rx="0.5" />
          </svg>
        </button>
        <button
          type="button"
          aria-label="关闭窗口"
          title="关闭"
          onClick={() => void bridge.closeWindow()}
          className="inline-flex h-full w-10 items-center justify-center text-text-muted transition-colors hover:bg-danger hover:text-white"
        >
          <svg
            width="10"
            height="10"
            viewBox="0 0 10 10"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.2"
          >
            <line x1="2" y1="2" x2="8" y2="8" />
            <line x1="8" y1="2" x2="2" y2="8" />
          </svg>
        </button>
      </div>
    </div>
  )
}

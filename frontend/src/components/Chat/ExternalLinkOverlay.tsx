import { useCallback, useEffect, useLayoutEffect, useRef } from 'react'
import { useDismissOnOutsideClick } from '../../hooks/useDismissOnOutsideClick'
import { clampMenuPosition } from '../../lib/externalLinks'
import { useExternalLinkOverlayStore } from '../../store/externalLinkOverlay'
import { Icon, type IconName } from '../ui/Icon'

const ESTIMATED_MENU_WIDTH = 264
const ESTIMATED_MENU_HEIGHT = 176
const VIEWPORT_MARGIN = 10

interface LinkMenuItem {
  id: string
  icon: IconName
  label: string
  primary?: boolean
  onSelect: () => void
}

export default function ExternalLinkOverlay() {
  const hoveredLink = useExternalLinkOverlayStore((s) => s.hoveredLink)
  const contextMenu = useExternalLinkOverlayStore((s) => s.contextMenu)
  const feedback = useExternalLinkOverlayStore((s) => s.feedback)
  const closeContextMenu = useExternalLinkOverlayStore(
    (s) => s.closeContextMenu
  )
  const setHoveredLink = useExternalLinkOverlayStore((s) => s.setHoveredLink)
  const openExternalLink = useExternalLinkOverlayStore(
    (s) => s.openExternalLink
  )
  const copyLinkAddress = useExternalLinkOverlayStore((s) => s.copyLinkAddress)
  const copyMarkdownLink = useExternalLinkOverlayStore(
    (s) => s.copyMarkdownLink
  )

  const menuRef = useRef<HTMLDivElement | null>(null)

  useDismissOnOutsideClick(menuRef, Boolean(contextMenu), closeContextMenu)

  // Refine menu position after layout using actual measured dimensions to avoid viewport clipping.
  useLayoutEffect(() => {
    const el = menuRef.current
    if (!el || !contextMenu) return
    const rect = el.getBoundingClientRect()
    const pos = clampMenuPosition(
      contextMenu.x,
      contextMenu.y,
      rect.width,
      rect.height,
      window.innerWidth,
      window.innerHeight,
      VIEWPORT_MARGIN
    )
    el.style.left = `${pos.left}px`
    el.style.top = `${pos.top}px`
    el.focus({ preventScroll: true })
  }, [contextMenu])

  // Dismiss detached context menu or stale hover preview on scroll/resize/blur.
  useEffect(() => {
    if (!contextMenu && !hoveredLink) return
    const handleDismiss = () => {
      if (contextMenu) closeContextMenu()
      if (hoveredLink) setHoveredLink(null)
    }
    const handleScroll = (event: Event) => {
      if (
        contextMenu &&
        menuRef.current &&
        event.target instanceof Node &&
        menuRef.current.contains(event.target)
      ) {
        return
      }
      handleDismiss()
    }
    window.addEventListener('blur', handleDismiss)
    if (contextMenu) {
      window.addEventListener('resize', handleDismiss)
    }
    document.addEventListener('scroll', handleScroll, {
      capture: true,
      passive: true,
    })
    return () => {
      window.removeEventListener('blur', handleDismiss)
      if (contextMenu) {
        window.removeEventListener('resize', handleDismiss)
      }
      document.removeEventListener('scroll', handleScroll, true)
    }
  }, [closeContextMenu, contextMenu, hoveredLink, setHoveredLink])

  const handleMenuKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLDivElement>) => {
      const items = menuRef.current?.querySelectorAll<HTMLButtonElement>(
        'button[role="menuitem"]'
      )
      if (!items || items.length === 0) return

      const currentIndex = Array.from(items).findIndex(
        (item) => item === document.activeElement
      )
      if (event.key === 'ArrowDown') {
        event.preventDefault()
        const nextIndex =
          currentIndex < 0 ? 0 : (currentIndex + 1) % items.length
        items[nextIndex]?.focus()
      } else if (event.key === 'ArrowUp') {
        event.preventDefault()
        const nextIndex =
          currentIndex <= 0 ? items.length - 1 : currentIndex - 1
        items[nextIndex]?.focus()
      } else if (event.key === 'Home') {
        event.preventDefault()
        items[0]?.focus()
      } else if (event.key === 'End') {
        event.preventDefault()
        items[items.length - 1]?.focus()
      }
    },
    []
  )

  const initialPos = contextMenu
    ? clampMenuPosition(
        contextMenu.x,
        contextMenu.y,
        ESTIMATED_MENU_WIDTH,
        ESTIMATED_MENU_HEIGHT,
        typeof window === 'undefined' ? 1200 : window.innerWidth,
        typeof window === 'undefined' ? 800 : window.innerHeight,
        VIEWPORT_MARGIN
      )
    : null

  const showHoverPill = Boolean(hoveredLink && !contextMenu && !feedback)

  if (!contextMenu && !feedback && !showHoverPill) {
    return null
  }

  const menuItems: LinkMenuItem[] = contextMenu
    ? [
        {
          id: 'open',
          icon: contextMenu.link.kind === 'mailto' ? 'mail' : 'external-link',
          label:
            contextMenu.link.kind === 'mailto'
              ? '打开邮件客户端'
              : '在默认浏览器中打开',
          primary: true,
          onSelect: () => void openExternalLink(contextMenu.link),
        },
        {
          id: 'copy-url',
          icon: 'copy',
          label: '复制链接地址',
          onSelect: () => void copyLinkAddress(contextMenu.link),
        },
        {
          id: 'copy-md',
          icon: 'link',
          label: '复制 Markdown 链接',
          onSelect: () =>
            void copyMarkdownLink(contextMenu.link, contextMenu.label),
        },
      ]
    : []

  return (
    <>
      {contextMenu && initialPos && (
        <div
          ref={menuRef}
          role="menu"
          aria-label="外部链接操作"
          tabIndex={-1}
          onKeyDown={handleMenuKeyDown}
          onContextMenu={(event) => event.preventDefault()}
          className="link-overlay-enter fixed z-[110] w-[264px] max-w-[calc(100vw-20px)] overflow-hidden rounded-xl border border-border bg-surface shadow-surface-lg outline-none"
          style={{ left: initialPos.left, top: initialPos.top }}
        >
          <div className="border-b border-border bg-surface-soft/80 px-3 py-2">
            <div className="flex items-center gap-1.5">
              <Icon
                name={contextMenu.link.kind === 'mailto' ? 'mail' : 'globe'}
                size={12.5}
                className="shrink-0 text-accent"
              />
              <span className="min-w-0 flex-1 truncate text-[12px] font-semibold text-text-primary">
                {contextMenu.link.host}
              </span>
              <span className="shrink-0 rounded bg-surface-muted px-1.5 py-0.5 font-mono text-[10px] uppercase tracking-wider text-text-muted">
                {contextMenu.link.protocol}
              </span>
            </div>
            <div
              className="mt-0.5 truncate font-mono text-[11px] text-text-muted"
              title={contextMenu.link.href}
            >
              {contextMenu.link.href}
            </div>
          </div>

          <div className="py-1">
            {menuItems.map((item) => (
              <button
                key={item.id}
                type="button"
                role="menuitem"
                className={`flex w-full items-center gap-2.5 px-3 py-1.5 text-left text-[12.5px] transition-colors duration-100 hover:bg-surface-muted focus-visible:bg-surface-muted focus-visible:outline-none ${
                  item.primary
                    ? 'font-medium text-text-primary'
                    : 'text-text-secondary hover:text-text-primary focus-visible:text-text-primary'
                }`}
                onClick={() => {
                  closeContextMenu()
                  item.onSelect()
                }}
              >
                <Icon
                  name={item.icon}
                  size={13.5}
                  className={
                    item.primary
                      ? 'shrink-0 text-accent'
                      : 'shrink-0 text-text-muted'
                  }
                />
                <span>{item.label}</span>
              </button>
            ))}
          </div>
        </div>
      )}

      {feedback && (
        <div
          role="status"
          aria-live="polite"
          className={`link-overlay-enter pointer-events-none fixed bottom-3 left-3 z-[95] flex max-w-[min(520px,calc(100vw-24px))] items-center gap-2 rounded-lg border px-2.5 py-1.5 text-[12px] shadow-surface-lg backdrop-blur-md ${
            feedback.tone === 'error'
              ? 'border-danger/25 bg-surface/95 text-danger'
              : 'border-border bg-surface/95 text-text-primary'
          }`}
        >
          <Icon
            name={feedback.tone === 'error' ? 'close' : 'check'}
            size={13}
            className={
              feedback.tone === 'error'
                ? 'shrink-0 text-danger'
                : 'shrink-0 text-success'
            }
          />
          <span className="shrink-0 font-medium">{feedback.message}</span>
          {feedback.detail && (
            <>
              <span className="text-text-muted">·</span>
              <span className="min-w-0 truncate font-mono text-[11.5px] text-text-muted">
                {feedback.detail}
              </span>
            </>
          )}
        </div>
      )}

      {showHoverPill && hoveredLink && (
        <div
          aria-hidden="true"
          className="link-overlay-enter pointer-events-none fixed bottom-3 left-3 z-[90] flex max-w-[min(560px,calc(100vw-24px))] items-center gap-1.5 rounded-lg border border-border bg-surface/95 px-2.5 py-1 text-[12px] shadow-soft backdrop-blur-md"
        >
          <Icon
            name={hoveredLink.kind === 'mailto' ? 'mail' : 'globe'}
            size={12}
            className="shrink-0 text-text-muted"
          />
          {hoveredLink.protocol === 'http' && (
            <span className="shrink-0 font-mono text-[11px] text-warning">
              http://
            </span>
          )}
          <span className="shrink-0 font-medium text-text-primary">
            {hoveredLink.host}
          </span>
          {hoveredLink.pathHint && (
            <span className="min-w-0 truncate font-mono text-[11.5px] text-text-muted">
              {hoveredLink.pathHint}
            </span>
          )}
        </div>
      )}
    </>
  )
}

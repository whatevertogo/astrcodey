import { useEffect, useId, useRef, type ReactNode } from 'react'
import { createPortal } from 'react-dom'
import { cn } from '../../lib/utils'
import { IconButton } from './IconButton'

interface DrawerProps {
  open: boolean
  title: string
  subtitle?: string
  onClose: () => void
  widthClassName?: string
  footer?: ReactNode
  children: ReactNode
}

export function Drawer({
  open,
  title,
  subtitle,
  onClose,
  widthClassName = 'w-[520px]',
  footer,
  children,
}: DrawerProps) {
  const titleId = useId()
  const panelRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        onClose()
      }
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [open, onClose])

  useEffect(() => {
    if (open) {
      panelRef.current?.focus()
    }
  }, [open])

  if (!open) {
    return null
  }

  const drawerContent = (
    <div
      className="fixed inset-0 z-[10000] flex justify-end bg-overlay-backdrop backdrop-blur-[6px]"
      role="presentation"
      onClick={(event) => {
        if (event.target === event.currentTarget) {
          onClose()
        }
      }}
    >
      <div
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
        className={cn(
          'flex h-full max-w-[100vw] flex-col border-l border-border bg-surface shadow-surface-lg outline-none',
          widthClassName
        )}
        onClick={(event) => event.stopPropagation()}
      >
        <header className="flex shrink-0 items-start justify-between gap-3 border-b border-border bg-surface px-6 py-4">
          <div className="min-w-0">
            <h2
              id={titleId}
              className="truncate text-[16px] font-semibold text-text-primary"
            >
              {title}
            </h2>
            {subtitle && (
              <p className="mt-1 truncate text-[13px] text-text-secondary">
                {subtitle}
              </p>
            )}
          </div>
          <IconButton icon="close" label="关闭抽屉" onClick={onClose} />
        </header>

        <div className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
          {children}
        </div>

        {footer && (
          <footer className="shrink-0 border-t border-border bg-surface-soft px-6 py-3.5">
            {footer}
          </footer>
        )}
      </div>
    </div>
  )

  return typeof document !== 'undefined'
    ? createPortal(drawerContent, document.body)
    : drawerContent
}

import { useEffect, useRef, useState } from 'react'
import * as api from '../../services/api'
import type { WorkspaceSearchItemDto } from '../../services/generated'
import { cn } from '../../lib/utils'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon } from '../ui/Icon'

interface FileQuickPickerProps {
  sessionId: string
  open: boolean
  onClose: () => void
  onSelectFile: (path: string) => void
}

export function FileQuickPicker({
  sessionId,
  open,
  onClose,
  onSelectFile,
}: FileQuickPickerProps) {
  const [query, setQuery] = useState('')
  const [items, setItems] = useState<WorkspaceSearchItemDto[]>([])
  const [loading, setLoading] = useState(false)
  const [selectedIndex, setSelectedIndex] = useState(0)
  const inputRef = useRef<HTMLInputElement>(null)
  const seqRef = useRef(0)

  const [prevOpen, setPrevOpen] = useState(open)
  if (prevOpen !== open) {
    setPrevOpen(open)
    if (open) {
      setQuery('')
      setSelectedIndex(0)
    }
  }

  useEffect(() => {
    if (!open) return
    requestAnimationFrame(() => inputRef.current?.focus())
  }, [open])

  useEffect(() => {
    if (!open) return
    const seq = ++seqRef.current
    const timer = window.setTimeout(() => {
      setLoading(true)
      api
        .searchWorkspaceFiles(sessionId, query, 40)
        .then((res) => {
          if (seqRef.current !== seq) return
          setItems(res.items)
        })
        .catch(() => {
          if (seqRef.current !== seq) return
          setItems([])
        })
        .finally(() => {
          if (seqRef.current === seq) setLoading(false)
        })
    }, 140)
    return () => window.clearTimeout(timer)
  }, [open, query, sessionId])

  if (!open) return null

  const clamped =
    items.length === 0 ? 0 : Math.min(selectedIndex, items.length - 1)

  return (
    <div
      className="fixed inset-0 z-[10000] flex items-start justify-center bg-overlay-backdrop px-4 pt-[12vh] backdrop-blur-[4px]"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose()
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="打开工作区文件"
        className="w-full max-w-[520px] overflow-hidden rounded-xl border border-border-strong bg-surface shadow-surface-lg"
        onKeyDown={(event) => {
          if (event.key === 'Escape') {
            event.preventDefault()
            onClose()
          } else if (event.key === 'ArrowDown') {
            event.preventDefault()
            setSelectedIndex((i) => (items.length ? (i + 1) % items.length : 0))
          } else if (event.key === 'ArrowUp') {
            event.preventDefault()
            setSelectedIndex((i) =>
              items.length ? (i - 1 + items.length) % items.length : 0
            )
          } else if (event.key === 'Enter' && items[clamped]) {
            event.preventDefault()
            onSelectFile(items[clamped].path)
            onClose()
          }
        }}
      >
        <div className="flex items-center gap-2 border-b border-border px-3 py-2">
          <Icon name="search" size={14} className="shrink-0 text-text-muted" />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(event) => {
              setQuery(event.target.value)
              setSelectedIndex(0)
            }}
            placeholder="输入文件名或路径打开…"
            className="min-w-0 flex-1 bg-transparent text-[13px] text-text-primary outline-none placeholder:text-text-muted"
          />
          {loading ? (
            <span className="text-[11px] text-text-muted">搜索中…</span>
          ) : null}
        </div>

        <div className="max-h-[360px] overflow-y-auto p-1.5">
          {items.length === 0 ? (
            <div className="px-3 py-6 text-center text-[12.5px] text-text-muted">
              {loading ? '正在检索工作区文件…' : '未找到匹配文件'}
            </div>
          ) : (
            items.map((item, index) => (
              <button
                key={item.path}
                type="button"
                className={cn(
                  'flex w-full items-center gap-2 rounded-md px-2.5 py-1.5 text-left text-[12.5px] transition-colors',
                  index === clamped
                    ? 'bg-surface-muted text-text-primary'
                    : 'text-text-secondary hover:bg-surface-muted/60 hover:text-text-primary'
                )}
                onMouseEnter={() => setSelectedIndex(index)}
                onClick={() => {
                  onSelectFile(item.path)
                  onClose()
                }}
              >
                <FileTypeBadge path={item.path} />
                <span className="shrink-0 font-medium">{item.name}</span>
                <span className="min-w-0 flex-1 truncate font-mono text-[11.5px] text-text-muted">
                  {item.path}
                </span>
              </button>
            ))
          )}
        </div>
      </div>
    </div>
  )
}

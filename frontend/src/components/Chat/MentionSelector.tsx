import { useCompletionListNavigation } from '../../hooks/useCompletionListNavigation'
import type { WorkspaceSearchItemDto } from '../../services/generated'
import { cn } from '../../lib/utils'
import { FileTypeBadge } from '../ui/FileTypeBadge'

interface MentionSelectorProps {
  visible: boolean
  items: WorkspaceSearchItemDto[]
  loading: boolean
  truncated: boolean
  onSelect: (item: WorkspaceSearchItemDto) => void
  onClose: () => void
}

export default function MentionSelector({
  visible,
  items,
  loading,
  truncated,
  onSelect,
  onClose,
}: MentionSelectorProps) {
  const { panelRef, selectedIndex, setSelectedIndex } =
    useCompletionListNavigation({
      visible,
      items,
      onSelect,
      onClose,
    })

  if (!visible) return null

  return (
    <div
      className="absolute bottom-[calc(100%+8px)] left-0 z-[9999] max-h-[280px] w-full overflow-y-auto rounded-xl border border-border-strong bg-surface p-1.5 shadow-surface-lg"
      ref={panelRef}
      onMouseDown={(e) => e.preventDefault()}
      role="listbox"
      aria-label="引用工作区文件"
    >
      {loading && items.length === 0 ? (
        <div className="flex items-center justify-center py-4 text-xs text-text-muted">
          正在检索文件…
        </div>
      ) : items.length === 0 ? (
        <div className="px-3 py-2 text-xs text-text-muted">未找到匹配文件</div>
      ) : (
        <>
          {items.map((item, index) => (
            <button
              key={item.path}
              type="button"
              role="option"
              aria-selected={index === selectedIndex}
              data-index={index}
              onMouseEnter={() => setSelectedIndex(index)}
              onClick={() => onSelect(item)}
              className={cn(
                'flex h-8 w-full cursor-pointer items-center gap-2 rounded-lg px-2.5 text-left text-[12.5px] transition-colors',
                index === selectedIndex
                  ? 'bg-surface-muted font-medium text-text-primary'
                  : 'text-text-secondary hover:bg-surface-muted/65 hover:text-text-primary'
              )}
            >
              <FileTypeBadge path={item.path} />
              <span className="shrink-0">{item.name}</span>
              <span className="min-w-0 flex-1 truncate font-mono text-[11.5px] text-text-muted">
                {item.path}
              </span>
            </button>
          ))}
          {truncated ? (
            <div className="px-2.5 py-1 text-[11px] text-text-muted">
              结果已截断，请继续输入缩小范围
            </div>
          ) : null}
        </>
      )}
    </div>
  )
}

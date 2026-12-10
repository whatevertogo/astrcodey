import { cn } from '../../lib/utils'
import {
  basenameOf,
  normalizeWorkspaceRelativePath,
} from '../../lib/workspacePaths'
import { useAppStore } from '../../store/conversation'
import { useWorkspaceStore } from '../../store/workspace'
import { FileTypeBadge } from './FileTypeBadge'

interface FileChipProps {
  path: string
  label?: string
  lineStart?: number
  lineEnd?: number
  openDiff?: boolean
  className?: string
  compact?: boolean
}

export function FileChip({
  path,
  label,
  lineStart,
  lineEnd,
  openDiff = false,
  className,
  compact = false,
}: FileChipProps) {
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const workingDir = useAppStore((s) => s.workingDir)
  const openFile = useWorkspaceStore((s) => s.openFile)
  const openDiffView = useWorkspaceStore((s) => s.openDiff)

  const relativePath = normalizeWorkspaceRelativePath(path, workingDir)
  const display = label ?? basenameOf(relativePath ?? path)
  const rangeLabel =
    lineStart != null
      ? lineEnd != null && lineEnd > lineStart
        ? `#L${lineStart}-${lineEnd}`
        : `#L${lineStart}`
      : null

  const canOpen = Boolean(activeSessionId && relativePath)

  const handleClick = (event: React.MouseEvent) => {
    event.preventDefault()
    event.stopPropagation()
    if (!activeSessionId || !relativePath) return
    if (openDiff) {
      void openDiffView(activeSessionId, relativePath)
    } else {
      void openFile(activeSessionId, relativePath, { lineStart, lineEnd })
    }
  }

  return (
    <button
      type="button"
      onClick={handleClick}
      disabled={!canOpen}
      title={relativePath ?? path}
      className={cn(
        'inline-flex max-w-full items-center gap-1 align-baseline rounded border border-border/80 bg-surface-soft/90 px-1.5 py-px font-mono text-[12px] leading-snug text-text-primary transition-colors',
        canOpen
          ? 'cursor-pointer hover:border-border-strong hover:bg-surface-muted'
          : 'cursor-default opacity-80',
        compact &&
          'border-transparent bg-transparent px-1 py-0 hover:bg-surface-muted/80',
        className
      )}
    >
      <FileTypeBadge path={relativePath ?? path} />
      <span className="min-w-0 truncate">{display}</span>
      {rangeLabel ? (
        <span className="shrink-0 text-[11px] text-text-muted">
          {rangeLabel}
        </span>
      ) : null}
    </button>
  )
}

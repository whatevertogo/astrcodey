import { memo, useState } from 'react'
import type { ConversationBlock } from '../../services/types'
import { useElapsedSeconds } from '../../hooks/useElapsedSeconds'
import { cn } from '../../lib/utils'
import { Icon } from '../ui/Icon'

interface CompactSummaryCardProps {
  block: Extract<ConversationBlock, { kind: 'compactSummary' }>
}

function triggerLabel(trigger: string): string {
  switch (trigger) {
    case 'manual_command':
      return '手动'
    case 'auto_threshold':
      return '自动'
    case 'reactive_prompt_too_long':
      return '超限补救'
    default:
      return trigger
  }
}

export const CompactingNotice = memo(function CompactingNotice({
  manual,
}: {
  manual: boolean
}) {
  const elapsed = useElapsedSeconds(true)

  return (
    <div
      className="space-y-4 py-1 animate-message-enter motion-reduce:animate-none"
      role="status"
      aria-live="polite"
    >
      {manual ? (
        <div className="flex justify-end">
          <span className="inline-flex items-center gap-1.5 rounded-full border border-user-bubble-border bg-user-bubble px-3 py-1 text-[12.5px] font-medium text-text-secondary">
            <Icon name="compact" size={13} className="text-text-muted" />
            <span className="font-mono">compact</span>
          </span>
        </div>
      ) : null}

      <div className="flex items-center gap-2 py-1 text-[13.5px] leading-relaxed">
        <Icon
          name="compact"
          size={14}
          className="shrink-0 text-text-muted/80 motion-safe:animate-pulse"
        />
        <span className="text-shimmer font-normal tracking-[0.01em]">
          正在压缩上下文
        </span>
        {elapsed >= 2 ? (
          <span className="font-mono text-[11.5px] tabular-nums text-text-muted/65">
            {elapsed}s
          </span>
        ) : null}
      </div>
    </div>
  )
})

function CompactSummaryCard({ block }: CompactSummaryCardProps) {
  const [expanded, setExpanded] = useState(false)
  const trimmedSummary = block.summary.trim()
  const lines = trimmedSummary ? trimmedSummary.split('\n') : []
  const previewText = lines.slice(0, 2).join('\n')
  const hasExpandableDetail = lines.length > 2 || Boolean(block.transcriptPath)
  const savedPercent =
    block.preTokens > 0 && block.postTokens < block.preTokens
      ? Math.round(
          ((block.preTokens - block.postTokens) / block.preTokens) * 100
        )
      : null

  return (
    <div className="rounded-xl border border-border/80 bg-surface-soft/55 px-4 py-3 transition-colors">
      <button
        type="button"
        className={cn(
          'flex w-full items-center gap-2 text-left text-[12.5px]',
          hasExpandableDetail ? 'cursor-pointer' : 'cursor-default'
        )}
        aria-expanded={hasExpandableDetail ? expanded : undefined}
        onClick={() => {
          if (hasExpandableDetail) setExpanded((current) => !current)
        }}
      >
        <Icon name="compact" size={14} className="shrink-0 text-text-muted" />
        <span className="font-medium text-text-secondary">已压缩上下文</span>
        <span className="text-text-muted/70">
          · {triggerLabel(block.trigger)}
        </span>
        <span className="ml-auto shrink-0 font-mono text-[11px] tabular-nums text-text-muted">
          {block.preTokens.toLocaleString()} &rarr;{' '}
          {block.postTokens.toLocaleString()} tokens
          {savedPercent !== null && savedPercent > 0 ? (
            <span className="text-text-secondary"> (-{savedPercent}%)</span>
          ) : null}
        </span>
        {hasExpandableDetail ? (
          <span
            className={cn(
              'inline-flex h-4 w-4 shrink-0 items-center justify-center text-text-muted/80 transition-transform duration-150',
              expanded && 'rotate-90'
            )}
          >
            <Icon name="chevron-right" size={13} />
          </span>
        ) : null}
      </button>

      {trimmedSummary ? (
        <div
          className={cn(
            'mt-2.5 border-l border-border/80 pl-3 whitespace-pre-wrap text-[12.5px] leading-relaxed text-text-secondary',
            hasExpandableDetail && 'cursor-pointer',
            !expanded && lines.length > 2 && 'line-clamp-2 text-text-muted'
          )}
          onClick={() => {
            if (hasExpandableDetail) setExpanded((current) => !current)
          }}
        >
          {expanded ? trimmedSummary : previewText}
        </div>
      ) : null}

      {expanded && block.transcriptPath ? (
        <div className="mt-2 truncate pl-3 font-mono text-[11px] text-text-muted/80">
          {block.transcriptPath}
        </div>
      ) : null}
    </div>
  )
}

export default memo(CompactSummaryCard)

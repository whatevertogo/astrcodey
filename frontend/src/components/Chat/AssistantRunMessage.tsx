import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import {
  useElapsedSeconds,
  runningElapsedLabel,
} from '../../hooks/useElapsedSeconds'
import { ghostIconButton } from '../../lib/styles'
import { cn } from '../../lib/utils'
import { toolCallHasError, toolCallIsTerminal } from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { useWorkspaceStore } from '../../store/workspace'
import { normalizeWorkspaceRelativePath } from '../../lib/workspacePaths'
import { Icon } from '../ui/Icon'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { resolveWorkbenchIcon } from '../Workbench/resolveWorkbenchIcon'
import { AssistantMessageContent } from './AssistantMessage'
import { MarkdownContent, StreamingMarkdown } from './MarkdownContent'
import ToolCallBlock from './ToolCallBlock'
import { AskUserCard } from './tools/AskUserCard'
import { toolArgs } from './tools/helpers'
import { GuardedDetails } from './tools/shared'
import {
  activityGroupSummary,
  assistantRunCompletedReply,
  assistantRunCopyText,
  buildAssistantRunModel,
  collectResolvedWorkbenchViews,
  durationSecondsFor,
  groupProcessEntries,
  resolveToolWorkbenchView,
  type AssistantLikeBlock,
  type ProcessEntry,
  type ProcessTimelineNode,
  type ResolvedToolWorkbenchView,
  type ToolActivity,
  processSummaryTitle,
} from './assistantRunModel'
import { isPendingAskUser } from './tools/askUser'

interface AssistantRunMessageProps {
  blocks: AssistantLikeBlock[]
  actionBlocks: AssistantLikeBlock[] | null
  sessionId: string | null
}

function AssistantRunActions({
  copyText,
  sessionId,
  storageSeq,
}: {
  copyText: string
  sessionId: string | null
  storageSeq?: number
}) {
  const forkSession = useAppStore((state) => state.forkSession)
  const [copied, setCopied] = useState(false)
  const resetTimerRef = useRef<number | null>(null)

  useEffect(
    () => () => {
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current)
        resetTimerRef.current = null
      }
    },
    []
  )

  const handleCopy = useCallback(async () => {
    try {
      await navigator.clipboard.writeText(copyText)
      setCopied(true)
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current)
      }
      resetTimerRef.current = window.setTimeout(() => {
        resetTimerRef.current = null
        setCopied(false)
      }, 2000)
    } catch {
      // Clipboard API may be unavailable or denied in restricted contexts.
    }
  }, [copyText])

  return (
    <div
      className="flex min-h-8 items-center gap-1 pt-1 text-text-muted opacity-60 transition-opacity duration-150 hover:opacity-100 focus-within:opacity-100 motion-reduce:transition-none"
      role="group"
      aria-label="Turn 操作"
    >
      <button
        type="button"
        className={cn(
          ghostIconButton,
          'h-7 gap-1.5 rounded-md px-2 text-[12px] font-medium'
        )}
        onClick={() => void handleCopy()}
        aria-label={copied ? '已复制' : '复制此 Turn'}
      >
        <Icon name="copy" size={15} />
        {copied ? '已复制' : '复制'}
      </button>
      {sessionId && storageSeq != null ? (
        <button
          type="button"
          className={cn(
            ghostIconButton,
            'h-7 gap-1.5 rounded-md px-2 text-[12px] font-medium'
          )}
          onClick={() => void forkSession(sessionId, storageSeq)}
          aria-label="从此 Turn 分叉"
        >
          <Icon name="branch" size={15} />
          分叉
        </button>
      ) : null}
      <span className="sr-only" aria-live="polite">
        {copied ? '已复制' : ''}
      </span>
    </div>
  )
}

function InlineActionTrigger({
  className,
  title,
  ariaLabel,
  onActivate,
  children,
}: {
  className?: string
  title?: string
  ariaLabel?: string
  onActivate: () => void
  children: ReactNode
}) {
  return (
    <span
      role="button"
      tabIndex={0}
      className={className}
      title={title}
      aria-label={ariaLabel ?? title}
      onClick={(event) => {
        event.preventDefault()
        event.stopPropagation()
        onActivate()
      }}
      onKeyDown={(event) => {
        if (event.key !== 'Enter' && event.key !== ' ') return
        event.preventDefault()
        event.stopPropagation()
        onActivate()
      }}
    >
      {children}
    </span>
  )
}

function toolNeedsAttention(block: ToolActivity['block']) {
  if (toolCallIsTerminal(block.status)) return false
  return block.approval != null || isPendingAskUser(block)
}

function ActivitySummaryContent({
  activity,
  sessionId,
  resolvedWorkbenchView,
  onOpenWorkbenchView,
}: {
  activity: ToolActivity
  sessionId: string | null
  resolvedWorkbenchView: ResolvedToolWorkbenchView | null
  onOpenWorkbenchView: () => void
}) {
  const streaming = activity.block.status === 'running'
  const elapsed = useElapsedSeconds(streaming && activity.kind === 'command')
  const workingDir = useAppStore((s) => s.workingDir)
  const openFile = useWorkspaceStore((s) => s.openFile)
  const openDiff = useWorkspaceStore((s) => s.openDiff)
  const showFileBadge =
    Boolean(activity.fullPath) &&
    (activity.kind === 'read' ||
      activity.kind === 'edited' ||
      activity.kind === 'created')
  const relPath =
    showFileBadge && activity.fullPath
      ? normalizeWorkspaceRelativePath(activity.fullPath, workingDir)
      : null
  const runtimeDetail =
    activity.kind === 'command' && streaming
      ? runningElapsedLabel(elapsed, 'en')
      : activity.detail
  const displayLabel =
    resolvedWorkbenchView?.label ??
    (activity.label && activity.label !== activity.toolName
      ? activity.label
      : '')

  return (
    <span className="flex min-w-0 flex-1 flex-wrap items-center gap-x-1.5 gap-y-0.5 text-[12.5px] leading-snug">
      <span className="shrink-0 font-mono text-[12px] text-text-muted">
        {activity.toolName}
      </span>
      {resolvedWorkbenchView ? (
        <Icon
          name={resolveWorkbenchIcon(resolvedWorkbenchView.view.icon)}
          size={12}
          className="shrink-0 text-text-muted"
        />
      ) : showFileBadge && activity.fullPath ? (
        <FileTypeBadge path={activity.fullPath} />
      ) : null}
      {displayLabel ? (
        resolvedWorkbenchView && sessionId ? (
          <InlineActionTrigger
            className={cn(
              'inline-flex min-w-0 items-center gap-1 rounded px-0.5 transition-colors hover:bg-surface-muted hover:underline',
              toolCallHasError(activity.block.status)
                ? 'text-danger'
                : 'text-text-secondary group-hover/row:text-text-primary'
            )}
            title={`在右侧打开 ${resolvedWorkbenchView.view.title}`}
            onActivate={onOpenWorkbenchView}
          >
            <span className="truncate">{displayLabel}</span>
            <Icon
              name="panel-right"
              size={11}
              className="shrink-0 text-text-muted/75 opacity-70 transition-opacity group-hover/row:opacity-100"
            />
          </InlineActionTrigger>
        ) : relPath && sessionId ? (
          <InlineActionTrigger
            className={cn(
              'min-w-0 truncate rounded px-0.5 transition-colors hover:bg-surface-muted hover:underline',
              toolCallHasError(activity.block.status)
                ? 'text-danger'
                : 'text-text-secondary group-hover/row:text-text-primary'
            )}
            title={`在右侧打开 ${relPath}`}
            onActivate={() => {
              if (activity.kind === 'edited') {
                void openDiff(sessionId, relPath)
              } else {
                void openFile(sessionId, relPath, {
                  lineStart: activity.lineStart,
                  lineEnd: activity.lineEnd,
                })
              }
            }}
          >
            {displayLabel}
          </InlineActionTrigger>
        ) : (
          <span
            className={cn(
              'min-w-0 truncate',
              toolCallHasError(activity.block.status)
                ? 'text-danger'
                : 'text-text-secondary group-hover/row:text-text-primary'
            )}
            title={activity.fullPath ?? displayLabel}
          >
            {displayLabel}
          </span>
        )
      ) : null}
      {activity.lineRange ? (
        <span className="shrink-0 font-mono text-[11.5px] text-text-muted">
          {activity.lineRange}
        </span>
      ) : null}
      {activity.insertions != null ? (
        <span className="shrink-0 font-mono text-[11.5px] text-success">
          +{activity.insertions}
        </span>
      ) : null}
      {activity.deletions != null ? (
        <span className="shrink-0 font-mono text-[11.5px] text-danger">
          -{activity.deletions}
        </span>
      ) : null}
      {activity.exitStatus ? (
        <span className="shrink-0 text-[12px] text-danger/90">
          · {activity.exitStatus}
        </span>
      ) : null}
      {runtimeDetail ? (
        <span className="shrink-0 text-[11.5px] text-text-muted/85">
          · {runtimeDetail}
        </span>
      ) : null}
      {streaming ? (
        <span className="h-1.5 w-1.5 shrink-0 animate-pulse rounded-full bg-accent" />
      ) : null}
    </span>
  )
}

function ActivityToolRow({
  activity,
  sessionId,
}: {
  activity: ToolActivity
  sessionId: string | null
}) {
  const extensions = useAppStore((s) => s.extensions)
  const openExtensionDockTab = useWorkspaceStore((s) => s.openExtensionDockTab)
  const resolvedWorkbenchView = resolveToolWorkbenchView(
    extensions,
    activity.workbenchView
  )
  const handleOpenWorkbenchView = () => {
    if (!sessionId || !resolvedWorkbenchView) return
    openExtensionDockTab(
      sessionId,
      resolvedWorkbenchView.extensionId,
      resolvedWorkbenchView.view.id,
      resolvedWorkbenchView.view.title,
      resolvedWorkbenchView.view.icon
    )
  }

  return (
    <ToolCallBlock
      block={activity.block}
      sessionId={sessionId}
      summaryContent={
        <ActivitySummaryContent
          activity={activity}
          sessionId={sessionId}
          resolvedWorkbenchView={resolvedWorkbenchView}
          onOpenWorkbenchView={handleOpenWorkbenchView}
        />
      }
      headerAction={
        resolvedWorkbenchView && sessionId ? (
          <button
            type="button"
            className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
            onClick={handleOpenWorkbenchView}
            title={`在右侧打开 ${resolvedWorkbenchView.view.title}`}
          >
            <Icon name="panel-right" size={11} />
            <span>在右侧打开</span>
          </button>
        ) : null
      }
    />
  )
}

function ToolGroupNode({
  node,
  sessionId,
  forceOpen,
}: {
  node: Extract<ProcessTimelineNode, { type: 'toolGroup' }>
  sessionId: string | null
  forceOpen: boolean
}) {
  const [groupOpen, setGroupOpen] = useState(true)
  const open = forceOpen || groupOpen

  return (
    <GuardedDetails
      className="group/sub bg-transparent"
      open={open}
      forceOpen={forceOpen}
      onOpenChange={setGroupOpen}
    >
      <summary className="inline-flex max-w-full cursor-pointer list-none items-center gap-1.5 rounded-md px-1.5 py-0.5 text-[12.5px] text-text-secondary select-none transition-colors hover:text-text-primary [&::-webkit-details-marker]:hidden">
        <span className={cn('truncate', node.hasError && 'text-danger')}>
          {node.summary}
        </span>
        <span className="inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center text-text-muted transition-transform duration-150 group-open/sub:rotate-90">
          <Icon name="chevron-right" size={13} />
        </span>
      </summary>
      {open ? (
        <div className="mt-0.5 space-y-px pl-2">
          {node.activities.map((activity) => (
            <ActivityToolRow
              key={activity.block.id}
              activity={activity}
              sessionId={sessionId}
            />
          ))}
        </div>
      ) : null}
    </GuardedDetails>
  )
}

function ProcessSummary({
  title,
  entries,
  sessionId,
  hasFollowingContent,
  forceOpen,
}: {
  title: string
  entries: ProcessEntry[]
  sessionId: string | null
  hasFollowingContent: boolean
  forceOpen: boolean
}) {
  const [userOpen, setUserOpen] = useState(false)
  const extensions = useAppStore((s) => s.extensions)
  const openExtensionDockTab = useWorkspaceStore((s) => s.openExtensionDockTab)
  if (entries.length === 0) return null
  const open = forceOpen || userOpen
  const hasError = entries.some(
    (entry) =>
      entry.type === 'tool' && toolCallHasError(entry.activity.block.status)
  )
  const toolActivities = entries
    .filter(
      (entry): entry is Extract<ProcessEntry, { type: 'tool' }> =>
        entry.type === 'tool'
    )
    .map((entry) => entry.activity)
  const collapsedWorkbenchViews =
    !open && sessionId
      ? collectResolvedWorkbenchViews(toolActivities, extensions)
      : []
  const lastEntry = entries[entries.length - 1]
  const summaryPreview =
    toolActivities.length > 0
      ? activityGroupSummary(toolActivities)
      : lastEntry.type === 'thinking' && lastEntry.entry.streaming
        ? '正在思考'
        : '思考过程'
  const timelineNodes = open ? groupProcessEntries(entries) : []

  return (
    <GuardedDetails
      className={cn(
        'group bg-transparent border-none rounded-none overflow-visible',
        hasFollowingContent ? 'mb-2.5' : 'my-2'
      )}
      open={open}
      forceOpen={forceOpen}
      onOpenChange={setUserOpen}
    >
      <summary className="inline-flex max-w-full cursor-pointer list-none items-center gap-1.5 rounded-md py-0.5 text-[13px] font-medium leading-relaxed text-text-muted select-none transition-colors duration-150 hover:text-text-secondary [&::-webkit-details-marker]:hidden">
        <span className={cn('shrink-0', hasError && 'text-danger')}>
          {hasError ? '处理失败' : title}
        </span>
        {!open && summaryPreview ? (
          <span className="min-w-0 truncate font-mono text-[12px] font-normal text-text-muted/80">
            · {summaryPreview}
          </span>
        ) : null}
        <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center text-text-muted/80 transition-transform duration-150 ease-out group-open:rotate-90">
          <Icon name="chevron-right" size={14} />
        </span>
        {sessionId && collapsedWorkbenchViews.length > 0
          ? collapsedWorkbenchViews.map((item) => (
              <InlineActionTrigger
                key={`${item.extensionId}:${item.view.id}`}
                className="inline-flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[12px] font-normal text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
                title={`在右侧打开 ${item.view.title}`}
                onActivate={() =>
                  openExtensionDockTab(
                    sessionId,
                    item.extensionId,
                    item.view.id,
                    item.view.title,
                    item.view.icon
                  )
                }
              >
                <Icon
                  name={resolveWorkbenchIcon(item.view.icon)}
                  size={12}
                  className="shrink-0 text-text-muted"
                />
                <span className="max-w-[180px] truncate">{item.label}</span>
                <Icon
                  name="panel-right"
                  size={11}
                  className="shrink-0 text-text-muted/75"
                />
              </InlineActionTrigger>
            ))
          : null}
      </summary>

      {open ? (
        <div className="mt-1 min-w-0 space-y-1.5 border-l border-border/80 pb-0.5 pl-2.5">
          {timelineNodes.map((node) => {
            if (node.type === 'thinking') {
              return (
                <div
                  key={node.id}
                  className="prose-chat px-1.5 py-0.5 text-[13px] leading-relaxed text-text-secondary"
                >
                  {node.entry.streaming ? (
                    <StreamingMarkdown
                      text={node.entry.text}
                      cacheKey={`${node.entry.blockId}:run-thinking`}
                    />
                  ) : (
                    <MarkdownContent text={node.entry.text} />
                  )}
                </div>
              )
            }

            return (
              <ToolGroupNode
                key={node.id}
                node={node}
                sessionId={sessionId}
                forceOpen={node.activities.some((activity) =>
                  toolNeedsAttention(activity.block)
                )}
              />
            )
          })}
        </div>
      ) : null}
    </GuardedDetails>
  )
}

function entriesNeedAttention(entries: readonly ProcessEntry[]): boolean {
  return entries.some(
    (entry) => entry.type === 'tool' && toolNeedsAttention(entry.activity.block)
  )
}

function entriesSummaryMetrics(entries: readonly ProcessEntry[]): {
  hasStreamingWork: boolean
  durationSeconds: number
} {
  let hasStreamingWork = false
  let durationSeconds = 0
  for (const entry of entries) {
    if (entry.type === 'thinking') {
      if (entry.entry.streaming) hasStreamingWork = true
      continue
    }
    if (!toolCallIsTerminal(entry.activity.block.status)) {
      hasStreamingWork = true
    }
    durationSeconds += durationSecondsFor(entry.activity)
  }
  return { hasStreamingWork, durationSeconds }
}

function isPendingAskUserEntry(entry: ProcessEntry): boolean {
  return entry.type === 'tool' && isPendingAskUser(entry.activity.block)
}

/// 待回答的 askUser 问题：从 process 折叠中提取出来，直接渲染在消息流里。
/// 完成后（block 不再 streaming）自然回到 process 折叠中显示结果。
function PendingAskUserPrompts({
  entries,
  sessionId,
}: {
  entries: Extract<ProcessEntry, { type: 'tool' }>[]
  sessionId: string | null
}) {
  const askUserEntries = entries.filter(isPendingAskUserEntry)
  if (askUserEntries.length === 0) return null

  return (
    <div className="space-y-2">
      {askUserEntries.map((entry) => (
        <div
          key={entry.id}
          className="rounded-lg border border-accent/30 bg-accent/5 p-3"
        >
          <AskUserCard
            block={entry.activity.block}
            sessionId={sessionId}
            args={toolArgs(entry.activity.block)}
          />
        </div>
      ))}
    </div>
  )
}

function AssistantRunMessage({
  blocks,
  actionBlocks,
  sessionId,
}: AssistantRunMessageProps) {
  const runModel = buildAssistantRunModel(blocks)
  const completedReply = actionBlocks
    ? assistantRunCompletedReply(actionBlocks)
    : null
  const copyText =
    completedReply && actionBlocks ? assistantRunCopyText(actionBlocks) : ''

  return (
    <div className="flex items-start animate-message-enter motion-reduce:animate-none">
      <div className="min-w-0 flex-1 pt-0.5">
        <div className="relative min-w-0 max-w-full wrap-anywhere bg-transparent py-2 text-text-primary prose-chat">
          {runModel.segments.map((segment, index) => {
            if (segment.type === 'content') {
              return (
                <AssistantMessageContent
                  key={segment.id}
                  block={segment.block}
                  reasoningText={segment.block.reasoningContent ?? null}
                />
              )
            }

            const nextSegment = runModel.segments[index + 1]
            const pendingAskUser = segment.entries.filter(
              isPendingAskUserEntry
            ) as Extract<ProcessEntry, { type: 'tool' }>[]
            const remainingEntries = segment.entries.filter(
              (entry) => !isPendingAskUserEntry(entry)
            )
            const forceOpen = entriesNeedAttention(remainingEntries)

            return (
              <div key={segment.id} className="space-y-2">
                <PendingAskUserPrompts
                  entries={pendingAskUser}
                  sessionId={sessionId}
                />
                {remainingEntries.length > 0 ? (
                  <ProcessSummary
                    title={processSummaryTitle(
                      entriesSummaryMetrics(remainingEntries)
                    )}
                    entries={remainingEntries}
                    sessionId={sessionId}
                    hasFollowingContent={nextSegment?.type === 'content'}
                    forceOpen={forceOpen}
                  />
                ) : null}
              </div>
            )
          })}
        </div>
        {completedReply && copyText ? (
          <AssistantRunActions
            copyText={copyText}
            sessionId={sessionId}
            storageSeq={completedReply.storageSeq}
          />
        ) : null}
      </div>
    </div>
  )
}

export default memo(AssistantRunMessage)

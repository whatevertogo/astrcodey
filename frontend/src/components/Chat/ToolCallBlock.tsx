import { memo, useState, type ReactNode } from 'react'
import {
  toolCallHasError,
  toolCallIsTerminal,
  type ConversationBlock,
} from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { cn } from '../../lib/utils'
import { toolPanelScrollViewport } from '../../lib/styles'
import { RenderSpecViewer } from './RenderSpecViewer'
import './tools/builtinRenderers'
import {
  getToolRenderer,
  type ToolRenderer,
  type ToolRendererContext,
} from './toolRendererRegistry'
import { toolArgs, toolMeta } from './tools/helpers'
import { DefaultToolDetails, GuardedDetails } from './tools/shared'
import { buildStreamingAgentSpec } from './tools/agentSpec'
import { AgentChildSessionPanel } from './tools/AgentChildSessionPanel'
import { AskUserCard } from './tools/AskUserCard'
import { isPendingAskUser } from './tools/askUser'
import { ToolApprovalCard } from './tools/ToolApprovalCard'
import { Icon } from '../ui/Icon'

interface ToolCallBlockProps {
  block: Extract<ConversationBlock, { kind: 'toolCall' }>
  sessionId: string | null
  defaultOpen?: boolean
  summaryContent: ReactNode
  headerAction?: ReactNode
}

function ToolDetails({
  toolContext,
  approvalUi,
  renderer,
  agentChildUi,
}: {
  toolContext: ToolRendererContext
  approvalUi: ReactNode | null
  renderer?: ToolRenderer
  agentChildUi?: ReactNode | null
}) {
  if (toolContext.agentSpec) {
    return (
      <div className="space-y-3">
        <RenderSpecViewer spec={toolContext.agentSpec} />
        {agentChildUi}
      </div>
    )
  }
  if (approvalUi) return approvalUi
  const rendered = renderer?.render?.(toolContext)
  if (rendered !== undefined) {
    if (rendered === null) return agentChildUi ?? null
    return (
      <div className="space-y-3">
        {rendered}
        {agentChildUi}
      </div>
    )
  }
  if (agentChildUi) return agentChildUi
  return <DefaultToolDetails block={toolContext.block} />
}

function DetailRow({
  label,
  children,
}: {
  label: string
  children: ReactNode
}) {
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <span className="text-[11px] font-semibold uppercase tracking-wide text-text-muted">
        {label}
      </span>
      {children}
    </div>
  )
}

function DetailValue({ children }: { children: ReactNode }) {
  return (
    <div className="min-w-0 wrap-anywhere rounded bg-transparent font-mono text-[12px] leading-relaxed text-text-secondary">
      {children}
    </div>
  )
}

function formatArgs(args: Record<string, unknown>, fallback: string): string {
  if (Object.keys(args).length > 0) {
    return JSON.stringify(args, null, 2)
  }
  const trimmed = fallback.trim()
  if (!trimmed) return '{}'
  try {
    return JSON.stringify(JSON.parse(trimmed), null, 2)
  } catch {
    return trimmed
  }
}

function formatMetadata(metadata: unknown): string {
  if (metadata === undefined || metadata === null) return ''
  try {
    return JSON.stringify(metadata, null, 2)
  } catch {
    return String(metadata)
  }
}

function ToolCallDetailsPanel({
  block,
  sessionId,
  gatePending,
  headerAction,
}: {
  block: Extract<ConversationBlock, { kind: 'toolCall' }>
  sessionId: string | null
  gatePending: boolean
  headerAction?: ReactNode
}) {
  const [showRaw, setShowRaw] = useState(false)
  const switchSession = useAppStore((s) => s.switchSession)
  const linkedAgent = useAppStore((state) =>
    block.name === 'agent'
      ? state.agentSessions.find((agent) => agent.toolCallId === block.id)
      : undefined
  )
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const agentSpec =
    block.name === 'agent' && block.argumentsJson
      ? buildStreamingAgentSpec(block.argumentsJson)
      : undefined
  const context: ToolRendererContext = {
    block,
    args,
    meta,
    agentSpec,
  }
  const renderer = getToolRenderer(context)
  const approvalUi =
    block.name === 'askUser' ? (
      <AskUserCard block={block} sessionId={sessionId} args={args} />
    ) : null

  const detailArgs = showRaw ? formatArgs(args, block.arguments) : ''
  const detailMeta = showRaw ? formatMetadata(block.metadata) : ''
  const agentChildUi = linkedAgent ? (
    <AgentChildSessionPanel
      agent={linkedAgent}
      onOpenChild={(childSessionId) => void switchSession(childSessionId)}
    />
  ) : null

  return (
    <div
      className={cn(
        'my-1 ml-2 min-w-0 overflow-hidden rounded-lg border border-border bg-surface-soft/80 px-3 py-2',
        toolCallHasError(block.status) && 'border-danger/25 bg-danger-soft/30',
        block.status === 'cancelled' && 'border-warning/25 bg-warning-soft/25'
      )}
    >
      <div className={toolPanelScrollViewport}>
        <div className="space-y-2.5 pb-0.5">
          <div className="flex items-center justify-end gap-1.5">
            {headerAction}
            <button
              type="button"
              className={cn(
                'inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-mono text-[11px] transition-colors',
                showRaw
                  ? 'bg-surface-muted text-text-primary'
                  : 'text-text-muted hover:bg-surface-muted hover:text-text-secondary'
              )}
              onClick={() => setShowRaw((current) => !current)}
              aria-pressed={showRaw}
              title="查看原始调用参数与元数据"
            >
              <Icon name="code" size={11} />
              <span>Raw</span>
            </button>
          </div>

          {showRaw ? (
            <div className="space-y-2 rounded-md border border-border/80 bg-editor-bg/70 p-2.5">
              <DetailRow label="ID">
                <DetailValue>{block.id}</DetailValue>
              </DetailRow>
              <DetailRow label="Args">
                <pre className="m-0 max-h-[180px] overflow-auto whitespace-pre-wrap bg-transparent font-mono text-[11.5px] leading-relaxed text-text-secondary">
                  {detailArgs}
                </pre>
              </DetailRow>
              {detailMeta ? (
                <DetailRow label="Metadata">
                  <pre className="m-0 max-h-[180px] overflow-auto whitespace-pre-wrap bg-transparent font-mono text-[11.5px] leading-relaxed text-text-secondary">
                    {detailMeta}
                  </pre>
                </DetailRow>
              ) : null}
            </div>
          ) : null}

          {gatePending && sessionId && block.approval ? (
            <ToolApprovalCard
              sessionId={sessionId}
              toolName={block.name}
              approval={block.approval}
            />
          ) : (
            <div className="min-w-0">
              <ToolDetails
                toolContext={context}
                approvalUi={approvalUi}
                renderer={renderer}
                agentChildUi={agentChildUi}
              />
            </div>
          )}
        </div>
      </div>
    </div>
  )
}

function ToolCallBlock({
  block,
  sessionId,
  defaultOpen = false,
  summaryContent,
  headerAction,
}: ToolCallBlockProps) {
  const [isOpen, setIsOpen] = useState(defaultOpen)
  const gatePending =
    !toolCallIsTerminal(block.status) && block.approval != null
  const forceOpen = isPendingAskUser(block) || gatePending
  const open = forceOpen || isOpen

  return (
    <GuardedDetails
      className="group/row block max-w-full min-w-0 text-text-secondary"
      open={open}
      forceOpen={forceOpen}
      onOpenChange={setIsOpen}
    >
      <summary className="flex min-h-7 max-w-full cursor-pointer list-none items-center gap-1.5 rounded-md px-2 py-0.5 text-[12.5px] leading-snug text-text-secondary select-none transition-colors duration-100 hover:bg-surface-muted/70 hover:text-text-primary group-open/row:bg-surface-muted/50 [&::-webkit-details-marker]:hidden">
        <span className="flex min-w-0 flex-1 items-center">
          {summaryContent}
        </span>
        <span className="inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center text-text-muted/70 opacity-60 transition-all duration-150 ease-out group-hover/row:opacity-100 group-open/row:rotate-90 group-open/row:opacity-100">
          <Icon name="chevron-right" size={13} />
        </span>
      </summary>
      {open ? (
        <ToolCallDetailsPanel
          block={block}
          sessionId={sessionId}
          gatePending={gatePending}
          headerAction={headerAction}
        />
      ) : null}
    </GuardedDetails>
  )
}

export default memo(ToolCallBlock)

import { useState } from 'react'
import type { AgentSessionStatus } from '../../services/types'
import { useAppStore } from '../../store/conversation'
import type { SessionStreamStatus } from '../../store/sessionStreamController'
import { cn, projectNameFromDir } from '../../lib/utils'
import { PHASE_BG_CLASS } from '../../lib/styles'
import { effectiveConversationPhase } from '../../store/phaseHelpers'
import { Dropdown, Icon, IconButton } from '../ui'

const PHASE_LABELS: Record<string, string> = {
  idle: '就绪',
  thinking: '思考中',
  streaming: '生成中',
  calling_tool: '调用工具',
  compacting: '压缩中',
  error: '错误',
}

const STATUS_LABELS: Record<string, string> = {
  running: '运行中',
  completed: '已完成',
  failed: '失败',
}

const STREAM_STATUS_LABELS: Partial<Record<SessionStreamStatus, string>> = {
  connecting: '连接中',
  reconnecting: '正在重连',
  degraded: '实时连接异常',
}

interface TopBarProps {
  isSidebarOpen: boolean
  onToggleSidebar: () => void
}

function statusDotClass(status: AgentSessionStatus): string {
  switch (status) {
    case 'running':
      return 'text-accent'
    case 'completed':
      return 'text-success'
    case 'failed':
      return 'text-danger'
  }
}

export default function TopBar({
  isSidebarOpen,
  onToggleSidebar,
}: TopBarProps) {
  const phase = useAppStore((state) =>
    effectiveConversationPhase(state.control, state.compactSubmitting)
  )
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const activeSessionTitle = useAppStore((s) => s.activeSessionTitle)
  const workingDir = useAppStore((s) => s.workingDir)
  const agentSessions = useAppStore((s) => s.agentSessions)
  const switchSession = useAppStore((s) => s.switchSession)
  const sessionStreamStatus = useAppStore((s) => s.sessionStreamStatus)
  const sessionStreamError = useAppStore((s) => s.sessionStreamError)

  const [subsessionMenuOpen, setSubsessionMenuOpen] = useState(false)

  return (
    <header
      className={cn(
        'relative shrink-0 border-b border-border bg-panel-bg/92 backdrop-blur-[12px]',
        isSidebarOpen ? 'z-10 md:z-30' : 'z-30'
      )}
    >
      <div className="flex h-14 items-center gap-3 px-[var(--layout-page-padding-x)]">
        <div className="flex min-w-0 flex-1 items-center gap-2.5">
          {!isSidebarOpen && (
            <IconButton
              icon="sidebar"
              label="展开侧边栏"
              onClick={onToggleSidebar}
              className="-ml-1 shrink-0"
            />
          )}
          {activeSessionId !== null || phase !== 'idle' ? (
            <span
              className={cn(
                'h-2 w-2 shrink-0 rounded-full transition-[background-color] duration-300 ease-out',
                PHASE_BG_CLASS[phase] ?? PHASE_BG_CLASS.idle
              )}
              title={phase}
              aria-hidden="true"
            />
          ) : (
            <Icon name="chat" size={17} className="shrink-0 text-text-muted" />
          )}
          <span className="min-w-0 truncate text-[14px] font-semibold text-text-primary">
            {activeSessionId ? activeSessionTitle || '新会话' : '对话'}
          </span>
          {activeSessionId && workingDir && (
            <span
              className="hidden shrink-0 items-center gap-1 rounded-md border border-border bg-surface-soft px-2 py-0.5 text-[12px] text-text-muted sm:inline-flex"
              title={workingDir}
            >
              <Icon name="folder" size={12} />
              {projectNameFromDir(workingDir)}
            </span>
          )}
          {phase !== 'idle' && (
            <span className="shrink-0 text-[12px] text-text-secondary">
              {PHASE_LABELS[phase] ?? phase}
            </span>
          )}
          {STREAM_STATUS_LABELS[sessionStreamStatus] && (
            <span
              className={cn(
                'shrink-0 text-[12px]',
                sessionStreamStatus === 'degraded'
                  ? 'text-danger'
                  : 'text-text-secondary'
              )}
              title={sessionStreamError ?? undefined}
              aria-live="polite"
            >
              {STREAM_STATUS_LABELS[sessionStreamStatus]}
            </span>
          )}
        </div>

        {agentSessions.length > 0 && (
          <div className="ml-auto shrink-0">
            <Dropdown
              open={subsessionMenuOpen}
              onClose={() => setSubsessionMenuOpen(false)}
              label="子会话"
              align="right"
              trigger={
                <button
                  type="button"
                  className="inline-flex items-center gap-1 rounded-full bg-accent-soft/20 px-2 py-0.5 text-xs font-medium text-accent hover:bg-accent-soft/30"
                  onClick={() => setSubsessionMenuOpen((v) => !v)}
                  aria-expanded={subsessionMenuOpen}
                  aria-haspopup="menu"
                >
                  <Icon name="users" size={12} />
                  {agentSessions.length} 个子会话
                </button>
              }
            >
              {agentSessions.map((agent) => (
                <button
                  key={agent.childSessionId}
                  type="button"
                  className="flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-accent-soft/10"
                  role="menuitem"
                  onClick={() => {
                    switchSession(agent.childSessionId)
                    setSubsessionMenuOpen(false)
                  }}
                >
                  <span
                    className={statusDotClass(agent.status)}
                    aria-hidden="true"
                  >
                    ●
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="flex min-w-0 items-center gap-2">
                      <span className="truncate font-medium text-text-primary">
                        {agent.agentName}
                      </span>
                      <span className="shrink-0 text-[11px] text-text-secondary">
                        {agent.status === 'running' && agent.phase
                          ? PHASE_LABELS[agent.phase]
                          : STATUS_LABELS[agent.status]}
                      </span>
                    </span>
                    <span className="block truncate text-text-secondary">
                      {agent.task}
                    </span>
                    {agent.status === 'running' && agent.currentTool && (
                      <span className="block truncate text-[11px] text-text-secondary">
                        {agent.currentTool}
                      </span>
                    )}
                    {agent.status === 'completed' && agent.summary && (
                      <span className="block truncate text-[11px] text-text-secondary">
                        {agent.summary}
                      </span>
                    )}
                    {agent.status === 'failed' && agent.error && (
                      <span className="block truncate text-[11px] text-danger">
                        {agent.error}
                      </span>
                    )}
                  </span>
                </button>
              ))}
            </Dropdown>
          </div>
        )}
      </div>
    </header>
  )
}

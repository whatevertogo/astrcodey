import { useState } from 'react'
import type { AgentSessionStatus } from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'
import type { SessionStreamStatus } from '../../store/sessionStreamController'
import { cn, projectNameFromDir } from '../../lib/utils'
import { isSameWorkspaceDir } from '../../lib/workspacePaths'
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
  const hasDraftSession = useAppStore((s) => s.draftSession !== null)
  const activeSessionTitle = useAppStore((s) => s.activeSessionTitle)
  const workingDir = useAppStore((s) => s.workingDir)
  const defaultWorkspaceDir = useAppStore(
    (s) => s.workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
  )
  const agentSessions = useAppStore((s) => s.agentSessions)
  const switchSession = useAppStore((s) => s.switchSession)
  const sessionStreamStatus = useAppStore((s) => s.sessionStreamStatus)
  const sessionStreamError = useAppStore((s) => s.sessionStreamError)
  const dockOpen = useNavigationStore((s) => s.dockOpen)
  const toggleDock = useNavigationStore((s) => s.toggleDock)

  const [subsessionMenuOpen, setSubsessionMenuOpen] = useState(false)
  const hasConversation = Boolean(activeSessionId || hasDraftSession)
  const showProjectPrefix = Boolean(
    hasConversation &&
    workingDir &&
    !isSameWorkspaceDir(workingDir, defaultWorkspaceDir)
  )

  return (
    <header
      className={cn(
        'relative shrink-0 border-b border-border bg-panel-bg/92 backdrop-blur-[12px]',
        isSidebarOpen ? 'z-10 md:z-30' : 'z-30'
      )}
    >
      <div className="flex h-11 items-center gap-2 px-3.5">
        <div className="flex min-w-0 flex-1 items-center gap-2">
          {!isSidebarOpen && (
            <IconButton
              icon="sidebar"
              label="展开侧边栏"
              onClick={onToggleSidebar}
              className="-ml-1 h-7 w-7 shrink-0"
            />
          )}
          {showProjectPrefix && workingDir ? (
            <span
              className="hidden max-w-[160px] shrink-0 truncate text-[13px] text-text-muted sm:inline"
              title={workingDir}
            >
              {projectNameFromDir(workingDir)}
            </span>
          ) : null}
          {showProjectPrefix ? (
            <span className="hidden shrink-0 text-[12px] text-text-muted/60 sm:inline">
              /
            </span>
          ) : null}
          <span className="min-w-0 truncate text-[13px] font-medium text-text-primary">
            {hasConversation ? activeSessionTitle || '新会话' : '对话'}
          </span>
          {phase !== 'idle' && (
            <span className="inline-flex shrink-0 items-center gap-1.5 text-[11.5px] text-text-secondary">
              <span
                className={cn(
                  'h-1.5 w-1.5 shrink-0 rounded-full',
                  PHASE_BG_CLASS[phase] ?? PHASE_BG_CLASS.idle
                )}
                aria-hidden="true"
              />
              {PHASE_LABELS[phase] ?? phase}
            </span>
          )}
          {STREAM_STATUS_LABELS[sessionStreamStatus] && (
            <span
              className={cn(
                'shrink-0 text-[11.5px]',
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

        <div className="ml-auto flex shrink-0 items-center gap-1">
          {agentSessions.length > 0 && (
            <Dropdown
              open={subsessionMenuOpen}
              onClose={() => setSubsessionMenuOpen(false)}
              label="子会话"
              align="right"
              trigger={
                <button
                  type="button"
                  className="inline-flex items-center gap-1 rounded-md bg-accent-soft/30 px-2 py-1 text-[11.5px] font-medium text-accent hover:bg-accent-soft/50"
                  onClick={() => setSubsessionMenuOpen((v) => !v)}
                  aria-expanded={subsessionMenuOpen}
                  aria-haspopup="menu"
                >
                  <Icon name="users" size={12} />
                  {agentSessions.length}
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
          )}
          <IconButton
            icon="panel-right"
            label={dockOpen ? '收起工作区面板' : '展开工作区面板'}
            title="切换工作区面板 (Ctrl+\)"
            onClick={toggleDock}
            className={cn(
              'h-7 w-7',
              dockOpen && 'bg-surface-muted text-text-primary'
            )}
          />
        </div>
      </div>
    </header>
  )
}

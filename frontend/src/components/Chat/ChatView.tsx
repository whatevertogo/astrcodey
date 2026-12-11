import { useState } from 'react'
import { useAppStore } from '../../store/conversation'
import MessageList from './MessageList'
import InputBar from './InputBar'
import TopBar from './TopBar'
import { ChangedFilesBar } from './ChangedFilesBar'
import { PendingAskUserBanner } from './PendingAskUserBanner'
import { useKeybindings } from '../../hooks/useKeybindings'
import { cn, projectNameFromDir } from '../../lib/utils'
import { getHostBridge } from '../../lib/hostBridge'
import { Button, Icon } from '../ui'
import NewProjectModal from '../Sidebar/NewProjectModal'
import { effectiveConversationPhase } from '../../store/phaseHelpers'

interface ChatViewProps {
  isSidebarOpen: boolean
  onToggleSidebar: () => void
}

export default function ChatView({
  isSidebarOpen,
  onToggleSidebar,
}: ChatViewProps) {
  const hasBlocks = useAppStore((s) => s.blocks.length > 0)
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const workingDir = useAppStore((s) => s.workingDir)
  const recentSessionId = useAppStore((s) => s.sessions[0]?.sessionId ?? null)
  const createSession = useAppStore((s) => s.createSession)
  const switchSession = useAppStore((s) => s.switchSession)
  const compactSubmitting = useAppStore((s) => s.compactSubmitting)
  const phase = useAppStore((state) =>
    effectiveConversationPhase(state.control, state.compactSubmitting)
  )
  const [showNewProject, setShowNewProject] = useState(false)
  const bridge = getHostBridge()

  useKeybindings()
  const showHeroComposer =
    activeSessionId !== null && !hasBlocks && phase === 'idle'

  const handleCreateProject = async (dir: string) => {
    await createSession(dir)
    setShowNewProject(false)
  }

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      <TopBar isSidebarOpen={isSidebarOpen} onToggleSidebar={onToggleSidebar} />
      <PendingAskUserBanner />
      {activeSessionId === null ? (
        <div className="flex min-h-0 flex-1 flex-col items-center justify-center px-[var(--layout-page-padding-x)] pb-12 pt-6">
          <div className="mx-auto flex w-full max-w-[520px] flex-col items-center text-center">
            <span className="mb-5 inline-flex h-12 w-12 items-center justify-center rounded-2xl bg-accent-soft text-accent">
              <Icon name="spark" size={24} />
            </span>
            <h1 className="text-[24px] font-semibold tracking-[-0.02em] text-text-primary">
              开始新的开发对话
            </h1>
            <p className="mt-2 text-[14px] leading-relaxed text-text-secondary">
              选择一个本地项目目录创建会话，或从左侧边栏切换已有对话。
            </p>
            <div className="mt-6 flex flex-wrap items-center justify-center gap-3">
              <Button
                variant="primary"
                className="gap-1.5"
                onClick={() => setShowNewProject(true)}
              >
                <Icon name="folder" size={15} />
                <span>选择项目并开始</span>
              </Button>
              {recentSessionId && (
                <Button
                  variant="secondary"
                  onClick={() => void switchSession(recentSessionId)}
                >
                  继续最近会话
                </Button>
              )}
            </div>
          </div>
        </div>
      ) : (
        <div
          className={cn(
            'flex min-h-0 flex-1 flex-col',
            showHeroComposer &&
              'items-center justify-center px-[var(--layout-page-padding-x)] pb-12 pt-6'
          )}
        >
          {showHeroComposer ? (
            <div className="mx-auto mb-7 flex w-full max-w-[var(--layout-hero-composer-max-width)] flex-col items-center">
              <Icon
                name="spark"
                size={44}
                className="mb-4 text-text-muted/65"
              />
              <h1 className="text-center text-[clamp(26px,2.4vw,34px)] font-normal leading-tight tracking-[-0.025em] text-text-primary">
                要在{' '}
                <span className="decoration-text-muted/60 underline decoration-dotted underline-offset-[6px]">
                  {workingDir ? projectNameFromDir(workingDir) : 'astrcodey'}
                </span>{' '}
                内开发什么？
              </h1>
            </div>
          ) : (
            <>
              <MessageList
                sessionId={activeSessionId}
                isCompacting={phase === 'compacting'}
                manualCompact={compactSubmitting}
              />
              <ChangedFilesBar sessionId={activeSessionId} />
            </>
          )}
          <InputBar presentation={showHeroComposer ? 'hero' : 'docked'} />
        </div>
      )}
      {showNewProject && (
        <NewProjectModal
          onConfirm={handleCreateProject}
          onCancel={() => setShowNewProject(false)}
          canBrowse={bridge.canSelectDirectory}
          onSelectDirectory={bridge.selectDirectory}
        />
      )}
    </div>
  )
}

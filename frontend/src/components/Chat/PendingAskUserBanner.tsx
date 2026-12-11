import { useMemo } from 'react'
import type { PendingAskUserQuestion } from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { pendingAskUserKey } from '../../store/delta/applyDelta'
import { Icon } from '../ui'
import { AskUserCard } from './tools/AskUserCard'
import {
  pendingAskUserHasVisibleBlock,
  recoveredAskUserBlock,
} from './tools/askUser'

function PendingAskUserBannerContent({
  pendingAskUserQuestions,
}: {
  pendingAskUserQuestions: Record<string, PendingAskUserQuestion>
}) {
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const sessions = useAppStore((s) => s.sessions)
  const switchSession = useAppStore((s) => s.switchSession)
  const recoveredCallIdsKey = useAppStore((s) => {
    const active = s.activeSessionId
    if (!active) return ''
    let key = ''
    for (const question of Object.values(s.pendingAskUserQuestions)) {
      if (question.sessionId !== active) continue
      if (!pendingAskUserHasVisibleBlock(s.blocks, question)) {
        key += key ? `\0${question.callId}` : question.callId
      }
    }
    return key
  })

  const questions = useMemo(
    () => Object.values(pendingAskUserQuestions),
    [pendingAskUserQuestions]
  )
  const recoveredItems = useMemo(() => {
    if (!recoveredCallIdsKey || !activeSessionId) return []
    const recoveredCallIds = new Set(recoveredCallIdsKey.split('\0'))
    return questions
      .filter(
        (question) =>
          question.sessionId === activeSessionId &&
          recoveredCallIds.has(question.callId)
      )
      .map((question) => ({
        key: pendingAskUserKey(question.sessionId, question.callId),
        question,
        block: recoveredAskUserBlock(question),
      }))
  }, [activeSessionId, questions, recoveredCallIdsKey])

  const otherSessionQuestions = useMemo(
    () =>
      questions.filter((question) => question.sessionId !== activeSessionId),
    [activeSessionId, questions]
  )

  if (recoveredItems.length === 0 && otherSessionQuestions.length === 0) {
    return null
  }

  const titleFor = (sessionId: string) =>
    sessions.find((session) => session.sessionId === sessionId)?.title ??
    sessionId.slice(0, 8)

  return (
    <div className="border-b border-border bg-surface-soft/60 px-[var(--layout-page-padding-x)] py-2">
      <div className="mx-auto flex w-full max-w-[var(--layout-content-max-width)] flex-col gap-1.5">
        {recoveredItems.map(({ key, question, block }) => (
          <div
            key={key}
            className="rounded-lg border border-accent/30 bg-accent/5 p-3"
          >
            <AskUserCard
              block={block}
              sessionId={question.sessionId}
              args={block.argumentsJson ?? {}}
            />
          </div>
        ))}
        {otherSessionQuestions.map((question) => (
          <button
            key={pendingAskUserKey(question.sessionId, question.callId)}
            type="button"
            className="flex items-center gap-2 rounded-md border border-accent/30 bg-accent/5 px-3 py-1.5 text-left text-[13px] text-text-primary transition-colors hover:bg-accent/10"
            onClick={() => void switchSession(question.sessionId)}
          >
            <Icon name="spark" size={14} className="shrink-0 text-accent" />
            <span className="min-w-0 flex-1 truncate">
              会话「{titleFor(question.sessionId)}」有问题待回答：
              {question.questions[0]?.question}
            </span>
            <span className="shrink-0 text-[12px] text-text-muted">
              切换会话 →
            </span>
          </button>
        ))}
      </div>
    </div>
  )
}

// 当前会话在重连时可能丢失 live tool block，此处用 pending 快照恢复问卷；
// 其他会话的待回答问题仍渲染成可点击横幅。
export function PendingAskUserBanner() {
  const pendingAskUserQuestions = useAppStore((s) => s.pendingAskUserQuestions)
  if (Object.keys(pendingAskUserQuestions).length === 0) {
    return null
  }
  return (
    <PendingAskUserBannerContent
      pendingAskUserQuestions={pendingAskUserQuestions}
    />
  )
}

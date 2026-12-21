import type { SessionListItem } from '../../services/types'
import { isSameWorkspaceDir } from '../../lib/workspacePaths'

function compareAscii(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0
}

function compareIsoTimestampsAsc(a: string, b: string): number {
  const aMs = Date.parse(a)
  const bMs = Date.parse(b)
  const aValid = Number.isFinite(aMs)
  const bValid = Number.isFinite(bMs)
  if (aValid && bValid) {
    return aMs - bMs
  }
  if (aValid !== bValid) {
    return aValid ? -1 : 1
  }
  return compareAscii(a, b)
}

function earliestCreatedAt(sessions: SessionListItem[]): string {
  return sessions.reduce(
    (min, session) =>
      compareIsoTimestampsAsc(session.createdAt, min) < 0
        ? session.createdAt
        : min,
    sessions[0].createdAt
  )
}

/** 按各文件夹内最早会话的 createdAt 升序排列（先创建的在前）。 */
export function computeInitialProjectFolderOrder(
  sessions: SessionListItem[]
): string[] {
  const byWorkingDir = new Map<string, SessionListItem[]>()
  for (const session of sessions) {
    const group = byWorkingDir.get(session.workingDir)
    if (group) {
      group.push(session)
    } else {
      byWorkingDir.set(session.workingDir, [session])
    }
  }

  return [...byWorkingDir.entries()]
    .sort(([, aSessions], [, bSessions]) =>
      compareIsoTimestampsAsc(
        earliestCreatedAt(aSessions),
        earliestCreatedAt(bSessions)
      )
    )
    .map(([workingDir]) => workingDir)
}

/**
 * 保持已有顺序；移除已删项目；新文件夹追加到末尾（不重新排序）。
 */
export function syncProjectFolderOrder(
  currentOrder: string[],
  sessions: SessionListItem[]
): string[] {
  const activeDirs = new Set(sessions.map((session) => session.workingDir))
  const next = currentOrder.filter((workingDir) => activeDirs.has(workingDir))

  for (const session of sessions) {
    if (!next.includes(session.workingDir)) {
      next.push(session.workingDir)
    }
  }

  return next
}

/** 最近使用的会话在前（updatedAt 降序，相同时 createdAt 降序，再按 sessionId 稳定兜底）。 */
export function compareSessionsByLastUsed(
  a: SessionListItem,
  b: SessionListItem
): number {
  const byUpdated = compareIsoTimestampsAsc(b.updatedAt, a.updatedAt)
  if (byUpdated !== 0) return byUpdated
  const byCreated = compareIsoTimestampsAsc(b.createdAt, a.createdAt)
  if (byCreated !== 0) return byCreated
  return compareAscii(a.sessionId, b.sessionId)
}

export function groupSessionsByWorkingDir(
  sessions: SessionListItem[]
): Map<string, SessionListItem[]> {
  const groups = new Map<string, SessionListItem[]>()
  for (const session of sessions) {
    const existing = groups.get(session.workingDir)
    if (existing) {
      existing.push(session)
    } else {
      groups.set(session.workingDir, [session])
    }
  }
  for (const group of groups.values()) {
    group.sort(compareSessionsByLastUsed)
  }
  return groups
}

/** 将会话划分为无项目通用对话与按目录分组的项目会话。 */
export function partitionSessionsByWorkspace(
  sessions: SessionListItem[],
  defaultWorkspaceDir: string | null
): {
  projectlessSessions: SessionListItem[]
  projectGroups: Map<string, SessionListItem[]>
} {
  const projectlessSessions: SessionListItem[] = []
  const projectSessions: SessionListItem[] = []

  for (const session of sessions) {
    if (isSameWorkspaceDir(session.workingDir, defaultWorkspaceDir)) {
      projectlessSessions.push(session)
    } else {
      projectSessions.push(session)
    }
  }

  projectlessSessions.sort(compareSessionsByLastUsed)
  return {
    projectlessSessions,
    projectGroups: groupSessionsByWorkingDir(projectSessions),
  }
}

export type NewConversationTarget =
  | { kind: 'projectless' }
  | { kind: 'project'; workingDir: string }
  | { kind: 'prompt-user' }

export function resolveNewConversationTarget(params: {
  defaultWithoutProject: boolean
  defaultWorkspaceDir: string | null
  sessions: readonly SessionListItem[]
  workingDir: string | null
  activeSessionId: string | null
}): NewConversationTarget {
  if (params.defaultWithoutProject) {
    return { kind: 'projectless' }
  }
  const inheritedDir = resolveDefaultWorkingDir(
    params.sessions,
    params.workingDir,
    params.activeSessionId
  )
  if (!inheritedDir) {
    return { kind: 'prompt-user' }
  }
  if (isSameWorkspaceDir(inheritedDir, params.defaultWorkspaceDir)) {
    return { kind: 'projectless' }
  }
  return { kind: 'project', workingDir: inheritedDir }
}

export function resolveDefaultWorkingDir(
  sessions: readonly SessionListItem[],
  workingDir: string | null,
  activeSessionId: string | null
): string | null {
  if (workingDir) return workingDir
  const activeDir = sessions.find(
    (session) => session.sessionId === activeSessionId
  )?.workingDir
  if (activeDir) return activeDir
  if (sessions.length === 0) return null
  const recentSession = sessions.reduce((latest, session) =>
    compareSessionsByLastUsed(session, latest) < 0 ? session : latest
  )
  return recentSession.workingDir
}

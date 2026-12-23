import type {
  AgentSessionLink,
  ConversationBlock,
  ConversationControlState,
  ExtensionStateView,
  KeybindingInfo,
  PromptAttachment,
  SessionListItem,
  SlashCommandInfo,
  WorkspaceConfigView,
} from '../services/types'
import type { SessionStreamStatus } from './sessionStreamController'

export type MessageDelivery = 'queued' | 'inject'

/** 本次提交的落地方式；`queued` 时预览 URL 的所有权转交 pending 队列。 */
export type PromptDelivery = 'sent' | 'queued' | 'injected' | 'handled'

export interface PendingMessage {
  id: string
  text: string
  delivery: MessageDelivery
  attachments: PromptAttachment[]
}

export interface ActiveSessionStream {
  stop: () => void
}

export interface DraftSessionModelSelection {
  profileName: string
  modelId: string
}

export interface DraftSession {
  draftId: string
  /** `null` 表示无项目通用对话；非空字符串表示项目目录。 */
  workingDir: string | null
  modelOverride: DraftSessionModelSelection | null
}

export interface AppState {
  serverPort: number | null
  connectionStatus: 'disconnected' | 'connecting' | 'connected' | 'error'
  connectionError: string | null

  sessions: SessionListItem[]
  unsupportedLogCount: number
  corruptLogCount: number
  /** 文件夹（workingDir）显示顺序；应用启动后首次拉取会话时排序，之后仅追加/移除。 */
  projectFolderOrder: string[]
  activeSessionId: string | null
  draftSession: DraftSession | null
  /** 标识当前输入框归属的会话或草稿；草稿转正为真实会话时保持不变以避免清空输入。 */
  composerKey: string | null
  activeSessionTitle: string | null
  workingDir: string | null
  workspaceConfig: WorkspaceConfigView | null

  blocks: ConversationBlock[]
  /** 工具调用进入终态时 O(1) 递增，供工作区/扩展面板订阅而不每帧扫描 blocks。 */
  settledToolCount: number
  settledMutationCount: number
  /** Live preview block id -> owning turn id. Durable blocks never appear here. */
  transientBlockOwners: Record<string, string>
  control: ConversationControlState | null
  cursor: string | null
  timelineOlderCursor: string | null
  timelineHasOlder: boolean
  timelineLoading: boolean
  timelinePageBlockIds: string[][]
  timelineDetachedFromLatest: boolean
  compactSubmitting: boolean

  sessionStream: ActiveSessionStream | null
  sessionStreamStatus: SessionStreamStatus
  sessionStreamError: string | null
  modelRefreshKey: number
  configRefreshKey: number
  agentSessions: AgentSessionLink[]
  keybindings: KeybindingInfo[]
  slashCommands: SlashCommandInfo[]
  extensions: ExtensionStateView[]
  transientHint: string | null
  pendingMessages: PendingMessage[]
  composerDeliveryMode: MessageDelivery

  initServer: () => Promise<void>
  refreshSessions: () => Promise<void>
  refreshWorkspaceConfig: () => Promise<void>
  setWorkspaceConfig: (workspaceConfig: WorkspaceConfigView) => void
  startNewSession: (
    workingDir?: string | null,
    options?: { validateDirectory?: boolean }
  ) => Promise<boolean>
  setDraftModelOverride: (selection: DraftSessionModelSelection | null) => void
  deleteSession: (sessionId: string) => Promise<void>
  handleSessionDeleted: (
    sessionId: string,
    options?: { notifyUser?: boolean }
  ) => void
  handleGlobalRuntimeEvent: (
    event: import('../services/types').GlobalRuntimeEvent
  ) => void
  reconcileRemoteState: () => void
  forkSession: (sourceSessionId: string, storageSeq?: number) => Promise<void>
  deleteProject: (workingDir: string) => Promise<void>
  bumpModelRefreshKey: () => void
  switchSession: (sessionId: string) => Promise<void>
  refreshConversationSnapshot: () => Promise<string | null>
  loadOlderConversationItems: () => Promise<void>
  returnToLatestConversation: () => Promise<void>
  refreshExtensionData: (options?: { rethrow?: boolean }) => Promise<void>
  refreshCommands: () => Promise<void>
  executeExtensionCommand: (
    command: string,
    argumentsText?: string
  ) => Promise<boolean>
  submitPrompt: (
    text: string,
    attachments?: PromptAttachment[]
  ) => Promise<PromptDelivery | false>
  abortCurrentTurn: () => Promise<void>
  applyDelta: (delta: import('../services/types').ConversationDelta) => void
  clearTransientHint: () => void
  toggleComposerDeliveryMode: () => void
  injectPendingMessage: (id: string) => Promise<void>
  removePendingMessage: (id: string) => void
  resendPendingMessage: (id: string) => Promise<void>
  restorePendingMessage: (id: string) => PendingMessage | null
  flushPendingQueued: () => Promise<void>
}
